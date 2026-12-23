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
