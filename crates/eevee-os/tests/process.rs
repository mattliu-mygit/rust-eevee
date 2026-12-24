//! `process`: `run`'s output, input, limit, and stop, in files and in pipes; what a child left
//! running, in its tree and outside it; `stop_tree` reaching a group the child's tree started, in
//! a Seatbelt sandbox too; and `exited` leaving the child to be reaped.

mod support;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use eevee_os::process::{
    Capture, GRACE, Limits, RunError, Tree, exited, run, run_with, spawn_in_group, stop_tree,
};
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
        let limits = Limits {
            limit: Some(Duration::from_millis(300)),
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
        let stop = || started.elapsed() > Duration::from_millis(300);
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
    use eevee_os::spawn::Spawn;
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
        limit: Some(Duration::from_millis(500)),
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
