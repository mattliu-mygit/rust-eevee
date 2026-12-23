//! Writing a file whole, so a reader sees the old file or the new one, never part of either.
//!
//! Both functions make the path's folder, write the bytes to a temporary file of a random name
//! beside the path (`.<name>.XXXXXX`, the name cut short when it is long), fsync it, move it to
//! the path, and fsync the folder ([`fsync`]), so the new file survives a crash of the machine
//! once they return. A write that fails removes its temporary file and leaves what was at the
//! path as it was.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tempfile::NamedTempFile;

/// Replaces the file at `path` with `bytes`. The file keeps the mode of the one it replaces (of
/// the file a link at `path` leads to, though the link itself is replaced); a new file gets
/// `0o666` less the process's umask, as `open` gives one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mode = fs::metadata(path)
        .ok()
        .map(|old| old.permissions().mode() & 0o777);
    let file = filled(path, bytes, mode)?;
    file.persist(path).map_err(|e| e.error)?;
    sync_folder(path)
}

/// Writes `bytes` to a new file at `path`, mode `0o666` less the process's umask, and fails with
/// [`io::ErrorKind::AlreadyExists`] when something is there, even something that appeared during
/// the write: of two writers, only the first succeeds.
pub fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file = filled(path, bytes, None)?;
    file.persist_noclobber(path).map_err(|e| e.error)?;
    sync_folder(path)
}

/// A temporary file beside `path`, holding `bytes` on disk. It is made with `mode`, or `0o666`,
/// less the umask, so it is never readable by more users than the file it replaces, and then set
/// to `mode` exactly before anything is written to it.
fn filled(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<NamedTempFile> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} names no file", path.display()),
        )
    })?;
    let folder = folder_of(path);
    fs::create_dir_all(folder)?;
    let mut prefix = std::ffi::OsString::from(".");
    prefix.push(OsStr::from_bytes(cut(name.as_bytes())));
    prefix.push(".");
    let mut file = tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(RANDOM)
        .permissions(Permissions::from_mode(mode.unwrap_or(0o666)))
        .tempfile_in(folder)?;
    if let Some(mode) = mode {
        file.as_file()
            .set_permissions(Permissions::from_mode(mode))?;
    }
    file.write_all(bytes)?;
    fsync(file.as_file())?;
    Ok(file)
}

/// The longest file name, in bytes, that macOS and Linux file systems take.
const NAME_MAX: usize = 255;
/// The random characters at the end of a temporary file's name.
const RANDOM: usize = 6;

/// As much of a file's `name` as a temporary file's name, `.<name>.` and [`RANDOM`] characters,
/// holds within [`NAME_MAX`]: cut between characters, since APFS refuses a name that isn't UTF-8.
fn cut(name: &[u8]) -> &[u8] {
    let most = NAME_MAX - 2 - RANDOM;
    if name.len() <= most {
        return name;
    }
    let mut end = most;
    if let Ok(text) = std::str::from_utf8(name) {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    &name[..end]
}

/// Fsyncs the folder holding `path`, so the name the write moved there is on disk too.
fn sync_folder(path: &Path) -> io::Result<()> {
    fsync(&File::open(folder_of(path))?)
}

/// The folder holding `path`: its parent, or the working folder for a bare name.
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Asks the kernel to write `file` to disk (`fsync(2)`), so the rename after it can't reach the
/// disk before the bytes do. On macOS this is not `F_FULLFSYNC`, which std's `sync_all` sends: that
/// also empties the drive's own cache, guarding against a power loss rather than a kernel crash,
/// and made a chat store's every change about twenty times slower.
fn fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for as long as `file` is borrowed.
    match unsafe { libc::fsync(file.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
