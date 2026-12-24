//! `run_lock`: taking, refusing, and taking over a lock, and reading its holder, in a Seatbelt
//! sandbox too, with other takers in child processes of this test binary, whose command line
//! names the binary as the program.

// Only `in_child_under` is used here.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use eevee_os::run_lock::{Taken, holder, pid_in, reading, take};
use eevee_os::spawn::Spawn;
use tempfile::tempdir;

/// The lock's name in the tests' state folders.
const NAME: &str = "run.lock";
/// The variable naming a child taker's control folder ([`taker_in_a_child_process`]).
const CONTROL: &str = "EEVEE_OS_TAKER";
/// The variable naming a child taker's state folder.
const STATE: &str = "EEVEE_OS_TAKER_STATE";
/// The variable naming the holder's process ID, for the reader in a sandbox.
#[cfg(target_os = "macos")]
const HOLDER: &str = "EEVEE_OS_HOLDER";
/// How long a test waits for a child taker before failing.
const WAIT: Duration = Duration::from_secs(30);

/// The program the lock names: this test binary, as its command line shows it.
fn program() -> String {
    let exe = std::env::current_exe().unwrap();
    exe.file_name().unwrap().to_string_lossy().into_owned()
}

/// Waits until `path` exists, failing after [`WAIT`].
fn wait_for(path: &Path) {
    let until = Instant::now() + WAIT;
    while !path.exists() {
        assert!(Instant::now() < until, "{} never came", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A child process of this test binary taking the lock in `state`, told what to do through
/// files in `control`; it is killed when dropped, so none outlives the test.
struct Taker {
    child: Child,
    control: PathBuf,
}

impl Taker {
    /// Starts a taker. It says `started` just before it takes the lock, `filling` once it is in
    /// `fill`, where it waits for `go`, then writes its result to `result`, and holds the lock
    /// until `done`, then exits.
    fn start(state: &Path, control: &Path) -> Taker {
        fs::create_dir_all(control).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "taker_in_a_child_process", "--nocapture"])
            .args(["--test-threads", "1"])
            .env_clear()
            .env(CONTROL, control)
            .env(STATE, state)
            .stdout(Stdio::null())
            .spawn_locked()
            .unwrap();
        Taker {
            child,
            control: control.to_path_buf(),
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.control.join(name)
    }

    /// Tells it to go on from `fill`.
    fn go(&self) {
        fs::write(self.file("go"), "").unwrap();
    }

    /// Its result, once it has one: `taken`, `held <pid>`, or the error.
    fn result(&self) -> String {
        wait_for(&self.file("result"));
        fs::read_to_string(self.file("result")).unwrap()
    }

    /// Tells it to let go of the lock, and waits for it to exit.
    fn finish(mut self) {
        fs::write(self.file("done"), "").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Taker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn taker_in_a_child_process() {
    let (Some(control), Some(state)) = (std::env::var_os(CONTROL), std::env::var_os(STATE)) else {
        return;
    };
    let (control, state) = (PathBuf::from(control), PathBuf::from(state));
    fs::write(control.join("started"), "").unwrap();
    let taken = take(&state, NAME, &program(), |lock| {
        fs::write(lock.join("note"), "made by the taker")?;
        fs::write(control.join("filling"), "")?;
        wait_for(&control.join("go"));
        Ok(())
    });
    let result = match &taken {
        Ok(_) => "taken".to_string(),
        Err(Taken::Held { pid }) => format!("held {pid}"),
        Err(Taken::Io(error)) => error.to_string(),
    };
    fs::write(control.join("result"), result).unwrap();
    wait_for(&control.join("done"));
}

#[test]
fn a_lock_is_made_whole_held_and_removed_when_dropped() {
    let state = tempdir().unwrap();
    let lock = take(state.path(), NAME, &program(), |lock| {
        fs::write(lock.join("note"), "mine")
    })
    .unwrap();
    let folder = state.path().join(NAME);
    assert_eq!(lock.path(), folder);
    assert!(!lock.resumed());
    assert_eq!(fs::read_to_string(folder.join("note")).unwrap(), "mine");
    assert_eq!(
        fs::read_to_string(folder.join("pid")).unwrap(),
        format!("{}\n", std::process::id())
    );
    assert_eq!(
        holder(state.path(), NAME, &program()),
        Some(std::process::id())
    );
    assert_eq!(holder(state.path(), NAME, "another-program"), None);
    drop(lock);
    assert!(!folder.exists());
    assert_eq!(holder(state.path(), NAME, &program()), None);
}

#[test]
fn a_lock_naming_this_process_is_resumed_without_fill() {
    // As after the program restarted itself in place.
    let state = tempdir().unwrap();
    let folder = state.path().join(NAME);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("pid"), format!("{}\n", std::process::id())).unwrap();
    let lock = take(state.path(), NAME, &program(), |_| {
        panic!("a resumed lock isn't filled again")
    })
    .unwrap();
    assert!(lock.resumed());
    drop(lock);
    assert!(!folder.exists());
}

#[test]
fn a_failed_fill_leaves_no_lock() {
    let state = tempdir().unwrap();
    let error = take(state.path(), "locks/pr-1", &program(), |_| {
        Err(std::io::Error::other("no room"))
    })
    .unwrap_err();
    assert!(matches!(&error, Taken::Io(error) if error.to_string() == "no room"));
    assert!(!state.path().join("locks/pr-1").exists());
}

#[test]
fn a_lock_whose_process_ended_is_taken_over() {
    let state = tempdir().unwrap();
    let mut ended = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn_locked()
        .unwrap();
    ended.wait().unwrap();
    let folder = state.path().join(NAME);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("pid"), format!("{}\n", ended.id())).unwrap();
    fs::write(folder.join("note"), "theirs").unwrap();
    assert_eq!(holder(state.path(), NAME, "sh"), None);
    let lock = take(state.path(), NAME, "sh", |_| Ok(())).unwrap();
    assert!(!lock.resumed());
    assert!(!folder.join("note").exists(), "the stale lock's files went");
}

#[test]
fn a_lock_whose_pid_now_runs_another_program_is_taken_over() {
    struct Killed(Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let state = tempdir().unwrap();
    let other = Killed(Command::new("/bin/sleep").arg("30").spawn_locked().unwrap());
    let folder = state.path().join(NAME);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("pid"), format!("{}\n", other.0.id())).unwrap();
    assert_eq!(holder(state.path(), NAME, "sleep"), Some(other.0.id()));
    assert_eq!(holder(state.path(), NAME, &program()), None);
    let lock = take(state.path(), NAME, &program(), |_| Ok(())).unwrap();
    assert_eq!(
        holder(state.path(), NAME, &program()),
        Some(std::process::id())
    );
    drop(lock);
    // Process IDs 0 and 1 never count.
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("pid"), "1\n").unwrap();
    assert_eq!(holder(state.path(), NAME, "launchd"), None);
    assert_eq!(holder(state.path(), NAME, "init"), None);
}

#[test]
fn a_lock_another_live_process_holds_is_refused() {
    let state = tempdir().unwrap();
    let control = tempdir().unwrap();
    let other = Taker::start(state.path(), control.path());
    other.go();
    assert_eq!(other.result(), "taken");
    let refused = take(state.path(), NAME, &program(), |_| Ok(())).unwrap_err();
    assert!(
        matches!(refused, Taken::Held { pid } if pid == other.pid()),
        "{refused:?}"
    );
    assert_eq!(holder(state.path(), NAME, &program()), Some(other.pid()));
    other.finish();
    assert!(!state.path().join(NAME).exists());
    assert_eq!(holder(state.path(), NAME, &program()), None);
}

/// macOS refuses a process in a Seatbelt sandbox every setuid program, `/bin/ps` among them, which
/// the profile refuses by name too; a reader in the sandbox still finds the live holder, and a
/// taker there is refused. The reader is a child test process inside the sandbox, the holder a
/// taker outside it.
#[cfg(target_os = "macos")]
#[test]
fn in_a_sandbox_a_live_holder_is_found() {
    const PROFILE: &str = "(version 1)(allow default)(deny process-exec (literal \"/bin/ps\"))";
    // In the child test process `in_child_under` starts in the sandbox.
    if let (Some(state), Some(pid)) = (std::env::var_os(STATE), std::env::var_os(HOLDER)) {
        assert!(
            Command::new("/bin/ps")
                .stdout(Stdio::null())
                .status_locked()
                .is_err(),
            "the sandbox should refuse /bin/ps"
        );
        let (state, pid) = (PathBuf::from(state), pid.to_str().unwrap().parse().unwrap());
        assert_eq!(holder(&state, NAME, &program()), Some(pid));
        let refused = take(&state, NAME, &program(), |_| Ok(())).unwrap_err();
        assert!(
            matches!(refused, Taken::Held { pid: held } if held == pid),
            "{refused:?}"
        );
        return;
    }
    let state = tempdir().unwrap();
    let control = tempdir().unwrap();
    let taker = Taker::start(state.path(), control.path());
    taker.go();
    assert_eq!(taker.result(), "taken");
    support::in_child_under(
        &["/usr/bin/sandbox-exec", "-p", PROFILE],
        "in_a_sandbox_a_live_holder_is_found",
        &[
            (STATE, state.path().to_str().unwrap()),
            (HOLDER, &taker.pid().to_string()),
        ],
    );
    taker.finish();
}

#[test]
fn two_takers_of_one_stale_lock_leave_one_holder() {
    // A lock a taker was killed while making: its folder, but no pid. The first taker takes it
    // over and, while it fills the new lock, a second taker finds it without a pid too.
    let state = tempdir().unwrap();
    fs::create_dir_all(state.path().join(NAME)).unwrap();
    let control = tempdir().unwrap();
    let first = Taker::start(state.path(), &control.path().join("first"));
    wait_for(&first.file("filling"));
    let second = Taker::start(state.path(), &control.path().join("second"));
    wait_for(&second.file("started"));
    // Long enough for the second to reach its own fill, were nothing to stop it.
    std::thread::sleep(Duration::from_millis(500));
    first.go();
    second.go();
    assert_eq!(first.result(), "taken");
    assert_eq!(second.result(), format!("held {}", first.pid()));
    assert_eq!(holder(state.path(), NAME, &program()), Some(first.pid()));
    assert_eq!(
        fs::read_to_string(state.path().join(NAME).join("note")).unwrap(),
        "made by the taker"
    );
    first.finish();
    second.finish();
}

#[test]
fn the_holder_of_a_lock_being_made_is_read_once_it_is_made() {
    let state = tempdir().unwrap();
    let control = tempdir().unwrap();
    let taker = Taker::start(state.path(), control.path());
    wait_for(&taker.file("filling"));
    let path = state.path().to_path_buf();
    let reading = std::thread::spawn(move || holder(&path, NAME, &program()));
    std::thread::sleep(Duration::from_millis(300));
    taker.go();
    assert_eq!(reading.join().unwrap(), Some(taker.pid()));
    assert_eq!(taker.result(), "taken");
    taker.finish();
}

/// A reader of the lock's files under `reading` waits for a lock being made, then reads its pid,
/// which `pid_in` reads whether or not its process lives.
#[test]
fn a_lock_read_under_reading_is_whole() {
    let state = tempdir().unwrap();
    assert!(reading(state.path()).is_none(), "no guard folder yet");
    assert_eq!(pid_in(&state.path().join(NAME)), None);
    let control = tempdir().unwrap();
    let taker = Taker::start(state.path(), control.path());
    wait_for(&taker.file("filling"));
    let path = state.path().to_path_buf();
    let read = std::thread::spawn(move || {
        let _reading = reading(&path).expect("the guard, once the lock is made");
        let note = fs::read_to_string(path.join(NAME).join("note")).unwrap();
        (pid_in(&path.join(NAME)), note)
    });
    std::thread::sleep(Duration::from_millis(300));
    taker.go();
    assert_eq!(
        read.join().unwrap(),
        (Some(taker.pid()), "made by the taker".to_string())
    );
    assert_eq!(taker.result(), "taken");
    taker.finish();
    // Its process ended, and the lock went with it.
    assert_eq!(pid_in(&state.path().join(NAME)), None);
}
