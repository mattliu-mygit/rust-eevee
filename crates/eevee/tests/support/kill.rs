//! Whether the processes a test's stand-ins started have ended, and the pids they wrote.

use std::path::Path;
use std::time::{Duration, Instant};

use eevee_os::spawn::Spawn;

/// Whether process `pid` still runs; a zombie, which has ended and waits to be reaped, counts
/// as ended.
pub fn alive(pid: i32) -> bool {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output_locked()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

/// Whether no process `pid` is left, not even a zombie yet to be reaped.
pub fn gone(pid: i32) -> bool {
    // SAFETY: kill(2) with signal 0 sends nothing and touches no memory of ours.
    unsafe { libc::kill(pid, 0) == -1 }
}

/// Asserts the process `pid` ends within 5 seconds ([`alive`]); kills it before failing, so a
/// failed test leaves nothing running.
#[track_caller]
pub fn assert_gone_soon(pid: i32, what: &str) {
    let start = Instant::now();
    while alive(pid) {
        if start.elapsed() > Duration::from_secs(5) {
            // SAFETY: as in `gone`.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("{what}: process {pid} still runs");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The pid a stand-in wrote to `pid_file`, such as a [`super::detached_sleeper`]'s.
pub fn sleeper_pid(pid_file: &Path) -> i32 {
    std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// The pids a stand-in that starts a child wrote into `dir`: its own (`leader.pid`) and its
/// child's (`child.pid`).
pub fn leader_and_child(dir: &Path) -> (i32, i32) {
    (
        sleeper_pid(&dir.join("leader.pid")),
        sleeper_pid(&dir.join("child.pid")),
    )
}
