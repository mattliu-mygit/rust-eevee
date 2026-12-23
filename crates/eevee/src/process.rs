//! What `run_once` and sessions share about running a CLI as a process on this machine: its
//! transcript folder, stopping its process tree, and quoting its stderr.
//!
//! A CLI runs in a process group of its own, which it leads, so its group id is its pid. Until
//! the CLI is reaped its pid can't be reused, so signalling the group can't reach another
//! process: the runner checks whether the CLI exited without reaping it ([`exited`]), signals
//! the group, and only then reaps it.
//!
//! What the CLI starts in a session or group of its own, such as a dev server an agent started
//! with `setsid`, isn't in that group. Ending a CLI ends those too ([`kill_tree`]): every process
//! group holding a process below the CLI's group, found by walking parent process ids.

use std::collections::BTreeSet;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Kind};
use crate::spec::RunSpec;
use eevee_sandbox::spawn::Spawn;

/// How long a stopped CLI gets between `SIGTERM` and `SIGKILL`, and how long the stream's last
/// lines get to arrive after the CLI exits.
pub(crate) const GRACE: Duration = Duration::from_secs(2);
/// How often a runner looks at the CLI, the clock, and its cancel.
pub(crate) const POLL: Duration = Duration::from_millis(20);

/// Stops a CLI and everything it started: `SIGTERM` to its group, then, once the CLI exits or
/// the grace passes, `SIGKILL` to `groups` and every group below them, and reaps the CLI.
/// `groups` is [`tree`] of the CLI, found while the CLI was still running, before anything that
/// can end it, since what the CLI started itself has a new parent once it exits.
pub(crate) fn stop(pid: u32, child: &mut Child, groups: BTreeSet<i32>) {
    end(pid, groups);
    let _ = child.wait();
}

/// [`stop`] without reaping: `SIGTERM`s the CLI `pid`'s group, waits up to [`GRACE`] for the
/// CLI to exit, then kills `groups`. Only while the CLI is unreaped.
pub(crate) fn end(pid: u32, groups: BTreeSet<i32>) {
    signal_group(pid, libc::SIGTERM);
    let since = Instant::now();
    while !exited(pid) && since.elapsed() < GRACE {
        std::thread::sleep(POLL);
    }
    kill(groups);
}

/// `SIGKILL`s the group the CLI `pid` leads and every group below it; only while the CLI is
/// unreaped. Once the CLI has exited, what it started itself has a new parent and is out of
/// reach; what a process still in its group started, as a tool's shell starts a command, isn't.
pub(crate) fn kill_tree(pid: u32) {
    kill(tree(pid));
}

/// The group the CLI `pid` leads and every group below it; only while the CLI is unreaped.
pub(crate) fn tree(pid: u32) -> BTreeSet<i32> {
    let mut groups = BTreeSet::from([pid as i32]);
    groups.extend(below(&groups));
    groups
}

/// Freezes `groups` with `SIGSTOP`, and what appears below them until nothing new does, so
/// nothing in them can start another group meanwhile, then `SIGKILL`s all of it. A group other
/// than the CLI's could, in principle, have ended and had its id reused by the time it is
/// signalled; that takes the system wrapping its process ids within the stop.
fn kill(mut groups: BTreeSet<i32>) {
    loop {
        for &group in &groups {
            unsafe { libc::killpg(group, libc::SIGSTOP) };
        }
        let mut found = below(&groups);
        found.extend(groups.iter().copied());
        if found == groups {
            break;
        }
        groups = found;
    }
    for &group in &groups {
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
}

/// The process groups below `groups`: the group of each process in them and of each process
/// those started, however deep, by parent process id, leaving out the groups of this process
/// and its ancestors, which a CLI in this process's session could join. Empty when the process
/// table can't be read.
fn below(groups: &BTreeSet<i32>) -> BTreeSet<i32> {
    let rows = processes();
    let mut under: BTreeSet<i32> = rows
        .iter()
        .filter(|row| groups.contains(&row.group))
        .map(|row| row.pid)
        .collect();
    loop {
        let more: Vec<i32> = rows
            .iter()
            .filter(|row| !under.contains(&row.pid) && under.contains(&row.parent))
            .map(|row| row.pid)
            .collect();
        if more.is_empty() {
            break;
        }
        under.extend(more);
    }
    let mut mine = BTreeSet::new();
    let mut pid = std::process::id() as i32;
    while pid > 1 {
        let Some(row) = rows.iter().find(|row| row.pid == pid) else {
            break;
        };
        mine.insert(row.group);
        pid = row.parent;
    }
    rows.iter()
        .filter(|row| under.contains(&row.pid) && !mine.contains(&row.group) && row.group > 1)
        .map(|row| row.group)
        .collect()
}

/// One process in the process table.
struct Row {
    pid: i32,
    parent: i32,
    group: i32,
}

/// Every process, from `/proc`.
#[cfg(target_os = "linux")]
fn processes() -> Vec<Row> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let pid: i32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // `pid (command) state ppid pgrp ...`; the command may hold spaces and parentheses.
            let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace().skip(1);
            let parent = fields.next()?.parse().ok()?;
            let group = fields.next()?.parse().ok()?;
            Some(Row { pid, parent, group })
        })
        .collect()
}

/// Every process, from `ps`.
#[cfg(not(target_os = "linux"))]
fn processes() -> Vec<Row> {
    let Ok(out) = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid="])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn_locked()
        .and_then(std::process::Child::wait_with_output)
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(|field| field.parse().ok());
            Some(Row {
                pid: fields.next()??,
                parent: fields.next()??,
                group: fields.next()??,
            })
        })
        .collect()
}

/// Signals the process group the CLI `pid` leads; only while the CLI is unreaped.
pub(crate) fn signal_group(pid: u32, signal: i32) {
    // The CLI leads its own process group, whose id is its pid. Until the CLI is reaped its pid
    // can't be reused, so the signal can't reach another process.
    unsafe {
        libc::killpg(pid as libc::pid_t, signal);
    }
}

/// Whether the CLI has exited, without reaping it (see [`signal_group`]).
pub(crate) fn exited(pid: u32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == -1 {
        // Already reaped, or not our child: either way it isn't running.
        return true;
    }
    info.si_signo != 0
}

/// The last part of a CLI's stderr, for an error message.
pub(crate) fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let start = text
        .char_indices()
        .rev()
        .nth(999)
        .map_or(0, |(index, _)| index);
    if text.is_empty() {
        "no stderr".into()
    } else {
        text[start..].to_string()
    }
}

/// A new folder for one run's or session's transcript, named after `name` (the CLI), only this
/// user can read, inside the spec's `transcript_dir` (the workdir's parent when that is empty).
pub(crate) fn run_folder(spec: &RunSpec, name: &str) -> Result<PathBuf, Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = if spec.transcript_dir.as_os_str().is_empty() {
        spec.workdir.parent().unwrap_or(&spec.workdir).to_path_buf()
    } else {
        spec.transcript_dir.clone()
    };
    std::fs::create_dir_all(&base)
        .map_err(|e| failed(format!("can't create {}: {e}", base.display())))?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for _ in 0..16 {
        let path = base.join(format!(
            "{name}-{seconds}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(failed(format!("can't create {}: {e}", path.display()))),
        }
    }
    Err(failed(format!(
        "can't create a run folder in {}: every name was taken",
        base.display()
    )))
}

fn failed(message: String) -> Error {
    Error::new(Kind::Failed, message)
}
