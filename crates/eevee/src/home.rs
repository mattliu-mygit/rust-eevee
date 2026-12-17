//! A run's home: the user's own, or an isolated one holding only the CLI's stored login. An
//! isolated home finds that login where the parent environment says the user keeps it: under its
//! `HOME`, or for Codex in its `CODEX_HOME` when it sets one, as Codex itself does.

use std::collections::BTreeMap;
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
    /// The folder removed when an isolated home is dropped: the home itself, or for Codex its
    /// own home, which holds the run's.
    root: PathBuf,
    isolated: bool,
    codex_home: Option<PathBuf>,
}

impl RunHome {
    /// A fresh temporary home linking only `cli`'s stored login, found where the parent
    /// environment `parent` (such as [`crate::env::process_env`]) says the user keeps it, removed
    /// when dropped. Refused when it would sit inside `workdir`, where the run could read its
    /// login as part of its workspace, and for Claude, which always runs in the user's home.
    /// Codex's login goes in a home of Codex's own ([`RunHome::codex_home`], its `CODEX_HOME`),
    /// and the run's home is an empty folder inside that, so a command that reads the run's home
    /// can't reach the login.
    pub fn isolated_from(
        parent: &BTreeMap<String, String>,
        cli: Cli,
        workdir: &Path,
    ) -> Result<RunHome, Error> {
        RunHome::isolated_for(parent, cli, Some(workdir))
    }

    /// [`RunHome::isolated_from`], checked against `workdir` when the home is for a run that has
    /// one; a sign-in check has none.
    pub(crate) fn isolated_for(
        parent: &BTreeMap<String, String>,
        cli: Cli,
        workdir: Option<&Path>,
    ) -> Result<RunHome, Error> {
        if cli == Cli::Claude {
            return Err(Error::new(
                Kind::Refused,
                "Claude runs in the user's home; its tools are turned off by its \
                          command line"
                    .into(),
            ));
        }
        let root = fresh_folder()?;
        // Dropped, and so removed, on any error below.
        let mut home = RunHome {
            path: root.clone(),
            root,
            isolated: true,
            codex_home: None,
        };
        let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(workdir) = workdir
            && canonical(&home.root).starts_with(canonical(workdir))
        {
            return Err(Error::new(
                Kind::Refused,
                format!(
                    "an isolated home would sit inside the workdir {}",
                    workdir.display()
                ),
            ));
        }
        if cli == Cli::Codex {
            let path = home.root.join("home");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|e| failed(format!("can't create {}: {e}", path.display())))?;
            home.path = path;
            home.codex_home = Some(home.root.clone());
        }
        for (login, linked) in logins(cli, parent) {
            link_login(&login, &home.root.join(linked)).map_err(|e| {
                failed(format!(
                    "can't link {}'s login {} into its home: {e}",
                    cli.binary(),
                    login.display()
                ))
            })?;
        }
        Ok(home)
    }

    /// The user's own home at `path`.
    pub fn user_at(path: &Path) -> RunHome {
        RunHome {
            path: path.to_path_buf(),
            root: path.to_path_buf(),
            isolated: false,
            codex_home: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Codex's own home in an isolated home, holding its login, for its `CODEX_HOME`; `None` for
    /// the user's home and the other CLIs'.
    pub fn codex_home(&self) -> Option<&Path> {
        self.codex_home.as_deref()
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
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// Each CLI's stored login, where the parent environment `parent` says the user keeps it, and
/// where an isolated home links it, relative to the isolated home's root. Codex keeps its login
/// in `auth.json` in the user's `CODEX_HOME`, or `~/.codex` without one, linked at the root of
/// Codex's own home (the run's `CODEX_HOME`); Devin in `~/.local/share/devin/credentials.toml`,
/// and Cursor's `agent`, on a Mac, in the user's keychain, which it finds under `HOME`, both
/// linked at the same place. `~` is the parent's `HOME`. Claude never gets an isolated home.
fn logins(cli: Cli, parent: &BTreeMap<String, String>) -> Vec<(PathBuf, &'static str)> {
    let home = user_home_in(parent);
    match cli {
        Cli::Claude => Vec::new(),
        Cli::Codex => {
            let codex_home = parent
                .get("CODEX_HOME")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"));
            vec![(codex_home.join("auth.json"), "auth.json")]
        }
        Cli::Devin => vec![(
            home.join(".local/share/devin/credentials.toml"),
            ".local/share/devin/credentials.toml",
        )],
        Cli::Cursor => vec![(home.join("Library/Keychains"), "Library/Keychains")],
    }
}

/// The user's home a parent environment names: its `HOME`, or `/` without one.
pub(crate) fn user_home_in(parent: &BTreeMap<String, String>) -> PathBuf {
    parent
        .get("HOME")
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
    Error::new(Kind::Failed, message)
}
