//! Runs in a provider's environment ([`crate::spec::Placement::Provider`]): a cloud sandbox, or
//! any program that serves `eevee-sandbox`'s contract, rather than a process on this machine.
//!
//! A CLI there signs in from a provider secret ([`crate::spec::Login::Secret`]): the provider
//! resolves the secret named by [`crate::registry::Cli::secret`] when it creates the
//! environment, so its value never reaches eevee. Claude and Cursor read their variable
//! themselves; Codex and Devin read a file, which [`crate::registry::Cli::login_script`] writes
//! from the variable. Each environment may reach only its CLI's hosts
//! ([`crate::registry::Cli::hosts`]) and the spec's `additions.hosts`.

pub(crate) mod bridge;
pub(crate) mod environment;
mod exec;
mod full;
pub(crate) mod login;
pub(crate) mod prepare;
pub(crate) mod redact;
mod retry;
pub(crate) mod run;
mod scripts;
pub(crate) mod session;
pub(crate) mod session_env;
mod staged;
mod steps;
pub(crate) mod user;

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Kind};

/// `duration` in whole seconds, rounded up.
fn whole_seconds(duration: Duration) -> u64 {
    duration.as_secs_f64().ceil() as u64
}

/// `path`, absolute in the environment, relative to `/`.
fn relative(path: &Path) -> String {
    path_text(path).trim_start_matches('/').to_string()
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 16 random hex digits.
pub(crate) fn random_hex() -> Result<String, Error> {
    use std::io::Read;
    let mut bytes = [0u8; 8];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|e| Error::new(Kind::Failed, format!("can't read /dev/urandom: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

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

    /// Each script eevee runs in an environment parses, as it is sent: the files in `scripts/`,
    /// and the redaction's two, which Rust puts together around the part they share
    /// (`secrets_perl!`). Shell scripts (`*.sh`, run as `sh -c`) go through `bash -n` and
    /// `shellcheck -s sh`, and Perl (`*.pl`) through `perl -c`; a tool that isn't installed is
    /// skipped.
    #[test]
    fn every_script_parses() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/provider/scripts");
        let mut scripts: Vec<(String, String)> = (std::fs::read_dir(&folder).unwrap())
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read_to_string(&path).unwrap())
            })
            .collect();
        scripts.push((
            "REDACT_SCRIPT.pl".into(),
            super::redact::REDACT_SCRIPT.into(),
        ));
        scripts.push((
            "REDACT_STREAM.pl".into(),
            super::redact::REDACT_STREAM.into(),
        ));
        for (name, text) in scripts {
            let checks: &[&[&str]] = match name.rsplit_once('.').map(|(_, kind)| kind) {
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
                Some("pl") => &[&["perl", "-c", "-"]],
                _ => panic!("{name} is neither a shell script (.sh) nor Perl (.pl)"),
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
