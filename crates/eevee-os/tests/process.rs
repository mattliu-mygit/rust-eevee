//! `process`: `run`'s output, input, limit, and stop, in files and in pipes; what a child left
//! running, in its tree and outside it; `stop_tree` reaching a group the child's tree started, in
//! a Seatbelt sandbox too, and a child in this process's group process by process; `exited`
//! leaving the child to be reaped; a session's child; and `wait` and `wait_pid`.

mod support;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use eevee_os::process::{
    Capture, GRACE, Limits, RunError, Tree, children, exited, is_child, run, run_with,
    spawn_in_group, spawn_in_session, stop_tree, wait, wait_pid,
};
use eevee_os::spawn::Spawn;
use support::in_child;
use tempfile::tempdir;

const CAPTURES: [Capture; 2] = [Capture::Files, Capture::Pipes];

const NONE: Limits = Limits {
    limit: Some(Duration::from_secs(30)),
    stop: None,
};

fn sh(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]);
    command
}

/// The pid a test's shell wrote to `file`, waited for; killed when the test ends however it ends.
struct Left(i32);

impl Left {
    fn read(file: &Path) -> Left {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return Left(pid);
            }
            assert!(Instant::now() < deadline, "no pid in {}", file.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether it is gone within a moment, as one just killed and left to its new parent is.
    fn gone(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(self.0, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        (unsafe { libc::kill(self.0, 0) }) != 0
    }
}

impl Drop for Left {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

#[test]
fn run_gives_the_exit_status_and_output_and_takes_input() {
    for capture in CAPTURES {
        let ran = run_with(
            &mut sh("cat; echo said >&2; exit 3"),
            Some(b"input"),
            1024,
            NONE,
            capture,
        )
        .unwrap();
        assert_eq!(ran.status.code(), Some(3), "{capture:?}");
        assert_eq!(ran.stdout, b"input", "{capture:?}");
        assert_eq!(ran.stderr, b"said\n", "{capture:?}");
        let ran = run_with(&mut sh("printf 0123456789"), None, 4, NONE, capture).unwrap();
        assert_eq!(ran.stdout, b"0123", "{capture:?}");
        assert!(
            matches!(
                run_with(
                    &mut Command::new("/nonexistent/program"),
                    None,
                    4,
                    NONE,
                    capture
                ),
                Err(RunError::Spawn(_))
            ),
            "{capture:?}"
        );
    }
}

#[test]
fn run_returns_at_the_exit_though_what_was_left_running_holds_the_output() {
    for capture in CAPTURES {
        let folder = tempdir().unwrap();
        let file = folder.path().join("pid");
        let started = Instant::now();
        let script = format!("sleep 30 & echo $! > {}; echo out", file.display());
        let ran = run_with(&mut sh(&script), None, 1024, NONE, capture).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{capture:?}: {:?}",
            started.elapsed()
        );
        assert_eq!(ran.stdout, b"out\n", "{capture:?}");
        // What it left in its group went with it.
        assert!(Left::read(&file).gone(), "{capture:?}");
    }
}

/// What a command started in a session of its own, which outlived the command before the runner
/// looked for its tree, so nothing stops it: it holds the output's pipes until it ends, in 30 s,
/// and the runner doesn't wait for that.
#[test]
fn run_returns_at_the_exit_though_a_process_outside_its_tree_holds_the_output() {
    for capture in CAPTURES {
        let folder = tempdir().unwrap();
        let file = folder.path().join("pid");
        let script = format!(
            "perl -e 'use POSIX; POSIX::setsid(); open my $f, \">\", \"$ARGV[0].new\"; print $f $$; \
             close $f; rename \"$ARGV[0].new\", $ARGV[0]; sleep 30' {file} &
             while [ ! -s {file} ]; do sleep 0.01; done; echo out",
            file = file.display()
        );
        let started = Instant::now();
        let ran = run_with(&mut sh(&script), None, 1024, NONE, capture).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{capture:?}: {:?}",
            started.elapsed()
        );
        assert_eq!(ran.stdout, b"out\n", "{capture:?}");
        let left = Left::read(&file);
        assert_eq!(
            unsafe { libc::kill(left.0, 0) },
            0,
            "{capture:?}: it should have outlived the run, holding the output"
        );
    }
}

#[test]
fn run_stops_the_tree_at_its_limit_and_at_a_stop() {
    for capture in CAPTURES {
        let folder = tempdir().unwrap();
        let file = folder.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", file.display());
        let started = Instant::now();
        // Long enough for the shell to start its sleep on a loaded machine, where starting a
        // program can take a few hundred milliseconds.
        let limits = Limits {
            limit: Some(Duration::from_secs(1)),
            stop: None,
        };
        let ran = run_with(&mut sh(&script), None, 1024, limits, capture);
        assert!(
            matches!(ran, Err(RunError::TimedOut)),
            "{capture:?}: {ran:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{capture:?}: {:?}",
            started.elapsed()
        );
        assert!(Left::read(&file).gone(), "{capture:?}");

        std::fs::remove_file(&file).unwrap();
        let started = Instant::now();
        let stop = || std::fs::metadata(&file).is_ok_and(|file| file.len() > 0);
        let limits = Limits {
            limit: None,
            stop: Some(&stop),
        };
        let ran = run_with(&mut sh(&script), None, 1024, limits, capture);
        assert!(
            matches!(ran, Err(RunError::Stopped)),
            "{capture:?}: {ran:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{capture:?}: {:?}",
            started.elapsed()
        );
        assert!(Left::read(&file).gone(), "{capture:?}");
    }
}

/// Pipes hold far less than a mebibyte: the command neither waits on a full one nor dies when it
/// leaves its input unread, and only `most` bytes are kept.
#[test]
fn pipes_take_and_give_more_than_they_hold() {
    let mebibyte = vec![b'x'; 1 << 20];
    let ran = run_with(
        &mut sh("cat; echo done >&2"),
        Some(&mebibyte),
        2 << 20,
        NONE,
        Capture::Pipes,
    )
    .unwrap();
    assert!(ran.status.success());
    assert!(ran.stdout == mebibyte, "{} bytes", ran.stdout.len());
    assert_eq!(ran.stderr, b"done\n");

    let ran = run_with(
        &mut sh("head -c 1048576 /dev/zero; echo done >&2"),
        None,
        10,
        NONE,
        Capture::Pipes,
    )
    .unwrap();
    assert!(ran.status.success());
    assert_eq!(ran.stdout, [0; 10]);
    assert_eq!(ran.stderr, b"done\n");

    let ran = run_with(&mut sh("exit 0"), Some(&mebibyte), 10, NONE, Capture::Pipes).unwrap();
    assert!(ran.status.success());
}

/// With `$TMPDIR` a folder that doesn't exist, files can't be made, and pipes need none.
#[test]
fn pipes_need_no_temporary_folder() {
    if !in_child(
        "pipes_need_no_temporary_folder",
        &[
            ("TMPDIR", "/nonexistent/eevee-os-test"),
            ("PATH", "/usr/bin:/bin"),
        ],
    ) {
        return;
    }
    let ran = run_with(&mut sh("cat"), Some(b"input"), 1024, NONE, Capture::Pipes).unwrap();
    assert_eq!(ran.stdout, b"input");
    let ran = run(&mut sh("cat"), Some(b"input"), 1024, NONE);
    assert!(matches!(ran, Err(RunError::Output(_))), "{ran:?}");
}

/// A shell that starts a sleep in a process group of its own, writes the sleep's pid to `file`,
/// and then runs `then`.
fn starting_a_group(file: &Path, then: &str) -> Command {
    sh(&format!(
        "perl -e 'setpgrp(0, 0); sleep 30' & echo $! > {}; {then}",
        file.display()
    ))
}

#[test]
fn stop_tree_stops_a_group_below_the_child() {
    let folder = tempdir().unwrap();
    let file = folder.path().join("pid");
    let mut child = spawn_in_group(starting_a_group(&file, "wait").stdin(Stdio::null())).unwrap();
    let left = Left::read(&file);
    // The sleep leads a group of its own, which the child's group doesn't hold.
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::getpgid(left.0) } != left.0 {
        assert!(Instant::now() < deadline, "the sleep never left the group");
        std::thread::sleep(Duration::from_millis(10));
    }
    stop_tree(child.id(), GRACE);
    child.wait().unwrap();
    assert!(left.gone());
}

/// macOS refuses a process in a Seatbelt sandbox every setuid program, `/bin/ps` among them, which
/// the profile refuses by name too; the runner still finds and stops, at the limit, a process the
/// command started in a session of its own. In a child test process inside the sandbox.
#[cfg(target_os = "macos")]
#[test]
fn in_a_sandbox_the_limit_stops_a_session_the_command_started() {
    use support::in_child_under;

    const PROFILE: &str = "(version 1)(allow default)(deny process-exec (literal \"/bin/ps\"))";
    if !in_child_under(
        &["/usr/bin/sandbox-exec", "-p", PROFILE],
        "in_a_sandbox_the_limit_stops_a_session_the_command_started",
        &[("PATH", "/usr/bin:/bin")],
    ) {
        return;
    }
    assert!(
        Command::new("/bin/ps")
            .stdout(Stdio::null())
            .status_locked()
            .is_err(),
        "the sandbox should refuse /bin/ps"
    );
    let folder = tempdir().unwrap();
    let file = folder.path().join("pid");
    let script = format!(
        "perl -e 'use POSIX; POSIX::setsid(); open my $f, \">\", \"$ARGV[0].new\"; print $f $$; \
         close $f; rename \"$ARGV[0].new\", $ARGV[0]; sleep 30' {file} &
         while [ ! -s {file} ]; do sleep 0.01; done; wait",
        file = file.display()
    );
    let limits = Limits {
        limit: Some(Duration::from_secs(2)),
        stop: None,
    };
    let ran = run_with(&mut sh(&script), None, 1024, limits, Capture::Pipes);
    assert!(matches!(ran, Err(RunError::TimedOut)), "{ran:?}");
    assert!(Left::read(&file).gone());
}

#[test]
fn a_tree_found_before_the_child_exits_reaches_what_it_left() {
    let folder = tempdir().unwrap();
    let file = folder.path().join("pid");
    let mut child =
        spawn_in_group(starting_a_group(&file, "read line").stdin(Stdio::piped())).unwrap();
    let left = Left::read(&file);
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::getpgid(left.0) } != left.0 {
        assert!(Instant::now() < deadline, "the sleep never left the group");
        std::thread::sleep(Duration::from_millis(10));
    }
    let tree = Tree::of(child.id());
    // Closing its stdin ends the child, and the sleep gets a new parent.
    drop(child.stdin.take());
    while !exited(child.id()) {
        assert!(Instant::now() < deadline, "the child never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    tree.stop(Duration::ZERO);
    child.wait().unwrap();
    assert!(left.gone());
}

#[test]
fn exited_leaves_the_child_to_be_reaped() {
    let mut child = spawn_in_group(Command::new("/usr/bin/true").stdin(Stdio::null())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !exited(child.id()) {
        assert!(Instant::now() < deadline, "true never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Still there to reap: a reaped child would be an error here.
    assert!(child.try_wait().unwrap().unwrap().success());
}

/// A shell that writes `term` to `file` when a `SIGTERM` ends it, and `ready` to it once the trap
/// is set, then runs `then`.
fn trapping_term(file: &Path, then: &str) -> Command {
    sh(&format!(
        "trap 'echo term > {file}; exit 0' TERM; echo ready > {file}; {then}",
        file = file.display()
    ))
}

/// Waits for `file` to hold `text`.
fn until_holds(file: &Path, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(file).unwrap_or_default().trim() != text {
        assert!(
            Instant::now() < deadline,
            "{} never held {text}",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn wait_gives_the_exit_status_and_ticks_between_looks() {
    let mut child = spawn_in_session(sh("sleep 0.2; exit 3").stdin(Stdio::null())).unwrap();
    let mut ticks = 0;
    let status = wait(&mut child, NONE, GRACE, || ticks += 1).unwrap();
    assert_eq!(status.code(), Some(3));
    assert!(ticks > 1, "{ticks} ticks");
}

/// At its limit, or once a tick says to stop, the wait `SIGTERM`s the child, which its trap shows,
/// and gives it `grace` to end.
#[test]
fn wait_stops_the_child_with_grace_at_its_limit_and_at_a_stop_a_tick_sets() {
    let folder = tempdir().unwrap();
    let file = folder.path().join("said");
    let mut child =
        spawn_in_session(trapping_term(&file, "sleep 30 & wait").stdin(Stdio::null())).unwrap();
    until_holds(&file, "ready");
    let limits = Limits {
        limit: Some(Duration::from_millis(200)),
        stop: None,
    };
    let ended = wait(&mut child, limits, GRACE, || {});
    assert!(matches!(ended, Err(RunError::TimedOut)), "{ended:?}");
    until_holds(&file, "term");

    let mut child =
        spawn_in_session(trapping_term(&file, "sleep 30 & wait").stdin(Stdio::null())).unwrap();
    until_holds(&file, "ready");
    let asked = std::cell::Cell::new(false);
    let stop = || asked.get();
    let limits = Limits {
        limit: Some(Duration::from_secs(30)),
        stop: Some(&stop),
    };
    let started = Instant::now();
    let ended = wait(&mut child, limits, GRACE, || {
        if started.elapsed() > Duration::from_millis(200) {
            asked.set(true);
        }
    });
    assert!(matches!(ended, Err(RunError::Stopped)), "{ended:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    until_holds(&file, "term");
}

/// What a child that exited left in its group gets a `SIGTERM` and `grace`, which its trap shows,
/// where `run` kills it at once.
#[test]
fn wait_gives_what_an_exited_child_left_grace_too() {
    let folder = tempdir().unwrap();
    let file = folder.path().join("said");
    let pid = folder.path().join("pid");
    let script = format!(
        "{{ trap 'echo term > {file}; exit 0' TERM; echo ready > {file}; \
           sleep 30 & wait; }} & echo $! > {pid}
         while [ \"$(cat {file} 2>/dev/null)\" != ready ]; do sleep 0.01; done",
        file = file.display(),
        pid = pid.display()
    );
    let mut child = spawn_in_session(sh(&script).stdin(Stdio::null())).unwrap();
    let status = wait(&mut child, NONE, GRACE, || {}).unwrap();
    assert!(status.success());
    until_holds(&file, "term");
    assert!(Left::read(&pid).gone());
}

/// A child known only by its pid, as after an in-place `exec`, is this process's until `wait_pid`
/// reaps it, gives its exit status, and stops what it left in its group.
#[test]
fn wait_pid_reaps_a_child_known_by_its_pid() {
    let folder = tempdir().unwrap();
    let file = folder.path().join("pid");
    let script = format!("sleep 30 & echo $! > {}; sleep 0.2; exit 7", file.display());
    let child = spawn_in_group(sh(&script).stdin(Stdio::null())).unwrap();
    let left = Left::read(&file);
    let pid = child.id();
    // Dropping a `Child` leaves it unreaped.
    drop(child);
    assert!(is_child(pid));
    let mut ticks = 0;
    let status = wait_pid(pid, NONE, GRACE, || ticks += 1).unwrap();
    assert_eq!(status.code(), Some(7));
    assert!(ticks > 0);
    assert!(left.gone());
    // Not `pid` again, which another test's child may have by now. Process 1 is no child of this
    // process's, and has no tree to stop.
    assert!(!is_child(1));
    assert!(matches!(
        wait_pid(1, NONE, GRACE, || {}),
        Err(RunError::Spawn(_))
    ));
}

/// A child in this process's group is stopped process by process, with what it started: a
/// `SIGTERM` to each, which its trap shows, then a `SIGKILL`; this process, in the same group,
/// goes on.
#[test]
fn stop_tree_stops_a_child_in_this_process_group_by_its_processes() {
    let folder = tempdir().unwrap();
    let file = folder.path().join("said");
    let pid = folder.path().join("pid");
    let script = format!("sleep 30 & echo $! > {}; wait", pid.display());
    let mut child = trapping_term(&file, &script)
        .stdin(Stdio::null())
        .spawn_locked()
        .unwrap();
    let left = Left::read(&pid);
    until_holds(&file, "ready");
    assert_eq!(unsafe { libc::getpgid(child.id() as i32) }, unsafe {
        libc::getpgrp()
    });
    assert_eq!(children(child.id()), [left.0 as u32]);
    stop_tree(child.id(), GRACE);
    assert!(child.wait().unwrap().success(), "its trap ended it");
    until_holds(&file, "term");
    assert!(left.gone());
}

/// A session's child leads its session and its group, and a `SIGTERM` ends it though this process
/// ignores the signal, which a child inherits otherwise. And a pid of 0, which signalling as a
/// group would reach this process's group, names no child, so nothing is stopped. In one child
/// test process, since ignoring a signal is the whole process's, and in a process group of its
/// own, which a mistaken stop of pid 0 would end; one, as each start of the test program costs.
#[test]
fn a_session_child_ends_on_a_stop_this_process_ignores_and_no_pid_stops_nothing() {
    const NAME: &str =
        "a_session_child_ends_on_a_stop_this_process_ignores_and_no_pid_stops_nothing";
    const VAR: &str = "EEVEE_OS_TEST_IN_GROUP";
    if std::env::var_os(VAR).is_none() {
        let child = spawn_in_group(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads", "1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env(VAR, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(" 1 passed"),
            "{:?}: {stdout}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    stop_tree(0, GRACE);
    Tree::of(0).stop(Duration::ZERO);

    eevee_os::signals::ignore();
    let mut child = spawn_in_session(sh("sleep 30; :").stdin(Stdio::null())).unwrap();
    let pid = child.id() as i32;
    assert_eq!(unsafe { libc::getsid(pid) }, pid, "it leads a session");
    assert_eq!(unsafe { libc::getpgid(pid) }, pid, "it leads a group");
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let limits = Limits {
        limit: Some(Duration::from_secs(5)),
        stop: None,
    };
    let status = wait(&mut child, limits, GRACE, || {}).unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}
