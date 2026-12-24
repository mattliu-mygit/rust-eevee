//! A lock that one running copy of a program holds, such as the run lock Prompting Time reads:
//! the folder `<state>/<name>`, holding the files the taker writes into it and, last, `pid`, the
//! holder's process ID in decimal.
//!
//! `mkdir` is atomic, so of two copies started at once only one makes the folder. A lock outlives
//! a `kill -9`, and its process ID can later belong to any program, so a lock counts as held only
//! while its process lives, its ID is above 1, and its command line, as `ps -o command=` prints
//! it, runs the program ([`runs_program`]); any other lock is stale, and the next taker takes it
//! over. Every taker holds an exclusive lock on the folder `<state>/locks` while it makes a lock
//! or takes one over, so two takers that find one stale lock can't both take it, and a reader
//! ([`holder`], [`reading`]) holds a shared one, so it never reads a lock still being made.
//!
//! The folder outlives an in-place `exec`, which an open file's lock doesn't: std opens files
//! close-on-exec. A program that restarts itself that way takes its lock again, and keeps it
//! ([`RunLock::resumed`]).

use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fmt, io};

/// The folder under the state folder whose lock guards making, taking over, and reading a lock.
const GUARD: &str = "locks";
/// How long [`holder`] waits for a lock being made, which takes milliseconds, before it reads
/// without waiting, as when the taker was stopped mid-way.
const READ_WAIT: Duration = Duration::from_secs(2);
/// How often [`holder`] looks again while it waits.
const READ_POLL: Duration = Duration::from_millis(20);

/// Why [`take`] didn't take the lock.
#[derive(Debug)]
pub enum Taken {
    /// Another live process running the program holds it.
    Held {
        pid: u32,
    },
    Io(io::Error),
}

impl From<io::Error> for Taken {
    fn from(error: io::Error) -> Taken {
        Taken::Io(error)
    }
}

impl fmt::Display for Taken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Taken::Held { pid } => write!(f, "process {pid} holds the lock"),
            Taken::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Taken {}

/// A lock this process holds ([`take`]). Dropping it removes the lock while its pid is still
/// this process's.
#[derive(Debug)]
pub struct RunLock {
    path: PathBuf,
    guard: PathBuf,
    resumed: bool,
}

impl RunLock {
    /// The lock's folder, `<state>/<name>`, for files that go with the lock.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the lock already named this process, as after the program restarted itself in
    /// place: no other live process can have its ID.
    pub fn resumed(&self) -> bool {
        self.resumed
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Under the guard, so a taker never finds the folder half removed. Removed without it
        // when the guard can't be had, rather than left behind.
        let _guard = File::open(&self.guard).and_then(|guard| guard.lock().map(|()| guard));
        if pid_in(&self.path) == Some(std::process::id()) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Takes the lock `<state>/<name>` for this process; `name` is a path relative to `state`, such
/// as `run.lock`, and its folders are made. It makes the lock's folder, runs `fill` to write the
/// lock's other files into it, and writes `pid` last, so a lock whose pid names a process has
/// all of its files; when `fill` fails, the folder goes and the error is returned. A lock held
/// by another live process running `program` is refused with that process's ID; a stale one is
/// removed and made again. A lock that already names this process stays as it is, without
/// `fill`, and is [`RunLock::resumed`].
pub fn take(
    state: &Path,
    name: &str,
    program: &str,
    fill: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<RunLock, Taken> {
    let path = state.join(name);
    let guard = state.join(GUARD);
    fs::create_dir_all(&guard)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let held = File::open(&guard)?;
    held.lock()?;
    let lock = |resumed| RunLock {
        path: path.clone(),
        guard: guard.clone(),
        resumed,
    };
    let mut fill = Some(fill);
    if make(&path, &mut fill)? {
        return Ok(lock(false));
    }
    if pid_in(&path) == Some(std::process::id()) {
        return Ok(lock(true));
    }
    if let Some(pid) = live_holder(&path, program) {
        return Err(Taken::Held { pid });
    }
    fs::remove_dir_all(&path)?;
    if make(&path, &mut fill)? {
        return Ok(lock(false));
    }
    Err(Taken::Io(io::Error::other(format!(
        "{} was made again while its takeover held {}",
        path.display(),
        guard.display()
    ))))
}

/// The process holding the lock `<state>/<name>`: the one its pid names, when that ID is above 1
/// and the process lives and runs `program` ([`runs_program`]); `None` for a stale lock or none.
/// It waits up to 2 s for a lock being made, then reads it as it is ([`reading`]).
pub fn holder(state: &Path, name: &str, program: &str) -> Option<u32> {
    let _reading = reading(state);
    live_holder(&state.join(name), program)
}

/// A shared lock on the guard `<state>/locks`, held while the value lives ([`reading`]).
pub struct Reading(#[allow(dead_code)] File);

/// Holds a shared lock on the guard `<state>/locks` while the returned value lives, so no lock is
/// made or taken over meanwhile: each lock read under it ([`pid_in`]) holds all of its files and
/// its pid, or is stale. For a reader of several locks, or of a lock and the files that go with
/// it, at one moment; [`holder`] takes it for one lock. It waits up to 2 s for a lock being made,
/// which takes milliseconds, then gives `None`, as when the taker was stopped mid-way, and the
/// reader reads without it; `None` too without the guard's folder.
pub fn reading(state: &Path) -> Option<Reading> {
    let guard = File::open(state.join(GUARD)).ok()?;
    let until = Instant::now() + READ_WAIT;
    loop {
        match guard.try_lock_shared() {
            Ok(()) => return Some(Reading(guard)),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(READ_POLL)
            }
            Err(_) => return None,
        }
    }
}

/// Whether `command`, a command line as `ps` prints it, runs `program`: whether it holds
/// `program` as a whole word or as the last part of a path, such as `/bin/sh
/// /plugins/x/bin/whooper-run` for a script whose interpreter is the first word. `ps` joins the
/// arguments with spaces, so a path that holds a space can't be told from two words: this
/// matches it anyway, and also matches a command that names the program's path as an argument,
/// such as an editor open on it.
pub fn runs_program(command: &str, program: &str) -> bool {
    command.match_indices(program).any(|(start, _)| {
        let before = command[..start].chars().next_back();
        let after = command[start + program.len()..].chars().next();
        matches!(before, None | Some('/' | ' ')) && matches!(after, None | Some(' '))
    })
}

/// Makes the lock folder `path`, the first `fill` taken out of `fill`, and its pid; false when
/// the folder is there already. A lock it can't finish goes.
fn make(path: &Path, fill: &mut Option<impl FnOnce(&Path) -> io::Result<()>>) -> io::Result<bool> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error),
    }
    let made = fill
        .take()
        .map_or(Ok(()), |fill| fill(path))
        .and_then(|()| {
            crate::fs::write_atomic(
                &path.join("pid"),
                format!("{}\n", std::process::id()).as_bytes(),
                0o644,
            )
        });
    if let Err(error) = made {
        let _ = fs::remove_dir_all(path);
        return Err(error);
    }
    Ok(true)
}

/// [`holder`] of the lock folder `path`, read without the guard.
fn live_holder(path: &Path, program: &str) -> Option<u32> {
    let pid = pid_in(path).filter(|&pid| pid > 1)?;
    runs_program(command_line(pid)?.trim(), program).then_some(pid)
}

/// The process `pid`'s arguments joined by spaces, as `ps -o command=` prints them, from `/proc`,
/// which shows them for every user's processes as `ps` does. Empty for a zombie, which `ps` shows
/// as `[name] <defunct>`; neither runs a program.
#[cfg(target_os = "linux")]
fn command_line(pid: u32) -> Option<String> {
    let arguments = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(&arguments).replace('\0', " "))
}

/// The process `pid`'s arguments joined by spaces, as `ps -o command=` prints them, read from the
/// kernel in this process: `ps` would cost a process start, and in a Seatbelt sandbox, which
/// refuses setuid programs such as `/bin/ps`, it can't start at all. The kernel gives another
/// user's arguments only to root, which `ps` runs as, so for a process this one can't read but
/// that lives, such as another user's, `ps` answers as before; a zombie, which it shows as
/// `<defunct>`, and an ended process have none.
#[cfg(target_os = "macos")]
fn command_line(pid: u32) -> Option<String> {
    use crate::spawn::Spawn;
    use std::process::Command;

    arguments(pid).or_else(|| {
        crate::process::short_info(pid as i32)?;
        let output = Command::new("/bin/ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output_locked()
            .ok()?;
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    })
}

/// The process `pid`'s arguments joined by spaces, from `sysctl`'s `KERN_PROCARGS2`, which the
/// kernel gives for this user's live processes: the argument count, the executable's path, `NUL`s
/// up to an aligned start, then each argument ended by a `NUL`, then the environment.
#[cfg(target_os = "macos")]
fn arguments(pid: u32) -> Option<String> {
    use std::ffi::c_int;
    use std::ptr::null_mut;

    let sysctl = |mib: &mut [c_int], buffer: *mut libc::c_void, size: &mut usize| {
        // SAFETY: `buffer`, when not null, holds `size` bytes, and the kernel writes at most that.
        unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buffer,
                size,
                null_mut(),
                0,
            )
        }
    };
    // The longest arguments and environment the kernel takes, which `ps` reads them into too.
    let mut most: c_int = 0;
    let mut size = size_of_val(&most);
    if sysctl(
        &mut [libc::CTL_KERN, libc::KERN_ARGMAX],
        (&raw mut most).cast(),
        &mut size,
    ) != 0
    {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(most).ok()?];
    let mut size = buffer.len();
    let mib = &mut [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
    if sysctl(mib, buffer.as_mut_ptr().cast(), &mut size) != 0 {
        return None;
    }
    buffer.truncate(size);
    let count = c_int::from_ne_bytes(buffer.get(..size_of::<c_int>())?.try_into().ok()?);
    let rest = &buffer[size_of::<c_int>()..];
    let rest = &rest[rest.iter().position(|&byte| byte == 0)?..];
    let rest = &rest[rest.iter().position(|&byte| byte != 0)?..];
    let arguments: Vec<_> = rest
        .split(|&byte| byte == 0)
        .take(usize::try_from(count).ok()?)
        .map(String::from_utf8_lossy)
        .collect();
    Some(arguments.join(" "))
}

/// The process ID in the lock folder `path`'s pid file, while it has one, live or not: [`holder`]
/// says whether it holds the lock. A reader that checks several locks' processes at once reads
/// them under [`reading`].
pub fn pid_in(path: &Path) -> Option<u32> {
    fs::read_to_string(path.join("pid"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_runs_a_program_only_as_a_whole_path_part() {
        for (command, runs) in [
            ("/bin/sh /plugins/fake-agent/bin/fake-run", true),
            (
                "/bin/bash -e /Library/Application Support/plugins/x/bin/fake-run --once",
                true,
            ),
            ("/plugins/fake-agent/bin/fake-run", true),
            ("fake-run", true),
            ("/bin/sh fake-run", true),
            ("/bin/sh /plugins/fake-agent/bin/fake-runner", false),
            ("/bin/sh -c sleep 30 fake-run-helper", false),
            ("/usr/bin/vim notes-fake-run", false),
            ("/usr/bin/python3 -m fake_run", false),
            ("/bin/sleep 30 --fake-run", false),
            ("", false),
        ] {
            assert_eq!(runs_program(command, "fake-run"), runs, "{command:?}");
        }
    }

    /// The command line read in this process is the one `ps -o command=` prints: for this
    /// process, a child whose arguments hold spaces and an empty one, a zombie, an ended
    /// process, and process 1, which is root's, so on macOS this reads it through `ps`.
    #[test]
    fn a_command_line_is_the_one_ps_prints() {
        use crate::spawn::Spawn;
        use std::process::Command;

        let ps = |pid: u32| {
            let output = Command::new("/bin/ps")
                .args(["-o", "command=", "-p", &pid.to_string()])
                .output_locked()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let read = |pid: u32| command_line(pid).unwrap_or_default().trim().to_string();
        // `:` last, so the shell doesn't replace itself with `sleep`.
        let mut sleeping = Command::new("/bin/sh")
            .args(["-c", "sleep 30; :", "two words", "", "last"])
            .spawn_locked()
            .unwrap();
        let mut ended = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn_locked()
            .unwrap();
        // Unreaped until after the comparison, so its ID stays a zombie's.
        while !crate::process::exited(ended.id()) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for pid in [std::process::id(), sleeping.id(), 1] {
            let command = read(pid);
            assert!(!command.is_empty(), "{pid}");
            assert_eq!(command, ps(pid), "{pid}");
        }
        #[cfg(target_os = "macos")]
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(arguments(1), None, "only root reads root's arguments");
        }
        assert!(!runs_program(&read(ended.id()), "sh"));
        assert!(!runs_program(&ps(ended.id()), "sh"));
        ended.wait().unwrap();
        assert_eq!(read(ended.id()), "");
        assert_eq!(ps(ended.id()), "");
        let _ = sleeping.kill();
        let _ = sleeping.wait();
    }
}
