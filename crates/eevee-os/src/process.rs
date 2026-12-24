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
//! [`run`] does all of it for a command whose output is read once it ends, keeping its stdin and
//! output in temporary files; [`run_with`] can keep them in pipes instead ([`Capture`]). A caller
//! that streams a child's output, or talks to it, uses the parts.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::spawn::Spawn;

/// How long a stopped child's group gets between `SIGTERM` and `SIGKILL` when [`run`] stops it.
pub const GRACE: Duration = Duration::from_secs(2);
/// The longest a runner waits between looks at the child, the clock, and its stop.
pub const POLL: Duration = Duration::from_millis(20);
/// How soon [`run`] first looks again at a child that hasn't exited, and again after its pipes
/// moved, as they do when it exits; each look after waits twice as long, up to [`POLL`], so a short
/// command, such as a `git` call of a few milliseconds, isn't kept a whole [`POLL`] past its exit.
const FIRST_POLL: Duration = Duration::from_millis(1);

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
    #[cfg(target_os = "linux")]
    if !answering.is_empty() {
        let rows = processes();
        return rows.is_empty()
            || rows
                .iter()
                .any(|row| !row.zombie && answering.contains(&row.group));
    }
    !answering.is_empty()
}

/// The process groups below `groups`: the group of each process in them and of each process
/// those started, however deep, by parent process id, leaving out the groups of this process
/// and its ancestors, which a child in this process's session could join. Empty when the process
/// table can't be read.
#[cfg(target_os = "linux")]
fn below(groups: &BTreeSet<i32>) -> BTreeSet<i32> {
    below_in(&processes(), groups)
}

/// [`below`], asking the kernel through libproc only for what it needs: each group's members, each
/// one's children and theirs, however deep, and the parent and group of each of those and of this
/// process and its ancestors. Reading the whole table instead ([`below_in`]) costs a record for each
/// of the machine's processes, about 1000 on a desktop Mac, where a command's tree is a handful.
/// The lists hold zombies, which have no record ([`short_info`]) and so no group here, as in the
/// whole table.
#[cfg(target_os = "macos")]
fn below(groups: &BTreeSet<i32>) -> BTreeSet<i32> {
    let mut under: BTreeSet<i32> = groups
        .iter()
        // SAFETY: `listed` gives a buffer of `size` bytes.
        .flat_map(|&group| {
            listed(|buffer, size| unsafe { libc::proc_listpgrppids(group, buffer, size) })
        })
        .collect();
    let mut next: Vec<i32> = under.iter().copied().collect();
    while let Some(pid) = next.pop() {
        // SAFETY: `listed` gives a buffer of `size` bytes.
        for child in listed(|buffer, size| unsafe { libc::proc_listchildpids(pid, buffer, size) }) {
            if under.insert(child) {
                next.push(child);
            }
        }
    }
    let mut mine = BTreeSet::new();
    let mut pid = std::process::id() as i32;
    while pid > 1 {
        let Some(info) = short_info(pid) else {
            break;
        };
        mine.insert(info.pbsi_pgid as i32);
        pid = info.pbsi_ppid as i32;
    }
    under
        .into_iter()
        .filter_map(short_info)
        .map(|info| info.pbsi_pgid as i32)
        .filter(|group| !mine.contains(group) && *group > 1)
        .collect()
}

/// [`below`] from the whole process table, `rows`.
#[cfg(any(target_os = "linux", test))]
fn below_in(rows: &[Row], groups: &BTreeSet<i32>) -> BTreeSet<i32> {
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
#[cfg(any(target_os = "linux", test))]
struct Row {
    pid: i32,
    parent: i32,
    group: i32,
    #[cfg(target_os = "linux")]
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

/// Every process but zombies, from the kernel through libproc, in this process: what [`below`]'s
/// test checks the kernel's narrower lists against.
#[cfg(all(target_os = "macos", test))]
fn processes() -> Vec<Row> {
    // SAFETY: `listed` gives a buffer of `size` bytes.
    let pids = listed(|buffer, size| unsafe { libc::proc_listallpids(buffer, size) });
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| {
            let info = short_info(pid)?;
            Some(Row {
                pid,
                parent: info.pbsi_ppid as i32,
                group: info.pbsi_pgid as i32,
            })
        })
        .collect()
}

/// The process IDs `list` writes, one of libproc's lists, such as `proc_listallpids`: called first
/// with a null buffer, it says how many there may be; then with a buffer of `size` bytes, it
/// writes up to that many and says how many it wrote.
#[cfg(target_os = "macos")]
fn listed(list: impl Fn(*mut std::ffi::c_void, std::ffi::c_int) -> std::ffi::c_int) -> Vec<i32> {
    let count = list(std::ptr::null_mut(), 0);
    if count <= 0 {
        return Vec::new();
    }
    // Room for processes started since.
    let mut pids = vec![0; count as usize + 64];
    let size = std::mem::size_of_val(pids.as_slice()) as std::ffi::c_int;
    let got = list(pids.as_mut_ptr().cast(), size);
    pids.truncate(got.max(0) as usize);
    pids
}

/// The process `pid`'s short BSD info, read in this process: `ps` would cost a process start, and
/// in a Seatbelt sandbox, which refuses setuid programs such as `/bin/ps`, it can't start at all.
/// It is the one record the kernel gives for every user's processes, as `ps` lists them; the full
/// one it refuses for another user's. `None` for a zombie and once the process has ended.
#[cfg(target_os = "macos")]
pub(crate) fn short_info(pid: i32) -> Option<libc::proc_bsdshortinfo> {
    use std::mem::{MaybeUninit, size_of};

    let mut info = MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let size = size_of::<libc::proc_bsdshortinfo>() as std::ffi::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: zeroed, then filled whole when `got == size`.
    (got == size).then(|| unsafe { info.assume_init() })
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
    /// Its stdin or output couldn't be kept in a temporary file or a pipe, or read back.
    Output(io::Error),
}

/// Where [`run_with`] keeps its command's stdin and output while it runs. Either way a process the
/// command left running that holds them can't keep the runner waiting, and the runner keeps at
/// most `most` bytes of each output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Capture {
    /// Unnamed temporary files in `$TMPDIR`, read back once the command ends: what [`run`] does,
    /// and the choice unless one of [`Capture::Pipes`]' reasons applies. The command writes as
    /// fast as it likes whatever this process does meanwhile, and what it left running outside
    /// its tree ([`Tree`]) may go on writing to them harmlessly; but its output is on disk, if
    /// briefly and unnamed, and a run fails when `$TMPDIR` can't be written.
    #[default]
    Files,
    /// Pipes, which this process reads as the command runs: for output that must never touch the
    /// disk, such as a secret a command prints, and for a process that may not write `$TMPDIR`,
    /// such as one in a sandbox that allows writing only where it works. Once the command exits
    /// and its tree is stopped, the runner reads what the pipes hold and returns, without waiting
    /// for their end, so a process outside the tree that holds them can't keep it waiting; that
    /// process gets `EPIPE` when it writes to them after. Output past `most` is read and dropped,
    /// so the command never waits on a full pipe. Writing stdin relies on `SIGPIPE` being ignored,
    /// as Rust's runtime sets it, when the command exits without reading all of it.
    Pipes,
}

/// Runs `command` in a process group of its own ([`spawn_in_group`]), with `stdin` as its
/// standard input, or none, until it exits, runs past `limits.limit`, or `limits.stop` says to;
/// then stops what is left of its tree ([`stop_tree`]: at once after its exit, else with
/// [`GRACE`]) and reaps it. Its stdout and stderr go to temporary files rather than pipes, so a
/// process it left running that holds them can't keep `run` waiting, and each is read back up to
/// `most` bytes. Replaces the command's stdin, stdout, and stderr. [`run_with`] with
/// [`Capture::Files`].
pub fn run(
    command: &mut Command,
    stdin: Option<&[u8]>,
    most: usize,
    limits: Limits,
) -> Result<Ran, RunError> {
    run_with(command, stdin, most, limits, Capture::Files)
}

/// [`run`], keeping the command's stdin and output where `capture` says.
pub fn run_with(
    command: &mut Command,
    stdin: Option<&[u8]>,
    most: usize,
    limits: Limits,
    capture: Capture,
) -> Result<Ran, RunError> {
    match capture {
        Capture::Files => run_in_files(command, stdin, most, limits),
        Capture::Pipes => run_in_pipes(command, stdin.unwrap_or_default(), most, limits),
    }
}

/// [`run`] with [`Capture::Files`].
fn run_in_files(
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
    let status = wait(&mut child, limits, |longest| {
        std::thread::sleep(longest);
        false
    })?;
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

/// [`run`] with [`Capture::Pipes`]; an empty `stdin` is none.
fn run_in_pipes(
    command: &mut Command,
    stdin: &[u8],
    most: usize,
    limits: Limits,
) -> Result<Ran, RunError> {
    command
        .stdin(if stdin.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_in_group(command).map_err(RunError::Spawn)?;
    let mut pipes = Pipes {
        stdin: child.stdin.take().map(|pipe| (pipe, stdin)),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
        out: Vec::new(),
        err: Vec::new(),
        most,
        failed: None,
    };
    if let Err(error) = pipes.unblock() {
        stop_tree(child.id(), Duration::ZERO);
        let _ = child.wait();
        return Err(RunError::Output(error));
    }
    let status = wait(&mut child, limits, |longest| pipes.pump(longest))?;
    // What the tree wrote before it was stopped is in the pipes now; whatever else holds them
    // isn't waited for.
    pipes.pump(Duration::ZERO);
    if let Some(error) = pipes.failed {
        return Err(RunError::Output(error));
    }
    Ok(Ran {
        status,
        stdout: pipes.out,
        stderr: pipes.err,
    })
}

/// Waits for the started `child` as [`run`] does, calling `pump` between looks with how long it
/// may wait, from [`FIRST_POLL`] doubling up to [`POLL`], and back to [`FIRST_POLL`] when it says
/// a pipe moved; then stops what is left of its tree and reaps it.
fn wait(
    child: &mut Child,
    limits: Limits,
    mut pump: impl FnMut(Duration) -> bool,
) -> Result<ExitStatus, RunError> {
    let pid = child.id();
    let mut longest = FIRST_POLL;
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
        longest = if pump(longest) {
            FIRST_POLL
        } else {
            (longest * 2).min(POLL)
        };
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
    match stopped {
        Some(stopped) => Err(stopped),
        None => Ok(status),
    }
}

/// [`Capture::Pipes`]' ends: the stdin still to write, and the output kept so far.
struct Pipes<'a> {
    stdin: Option<(ChildStdin, &'a [u8])>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    out: Vec<u8>,
    err: Vec<u8>,
    most: usize,
    /// The first read that failed, other than for want of anything to read.
    failed: Option<io::Error>,
}

impl Pipes<'_> {
    /// Makes this process's ends non-blocking, so a pump never waits on one.
    fn unblock(&self) -> io::Result<()> {
        let fds = [
            self.stdin.as_ref().map(|(pipe, _)| pipe.as_raw_fd()),
            self.stdout.as_ref().map(AsRawFd::as_raw_fd),
            self.stderr.as_ref().map(AsRawFd::as_raw_fd),
        ];
        for fd in fds.into_iter().flatten() {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags == -1
                || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Waits up to `longest` for any end to be ready, then writes what stdin takes and reads
    /// what each output holds, closing an end once it is done. Whether an end was ready.
    fn pump(&mut self, longest: Duration) -> bool {
        let mut ready: Vec<libc::pollfd> = Vec::with_capacity(3);
        if let Some((pipe, _)) = &self.stdin {
            ready.push(pollfd(pipe.as_raw_fd(), libc::POLLOUT));
        }
        for fd in [
            self.stdout.as_ref().map(AsRawFd::as_raw_fd),
            self.stderr.as_ref().map(AsRawFd::as_raw_fd),
        ]
        .into_iter()
        .flatten()
        {
            ready.push(pollfd(fd, libc::POLLIN));
        }
        let moved = if ready.is_empty() {
            std::thread::sleep(longest);
            false
        } else {
            // Which end is ready doesn't matter: each is tried below, and one that isn't says so.
            let millis = longest.as_millis().min(i32::MAX as u128) as i32;
            unsafe { libc::poll(ready.as_mut_ptr(), ready.len() as libc::nfds_t, millis) > 0 }
        };
        if let Some((mut pipe, mut left)) = self.stdin.take() {
            // An error other than a full pipe, such as `EPIPE` once the command closed its end,
            // ends the input, as with a file the command doesn't read to its end.
            let open = loop {
                match pipe.write(left) {
                    Ok(0) => break false,
                    Ok(written) if written < left.len() => left = &left[written..],
                    Ok(_) => break false,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => break e.kind() == io::ErrorKind::WouldBlock,
                }
            };
            if open {
                self.stdin = Some((pipe, left));
            }
        }
        let most = self.most;
        let failed = &mut self.failed;
        drain(&mut self.stdout, &mut self.out, most, failed);
        drain(&mut self.stderr, &mut self.err, most, failed);
        moved
    }
}

fn pollfd(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// Reads what `pipe` holds now, keeping up to `most` bytes in `kept` and dropping the rest;
/// closes it at its end or on an error, which goes in `failed` unless one is there.
fn drain(
    pipe: &mut Option<impl Read>,
    kept: &mut Vec<u8>,
    most: usize,
    failed: &mut Option<io::Error>,
) {
    let Some(reading) = pipe else {
        return;
    };
    let mut chunk = [0; 64 * 1024];
    loop {
        match reading.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let room = most.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..read.min(room)]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            Err(e) => {
                failed.get_or_insert(e);
                break;
            }
        }
    }
    *pipe = None;
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The kernel's lists find the groups the whole table does, for a tree of a child, a
    /// grandchild in its group, and great-grandchildren: one in a session of its own, one in this
    /// process's group, which neither counts, and a zombie in a session of its own, which the
    /// grandchild hasn't reaped and neither counts either.
    #[test]
    fn below_finds_what_the_whole_table_does() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("pids");
        let own_group = unsafe { libc::getpgrp() };
        let perl = r#"use POSIX;
            my $zombie = fork; if ($zombie == 0) { POSIX::setsid(); exit 0 }
            my $session = fork; if ($session == 0) { POSIX::setsid(); sleep 30; exit 0 }
            my $ours = fork; if ($ours == 0) { POSIX::setpgid(0, $ARGV[1]); sleep 30; exit 0 }
            open my $f, ">", "$ARGV[0].new"; print $f "$$ $zombie $session $ours\n"; close $f;
            rename "$ARGV[0].new", $ARGV[0]; sleep 30"#;
        let mut child = spawn_in_group(
            Command::new("/bin/sh")
                .args(["-c", "perl -e \"$0\" \"$1\" \"$2\" & wait"])
                .args([perl, file.to_str().unwrap(), &own_group.to_string()]),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let pids: Vec<i32> = loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if !text.is_empty() {
                break text
                    .split_whitespace()
                    .map(|pid| pid.parse().unwrap())
                    .collect();
            }
            assert!(Instant::now() < deadline, "no pids");
            std::thread::sleep(Duration::from_millis(10));
        };
        let [grandchild, zombie, session, ours] = pids[..] else {
            panic!("{pids:?}")
        };
        // Killed by pid rather than with `stop_tree`, which would reach this process's group
        // were `below` to count it.
        struct Killed(i32);
        impl Drop for Killed {
            fn drop(&mut self) {
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
        let _killed = [grandchild, session, ours].map(Killed);
        while short_info(ours).is_none_or(|info| info.pbsi_pgid as i32 != own_group) {
            assert!(
                Instant::now() < deadline,
                "{ours} didn't join this process's group"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // A zombie has no record, but its parent's children still list it.
        while short_info(zombie).is_some() {
            assert!(Instant::now() < deadline, "{zombie} didn't exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: `listed` gives a buffer of `size` bytes.
        let children =
            listed(|buffer, size| unsafe { libc::proc_listchildpids(grandchild, buffer, size) });
        let groups = BTreeSet::from([child.id() as i32]);
        let looked_up = below(&groups);
        let read = below_in(&processes(), &groups);
        assert!(children.contains(&zombie), "{children:?}");
        assert_eq!(looked_up, read);
        assert_eq!(looked_up, BTreeSet::from([child.id() as i32, session]));
        let _ = child.kill();
        child.wait().unwrap();
    }
}
