//! A run's home: the user's own, or an isolated one holding only the CLI's stored login.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Kind};
use crate::registry::Cli;

/// The folder a run's CLI gets as `HOME`.
#[derive(Debug)]
pub struct RunHome {
    path: PathBuf,
    isolated: bool,
}

impl RunHome {
    /// A fresh temporary home linking only `cli`'s stored login under the user's home (`HOME`),
    /// removed when dropped. Refused when it would sit inside `workdir`, where the run could read
    /// its login as part of its workspace, and for Claude, which always runs in the user's home.
    pub fn isolated(cli: Cli, workdir: &Path) -> Result<RunHome, Error> {
        RunHome::isolated_from(&user_home(), cli, workdir)
    }

    /// [`RunHome::isolated`] with the user's home at `real`.
    pub fn isolated_from(real: &Path, cli: Cli, workdir: &Path) -> Result<RunHome, Error> {
        if cli == Cli::Claude {
            return Err(Error {
                kind: Kind::Refused,
                message: "Claude runs in the user's home; its tools are turned off by its \
                          command line"
                    .into(),
            });
        }
        let path = fresh_folder()?;
        // Dropped, and so removed, on any error below.
        let home = RunHome {
            path,
            isolated: true,
        };
        let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if canonical(&home.path).starts_with(canonical(workdir)) {
            return Err(Error {
                kind: Kind::Refused,
                message: format!(
                    "an isolated home would sit inside the workdir {}",
                    workdir.display()
                ),
            });
        }
        for login in logins(cli) {
            link_login(&real.join(login), &home.path.join(login)).map_err(|e| {
                failed(format!(
                    "can't link {}'s login {login} into its home: {e}",
                    cli.binary()
                ))
            })?;
        }
        Ok(home)
    }

    /// The user's own home, from `HOME`.
    pub fn user() -> RunHome {
        RunHome::user_at(&user_home())
    }

    /// The user's own home at `path`.
    pub fn user_at(path: &Path) -> RunHome {
        RunHome {
            path: path.to_path_buf(),
            isolated: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether this is an isolated home rather than the user's.
    pub fn is_isolated(&self) -> bool {
        self.isolated
    }
}

impl Drop for RunHome {
    fn drop(&mut self) {
        // Removes the links, never what they point at.
        if self.isolated {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Each CLI's stored login, relative to a home, which an isolated home links at the same place.
/// Codex keeps its login in `~/.codex/auth.json` (the run's `CODEX_HOME` points at the isolated
/// home's `.codex`), Devin in `~/.local/share/devin/credentials.toml`, and Cursor's `agent`, on a
/// Mac, in the user's keychain, which it finds under `HOME`. Claude never gets an isolated home.
fn logins(cli: Cli) -> &'static [&'static str] {
    match cli {
        Cli::Claude => &[],
        Cli::Codex => &[".codex/auth.json"],
        Cli::Devin => &[".local/share/devin/credentials.toml"],
        Cli::Cursor => &["Library/Keychains"],
    }
}

/// The user's home: `HOME`, or `/` without one.
fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Links a CLI's stored login `real` into an isolated home at `isolated`; a login the user
/// doesn't have is skipped, and the CLI reports it.
fn link_login(real: &Path, isolated: &Path) -> std::io::Result<()> {
    if !real.exists() || isolated.symlink_metadata().is_ok() {
        return Ok(());
    }
    std::fs::create_dir_all(isolated.parent().expect("a login has a parent folder"))?;
    match std::os::unix::fs::symlink(real, isolated) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

/// A new folder only this user can read, under the system's temporary folder.
fn fresh_folder() -> Result<PathBuf, Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    for _ in 0..16 {
        let path = base.join(format!(
            "eevee-home-{}-{}-{nanos:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(failed(format!(
                    "can't create a home in {}: {e}",
                    base.display()
                )));
            }
        }
    }
    Err(failed(format!(
        "can't create a home in {}: every name was taken",
        base.display()
    )))
}

fn failed(message: String) -> Error {
    Error {
        kind: Kind::Failed,
        message,
    }
}
