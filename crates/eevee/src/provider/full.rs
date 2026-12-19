//! Level `full` on a provider, and what every level with tools gets there.
//!
//! `full` allows everything, so it runs only where everything is the run's own: a provider's
//! environment, made for the run from the placement's image and deleted when it ends, holding
//! only what eevee puts (the workdir, the run's files, a fresh home) and reaching only the CLI's
//! hosts and the spec's. Each CLI's everything-allowed command line:
//!
//! ```text
//! claude -p … --dangerously-skip-permissions [--strict-mcp-config with settings: none]
//! codex exec --json … --dangerously-bypass-approvals-and-sandbox …
//! devin -p … --permission-mode dangerous --respect-workspace-trust false …
//! ```
//!
//! Cursor has no such mode, and is refused, as on this machine. On this machine Claude's and
//! Codex's `full` are refused even with `allow_full_locally`; Devin's runs there only with it.
//!
//! As at every level with tools, the CLI's stdout and stderr go to files in the run's folder
//! there, never back on its command, and come back only through the redaction once it has ended:
//! they are the run's output, its stream (Claude's and Codex's) or printed answer (Devin's) and
//! its stderr transcript, like any other output file ([`super::run`]).
//!
//! # `settings: none` above level `none`
//!
//! On this machine `settings: none` above `none` is refused where the user's own files would
//! still reach the run. A provider's environment holds none of them, so two refusals don't apply
//! there:
//!
//! - Devin's `settings: none` at `read_only`, `auto`, and `full`: its home is the environment's
//!   own, holding only the login written from the secret and a config of the run's rules. The
//!   workdir it starts in is what eevee puts, so it may hold project config: its own `.devin`
//!   config is still refused at `read_only` and `auto`, and at `read_only` the workdir must
//!   still be empty, as here. At `full` that `.devin` config loads, since dangerous mode
//!   already runs every call but those the run's deny rules name, which a project's allow rules
//!   don't override; its hooks and MCP servers start as the repository's scripts would. Other
//!   tools' config there, which Devin imports by default and could start MCP servers or hooks from
//!   (`.mcp.json`, `.claude/settings.json`, `.cursor/mcp.json`, `opencode.json`,
//!   `.zed/settings.json`), is turned off in that config (`read_config_from`), with those tools'
//!   rules and skills; `AGENTS.md` and plain skill folders still load.
//! - Claude's `auto` with `settings: none`: the user's MCP servers exist only on this machine,
//!   and the run loads none of the workdir's either (`--strict-mcp-config`); the workdir's own
//!   `.claude/settings.json` and `.claude/settings.local.json` are still refused.
//!
//! # Read-only inputs and mounts
//!
//! The paths a placement names in [`crate::spec::ProviderPlacement::read_only`] arrive read-only
//! by the modes in the put's tar ([`append_workdir`]): their files lose their write bits and
//! their folders are 0555, which a provider applies after the folders' contents, as `tar` does.
//! No command of eevee's changes a mode there. Modes are a guard, not a wall: a command running
//! as root ignores them, and the files' owner, usually the agent's user, can `chmod` them back.
//! A listed file's folder stays writable, so the file can be removed or replaced; list the
//! folder to keep it. A listed link is locked only as a link: what it points to keeps its mode.
//!
//! A placement's [`crate::spec::ProviderPlacement::mounts`] go in a second put, at `/`, after
//! the run's own files: each file or folder named by its absolute path relative to `/`
//! ([`append_mount`]), read-only ones by the same modes. Folders above a mount's path aren't in
//! the tar, so a provider makes the missing ones with its default mode and leaves existing ones
//! as they are.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Appends the workdir `workdir`'s contents to `builder` under `work/`: folders, files, and
/// links kept as links, never followed (anything else is left out), each with its own mode,
/// except those at or under a path of `read_only` (relative to the workdir): their folders 0555,
/// their files without write bits. Fails with [`TooLarge`] as soon as the tar would pass
/// `limit` bytes, before reading the file that would pass it.
pub(crate) fn append_workdir(
    builder: &mut tar::Builder<Vec<u8>>,
    workdir: &Path,
    read_only: &[PathBuf],
    limit: usize,
) -> io::Result<()> {
    let locked = |relative: &Path| {
        !relative.as_os_str().is_empty() && read_only.iter().any(|path| relative.starts_with(path))
    };
    append(
        builder,
        workdir,
        Path::new("work/"),
        Path::new(""),
        &locked,
        limit,
    )
}

/// A tar that would pass its limit, at least `size` bytes once the entry that passed it is in:
/// what [`append_workdir`] and [`append_mount`] fail with, before reading that entry.
#[derive(Debug)]
pub(crate) struct TooLarge {
    pub(crate) size: u64,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the tar would be at least {} bytes", self.size)
    }
}

impl std::error::Error for TooLarge {}

/// The [`TooLarge`] an error carries, if it is one.
pub(crate) fn too_large(error: &io::Error) -> Option<&TooLarge> {
    error.get_ref()?.downcast_ref()
}

/// A tar entry's header, and a file's padding at most.
const ENTRY_OVERHEAD: u64 = 1024;

/// Appends the mount of `local` (a file or a folder, a link to one put as what it points to) at
/// the absolute path `at` to `builder`, named relative to `/`: the file, or the folder and its
/// contents, with links kept as links, never followed (anything else is left out), each with its
/// own mode, or with `read_only` folders 0555 and files without write bits. Fails with
/// [`TooLarge`] as soon as the tar would pass `limit` bytes, before reading the file that would.
pub(crate) fn append_mount(
    builder: &mut tar::Builder<Vec<u8>>,
    local: &Path,
    at: &Path,
    read_only: bool,
    limit: usize,
) -> io::Result<()> {
    let local = local.canonicalize()?;
    let name = at.strip_prefix("/").unwrap_or(at);
    append(builder, &local, name, Path::new(""), &|_| read_only, limit)
}

/// Appends `here`, at `relative` under what is put, as the entry `prefix` joined with
/// `relative` (`prefix` itself for the top), and, for a folder, everything in it: links kept as
/// links, never followed, anything but folders, files, and links left out. An entry `locked`
/// says is locked by its `relative` path gets folder mode 0555 or loses its write bits; the rest
/// keep their own modes. Each entry's size comes from its metadata, checked against `limit`
/// with what the tar already holds before anything of it is read; a file is read only up to
/// that size, should it grow meanwhile.
fn append(
    builder: &mut tar::Builder<Vec<u8>>,
    here: &Path,
    prefix: &Path,
    relative: &Path,
    locked: &dyn Fn(&Path) -> bool,
    limit: usize,
) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(here)?;
    let data = match metadata.file_type().is_file() {
        true => metadata.len(),
        false => 0,
    };
    let size = (builder.get_ref().len() as u64)
        .saturating_add(ENTRY_OVERHEAD)
        .saturating_add(data);
    if size > limit as u64 {
        return Err(io::Error::other(TooLarge { size }));
    }
    let name = match relative.as_os_str().is_empty() {
        true => prefix.to_path_buf(),
        false => prefix.join(relative),
    };
    let lock = locked(relative);
    let mut header = tar::Header::new_gnu();
    header.set_metadata(&metadata);
    let kind = metadata.file_type();
    if kind.is_dir() {
        if lock {
            header.set_mode(0o555);
        }
        builder.append_data(&mut header, &name, io::empty())?;
        let mut entries: Vec<_> = std::fs::read_dir(here)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            append(
                builder,
                &entry.path(),
                prefix,
                &relative.join(entry.file_name()),
                locked,
                limit,
            )?;
        }
    } else if kind.is_symlink() {
        builder.append_link(&mut header, &name, std::fs::read_link(here)?)?;
    } else if kind.is_file() {
        if lock {
            header.set_mode(metadata.permissions().mode() & 0o555);
        }
        builder.append_data(&mut header, &name, File::open(here)?.take(metadata.len()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_paths_lose_their_write_bits_and_the_rest_keep_their_modes() {
        let dir = std::env::temp_dir().join(format!("eevee-full-pack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("inputs/sub")).unwrap();
        std::fs::create_dir_all(dir.join("inputsmore")).unwrap();
        std::fs::write(dir.join("inputs/a.txt"), "a").unwrap();
        std::fs::write(dir.join("inputs/sub/b.txt"), "b").unwrap();
        std::fs::write(dir.join("inputsmore/c.txt"), "c").unwrap();
        std::os::unix::fs::symlink("a.txt", dir.join("inputs/link")).unwrap();
        for (path, mode) in [
            ("inputs/a.txt", 0o764),
            ("inputs/sub/b.txt", 0o600),
            ("inputsmore/c.txt", 0o644),
            ("inputs", 0o755),
        ] {
            std::fs::set_permissions(dir.join(path), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let mut builder = tar::Builder::new(Vec::new());
        append_workdir(&mut builder, &dir, &[PathBuf::from("inputs")], usize::MAX).unwrap();
        let tar = builder.into_inner().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let found: Vec<(String, u32, bool)> = tar::Archive::new(tar.as_slice())
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path().unwrap().display().to_string();
                let link = entry.header().entry_type().is_symlink();
                (path, entry.header().mode().unwrap() & 0o7777, link)
            })
            .filter(|(path, _, _)| path != "work" && path != "work/")
            .collect();
        assert_eq!(
            found,
            [
                ("work/inputs".to_string(), 0o555, false),
                ("work/inputs/a.txt".to_string(), 0o544, false),
                ("work/inputs/link".to_string(), found[2].1, true),
                ("work/inputs/sub".to_string(), 0o555, false),
                ("work/inputs/sub/b.txt".to_string(), 0o400, false),
                ("work/inputsmore".to_string(), found[5].1, false),
                ("work/inputsmore/c.txt".to_string(), 0o644, false),
            ]
        );
    }
}
