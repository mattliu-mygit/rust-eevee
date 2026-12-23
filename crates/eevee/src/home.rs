//! A run's home: the user's own, or an isolated one holding only the CLI's stored login. An
//! isolated home finds that login where the parent environment says the user keeps it: under its
//! `HOME`, or for Codex in its `CODEX_HOME` when it sets one, as Codex itself does.

use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::Error;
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
    /// login as part of its workspace (a sign-in check has no workdir), and for Claude, which
    /// always runs in the user's home. Codex's login goes in a home of Codex's own
    /// ([`RunHome::codex_home`], its `CODEX_HOME`), and the run's home is an empty folder inside
    /// that, so a command that reads the run's home can't reach the login.
    pub(crate) fn isolated(
        parent: &BTreeMap<String, String>,
        cli: Cli,
        workdir: Option<&Path>,
    ) -> Result<RunHome, Error> {
        if cli == Cli::Claude {
            return Err(Error::refused(
                "Claude runs in the user's home; its tools are turned off by its \
                          command line",
            ));
        }
        let root = fresh_folder("eevee-home")?;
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
            return Err(Error::refused(format!(
                "an isolated home would sit inside the workdir {}",
                workdir.display()
            )));
        }
        if cli == Cli::Codex {
            let path = home.root.join("home");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|e| Error::failed(format!("can't create {}: {e}", path.display())))?;
            home.path = path;
            home.codex_home = Some(home.root.clone());
        }
        for (login, linked) in logins(cli, parent) {
            link_login(&login, &home.root.join(linked)).map_err(|e| {
                Error::failed(format!(
                    "can't link {}'s login {} into its home: {e}",
                    cli.binary(),
                    login.display()
                ))
            })?;
        }
        Ok(home)
    }

    /// The user's own home at `path`.
    pub(crate) fn user_at(path: &Path) -> RunHome {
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

/// A new folder only this user can read, under the system's temporary folder, its name starting
/// with `prefix`.
pub(crate) fn fresh_folder(prefix: &str) -> Result<PathBuf, Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    for _ in 0..16 {
        let path = base.join(format!(
            "{prefix}-{}-{}-{nanos:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(Error::failed(format!(
                    "can't create a folder in {}: {e}",
                    base.display()
                )));
            }
        }
    }
    Err(Error::failed(format!(
        "can't create a folder in {}: every name was taken",
        base.display()
    )))
}

/// A fresh folder ([`fresh_folder`]) removed with everything in it when dropped.
pub(crate) struct TempFolder(PathBuf);

impl TempFolder {
    pub(crate) fn new(prefix: &str) -> Result<TempFolder, Error> {
        fresh_folder(prefix).map(TempFolder)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::error::Kind;

    /// The CLIs that get an isolated home; Claude runs in the user's.
    const ISOLATED: [Cli; 3] = [Cli::Codex, Cli::Devin, Cli::Cursor];

    /// Each CLI's stored login under the user's home, and where its isolated home links it:
    /// under the folder [`store`] names.
    fn logins_of(cli: Cli) -> &'static [(&'static str, &'static str)] {
        match cli {
            Cli::Claude => &[],
            Cli::Codex => &[(".codex/auth.json", "auth.json")],
            Cli::Devin => &[(
                ".local/share/devin/credentials.toml",
                ".local/share/devin/credentials.toml",
            )],
            Cli::Cursor => &[("Library/Keychains", "Library/Keychains")],
        }
    }

    /// A parent environment holding only `HOME`, so each CLI's login is under `home`.
    fn home_env(home: &Path) -> BTreeMap<String, String> {
        BTreeMap::from([("HOME".to_string(), home.display().to_string())])
    }

    /// Where an isolated home keeps `cli`'s login: Codex's own home (`CODEX_HOME`), outside the
    /// run's home, or the run's home.
    fn store(home: &RunHome, cli: Cli) -> PathBuf {
        match cli {
            Cli::Codex => home.codex_home().unwrap().to_path_buf(),
            _ => home.path().to_path_buf(),
        }
    }

    /// Every file and link under `root`, relative to it; folders only when empty.
    fn entries(root: &Path) -> BTreeSet<PathBuf> {
        let mut found = BTreeSet::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = path.symlink_metadata().unwrap();
                if meta.is_dir() {
                    stack.push(path);
                } else {
                    found.insert(path.strip_prefix(root).unwrap().to_path_buf());
                }
            }
        }
        found
    }

    #[test]
    fn an_isolated_home_links_only_the_clis_stored_login() {
        let folder = TempFolder::new("eevee-home-test").unwrap();
        let real = folder.path().join("real-home");
        let workdir = folder.path().join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let mut files: Vec<&str> = ISOLATED
            .iter()
            .flat_map(|cli| logins_of(*cli).iter().map(|(real, _)| *real))
            .collect();
        // Decoys: each CLI's own settings, and the user's other secrets.
        files.extend([
            ".claude.json",
            ".claude/.credentials.json",
            ".claude/settings.json",
            ".claude/CLAUDE.md",
            ".codex/config.toml",
            ".codex/AGENTS.md",
            ".config/devin/config.json",
            ".local/share/devin/sessions.db",
            ".cursor/cli-config.json",
            ".cursor/mcp.json",
            ".gitconfig",
            ".ssh/id_ed25519",
            ".config/gh/hosts.yml",
        ]);
        for file in &files {
            let path = real.join(file);
            if *file == "Library/Keychains" {
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join("login.keychain-db"), "keychain").unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, *file).unwrap();
            }
        }

        for cli in ISOLATED {
            let home = RunHome::isolated(&home_env(&real), cli, Some(&workdir)).unwrap();
            let root = home.path().to_path_buf();
            let stored = store(&home, cli);
            for folder in [&root, &stored] {
                assert!(
                    !folder.starts_with(&workdir),
                    "the home sits outside the workdir"
                );
            }
            let expected: BTreeSet<PathBuf> = logins_of(cli)
                .iter()
                .map(|(_, linked)| PathBuf::from(linked))
                .collect();
            assert_eq!(entries(&stored), expected, "{cli:?}");
            for (login, linked) in logins_of(cli) {
                let link = stored.join(linked);
                assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
                assert_eq!(std::fs::read_link(&link).unwrap(), real.join(login));
            }
            if cli == Cli::Codex {
                // The run's home is empty, so reading it can't reach the login.
                assert_eq!(entries(&root), BTreeSet::new());
                assert!(!stored.starts_with(&root));
            }

            // A second run gets a home of its own; dropping a home removes it and leaves the
            // user's login in place.
            let other = RunHome::isolated(&home_env(&real), cli, Some(&workdir)).unwrap();
            assert_ne!(other.path(), root);
            drop(home);
            assert!(!root.exists());
            assert!(!stored.exists());
            for (login, _) in logins_of(cli) {
                assert!(real.join(login).exists());
            }
        }

        // A login the user doesn't have is skipped: the CLI reports it.
        let empty = folder.path().join("empty-home");
        std::fs::create_dir_all(&empty).unwrap();
        for cli in ISOLATED {
            let home = RunHome::isolated(&home_env(&empty), cli, Some(&workdir)).unwrap();
            assert_eq!(entries(&store(&home, cli)), BTreeSet::new(), "{cli:?}");
        }

        // A home inside the workdir would let the run read its login as workspace: refused.
        let inside =
            RunHome::isolated(&home_env(&real), Cli::Codex, Some(Path::new("/"))).unwrap_err();
        assert_eq!(inside.kind, Kind::Refused);
    }

    #[test]
    fn claudes_isolated_home_is_refused() {
        let folder = TempFolder::new("eevee-home-test").unwrap();
        let real = folder.path().join("real-home");
        std::fs::create_dir_all(real.join(".claude")).unwrap();
        std::fs::write(real.join(".claude/.credentials.json"), "login").unwrap();
        let error = RunHome::isolated(&home_env(&real), Cli::Claude, None).unwrap_err();
        assert_eq!(error.kind, Kind::Refused);
        assert_eq!(
            error.message,
            "Claude runs in the user's home; its tools are turned off by its command line"
        );
    }
}
