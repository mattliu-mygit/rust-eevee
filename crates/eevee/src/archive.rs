//! One session of a CLI on this machine, moved to and from the archives session carry uses on
//! a provider ([`crate::spec::SessionCarry`]): [`pack_session`] packs one local session into an
//! archive a provider run can restore, and [`unpack_session`] unpacks an archive a provider run
//! saved into a local home, so a conversation can move between this machine and a provider.
//!
//! An archive is the gzip tar a provider run reads and writes: folders and plain files, each at
//! its path relative to the CLI's home, under one of the CLI's session paths
//! ([`Cli::session_paths`]), at most 256 MiB as a tar. `home` is the folder those paths are
//! relative to: the user's `HOME` for Claude and Devin, and Codex's own home, `CODEX_HOME`
//! (`~/.codex` unless set), for Codex.
//!
//! What one session is, by CLI:
//!
//! | CLI | One session's files |
//! | --- | --- |
//! | Claude | `.claude/projects/<project>/<id>.jsonl` and the folder `.claude/projects/<project>/<id>/` (its sub-agents and tool results), in each project folder that has them |
//! | Codex | each `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl` |
//! | Devin | none alone: every session is in one database, `.local/share/devin/cli/sessions.db`, so packing is refused |
//! | Cursor | unknown: refused, as session carry refuses it |
//!
//! Both fail closed. Neither follows a link: a link, or anything but a folder or a plain file,
//! where a session's files are, or on the way to them below `home`, refuses the pack or the
//! unpack, naming it. For a pack that is any link in Codex's `sessions`, and a Claude project
//! folder that is a link holding the session's files. An unpack takes `session::restore`'s
//! checks first (only the CLI's session paths, no `..`, no link, at most 256 MiB), keeps only
//! the named session's files of the archive, as a pack would take them (a provider run's agent
//! could have written others, such as a project's memory), then checks every path it would
//! write before writing any; it replaces a session file already there whole (a file written
//! beside it, then renamed over it), and refuses Devin's database where one is already, which
//! holds every other local Devin session.
//!
//! A session moves with its files' paths as they were: a Claude session keeps its project
//! folder's name (named after the folder it ran in), and a Codex rollout its date folders.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Kind};
use crate::provider::session::{self, SESSION_LIMIT, SessionFile, entry_size};
use crate::registry::{Cli, SessionPath};

/// Packs `cli`'s session `session_id` in `home` into an archive at `save`, written whole (into
/// a file beside it, renamed over it), and returns the paths it holds, relative to `home`.
/// `Refused` for a CLI whose one session eevee can't take alone (Devin, Cursor), an id that
/// isn't a plain name (letters, digits, `-`, and `_`), a link on the way, or files over 256 MiB
/// as a tar; `Failed` when the session isn't there or can't be read or written.
pub fn pack_session(
    cli: Cli,
    home: &Path,
    session_id: &str,
    save: &Path,
) -> Result<Vec<PathBuf>, Error> {
    let name = cli.binary();
    let paths = known(cli)?;
    plain_id(cli, session_id)?;
    let roots = match cli {
        Cli::Claude => claude_roots(home, session_id)?,
        Cli::Codex => codex_roots(home, session_id)?,
        Cli::Devin => {
            return Err(refused(format!(
                "{name} keeps every session in one database ({}), so eevee can't pack one \
                 session alone",
                session::listed(paths)
            )));
        }
        Cli::Cursor => unreachable!("refused by known"),
    };
    if roots.is_empty() {
        return Err(Error::new(
            Kind::Failed,
            format!(
                "{name} has no session {session_id} in {} ({})",
                home.display(),
                session::listed(paths)
            ),
        ));
    }
    let mut packing = Packing {
        home,
        folders: Vec::new(),
        files: Vec::new(),
        size: 0,
    };
    for root in &roots {
        // The folders above it within its session path, which a restore makes again.
        let above: Vec<&Path> = (root.ancestors().skip(1))
            .filter(|folder| SessionPath::carries(paths, folder, true))
            .collect();
        for folder in above.into_iter().rev() {
            packing.folder(folder.to_path_buf())?;
        }
        packing.add(root)?;
    }
    packing.folders.sort();
    packing.folders.dedup();
    let mut entries: Vec<SessionFile> = (packing.folders.into_iter())
        .map(|folder| (folder, None))
        .collect();
    entries.extend(packing.files);
    session::save(save, &entries, now_seconds())?;
    Ok(entries.into_iter().map(|(path, _)| path).collect())
}

/// Unpacks `cli`'s session `session_id` from the archive `archive` into `home`, `cli`'s home,
/// and returns the paths it wrote, relative to `home`: each of the session's folders, made when
/// missing, and each of its files, replacing one already there whole. It writes only that
/// session's files, as [`pack_session`] would take them, and leaves out the archive's others:
/// a provider run's agent can write anything in its home, such as another session's
/// transcript or a project's memory, which Claude would load in later sessions here. Devin's
/// database is the one exception, as eevee can't tell its sessions apart: all of it, and its
/// `summaries`, are written, but only into a home without one. `Refused` for an id that isn't
/// a plain name, when the archive holds anything `session::restore` refuses,
/// when a path on the way to one of its files below `home` is a link or not a folder, when a
/// file's place holds anything but a plain file, or for Devin, when `home` already has a
/// session database; nothing is written then. `Failed` when the archive holds no file of the
/// session, or can't be read or written.
pub fn unpack_session(
    cli: Cli,
    archive: &Path,
    home: &Path,
    session_id: &str,
) -> Result<Vec<PathBuf>, Error> {
    let name = cli.binary();
    plain_id(cli, session_id)?;
    let entries = session::restore(cli, archive)?;
    let entries = of_session(cli, session_id, entries);
    if !entries.iter().any(|(_, contents)| contents.is_some()) {
        return Err(Error::new(
            Kind::Failed,
            format!(
                "the session archive {} holds no file of {name}'s session {session_id}",
                archive.display()
            ),
        ));
    }
    let failed = |path: &Path, e: std::io::Error| {
        Error::new(
            Kind::Failed,
            format!("can't unpack {name}'s session into {}: {e}", path.display()),
        )
    };
    if !std::fs::metadata(home)
        .map_err(|e| failed(home, e))?
        .is_dir()
    {
        return Err(refused(format!(
            "can't unpack {name}'s session into {}: it isn't a folder",
            home.display()
        )));
    }
    if cli == Cli::Devin {
        let store = home.join(".local/share/devin/cli");
        for file in ["sessions.db", "sessions.db-wal", "sessions.db-shm"] {
            if std::fs::symlink_metadata(store.join(file)).is_ok() {
                return Err(refused(format!(
                    "{name}'s session can't be unpacked into {}: it already has {}, which holds \
                     every other {name} session there and the archive's would replace",
                    home.display(),
                    store.join(file).display()
                )));
            }
        }
    }
    // Every path is checked before anything is written.
    for (path, contents) in &entries {
        let below = |(other, _): &SessionFile| other != path && other.starts_with(path);
        if contents.is_some() && entries.iter().any(below) {
            return Err(refused(format!(
                "the session archive {} holds {} as a file and something below it",
                archive.display(),
                path.display()
            )));
        }
        check_place(home, path, contents.is_none())?;
    }
    let mut written = Vec::new();
    for (path, contents) in &entries {
        // Checked again as it goes, so a link made meanwhile still stops it.
        check_place(home, path, contents.is_none())?;
        let mut folder = home.to_path_buf();
        let parts: Vec<Component> = path.components().collect();
        let last = parts.len() - 1;
        for (n, part) in parts.iter().enumerate() {
            folder.push(part);
            if n == last && contents.is_some() {
                break;
            }
            match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(failed(&folder, e));
                }
                _ => {}
            }
            let made = std::fs::symlink_metadata(&folder).map_err(|e| failed(&folder, e))?;
            if !made.is_dir() {
                return Err(not_plain(name, home, &folder));
            }
        }
        if let Some(bytes) = contents {
            write_whole(&folder, bytes).map_err(|e| failed(&folder, e))?;
        }
        written.push(path.clone());
    }
    Ok(written)
}

/// The entries of `entries` that are session `id`'s, as [`pack_session`] would take them: its
/// files, the folders above them, and, for Claude, its `<id>/` folder's own; all of Devin's.
fn of_session(cli: Cli, id: &str, entries: Vec<SessionFile>) -> Vec<SessionFile> {
    let names = |path: &Path| -> Vec<String> {
        (path.components())
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let transcript = format!("{id}.jsonl");
    let rollout = format!("-{id}.jsonl");
    // Claude's `.claude/projects/<project>/<id>.jsonl` and what `<project>/<id>/` holds.
    let claude_own = |parts: &[String], folder: bool| match parts.len() {
        4 => match folder {
            true => parts[3] == id,
            false => parts[3] == transcript,
        },
        n => n > 4 && parts[3] == id,
    };
    let own = |path: &Path, folder: bool| -> bool {
        let parts = names(path);
        match cli {
            Cli::Devin => true,
            Cli::Claude => claude_own(&parts, folder),
            Cli::Codex => {
                !folder
                    && (parts.last())
                        .is_some_and(|last| last.starts_with("rollout") && last.ends_with(&rollout))
            }
            Cli::Cursor => false,
        }
    };
    let files: Vec<PathBuf> = (entries.iter())
        .filter(|(path, contents)| contents.is_some() && own(path, false))
        .map(|(path, _)| path.clone())
        .collect();
    (entries.into_iter())
        .filter(|(path, contents)| match contents {
            Some(_) => files.contains(path),
            None => {
                own(path, true) || (files.iter()).any(|file| file != path && file.starts_with(path))
            }
        })
        .collect()
}

/// What [`pack_session`] has gathered.
struct Packing<'a> {
    home: &'a Path,
    folders: Vec<PathBuf>,
    files: Vec<SessionFile>,
    /// What the gathered files and folders take as a tar.
    size: u64,
}

impl Packing<'_> {
    fn folder(&mut self, path: PathBuf) -> Result<(), Error> {
        self.grow(&path, 0)?;
        self.folders.push(path);
        Ok(())
    }

    /// Adds the folder or plain file at `path`, relative to the home, and all a folder holds,
    /// never following a link.
    fn add(&mut self, path: &Path) -> Result<(), Error> {
        let full = self.home.join(path);
        let meta = std::fs::symlink_metadata(&full).map_err(|e| unreadable(&full, e))?;
        if meta.is_dir() {
            self.folder(path.to_path_buf())?;
            let mut names: Vec<PathBuf> = (std::fs::read_dir(&full)
                .map_err(|e| unreadable(&full, e))?)
            .map(|entry| entry.map(|entry| PathBuf::from(entry.file_name())))
            .collect::<Result<_, _>>()
            .map_err(|e| unreadable(&full, e))?;
            names.sort();
            for name in names {
                self.add(&path.join(name))?;
            }
            return Ok(());
        }
        if !meta.is_file() {
            return Err(refused(format!(
                "{} isn't a folder or a plain file, such as a link; eevee packs only those",
                full.display()
            )));
        }
        self.grow(path, meta.len())?;
        let bytes = read_plain(&full, SESSION_LIMIT).map_err(|e| unreadable(&full, e))?;
        // Read once, without following a link: what it read counts, should it have grown.
        self.size -= entry_size(path, meta.len());
        self.grow(path, bytes.len() as u64)?;
        self.files.push((path.to_path_buf(), Some(bytes)));
        Ok(())
    }

    /// Counts a file of `size` bytes at `path`, refusing the pack once the tar would pass
    /// `SESSION_LIMIT`.
    fn grow(&mut self, path: &Path, size: u64) -> Result<(), Error> {
        self.size = self.size.saturating_add(entry_size(path, size));
        if self.size > SESSION_LIMIT {
            return Err(refused(format!(
                "the session's files in {} take over {SESSION_LIMIT} bytes as a tar, more than \
                 the 256 MiB a session may take",
                self.home.display()
            )));
        }
        Ok(())
    }
}

/// `cli`'s session paths, or `Refused` for a CLI whose session store eevee doesn't know.
fn known(cli: Cli) -> Result<&'static [SessionPath], Error> {
    cli.session_paths().ok_or_else(|| {
        refused(format!(
            "{} can't pack or unpack a session: eevee doesn't know its session store",
            cli.binary()
        ))
    })
}

/// Refuses an id that isn't a plain name, which could name another path.
fn plain_id(cli: Cli, id: &str) -> Result<(), Error> {
    let plain = !id.is_empty()
        && id.len() <= 128
        && (id.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    match plain {
        true => Ok(()),
        false => Err(refused(format!(
            "{}'s session id {id:?} isn't a plain name of letters, digits, `-`, and `_`",
            cli.binary()
        ))),
    }
}

/// Claude's session `id`: in each project folder, its `<id>.jsonl` and its `<id>/` folder,
/// relative to `home`. A project folder that is a link refuses it when the session's files are
/// behind it, and is passed over otherwise.
fn claude_roots(home: &Path, id: &str) -> Result<Vec<PathBuf>, Error> {
    let projects = Path::new(".claude/projects");
    let Some(names) = plain_folder(home, projects)? else {
        return Ok(Vec::new());
    };
    let mut roots = Vec::new();
    for project in names {
        let folder = projects.join(&project);
        let meta = std::fs::symlink_metadata(home.join(&folder))
            .map_err(|e| unreadable(&home.join(&folder), e))?;
        if meta.is_symlink() {
            // Looked through only to refuse it when it holds the session, naming it.
            for path in [folder.join(format!("{id}.jsonl")), folder.join(id)] {
                if std::fs::symlink_metadata(home.join(&path)).is_ok() {
                    return Err(not_plain("claude", home, &home.join(&folder)));
                }
            }
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        for (path, folder_wanted) in [
            (folder.join(format!("{id}.jsonl")), false),
            (folder.join(id), true),
        ] {
            match std::fs::symlink_metadata(home.join(&path)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(unreadable(&home.join(&path), e)),
                Ok(meta) if meta.is_symlink() => {
                    return Err(not_plain("claude", home, &home.join(&path)));
                }
                Ok(meta) if meta.is_dir() == folder_wanted => roots.push(path),
                // Not something of the session's, such as a file named as its folder would be.
                Ok(_) => {}
            }
        }
    }
    Ok(roots)
}

/// Codex's session `id`: each rollout file named `rollout-<time>-<id>.jsonl` (or
/// `rollout-<id>.jsonl`) under `sessions`, relative to `home`.
fn codex_roots(home: &Path, id: &str) -> Result<Vec<PathBuf>, Error> {
    fn walk(home: &Path, folder: &Path, id: &str, roots: &mut Vec<PathBuf>) -> Result<(), Error> {
        let Some(names) = plain_folder(home, folder)? else {
            return Ok(());
        };
        let wanted = format!("-{id}.jsonl");
        for name in names {
            let path = folder.join(&name);
            let full = home.join(&path);
            let meta = std::fs::symlink_metadata(&full).map_err(|e| unreadable(&full, e))?;
            let text = name.to_string_lossy();
            let named = text.starts_with("rollout") && text.ends_with(&wanted);
            if meta.is_dir() {
                walk(home, &path, id, roots)?;
            } else if meta.is_symlink() {
                // It could hold the rollout, which eevee can't tell without following it.
                return Err(not_plain("codex", home, &full));
            } else if named && meta.is_file() {
                roots.push(path);
            } else if named {
                return Err(not_plain("codex", home, &full));
            }
        }
        Ok(())
    }
    let mut roots = Vec::new();
    walk(home, Path::new("sessions"), id, &mut roots)?;
    Ok(roots)
}

/// The names in the folder `path` below `home`, sorted, or `None` when it is missing; refused
/// when it, or a folder on the way to it below `home`, is a link or not a folder.
fn plain_folder(home: &Path, path: &Path) -> Result<Option<Vec<std::ffi::OsString>>, Error> {
    let mut full = home.to_path_buf();
    for part in path.components() {
        full.push(part);
        match std::fs::symlink_metadata(&full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(unreadable(&full, e)),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(not_plain("the session", home, &full)),
        }
    }
    let mut names: Vec<std::ffi::OsString> = (std::fs::read_dir(&full)
        .map_err(|e| unreadable(&full, e))?)
    .map(|entry| entry.map(|entry| entry.file_name()))
    .collect::<Result<_, _>>()
    .map_err(|e| unreadable(&full, e))?;
    names.sort();
    Ok(Some(names))
}

/// Refuses an unpack to `path` below `home` when a folder on the way is a link or not a
/// folder, or the place itself holds anything but a folder (for a folder) or a plain file (for
/// a file). Missing folders are fine: the unpack makes them.
fn check_place(home: &Path, path: &Path, folder: bool) -> Result<(), Error> {
    let mut full = home.to_path_buf();
    let parts: Vec<Component> = path.components().collect();
    for (n, part) in parts.iter().enumerate() {
        full.push(part);
        let meta = match std::fs::symlink_metadata(&full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(unreadable(&full, e)),
            Ok(meta) => meta,
        };
        let last = n == parts.len() - 1;
        let fits = match (last, folder) {
            (true, false) => meta.is_file(),
            _ => meta.is_dir(),
        };
        if !fits {
            return Err(not_plain("the session", home, &full));
        }
    }
    Ok(())
}

/// Reads the plain file at `path` once, without following a link, up to `limit` bytes; more
/// is an error.
fn read_plain(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("it isn't a plain file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other(format!(
            "it holds over {limit} bytes"
        )));
    }
    Ok(bytes)
}

/// Writes `bytes` to `path` whole: into a new file beside it, never one already there, then
/// renamed over it, which replaces a file there and never follows a link.
fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(
        ".{}.partial",
        crate::provider::run::random_hex().map_err(std::io::Error::other)?
    ));
    let beside = PathBuf::from(beside);
    let written = (|| {
        let mut file: File = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&beside)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&beside, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written
}

fn not_plain(name: &str, home: &Path, path: &Path) -> Error {
    refused(format!(
        "{name}'s files in {}: {} is a link or not what eevee expects there (a folder on the \
         way, a folder or a plain file at the end); eevee follows no link",
        home.display(),
        path.display()
    ))
}

fn unreadable(path: &Path, e: std::io::Error) -> Error {
    Error::new(Kind::Failed, format!("can't read {}: {e}", path.display()))
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
