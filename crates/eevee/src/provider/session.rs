//! Session carry's archives on this machine ([`crate::spec::SessionCarry`]): reading one to
//! restore, which keeps only the CLI's session files, and writing one from the session files
//! the redaction read back whole ([`super::redact::REDACT_SCRIPT`]'s trees).
//!
//! An archive is a gzip tar of folders and plain files, each at its path relative to the run's
//! home (Codex's `CODEX_HOME`), at or under one of the CLI's session paths
//! ([`Cli::session_paths`]). A restore refuses anything else, such as the login's file, a
//! link, or a path with `..`, before anything is created, since the files go into the run's
//! home, where the login is too.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use crate::error::{Error, Kind};
use crate::registry::{Cli, SessionPath};

/// The most a session may take as a tar (its files, their headers, and their padding): 256 MiB.
/// The next run puts it in parts of its own ([`eevee_sandbox::parts`]), so the contract's 64 MiB
/// for one put doesn't bound it; this does, as the redaction reads it back whole and eevee holds
/// it in memory, there and here, at each save and restore.
pub(crate) const SESSION_LIMIT: u64 = 256 * 1024 * 1024;

/// A folder (`None`) or a file and its contents, by its path relative to the run's home.
pub(crate) type SessionFile = (PathBuf, Option<Vec<u8>>);

/// The files of the archive `archive`, to put in the run's home. Refused when the archive holds
/// anything but `cli`'s session paths and what their folders hold, folders and plain files, or
/// takes more than [`SESSION_LIMIT`] as a tar; `Failed` when it can't be read.
pub(crate) fn restore(cli: Cli, archive: &Path) -> Result<Vec<SessionFile>, Error> {
    let name = cli.binary();
    let paths = cli.session_paths().ok_or_else(|| {
        refused(format!(
            "{name} can't carry a session on a provider: eevee doesn't know its session store"
        ))
    })?;
    let unreadable = |e: std::io::Error| {
        Error::new(
            Kind::Failed,
            format!("can't read the session archive {}: {e}", archive.display()),
        )
    };
    let holds = |path: &Path, why: &str| {
        refused(format!(
            "the session archive {} holds {}, {why}; eevee restores only {name}'s session \
             files ({})",
            archive.display(),
            path.display(),
            listed(paths)
        ))
    };
    let file = File::open(archive).map_err(unreadable)?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));
    let mut files = Vec::new();
    let mut total: u64 = 0;
    for entry in tar.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let path = entry.path().map_err(unreadable)?.into_owned();
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(holds(&path, "which isn't a plain relative path"));
        }
        let folder = match entry.header().entry_type() {
            tar::EntryType::Directory => true,
            tar::EntryType::Regular => false,
            _ => return Err(holds(&path, "which isn't a folder or a plain file")),
        };
        if !SessionPath::carries(paths, &path, folder) {
            return Err(holds(
                &path,
                "which isn't one of its session paths or in one",
            ));
        }
        total = total.saturating_add(entry_size(&path, entry.size()));
        if total > SESSION_LIMIT {
            return Err(refused(format!(
                "the session archive {} takes over {SESSION_LIMIT} bytes as a tar, more than \
                 the 256 MiB a session may take",
                archive.display()
            )));
        }
        let contents = match folder {
            true => None,
            false => {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).map_err(unreadable)?;
                Some(bytes)
            }
        };
        files.push((path, contents));
    }
    Ok(files)
}

/// `cli`'s session paths, for a message.
pub(crate) fn listed(paths: &[SessionPath]) -> String {
    let names: Vec<&str> = paths.iter().map(|session| session.path).collect();
    names.join(", ")
}

/// What `files` take of a put as a tar, as [`restore`] counts it.
pub(crate) fn put_size(files: &[SessionFile]) -> u64 {
    (files.iter())
        .map(|(path, contents)| entry_size(path, contents.as_ref().map_or(0, |c| c.len() as u64)))
        .fold(0, u64::saturating_add)
}

/// What a file of `size` bytes at `path` takes of a tar: its header and its contents padded to
/// 512 bytes, and a long name's own header and blocks.
pub(crate) fn entry_size(path: &Path, size: u64) -> u64 {
    let blocks = |bytes: u64| bytes.div_ceil(512) * 512;
    let name = path.as_os_str().len() as u64;
    let long = if name > 100 {
        512 + blocks(name + 1)
    } else {
        0
    };
    512 + blocks(size) + long
}

/// A tar of `files`, each at its path under `home`, for the next run to put in parts at its root
/// and unpack there: every folder before the files, each folder above a file or a folder within
/// `home` included, as the archive may leave them out, folders `0700` and files `0600`.
pub(crate) fn put_tar(files: &[SessionFile], home: &Path, mtime: u64) -> std::io::Result<Vec<u8>> {
    let mut folders: Vec<&Path> = Vec::new();
    for (path, contents) in files {
        if contents.is_none() {
            folders.push(path);
        }
        folders.extend(
            path.ancestors()
                .skip(1)
                .filter(|a| !a.as_os_str().is_empty()),
        );
    }
    folders.sort();
    folders.dedup();
    let mut builder = tar::Builder::new(Vec::new());
    for folder in folders {
        append(&mut builder, &home.join(folder), None, mtime)?;
    }
    for (path, contents) in files {
        if let Some(bytes) = contents {
            append(&mut builder, &home.join(path), Some(bytes), mtime)?;
        }
    }
    builder.into_inner()
}

/// Appends a folder (`None`) or a file to `builder` at `path`, as an archive holds them.
fn append<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &Path,
    contents: Option<&[u8]>,
    mtime: u64,
) -> std::io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_mtime(mtime);
    match contents {
        None => {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o700);
            header.set_size(0);
            builder.append_data(&mut header, path, std::io::empty())
        }
        Some(bytes) => {
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o600);
            header.set_size(bytes.len() as u64);
            builder.append_data(&mut header, path, bytes)
        }
    }
}

/// Writes `files` to `save` as an archive, whole: into a file beside it, renamed over it once
/// written, so a failure leaves whatever was there.
pub(crate) fn save(save: &Path, files: &[SessionFile], mtime: u64) -> Result<(), Error> {
    let failed = |e: std::io::Error| {
        Error::new(
            Kind::Failed,
            format!("can't write the session archive {}: {e}", save.display()),
        )
    };
    let name = save.file_name().ok_or_else(|| {
        Error::new(
            Kind::Failed,
            format!(
                "can't write the session archive {}: it names no file",
                save.display()
            ),
        )
    })?;
    let mut partial = name.to_os_string();
    partial.push(format!(".{}.partial", super::run::random_hex()?));
    let partial = save.with_file_name(partial);
    let written = (|| {
        let file = File::create(&partial)?;
        let mut builder = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        for (path, contents) in files {
            append(&mut builder, path, contents.as_deref(), mtime)?;
        }
        let mut file = builder.into_inner()?.finish()?;
        file.flush()?;
        file.sync_all()?;
        std::fs::rename(&partial, save)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&partial);
        return Err(failed(e));
    }
    Ok(())
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_past_the_limit_is_refused_before_its_contents_are_read() {
        // One entry whose header says it is a byte over the limit, with no contents: the
        // restore refuses it from the header alone, never reading 256 MiB.
        let folder = tempfile_folder("restore-limit");
        let archive = folder.join("state.tar.gz");
        let mut header = tar::Header::new_gnu();
        header.set_path(".claude/projects/p/s.jsonl").unwrap();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(SESSION_LIMIT + 1);
        header.set_mode(0o600);
        header.set_cksum();
        let mut gz = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        gz.write_all(header.as_bytes()).unwrap();
        gz.finish().unwrap();
        let error = restore(Cli::Claude, &archive).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(
            error
                .message
                .contains("more than the 256 MiB a session may take"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_put_tar_holds_each_file_under_home_with_every_folder_first() {
        let files: Vec<SessionFile> = vec![
            (
                PathBuf::from(".claude/projects/p/s.jsonl"),
                Some(b"turn\n".to_vec()),
            ),
            (PathBuf::from(".claude/projects/q"), None),
        ];
        let tar = put_tar(&files, Path::new("home"), 7).unwrap();
        let mut archive = tar::Archive::new(tar.as_slice());
        let entries: Vec<(String, tar::EntryType, u32, Vec<u8>)> = (archive.entries().unwrap())
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().display().to_string();
                let kind = entry.header().entry_type();
                let mode = entry.header().mode().unwrap();
                let mut contents = Vec::new();
                entry.read_to_end(&mut contents).unwrap();
                (path, kind, mode, contents)
            })
            .collect();
        let folder = |path: &str| (path.to_string(), tar::EntryType::Directory, 0o700, vec![]);
        assert_eq!(
            entries,
            [
                folder("home/.claude"),
                folder("home/.claude/projects"),
                folder("home/.claude/projects/p"),
                folder("home/.claude/projects/q"),
                (
                    "home/.claude/projects/p/s.jsonl".to_string(),
                    tar::EntryType::Regular,
                    0o600,
                    b"turn\n".to_vec()
                ),
            ]
        );
    }

    fn tempfile_folder(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("eevee-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}
