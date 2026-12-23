//! Children started under `eevee_sandbox::spawn`'s lock from many threads at once inherit no other
//! child's pipes (`src/spawn.rs` says why they would without it).
//!
//! Each child is `ls /dev/fd`, which lists the descriptors it was given: any more than a child
//! started alone gets are another child's pipe ends, made by a thread at the same moment. Without
//! the lock, on macOS, some children list them within a few seconds; the ignored test shows it.

use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use eevee_sandbox::spawn::Spawn;

/// Keeps the two tests apart, since unlocked children could inherit the locked ones' pipes.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const THREADS: usize = 32;
const RUN: Duration = Duration::from_secs(3);

/// How many descriptors `ls /dev/fd` lists, started with all three streams piped.
fn listed(locked: bool) -> usize {
    let mut command = Command::new("/bin/ls");
    command
        .arg("/dev/fd")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = if locked {
        command.spawn_locked()
    } else {
        #[allow(clippy::disallowed_methods)]
        command.spawn()
    };
    let out = child.unwrap().wait_with_output().unwrap();
    assert!(out.status.success(), "ls /dev/fd failed: {out:?}");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .count()
}

/// How many of the children started from [`THREADS`] threads for [`RUN`] listed more descriptors
/// than one started alone, and how many started.
fn leaks(locked: bool) -> (usize, usize) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let alone = listed(true);
    let leaked = AtomicUsize::new(0);
    let started = AtomicUsize::new(0);
    let end = Instant::now() + RUN;
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                while Instant::now() < end {
                    if listed(locked) > alone {
                        leaked.fetch_add(1, Ordering::Relaxed);
                    }
                    started.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    (leaked.into_inner(), started.into_inner())
}

#[test]
fn locked_children_inherit_no_pipes() {
    let (leaked, started) = leaks(true);
    assert_eq!(
        leaked, 0,
        "{leaked} of {started} children inherited another's pipes"
    );
}

/// Shows the race the lock closes; on macOS it fails only if no child happened to start in
/// another's window, so it is not run by default.
#[test]
#[ignore = "shows the race without the lock; timing-dependent"]
fn unlocked_children_inherit_pipes() {
    let (leaked, started) = leaks(false);
    eprintln!("{leaked} of {started} children inherited another's pipes");
    if cfg!(target_os = "macos") {
        assert!(
            leaked > 0,
            "no child of {started} inherited another's pipes"
        );
    }
}
