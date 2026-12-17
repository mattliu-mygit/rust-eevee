//! What `run_once` and sessions share about running a CLI as a process on this machine: its
//! transcript folder, stopping its process group, and quoting its stderr.
//!
//! A CLI runs in a process group of its own, which it leads, so its group id is its pid. Until
//! the CLI is reaped its pid can't be reused, so signalling the group can't reach another
//! process: the runner checks whether the CLI exited without reaping it ([`exited`]), signals
//! the group, and only then reaps it.

use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Kind};
use crate::spec::RunSpec;

/// How long a stopped CLI gets between `SIGTERM` and `SIGKILL`, and how long the stream's last
/// lines get to arrive after the CLI exits.
pub(crate) const GRACE: Duration = Duration::from_secs(2);
/// How often a runner looks at the CLI, the clock, and its cancel.
pub(crate) const POLL: Duration = Duration::from_millis(20);

/// Stops a CLI's process group: `SIGTERM`, then `SIGKILL` once the CLI exits or the grace
/// passes, and reaps the CLI.
pub(crate) fn stop(pid: u32, child: &mut Child) {
    signal_group(pid, libc::SIGTERM);
    let since = Instant::now();
    while !exited(pid) && since.elapsed() < GRACE {
        std::thread::sleep(POLL);
    }
    signal_group(pid, libc::SIGKILL);
    let _ = child.wait();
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
    Error {
        kind: Kind::Failed,
        message,
    }
}
