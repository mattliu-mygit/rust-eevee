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

/// The most a session may take of one put as a tar (its files, their headers, and their
/// padding), so that the next run's put, which holds it with the run's own files and workdir,
/// stays under the contract's 64 MiB: 56 MiB.
pub(crate) const SESSION_LIMIT: u64 = 56 * 1024 * 1024;

/// A folder (`None`) or a file and its contents, by its path relative to the run's home.
pub(crate) type SessionFile = (PathBuf, Option<Vec<u8>>);

/// The files of the archive `archive`, to put in the run's home. Refused when the archive holds
/// anything but `cli`'s session paths and what their folders hold, folders and plain files, or
/// takes more than [`SESSION_LIMIT`] of a put; `Failed` when it can't be read.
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
                "the session archive {} takes over {SESSION_LIMIT} bytes of a put as a tar, \
                 more than the 56 MiB a session may take of a put's 64 MiB",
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
fn entry_size(path: &Path, size: u64) -> u64 {
    let blocks = |bytes: u64| bytes.div_ceil(512) * 512;
    let name = path.as_os_str().len() as u64;
    let long = if name > 100 {
        512 + blocks(name + 1)
    } else {
        0
    };
    512 + blocks(size) + long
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
            let mut header = tar::Header::new_gnu();
            header.set_mtime(mtime);
            match contents {
                None => {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_mode(0o700);
                    header.set_size(0);
                    builder.append_data(&mut header, path, std::io::empty())?;
                }
                Some(bytes) => {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_mode(0o600);
                    header.set_size(bytes.len() as u64);
                    builder.append_data(&mut header, path, bytes.as_slice())?;
                }
            }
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
