//! Environment files: how a repository's sandboxes are made, read and checked, with the setup
//! secrets a product makes on its own machine, the setup script built-in steps turn into, the
//! dependency stores work starts from, and the scripts that prepare an environment.
//!
//! - [`file`](mod@file): the environment file's format ([`EnvironmentFile`]): image, setup, secrets,
//!   networks, start and teardown, resources, and the dependency store recipe.
//! - [`secrets`]: where each setup secret's value comes from (a command, the macOS Keychain, a
//!   variable, a file) and [`Minter`], which makes the values in memory.
//! - [`steps`]: `{"steps": [...]}` setups and the script they run as ([`Setup::script`]).
//! - [`stores`]: dependency stores: their index, when one is due, and whether work on a change
//!   starts from one (a hit, a near miss, or a miss), with the pack its checkout takes.
//! - [`prepare`]: what a product runs in an environment to set up with secrets on standard input
//!   and replaced in the output, to check none is left, and to make and unpack a store.
//! - [`runner`]: [`runner::Runner`], which runs those on a provider: the setup environment that
//!   makes a snapshot, and the sandbox work runs in, with the product's labels, records, stop,
//!   and room for snapshots through [`runner::Hooks`].
//! - [`shared`]: [`shared::Stores`], the stores of one machine, which every product on it shares:
//!   the index and environment files in eevee's folders, and the builds and eviction that
//!   `eevee-env store sync` runs, which only the stores' owner does.
//! - [`from_store`]: the calls a product makes to find, hold, and report stores, make room on its
//!   provider, and start work from a store: a sandbox, an eevee session, or a near miss topped up.
//! - [`starter`]: a repository's starter environment file, from the lockfiles on its default
//!   branch, which a product writes for a repository that has none.
//! - [`cli`]: the `eevee-env` command (`eevee-env store status|sync|build|rebuild|evict`, and
//!   `eevee-env env init`).
//!
//! Everything here blocks; nothing starts an async runtime.
//!
//! ```
//! use eevee_env::{Changes, Context, EnvironmentFile, Format, Minter};
//!
//! let file = EnvironmentFile::parse(
//!     r#"{"image": "registry.example.com/example-org/tools:1",
//!         "setup": {"steps": [{"uses": "bun", "token": "NPM_TOKEN"}, {"uses": "go"}]},
//!         "setup_secrets": [{"name": "NPM_TOKEN", "from": "env", "variable": "EXAMPLE_NPM_TOKEN"}],
//!         "setup_network": {"mode": "allow", "hosts": ["registry.npmjs.org", "proxy.golang.org"]}}"#,
//!     &Format::default(),
//! )?;
//! let minting = Minter::default().mint(&file.setup_secrets);
//! for failure in &minting.failures {
//!     eprintln!("{failure}");
//! }
//! let context = Context::new("repo", "/workspace")?
//!     .changes(Changes::Files(vec!["web/src/app.ts".into()]))
//!     .secrets(file.secret_names())
//!     .settings_file("/workspace/.setup-env")?;
//! let script = file.setup.as_ref().unwrap().script(&context);
//! assert!(script.contains("bun install --frozen-lockfile"));
//! # Ok::<(), eevee_env::Error>(())
//! ```

pub mod cli;
pub mod file;
pub mod from_store;
pub mod prepare;
pub mod runner;
pub mod secrets;
pub mod shared;
pub mod starter;
pub mod steps;
pub mod stores;

pub use file::{EnvironmentFile, Error, Format, StoreRecipe};
pub use secrets::{Minted, Minter, Minting, SecretSource, SecretValue, SetupSecret};
pub use steps::{
    Changes, Context, Install, Setup, Step, Tool, Where, in_skipped_folder, skipped_folder,
};

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use eevee_os::process::{Limits, RunError, run};

    /// What shellcheck isn't asked about, as the scripts mean it: a variable a script reads that
    /// its caller, an `eval`, or a trap's string sets (SC2154); a `cd` without `|| exit` under
    /// `set -e` (SC2164); and `local x=`, an empty value on purpose (SC1007).
    const SHELLCHECK_OFF: &str = "SC2154,SC2164,SC1007";

    /// Each script in `scripts/` parses: shell scripts (`*.sh`, run as `sh -c`) through `bash -n`
    /// and `shellcheck -s sh`, the setup's bash (`*.bash`) through `bash -n` and
    /// `shellcheck -s bash`, and Perl (`*.pl`) through `perl -c`; a tool that isn't installed is
    /// skipped.
    #[test]
    fn every_script_parses() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/scripts");
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).unwrap();
            let checks: &[&[&str]] = match path.extension().and_then(|kind| kind.to_str()) {
                Some("sh") => &[
                    &["bash", "-n"],
                    &[
                        "shellcheck",
                        "-s",
                        "sh",
                        "-S",
                        "warning",
                        "-e",
                        SHELLCHECK_OFF,
                        "-",
                    ],
                ],
                Some("bash") => &[
                    &["bash", "-n"],
                    &[
                        "shellcheck",
                        "-s",
                        "bash",
                        "-S",
                        "warning",
                        "-e",
                        SHELLCHECK_OFF,
                        "-",
                    ],
                ],
                Some("pl") => &[&["perl", "-c", "-"]],
                _ => panic!("{name} is neither a shell script (.sh, .bash) nor Perl (.pl)"),
            };
            for check in checks {
                parses(&name, &text, check);
            }
        }
    }

    /// Runs `check` with the script `text` on its stdin, failing the test unless it exits 0; a
    /// check whose program isn't installed is skipped, saying so.
    fn parses(name: &str, text: &str, check: &[&str]) {
        let limits = Limits {
            limit: Some(Duration::from_secs(60)),
            stop: None,
        };
        let mut command = Command::new(check[0]);
        command.args(&check[1..]);
        match run(&mut command, Some(text.as_bytes()), 64 * 1024, limits) {
            Ok(ran) => assert!(
                ran.status.success(),
                "{} on {name}: {}{}",
                check[0],
                String::from_utf8_lossy(&ran.stdout),
                String::from_utf8_lossy(&ran.stderr)
            ),
            Err(RunError::Spawn(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("{} isn't installed: {name} not checked with it", check[0]);
            }
            Err(e) => panic!("{} on {name}: {e:?}", check[0]),
        }
    }
}
