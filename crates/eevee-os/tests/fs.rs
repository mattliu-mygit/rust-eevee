//! `fs::write_atomic` and `fs::write_new`: the mode a file gets, what a failed write leaves, and
//! what a reader sees during a write.

mod support;

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use eevee_os::fs::{write_atomic, write_new};
use support::in_child;
use tempfile::tempdir;

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The names in `folder`, in order.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_replaced_file_keeps_its_mode() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, "old").unwrap();
    // Wider than a umask of 022 would leave a new file, so the mode is set, not derived.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o606)).unwrap();
    write_atomic(&path, b"new").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    assert_eq!(mode(&path), 0o606);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    write_atomic(&path, b"newer").unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(names(folder.path()), ["settings.toml"]);
}

#[test]
fn a_new_file_takes_its_mode_from_the_umask() {
    let tmp = std::env::temp_dir();
    let vars = [("TMPDIR", tmp.to_str().unwrap())];
    if !in_child("a_new_file_takes_its_mode_from_the_umask", &vars) {
        return;
    }
    // SAFETY: umask only sets the process's mask; this child process runs this one test alone.
    unsafe { libc::umask(0o027) };
    let folder = tempdir().unwrap();
    let atomic = folder.path().join("atomic");
    write_atomic(&atomic, b"bytes").unwrap();
    assert_eq!(mode(&atomic), 0o640);
    let new = folder.path().join("new");
    write_new(&new, b"bytes").unwrap();
    assert_eq!(mode(&new), 0o640);
}

#[test]
fn the_folder_is_made() {
    let folder = tempdir().unwrap();
    let atomic = folder.path().join("a/b/atomic.json");
    write_atomic(&atomic, b"{}").unwrap();
    assert_eq!(fs::read_to_string(&atomic).unwrap(), "{}");
    let new = folder.path().join("c/d/new.json");
    write_new(&new, b"{}").unwrap();
    assert_eq!(fs::read_to_string(&new).unwrap(), "{}");
}

#[test]
fn a_failed_write_leaves_no_temporary_file() {
    let folder = tempdir().unwrap();
    // A file can't be moved over a folder, so the write fails after its temporary file is made.
    let path = folder.path().join("taken");
    fs::create_dir(&path).unwrap();
    write_atomic(&path, b"bytes").unwrap_err();
    assert!(path.is_dir());
    assert_eq!(names(folder.path()), ["taken"]);
}

#[test]
fn a_file_name_as_long_as_the_system_takes_is_written() {
    // The temporary file's name holds the target's, so it must be cut short to fit too; a name
    // cut inside a character would be refused by a file system that takes only UTF-8, as APFS.
    let folder = tempdir().unwrap();
    for name in ["c".repeat(255), "é".repeat(127)] {
        let atomic = folder.path().join(&name);
        write_atomic(&atomic, b"old").unwrap();
        write_atomic(&atomic, b"new").unwrap();
        assert_eq!(fs::read_to_string(&atomic).unwrap(), "new");
        fs::remove_file(&atomic).unwrap();
        write_new(&atomic, b"new").unwrap();
        assert_eq!(fs::read_to_string(&atomic).unwrap(), "new");
    }
    assert_eq!(names(folder.path()), ["c".repeat(255), "é".repeat(127)]);
}

#[test]
fn write_new_never_replaces_a_file() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("environment.json");
    write_new(&path, b"first").unwrap();
    let refused = write_new(&path, b"second").unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::AlreadyExists);
    assert_eq!(fs::read_to_string(&path).unwrap(), "first");
    assert_eq!(names(folder.path()), ["environment.json"]);
}

#[test]
fn a_reader_never_sees_part_of_a_file() {
    const SIZE: usize = 256 * 1024;
    const WRITES: usize = 100;
    let folder = tempdir().unwrap();
    let path = folder.path().join("index.json");
    let (a, b) = (vec![b'a'; SIZE], vec![b'b'; SIZE]);
    write_atomic(&path, &a).unwrap();
    let done = AtomicBool::new(false);
    let (done, path, a, b) = (&done, &path, &a, &b);
    std::thread::scope(|scope| {
        let mut readers = Vec::new();
        for _ in 0..4 {
            readers.push(scope.spawn(move || {
                let mut reads = 0;
                while !done.load(Ordering::Relaxed) {
                    let read = fs::read(path).unwrap();
                    assert!(read == *a || read == *b, "read {} bytes", read.len());
                    reads += 1;
                }
                reads
            }));
        }
        // A failed write panics only once the readers are told to stop, so the test can't hang.
        let written = (0..WRITES).try_for_each(|write| {
            let bytes = if write % 2 == 0 { b } else { a };
            write_atomic(path, bytes)
        });
        done.store(true, Ordering::Relaxed);
        written.unwrap();
        let reads: usize = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert!(reads > 0);
    });
    assert_eq!(names(folder.path()), ["index.json"]);
}
