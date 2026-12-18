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
use crate::registry::Cli;

/// A folder (`None`) or a file and its contents, by its path relative to the run's home.
pub(crate) type SessionFile = (PathBuf, Option<Vec<u8>>);

/// The files of the archive `archive`, to put in the run's home, which together hold at most
/// `limit` bytes. Refused when the archive holds anything but folders and plain files at or
/// under `cli`'s session paths, or more than `limit`; `Failed` when it can't be read.
pub(crate) fn restore(cli: Cli, archive: &Path, limit: usize) -> Result<Vec<SessionFile>, Error> {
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
            paths.join(", ")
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
        if !paths.iter().any(|session| path.starts_with(session)) {
            return Err(holds(&path, "which is outside its sessions"));
        }
        let contents = match entry.header().entry_type() {
            tar::EntryType::Directory => None,
            tar::EntryType::Regular => {
                total = total.saturating_add(entry.size());
                if total > limit as u64 {
                    return Err(refused(format!(
                        "the session archive {} holds over {limit} bytes (64 MiB), more than \
                         one put takes",
                        archive.display()
                    )));
                }
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).map_err(unreadable)?;
                Some(bytes)
            }
            _ => return Err(holds(&path, "which isn't a folder or a plain file")),
        };
        files.push((path, contents));
    }
    Ok(files)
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
    partial.push(format!(".{}.partial", std::process::id()));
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
