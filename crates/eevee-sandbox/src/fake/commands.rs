//! Running `exec` commands on the Mac, each in a process group of its own so that `cancel`, a
//! timeout, `delete`, or the end of the environment's lifetime stops everything it started, and
//! the fake's own end does too, however it ends (`Reaper`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::environments::Environment;
use super::server::Output;
use super::{error, invalid, provider};
use crate::error::{Error, ErrorKind};
use crate::types::{EnvironmentId, ExecOutput, ExecRequest, ExecResult, ExecStdin, Stream};

/// How long a stopped command's answer waits for its output to close once its process group is
/// killed: a process outside the group, such as one another command left running that holds a
/// copy of its output's pipe, can keep it open for ever.
const OUTPUT_GRACE: Duration = Duration::from_secs(3);

/// Held while the fake starts a process. On macOS the standard library makes a child's pipes
/// with `pipe` and then marks them close-on-exec, so a command started by another thread between
/// the two inherits them: a held command, such as a sandbox's start command waiting on its stdin,
/// would then keep another command's output open, and that command's answer waiting, until it is
/// cancelled, which may itself wait on that answer.
static SPAWNING: Mutex<()> = Mutex::new(());

/// The commands of `exec` requests not yet answered, by request id.
pub(super) struct Commands {
    running: Mutex<HashMap<u64, Arc<Running>>>,
    reaper: Reaper,
}

/// Kills, once the fake's process has ended, every running command's process group it noted:
/// `sh` reading `+<group>` and `-<group>` lines on its stdin, whose end comes when the fake's
/// process does, even by a SIGKILL, which would otherwise leave each command, in a group of its
/// own, running with no parent to stop it, such as a service's loop held running until cancelled.
/// It runs in a group of its own too, so a kill of the fake's group spares it.
const REAPER: &str = r#"gs=
while read -r op g; do
  case $op in
    +) gs="$gs $g" ;;
    -) n=; for h in $gs; do [ "$h" = "$g" ] || n="$n $h"; done; gs=$n ;;
  esac
done
for g in $gs; do kill -s KILL -- "-$g" 2>/dev/null; done
"#;

/// The reaper's stdin, or None when it couldn't start, when commands go on without it.
struct Reaper(Mutex<Option<ChildStdin>>);

impl Reaper {
    /// Starts the reaper. Called as the fake starts, before any command, so no command can
    /// inherit the reaper's stdin and hold it open past the fake's end.
    fn start() -> Reaper {
        let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        let reaper = Command::new("/bin/sh")
            .args(["-c", REAPER])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        match reaper {
            Ok(mut reaper) => Reaper(Mutex::new(reaper.stdin.take())),
            Err(e) => {
                eprintln!("fake-provider: can't start the reaper of its commands: {e}");
                Reaper(Mutex::new(None))
            }
        }
    }

    /// Notes the group `+` or forgets it `-`.
    fn note(&self, op: char, group: i32) {
        if let Some(stdin) = self.0.lock().unwrap().as_mut() {
            let _ = writeln!(stdin, "{op} {group}").and_then(|()| stdin.flush());
        }
    }
}

/// An `exec` request's command, from when its request is read until it is answered, so an
/// `exec/stdin` or `cancel` sent right after the request isn't lost before the command starts.
struct Running {
    state: Mutex<RunState>,
    ended: Condvar,
    /// Feeds the command's stdin; dropping it closes stdin. `None` once closed.
    stdin: Mutex<Option<Sender<Vec<u8>>>>,
    /// What `stdin` feeds, until the command starts and takes it.
    fed: Mutex<Option<Receiver<Vec<u8>>>>,
}

#[derive(Default)]
struct RunState {
    /// Set before the request looks its environment up, so a `delete` from then on stops it.
    environment: Option<EnvironmentId>,
    /// The command's process group, whose id is its process id; set when it starts.
    group: Option<i32>,
    /// The request is answered, or about to be: the command has exited and all its output is
    /// sent, or it never started.
    ended: bool,
    /// Why the provider stopped it, when it did.
    stopped: Option<Stop>,
}

#[derive(Clone, Copy)]
pub(super) enum Stop {
    Cancelled,
    TimedOut,
    /// The environment was deleted or its lifetime ended.
    Gone,
}

impl Commands {
    pub(super) fn new() -> Commands {
        Commands {
            running: Mutex::default(),
            reaper: Reaper::start(),
        }
    }

    /// Notes `exec` request `request_id` as it is read, before it runs on a thread of its own.
    pub(super) fn register(&self, request_id: u64) {
        let (feed, fed) = channel();
        let running = Arc::new(Running {
            state: Mutex::default(),
            ended: Condvar::new(),
            stdin: Mutex::new(Some(feed)),
            fed: Mutex::new(Some(fed)),
        });
        self.running.lock().unwrap().insert(request_id, running);
    }

    /// Notes the environment of `exec` request `request_id` before it is looked up. A `delete`
    /// moves the folder to the trash before stopping the environment's commands, so a request
    /// either finds no environment or is stopped by that `delete`, before or after its command
    /// starts.
    pub(super) fn claim(&self, request_id: u64, environment: &EnvironmentId) {
        if let Some(running) = self.find(request_id) {
            running.state.lock().unwrap().environment = Some(environment.clone());
        }
    }

    /// Runs the command of `exec` request `request_id`, streaming its output to `output`.
    pub(super) fn run(
        &self,
        request_id: u64,
        environment: &Environment,
        request: &ExecRequest,
        output: &Arc<Output>,
    ) -> Result<ExecResult, Error> {
        let running = self.find(request_id).unwrap_or_else(|| {
            self.register(request_id);
            self.find(request_id).unwrap()
        });
        let status = execute(
            &running,
            request_id,
            environment,
            request,
            output,
            &self.reaper,
        );
        match self.finish(request_id) {
            Some(Stop::Cancelled) => Err(provider("cancelled")),
            Some(Stop::TimedOut) => Err(error(
                ErrorKind::CommandTimeout,
                format!(
                    "the command ran past its timeout of {} seconds",
                    request.timeout_seconds
                ),
            )),
            Some(Stop::Gone) => Err(error(
                ErrorKind::NotFound,
                format!(
                    "environment {} was deleted or its lifetime ended",
                    environment.id.0
                ),
            )),
            None => {
                let status = status?;
                let exit_code = status
                    .code()
                    .or_else(|| status.signal().map(|signal| 128 + signal))
                    .expect("an exited command has a code or a signal");
                Ok(ExecResult { exit_code })
            }
        }
    }

    /// Marks `exec` request `request_id` answered, whether or not its command ran, and returns
    /// why the provider stopped the command, if it did. A second call does nothing.
    pub(super) fn finish(&self, request_id: u64) -> Option<Stop> {
        let running = self.running.lock().unwrap().remove(&request_id)?;
        let mut state = running.state.lock().unwrap();
        state.ended = true;
        running.ended.notify_all();
        state.stopped
    }

    /// Feeds an `exec/stdin` notification to its command, dropping one for a command that ended.
    pub(super) fn stdin(&self, notification: ExecStdin) {
        let Some(running) = self.find(notification.request_id) else {
            return;
        };
        let Ok(bytes) = BASE64.decode(&notification.data_base64) else {
            eprintln!(
                "fake-provider: dropped exec/stdin for {}: data_base64 isn't base64",
                notification.request_id
            );
            return;
        };
        let mut stdin = running.stdin.lock().unwrap();
        if let Some(feed) = stdin.as_ref() {
            let _ = feed.send(bytes);
        }
        if notification.close {
            *stdin = None;
        }
    }

    /// Stops the command of `exec` request `request_id`, if it runs, and waits until it has.
    pub(super) fn cancel(&self, request_id: u64) {
        if let Some(running) = self.find(request_id) {
            stop(&running, Stop::Cancelled);
        }
    }

    /// Stops every command in an environment being deleted, and waits until they have.
    pub(super) fn stop_environment(&self, environment: &EnvironmentId) {
        let running: Vec<_> = self
            .running
            .lock()
            .unwrap()
            .values()
            .filter(|running| {
                running.state.lock().unwrap().environment.as_ref() == Some(environment)
            })
            .cloned()
            .collect();
        for running in running {
            stop(&running, Stop::Gone);
        }
    }

    /// Stops every command, when the client has closed the provider's stdin.
    pub(super) fn stop_all(&self) {
        let running: Vec<_> = self.running.lock().unwrap().values().cloned().collect();
        for running in running {
            stop(&running, Stop::Cancelled);
        }
    }

    fn find(&self, request_id: u64) -> Option<Arc<Running>> {
        self.running.lock().unwrap().get(&request_id).cloned()
    }
}

/// Starts the command and waits until it has exited and all its output is sent. A command
/// stopped before it starts never does.
fn execute(
    running: &Arc<Running>,
    request_id: u64,
    environment: &Environment,
    request: &ExecRequest,
    output: &Arc<Output>,
    reaper: &Reaper,
) -> Result<ExitStatus, Error> {
    let Some((program, args)) = request.argv.split_first() else {
        return Err(invalid("argv is empty"));
    };
    if request.timeout_seconds == 0 {
        return Err(invalid("timeout_seconds must be at least 1"));
    }
    if let Some(key) = request
        .env
        .keys()
        .find(|key| environment.secret_names().contains(key))
    {
        return Err(invalid(format!("env sets {key}, which is a secret's name")));
    }
    let cwd = environment.resolve(request.cwd.as_deref().unwrap_or(environment.workdir()))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&cwd)
        .envs(environment.secrets()?)
        .envs(&request.env)
        .stdin(if request.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // The provider's own settings, and every secret's value, stay out of commands.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("FAKE_PROVIDER_") {
            command.env_remove(key);
        }
    }
    // Commands see the Mac's paths, so a test's stand-in finds the environment's `/` here.
    command.env("FAKE_PROVIDER_ROOT", environment.root());

    let mut child = {
        let mut state = running.state.lock().unwrap();
        if state.stopped.is_some() {
            return Err(provider("stopped before it started"));
        }
        let spawned = {
            let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
            command.spawn()
        };
        let child = spawned.map_err(|e| {
            // A `delete` may have trashed the folder and not yet stopped this request.
            if environment.exists() {
                provider(format!("can't start {program} in {cwd:?}: {e}"))
            } else {
                error(
                    ErrorKind::NotFound,
                    format!("environment {} was deleted", environment.id.0),
                )
            }
        })?;
        state.group = Some(child.id() as i32);
        reaper.note('+', child.id() as i32);
        child
    };

    let fed = running.fed.lock().unwrap().take();
    match (child.stdin.take(), fed) {
        (Some(mut stdin), Some(fed)) => {
            std::thread::spawn(move || {
                for bytes in fed {
                    if stdin.write_all(&bytes).is_err() {
                        return;
                    }
                }
            });
        }
        _ => *running.stdin.lock().unwrap() = None,
    }
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let answered = Arc::new(AtomicBool::new(false));
    let readers = [
        forward(
            stdout,
            Stream::Stdout,
            request_id,
            output.clone(),
            &answered,
        ),
        forward(
            stderr,
            Stream::Stderr,
            request_id,
            output.clone(),
            &answered,
        ),
    ];

    // The timer stops the command at its timeout or the environment's deadline, whichever comes
    // first.
    let timeout = Duration::from_secs(request.timeout_seconds);
    let lifetime = environment
        .deadline()
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    let (limit, why) = if lifetime < timeout {
        (lifetime, Stop::Gone)
    } else {
        (timeout, Stop::TimedOut)
    };
    let timer = running.clone();
    std::thread::spawn(move || {
        let state = timer.state.lock().unwrap();
        let (state, _) = timer
            .ended
            .wait_timeout_while(state, limit, |state| !state.ended)
            .unwrap();
        if !state.ended {
            drop(state);
            stop_now(&timer, why);
        }
    });

    let status = child.wait();
    // On macOS a kill that lands while a process of the group forks can miss the new process,
    // so a stopped command's group is killed again once its first process has exited.
    let state = running.state.lock().unwrap();
    if let (Some(_), Some(group)) = (state.stopped, state.group) {
        kill(group);
    }
    if let Some(group) = state.group {
        reaper.note('-', group);
    }
    drop(state);
    // A process the command left behind can hold its output open; the readers wait for it, or
    // for the timer to kill it. Once the command is stopped, they wait only OUTPUT_GRACE more,
    // since a process outside its group can hold the output past any kill; what they read after
    // that is dropped, as the answer has gone.
    let mut stopped_at = None;
    while !readers.iter().all(JoinHandle::is_finished) {
        if running.state.lock().unwrap().stopped.is_some() {
            let since = *stopped_at.get_or_insert_with(Instant::now);
            if since.elapsed() >= OUTPUT_GRACE {
                answered.store(true, Ordering::SeqCst);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !answered.swap(true, Ordering::SeqCst) {
        for reader in readers {
            let _ = reader.join();
        }
    }
    status.map_err(|e| provider(format!("can't wait for {program}: {e}")))
}

/// Sends everything `pipe` yields as `exec/output` notifications until it closes, or drops it once
/// `answered`.
fn forward(
    mut pipe: impl Read + Send + 'static,
    stream: Stream,
    request_id: u64,
    output: Arc<Output>,
    answered: &Arc<AtomicBool>,
) -> JoinHandle<()> {
    let answered = answered.clone();
    std::thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = pipe.read(&mut buffer) {
            if answered.load(Ordering::SeqCst) {
                continue;
            }
            output.notify(
                "exec/output",
                ExecOutput {
                    request_id,
                    stream,
                    data_base64: BASE64.encode(&buffer[..n]),
                },
            );
        }
    })
}

/// Stops the command, and waits until its request is answered.
fn stop(running: &Running, why: Stop) {
    stop_now(running, why);
    let state = running.state.lock().unwrap();
    let _unused = running.ended.wait_while(state, |state| !state.ended);
}

/// Stops the command without waiting.
fn stop_now(running: &Running, why: Stop) {
    let mut state = running.state.lock().unwrap();
    if !state.ended {
        state.stopped.get_or_insert(why);
        if let Some(group) = state.group {
            kill(group);
        }
    }
}

/// Kills every process in the group. Between reaping the command and marking it ended, a kill can
/// reach a group whose processes have all exited; that pid would have to be reused in that instant
/// to hit anything else, which a fake for tests accepts.
fn kill(group: i32) {
    // SAFETY: kill(2) takes plain integers and touches no memory of ours.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}
