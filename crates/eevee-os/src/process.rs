//! Running a child process with a time limit, and stopping it with everything it started.
//!
//! A child runs in a process group of its own, which it leads ([`spawn_in_group`]), so its group
//! id is its pid. Until the child is reaped its pid can't be reused, so signalling the group can't
//! reach another process: a runner checks whether the child exited without reaping it
//! ([`exited`]), stops what is left of its tree ([`stop_tree`]), and only then reaps it.
//!
//! What the child starts in a session or group of its own, such as a dev server an agent started
//! with `setsid`, isn't in that group. Stopping a child stops those too: every process group
//! holding a process below the child's group, found by walking parent process ids ([`Tree`]).
//!
//! [`run`] does all of it for a command whose output is read once it ends. A caller that streams
//! a child's output, or talks to it, uses the parts.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::spawn::Spawn;

/// How long a stopped child's group gets between `SIGTERM` and `SIGKILL` when [`run`] stops it.
pub const GRACE: Duration = Duration::from_secs(2);
/// How often a runner looks at the child, the clock, and its stop.
pub const POLL: Duration = Duration::from_millis(20);

/// Starts `command` in a process group of its own, which it leads, under the spawn lock.
pub fn spawn_in_group(command: &mut Command) -> io::Result<Child> {
    command.process_group(0).spawn_locked()
}

/// Whether the child `pid` has exited, without reaping it, so its group id stays its own until
/// it is reaped. True too when it was reaped already or isn't this process's child.
pub fn exited(pid: u32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == -1 {
        return true;
    }
    info.si_signo != 0
}

/// Stops the child `pid` and everything it started ([`Tree::stop`]); only while it is unreaped.
/// With no `grace` it kills them at once, as after a child's exit, so nothing it left running
/// outlives it.
pub fn stop_tree(pid: u32, grace: Duration) {
    Tree::of(pid).stop(grace);
}

/// The process groups of a child's tree: the group the child leads and every group below it.
/// What the child started itself has a new parent once the child exits, so a tree found while
/// the child still runs, before anything that can end it, reaches further than one found after.
pub struct Tree {
    leader: u32,
    groups: BTreeSet<i32>,
}

impl Tree {
    /// The tree of the child `pid`, as it stands; only while the child is unreaped.
    pub fn of(pid: u32) -> Tree {
        let mut groups = BTreeSet::from([pid as i32]);
        groups.extend(below(&groups));
        Tree {
            leader: pid,
            groups,
        }
    }

    /// `SIGTERM`s the child's group and waits up to `grace` for it to end, unless `grace` is
    /// zero, then, when anything of the tree is left, freezes it with `SIGSTOP`, and what appears below it until nothing new
    /// does, so nothing in it can start another group meanwhile, `SIGKILL`s all of it, and waits
    /// up to [`GRACE`] for it to end. Only while the child is unreaped. A group other than the
    /// child's could, in principle, have ended and had its id reused by the time it is
    /// signalled; that takes the system wrapping its process ids within the stop.
    pub fn stop(self, grace: Duration) {
        let Tree { leader, mut groups } = self;
        if !grace.is_zero() {
            let own = BTreeSet::from([leader as i32]);
            unsafe { libc::killpg(leader as i32, libc::SIGTERM) };
            let since = Instant::now();
            while since.elapsed() < grace && alive(&own) {
                std::thread::sleep(POLL);
            }
        }
        if !alive(&groups) {
            return;
        }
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
        let since = Instant::now();
        while since.elapsed() < GRACE && alive(&groups) {
            std::thread::sleep(POLL);
        }
    }
}

/// Whether a process of any of `groups` still runs. A signal reaches only a group's live processes
/// on macOS, where a group of zombies alone, such as an exited leader waiting to be reaped, answers
/// `EPERM`; on Linux a zombie answers too, so there the process table says whether any process of
/// a group that answers is more than one. Running, when the table can't be read.
fn alive(groups: &BTreeSet<i32>) -> bool {
    let answering: BTreeSet<i32> = groups
        .iter()
        .copied()
        .filter(|&group| unsafe { libc::killpg(group, 0) } == 0)
        .collect();
    if answering.is_empty() || !cfg!(target_os = "linux") {
        return !answering.is_empty();
    }
    let rows = processes();
    rows.is_empty()
        || rows
            .iter()
            .any(|row| !row.zombie && answering.contains(&row.group))
}

/// The process groups below `groups`: the group of each process in them and of each process
/// those started, however deep, by parent process id, leaving out the groups of this process
/// and its ancestors, which a child in this process's session could join. Empty when the process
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
    zombie: bool,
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
            let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
            let zombie = fields.next()? == "Z";
            let parent = fields.next()?.parse().ok()?;
            let group = fields.next()?.parse().ok()?;
            Some(Row {
                pid,
                parent,
                group,
                zombie,
            })
        })
        .collect()
}

/// Every process, from `ps`.
#[cfg(not(target_os = "linux"))]
fn processes() -> Vec<Row> {
    let Ok(out) = Command::new("/bin/ps")
        .args([
            "-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "stat=",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_locked()
        .and_then(Child::wait_with_output)
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut number = || fields.next()?.parse().ok();
            let (pid, parent, group) = (number()?, number()?, number()?);
            Some(Row {
                pid,
                parent,
                group,
                zombie: fields.next()?.starts_with('Z'),
            })
        })
        .collect()
}

/// What stops [`run`]'s command before it exits.
#[derive(Clone, Copy)]
pub struct Limits<'a> {
    /// How long it may run; none for no limit.
    pub limit: Option<Duration>,
    /// Stops it once this says to, such as when this program is asked to stop.
    pub stop: Option<&'a dyn Fn() -> bool>,
}

/// How [`run`]'s command ended: its exit status, and the start of its stdout and stderr.
#[derive(Debug)]
pub struct Ran {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Why [`run`]'s command has no [`Ran`].
#[derive(Debug)]
pub enum RunError {
    /// It ran past [`Limits::limit`].
    TimedOut,
    /// [`Limits::stop`] said to stop it.
    Stopped,
    /// It couldn't be started or waited for.
    Spawn(io::Error),
    /// Its stdin or output couldn't be kept in a temporary file, or read back.
    Output(io::Error),
}

/// Runs `command` in a process group of its own ([`spawn_in_group`]), with `stdin` as its
/// standard input, or none, until it exits, runs past `limits.limit`, or `limits.stop` says to;
/// then stops what is left of its tree ([`stop_tree`]: at once after its exit, else with
/// [`GRACE`]) and reaps it. Its stdout and stderr go to temporary files rather than pipes, so a
/// process it left running that holds them can't keep `run` waiting, and each is read back up to
/// `most` bytes. Replaces the command's stdin, stdout, and stderr.
pub fn run(
    command: &mut Command,
    stdin: Option<&[u8]>,
    most: usize,
    limits: Limits,
) -> Result<Ran, RunError> {
    let input = match stdin {
        Some(bytes) => {
            let mut file = tempfile::tempfile().map_err(RunError::Output)?;
            file.write_all(bytes)
                .and_then(|()| file.rewind())
                .map_err(RunError::Output)?;
            Stdio::from(file)
        }
        None => Stdio::null(),
    };
    let out = tempfile::tempfile().map_err(RunError::Output)?;
    let err = tempfile::tempfile().map_err(RunError::Output)?;
    command
        .stdin(input)
        .stdout(out.try_clone().map_err(RunError::Output)?)
        .stderr(err.try_clone().map_err(RunError::Output)?);
    let mut child = spawn_in_group(command).map_err(RunError::Spawn)?;
    let pid = child.id();
    let deadline = limits
        .limit
        .and_then(|limit| Instant::now().checked_add(limit));
    let stopped = loop {
        if exited(pid) {
            break None;
        }
        if limits.stop.is_some_and(|stop| stop()) {
            break Some(RunError::Stopped);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break Some(RunError::TimedOut);
        }
        std::thread::sleep(POLL);
    };
    stop_tree(
        pid,
        if stopped.is_some() {
            GRACE
        } else {
            Duration::ZERO
        },
    );
    let status = child.wait().map_err(RunError::Spawn)?;
    if let Some(stopped) = stopped {
        return Err(stopped);
    }
    let read = |mut file: File| -> io::Result<Vec<u8>> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(most as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    Ok(Ran {
        status,
        stdout: read(out).map_err(RunError::Output)?,
        stderr: read(err).map_err(RunError::Output)?,
    })
}
