//! The client: starts a provider as `<command> serve` and calls it over JSON-RPC on the provider's
//! stdin and stdout, as `docs/contract.md` describes.
//!
//! One [`Provider`] serves calls from many threads over one provider process. Each call registers
//! a channel under its request id; one reader thread routes each response, and each `exec/output`
//! notification, to its call's channel. When the provider's stdout closes or its process exits,
//! or it answers with an id the client can't match to a call, every waiting call and every later
//! one fails with `no_response`, quoting the end of the provider's stderr. Other stdout lines that
//! aren't the contract's, such as a stray log line, are noted with its stderr and otherwise
//! ignored, so the calls in flight go on.
//!
//! Every message is written to the provider's stdin without blocking, so a provider that stops
//! reading it can't hang its caller, which stops waiting at its deadline or its cancel. A
//! message none of which is out by then isn't sent. One already partly out goes on out on a
//! thread of its own, since a provider can't read anything after part of a line, and the next
//! message waits for it. Products share one provider between runs, so a provider that only
//! paused, such as one parsing a large line, keeps its connection. A write the provider has
//! read none of for 60 seconds gives up: with part of its line out, no message can follow, so
//! the client then closes the connection, and every waiting and later call fails with
//! `no_response`. A call waiting for the stdin behind such a message stops at its deadline, and
//! [`Provider::put_within`]'s and [`Provider::start_within`]'s at their cancel too;
//! [`Running::cancel`] returns at once and goes out when it can. A provider that closed its
//! stdin can take no message again, so that closes the connection too. A command's answer is
//! waited for only until [`Deadlines::stop`] past its timeout or after its cancel; past that its
//! call fails with `no_response` and the connection goes on, a late answer ignored.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee_os::spawn::Spawn;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::error::{Error, ErrorKind};
use crate::types::*;

/// The contract versions this client speaks.
const CONTRACT_VERSIONS: [u32; 1] = [1];
/// How much of the provider's stderr the client keeps for error messages.
const STDERR_RING: usize = 64 * 1024;
/// How much of a failed install script's output its error quotes.
const INSTALL_OUTPUT: usize = 4 * 1024;
/// How much of a stdout line that isn't the contract's a note or error quotes.
const BAD_LINE_QUOTE: usize = 1024;
/// How often `exec` asks its caller whether to cancel.
const CANCEL_POLL: Duration = Duration::from_millis(200);
/// How long a provider may take to answer `initialize`, so a command that isn't a provider
/// doesn't hang `spawn`.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a provider may take to answer each call other than `exec`, so a provider that never
/// answers can't hang its caller: past its deadline a call fails with `no_response`.
/// `docs/contract.md` gives the same times as how long a provider has to answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadlines {
    /// `check`: 60 seconds.
    pub check: Duration,
    /// `create`, not counting its install script: 10 minutes.
    pub create: Duration,
    /// `put`, `get`, and `snapshot`: 10 minutes.
    pub transfer: Duration,
    /// `delete`, `delete_snapshot`, `list`, and `list_snapshots`: 2 minutes.
    pub cleanup: Duration,
    /// `exec`, past its command's `timeout_seconds`, and after its `cancel`: 30 seconds, the
    /// contract's 20 and a margin. Past it, the command's [`Provider::exec`], [`Running::next`],
    /// and [`Running::wait`] fail with `no_response`, so a provider that never answers a command
    /// it stopped can't hang its caller.
    pub stop: Duration,
}

impl Default for Deadlines {
    fn default() -> Self {
        Deadlines {
            check: Duration::from_secs(60),
            create: Duration::from_secs(600),
            transfer: Duration::from_secs(600),
            cleanup: Duration::from_secs(120),
            stop: Duration::from_secs(30),
        }
    }
}
/// How long a dropped provider may take to exit after its stdin closes before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// How long the client waits for the rest of a provider's stderr after its stdout closes, so the
/// `no_response` message quotes what it wrote as it exited.
const STDERR_GRACE: Duration = Duration::from_millis(500);
/// How often the client checks whether the provider process has exited.
const EXIT_POLL: Duration = Duration::from_millis(100);
/// How long the client keeps reading answers from an exited provider's stdout before it fails
/// the calls still waiting.
const STDOUT_GRACE: Duration = Duration::from_millis(500);
/// How long a write may go with the provider reading none of it before the client gives up on
/// the provider.
const WRITE_STALL: Duration = Duration::from_secs(60);
/// How often a write waiting on the provider checks its caller's deadline and cancel.
const WRITE_POLL: Duration = Duration::from_millis(50);
/// Why every call fails once the provider's stdin broke.
const CLOSED_STDIN: &str = "the provider closed its stdin, so no message can reach it";
/// Why every call fails once a write stopped partway.
const STOPPED_READING: &str = "the provider stopped reading its stdin, so the client stopped \
                               writing a message partway, after which no message can follow";

/// A running provider process. Dropping it closes the provider's stdin and kills the process if
/// it hasn't exited 5 seconds later.
pub struct Provider {
    process: Process,
    capabilities: Capabilities,
    deadlines: Deadlines,
}

/// The provider process, shut down when dropped.
struct Process {
    connection: Arc<Connection>,
    child: Arc<Mutex<Child>>,
    pid: u32,
}

// Products share one provider between threads.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Provider>();
    shared::<Running>();
};

impl Provider {
    /// Starts `<command> serve` with `env` added to this process's environment, and initializes
    /// it with `options`, the provider's table from the client's config. A provider that speaks
    /// none of this client's contract versions is refused with `unsupported`.
    pub fn spawn(
        command: &[String],
        options: &Value,
        env: &[(String, String)],
    ) -> Result<Provider, Error> {
        let Some((program, args)) = command.split_first() else {
            return Err(error(ErrorKind::Invalid, "the provider's command is empty"));
        };
        let mut child = Command::new(program)
            .args(args)
            .arg("serve")
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()
            .map_err(|e| error(ErrorKind::Provider, format!("can't start {program}: {e}")))?;
        let stderr = Arc::new(Stderr::default());
        let pipe = child.stderr.take().expect("stderr is piped");
        std::thread::spawn({
            let stderr = stderr.clone();
            move || stderr.read(pipe)
        });
        let stdin = child.stdin.take().expect("stdin is piped");
        // Writes wait on the provider through `poll`, so a deadline or a cancel can stop them.
        // Only this end of the pipe is non-blocking; the provider's is its own.
        let fd = stdin.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let connection = Arc::new(Connection {
            stdin: Mutex::new(Stdin::Ready(stdin)),
            next_id: AtomicU64::new(0),
            calls: Mutex::default(),
            stderr,
        });
        let stdout = child.stdout.take().expect("stdout is piped");
        std::thread::spawn({
            let connection = connection.clone();
            move || connection.read(stdout)
        });

        let pid = child.id();
        let child = Arc::new(Mutex::new(child));
        std::thread::spawn({
            let (connection, child) = (connection.clone(), child.clone());
            move || watch(&connection, &child)
        });

        let process = Process {
            connection,
            child,
            pid,
        };
        let capabilities = initialize(&process.connection, options)?;
        Ok(Provider {
            process,
            capabilities,
            deadlines: Deadlines::default(),
        })
    }

    /// The provider with other deadlines for its calls, such as short ones in a test.
    pub fn with_deadlines(mut self, deadlines: Deadlines) -> Provider {
        self.deadlines = deadlines;
        self
    }

    /// How long the provider may take to answer each call.
    pub fn deadlines(&self) -> Deadlines {
        self.deadlines
    }

    /// What the provider said it can do in `initialize`.
    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// The provider process's id, for tests and logs.
    pub fn pid(&self) -> u32 {
        self.process.pid
    }

    /// Checks that the provider's credentials work and that it has capacity for an environment.
    /// A provider that doesn't answer within its `check` deadline, 60 seconds by default, fails
    /// it with `no_response`.
    pub fn check(&self) -> Result<(), Error> {
        self.check_within(self.deadlines.check)
    }

    /// `check`, failing with `no_response` when the provider doesn't answer within `deadline`.
    pub fn check_within(&self, deadline: Duration) -> Result<(), Error> {
        let Empty {} = self
            .process
            .connection
            .call_within("check", Empty {}, deadline)?;
        Ok(())
    }

    /// Creates an environment, then runs its definition's `install`, when set, as
    /// `sh -c <install>` in `workdir` within the environment's remaining lifetime. When the
    /// install fails, the environment is deleted and the error is `invalid` with the install's
    /// last 4 KiB of output, or the kind the install's `exec` failed with. A provider that doesn't
    /// answer `create` within its deadline, 10 minutes by default, fails it with `no_response`.
    pub fn create(&self, request: &CreateRequest) -> Result<EnvironmentId, Error> {
        let started = Instant::now();
        let CreateResult { id } =
            self.process
                .connection
                .call_within("create", request, self.deadlines.create)?;
        let Some(install) = &request.definition.install else {
            return Ok(id);
        };
        let remaining = request
            .definition
            .lifetime_seconds
            .saturating_sub(started.elapsed().as_secs())
            .max(1);
        let install = ExecRequest {
            argv: vec!["sh".to_string(), "-c".to_string(), install.clone()],
            cwd: Some(request.definition.workdir.clone()),
            env: BTreeMap::new(),
            timeout_seconds: remaining,
            stdin: false,
        };
        let mut tail = VecDeque::new();
        let result = self.exec(
            &id,
            &install,
            &mut |_, data| keep_last(&mut tail, data, INSTALL_OUTPUT),
            &|| false,
        );
        let mut failure = match result {
            Ok(0) => return Ok(id),
            Ok(code) => error(
                ErrorKind::Invalid,
                format!(
                    "the install script exited with code {code}; its output ends:\n{}",
                    String::from_utf8_lossy(tail.make_contiguous())
                ),
            ),
            Err(e) => Error {
                message: format!("the install script failed: {}", e.message),
                ..e
            },
        };
        if let Err(e) = self.delete(&id) {
            failure.message += &format!("; deleting environment {} failed too: {e}", id.0);
        }
        Err(failure)
    }

    /// Runs a command, passing each chunk of its output to `output` as it arrives, and returns
    /// its exit code. `cancelled` is asked every 200 ms; once it returns true the command is
    /// cancelled, and when the provider has stopped it the call fails with kind `provider` and
    /// message `cancelled`, unless the provider was lost first (`no_response`). A provider that
    /// doesn't answer within [`Deadlines::stop`] past the command's timeout, or after its
    /// cancel, fails it with `no_response` too. A command with `stdin: true` gets an empty stdin;
    /// use [`Provider::start`] to write to it.
    pub fn exec(
        &self,
        id: &EnvironmentId,
        request: &ExecRequest,
        output: &mut dyn FnMut(Stream, &[u8]),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<i32, Error> {
        // Waiting for the provider's stdin behind another message, it stops at a cancel too.
        let running = self.start_within(id, request, Duration::MAX, cancelled)?;
        if request.stdin {
            running.close_stdin()?;
        }
        let mut next_poll = Instant::now();
        loop {
            let mut timeout = None;
            if !running.cancelled.load(Ordering::Relaxed) {
                if Instant::now() >= next_poll {
                    if cancelled() {
                        // A cancel that can't be sent means the provider is gone, and the
                        // command's answer says so.
                        let _ = running.cancel();
                        continue;
                    }
                    next_poll = Instant::now() + CANCEL_POLL;
                }
                timeout = Some(next_poll.saturating_duration_since(Instant::now()));
            }
            match running.receive(timeout) {
                Received::Output(stream, data) => output(stream, &data),
                Received::Ended => return running.wait(),
                Received::Waiting => {}
            }
        }
    }

    /// Starts a command and returns it running, to write to its stdin (with `stdin: true`) and
    /// read its output.
    pub fn start(&self, id: &EnvironmentId, request: &ExecRequest) -> Result<Running, Error> {
        self.start_within(id, request, Duration::MAX, &|| false)
    }

    /// `start`, whose request, when it waits for the provider's stdin behind another message,
    /// stops waiting after `deadline`, failing with `no_response`, or once `cancelled`, asked
    /// every millisecond or so, returns true, failing with kind `provider` and message
    /// `cancelled`. A request none of which went out isn't sent.
    pub fn start_within(
        &self,
        id: &EnvironmentId,
        request: &ExecRequest,
        deadline: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Running, Error> {
        let params = ExecParams {
            id: id.clone(),
            request: request.clone(),
        };
        let connection = &self.process.connection;
        let bound = Bound {
            until: Instant::now().checked_add(deadline),
            stop: cancelled,
        };
        let sent = Instant::now();
        let (request_id, events) = match connection.send_within("exec", params, &bound) {
            Ok(sent) => sent,
            Err(_) if cancelled() => return Err(error(ErrorKind::Provider, "cancelled")),
            Err(e) if e.kind == ErrorKind::NoResponse && bound.over() => {
                return Err(connection.lost(&format!(
                    "the client stopped waiting to send exec after {} seconds",
                    deadline.as_secs_f64()
                )));
            }
            Err(e) => return Err(e),
        };
        Ok(Running {
            connection: connection.clone(),
            request_id,
            receiving: Mutex::new(Receiving {
                events,
                answer: None,
            }),
            cancelled: AtomicBool::new(false),
            cancel_sent: Arc::new(AtomicBool::new(false)),
            stdin_behind: StdinBehind::default(),
            timeout_seconds: request.timeout_seconds,
            timed_out: sent
                .checked_add(Duration::from_secs(request.timeout_seconds))
                .and_then(|at| at.checked_add(self.deadlines.stop)),
            cancelled_at: Mutex::new(None),
            stop: self.deadlines.stop,
        })
    }

    /// Whether the connection to the provider has closed, as when its process exited or it
    /// stopped reading its stdin: every call fails with `no_response` from then on.
    pub fn is_closed(&self) -> bool {
        self.process
            .connection
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed
            .is_some()
    }

    /// Unpacks `tar` into the folder `path` in the environment.
    pub fn put(&self, id: &EnvironmentId, path: &str, tar: &[u8]) -> Result<(), Error> {
        self.put_within(id, path, tar, self.deadlines.transfer, &|| false)
    }

    /// `put`, failing with `no_response` when the provider doesn't answer within `deadline`, or
    /// with kind `provider` and message `cancelled` once `cancelled`, asked every 200 ms, returns
    /// true. A tar partly out by then goes on out after (the module's docs say why), so a put
    /// given up on may still unpack later: delete its environment.
    pub fn put_within(
        &self,
        id: &EnvironmentId,
        path: &str,
        tar: &[u8],
        deadline: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let params = PutParams {
            id: id.clone(),
            path: path.to_string(),
            tar_base64: BASE64.encode(tar),
        };
        let Empty {} = self
            .process
            .connection
            .call_until("put", params, deadline, cancelled)?;
        Ok(())
    }

    /// Packs `path` in the environment into a tar.
    pub fn get(&self, id: &EnvironmentId, path: &str) -> Result<Vec<u8>, Error> {
        let params = GetParams {
            id: id.clone(),
            path: path.to_string(),
        };
        let GetResult { tar_base64 } =
            self.process
                .connection
                .call_within("get", params, self.deadlines.transfer)?;
        BASE64.decode(tar_base64).map_err(|e| {
            error(
                ErrorKind::Provider,
                format!("the provider's get answer isn't base64: {e}"),
            )
        })
    }

    /// Captures the environment's `workdir`.
    pub fn snapshot(&self, id: &EnvironmentId) -> Result<SnapshotId, Error> {
        self.snapshot_labeled(id, &BTreeMap::new())
    }

    /// Captures the environment's `workdir` as a snapshot carrying `labels`, which
    /// [`Provider::list_snapshots`] finds it by. With any label, a provider whose `initialize`
    /// didn't report `snapshot_labels` is refused here with `unsupported`, unasked, since one
    /// written before the capability could ignore the labels and answer an unlabeled snapshot.
    /// No labels is [`Provider::snapshot`].
    pub fn snapshot_labeled(
        &self,
        id: &EnvironmentId,
        labels: &BTreeMap<String, String>,
    ) -> Result<SnapshotId, Error> {
        if !labels.is_empty() {
            self.need_snapshot_labels("a snapshot with labels")?;
        }
        let params = SnapshotParams {
            id: id.clone(),
            labels: labels.clone(),
        };
        let SnapshotResult { snapshot_id } =
            self.process
                .connection
                .call_within("snapshot", params, self.deadlines.transfer)?;
        Ok(snapshot_id)
    }

    /// Lists the snapshots that carry every one of `labels`. A provider whose `initialize`
    /// didn't report `snapshot_labels` is refused here with `unsupported`, unasked.
    pub fn list_snapshots(
        &self,
        labels: &BTreeMap<String, String>,
    ) -> Result<Vec<ListedSnapshot>, Error> {
        self.need_snapshot_labels("list_snapshots")?;
        let params = ListSnapshotsParams {
            labels: labels.clone(),
        };
        let ListSnapshotsResult { snapshots } = self.process.connection.call_within(
            "list_snapshots",
            params,
            self.deadlines.cleanup,
        )?;
        Ok(snapshots)
    }

    fn need_snapshot_labels(&self, what: &str) -> Result<(), Error> {
        if self.capabilities.snapshot_labels {
            return Ok(());
        }
        Err(error(
            ErrorKind::Unsupported,
            format!("{what} needs a provider with snapshot_labels, which this one doesn't report"),
        ))
    }

    /// Deletes a snapshot.
    pub fn delete_snapshot(&self, id: &SnapshotId) -> Result<(), Error> {
        let params = DeleteSnapshotParams {
            snapshot_id: id.clone(),
        };
        let Empty {} = self.process.connection.call_within(
            "delete_snapshot",
            params,
            self.deadlines.cleanup,
        )?;
        Ok(())
    }

    /// Deletes an environment with its running commands.
    pub fn delete(&self, id: &EnvironmentId) -> Result<(), Error> {
        let params = EnvironmentParams { id: id.clone() };
        let Empty {} =
            self.process
                .connection
                .call_within("delete", params, self.deadlines.cleanup)?;
        Ok(())
    }

    /// Lists the environments that carry every one of `labels`.
    pub fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<Listed>, Error> {
        let params = ListParams {
            labels: labels.clone(),
        };
        let ListResult { environments } =
            self.process
                .connection
                .call_within("list", params, self.deadlines.cleanup)?;
        Ok(environments)
    }
}

impl Drop for Process {
    /// Closes the provider's stdin, waits up to 5 seconds for it to exit, and kills it if it
    /// hasn't. A write still waiting on the provider closes the stdin it holds within 50 ms.
    fn drop(&mut self) {
        let deadline = Instant::now() + EXIT_GRACE;
        self.connection.close_stdin();
        let mut child = self.child.lock().unwrap();
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Ok(Some(_)) | Err(_) => return,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Sends `initialize` and returns the provider's capabilities when it speaks a version this
/// client speaks.
fn initialize(connection: &Arc<Connection>, options: &Value) -> Result<Capabilities, Error> {
    let params = InitializeParams {
        contract_versions: CONTRACT_VERSIONS.to_vec(),
        options: options.clone(),
    };
    let result: InitializeResult =
        connection.call_within("initialize", params, INITIALIZE_TIMEOUT)?;
    if !result
        .contract_versions
        .iter()
        .any(|version| CONTRACT_VERSIONS.contains(version))
    {
        return Err(error(
            ErrorKind::Unsupported,
            format!(
                "the provider speaks contract versions {:?}; this client speaks {:?}",
                result.contract_versions, CONTRACT_VERSIONS
            ),
        ));
    }
    Ok(result.capabilities)
}

/// Fails every waiting call once the provider process has exited. Its stdout closing does that
/// too, but on macOS another process spawned at the same moment can inherit the pipe and hold it
/// open, because the standard library sets close-on-exec there only after creating the pipe, when
/// that process isn't started under [`eevee_os::spawn`]'s lock.
fn watch(connection: &Connection, child: &Mutex<Child>) {
    loop {
        std::thread::sleep(EXIT_POLL);
        if !matches!(child.lock().unwrap().try_wait(), Ok(None)) {
            break;
        }
    }
    std::thread::sleep(STDOUT_GRACE);
    connection.stderr.wait_for_end(STDERR_GRACE);
    connection.close(EXITED.to_string());
}

/// A command started with [`Provider::start`].
pub struct Running {
    connection: Arc<Connection>,
    request_id: u64,
    receiving: Mutex<Receiving>,
    /// `cancel` was asked for.
    cancelled: AtomicBool,
    /// The cancel went out, or failed to.
    cancel_sent: Arc<AtomicBool>,
    stdin_behind: StdinBehind,
    timeout_seconds: u64,
    /// When the client stops waiting for the answer of a command that ran past its timeout:
    /// `stop` after it, or never, when that is too far off to add to the clock.
    timed_out: Option<Instant>,
    /// When `cancel` was first asked for.
    cancelled_at: Mutex<Option<Instant>>,
    /// How long past the timeout, or after the cancel, the client waits for the answer.
    stop: Duration,
}

/// Whether a message to a command's stdin that its caller stopped waiting for is still going out
/// ([`Running::stdin_behind`]); every message after it waits for it.
#[derive(Clone, Debug, Default)]
pub struct StdinBehind(Arc<AtomicBool>);

impl StdinBehind {
    /// Whether that message is still going out.
    pub fn going_out(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct Receiving {
    events: Receiver<Event>,
    /// The `exec` request's answer, once it has come.
    answer: Option<Result<Value, Error>>,
}

enum Received {
    Output(Stream, Vec<u8>),
    /// The command's answer has come, after all its output.
    Ended,
    /// Nothing came before the timeout.
    Waiting,
}

impl Running {
    /// Writes `data` to the command's stdin.
    pub fn write(&self, data: &[u8]) -> Result<(), Error> {
        self.write_stdin(data, false, &|| false)
    }

    /// Closes the command's stdin.
    pub fn close_stdin(&self) -> Result<(), Error> {
        self.write_stdin(&[], true, &|| false)
    }

    /// Writes `data` to the command's stdin, closing it after when `close`, in one message. Once
    /// `stop` returns true, asked every 50 ms while the provider isn't reading, the call returns
    /// `no_response`: a message none of which is out isn't sent, and one partly out goes on out
    /// on a thread of its own (the module's docs say why).
    pub fn write_stdin(
        &self,
        data: &[u8],
        close: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let params = ExecStdin {
            request_id: self.request_id,
            data_base64: BASE64.encode(data),
            close,
        };
        let message = json!({
            "jsonrpc": "2.0",
            "method": "exec/stdin",
            "params": params,
        });
        let bound = Bound { until: None, stop };
        self.connection
            .write(&message, &bound, Some(&self.stdin_behind))
    }

    /// Says, as long as the command's handle is kept, whether a message to its stdin that
    /// [`Running::write_stdin`]'s caller stopped waiting for is still going out.
    pub fn stdin_behind(&self) -> StdinBehind {
        self.stdin_behind.clone()
    }

    /// Whether the cancel [`Running::cancel`] asked for went out, or failed to.
    pub fn cancel_sent(&self) -> bool {
        self.cancel_sent.load(Ordering::SeqCst)
    }

    /// Asks the provider to stop the command; [`Running::wait`] then fails with kind `provider`
    /// and message `cancelled`. Returns at once: the cancel goes out on a thread of its own as
    /// soon as the provider's stdin takes it, behind any message going out
    /// ([`Running::cancel_sent`]); one that can't, as the provider is gone, leaves the command's
    /// answer to say so. Fails with `no_response` when the connection has already closed.
    pub fn cancel(&self) -> Result<(), Error> {
        self.cancelled_at
            .lock()
            .unwrap()
            .get_or_insert_with(Instant::now);
        self.cancelled.store(true, Ordering::Relaxed);
        if self.connection.calls.lock().unwrap().closed.is_some() {
            self.cancel_sent.store(true, Ordering::SeqCst);
            return Err(self.connection.no_response());
        }
        let (connection, request_id) = (Arc::clone(&self.connection), self.request_id);
        let sent = Arc::clone(&self.cancel_sent);
        std::thread::spawn(move || {
            // The command's answer confirms the cancel, so `cancel`'s own answer is dropped.
            let _ = connection.send("cancel", CancelParams { request_id });
            sent.store(true, Ordering::SeqCst);
        });
        Ok(())
    }

    /// The command's next chunk of output, or `None` once it has ended.
    pub fn next(&self) -> Option<(Stream, Vec<u8>)> {
        loop {
            match self.receive(None) {
                Received::Output(stream, data) => return Some((stream, data)),
                Received::Ended => return None,
                Received::Waiting => {}
            }
        }
    }

    /// Waits for the command to end, dropping output not yet read, and returns its exit code.
    pub fn wait(self) -> Result<i32, Error> {
        self.ended()
    }

    /// [`Running::wait`] for a handle other threads share, as one reading the output while
    /// another writes the stdin; it can be asked again.
    pub fn ended(&self) -> Result<i32, Error> {
        while self.next().is_some() {}
        let answer = (self.receiving.lock().unwrap().answer.clone())
            .expect("next returns None once the answer has come");
        match answer {
            Err(e) if e.kind == ErrorKind::NoResponse => Err(e),
            _ if self.cancelled.load(Ordering::Relaxed) => {
                Err(error(ErrorKind::Provider, "cancelled"))
            }
            answer => Ok(decode::<ExecResult>("exec", answer?)?.exit_code),
        }
    }

    /// When the client stops waiting for the command's answer, and why: `stop` past its timeout
    /// or after its cancel, whichever comes first.
    fn given_up(&self) -> Option<(Instant, String)> {
        let timed_out = self.timed_out.map(|at| {
            (
                at,
                format!(
                    "the provider didn't answer exec within {} seconds past its command's timeout \
                     of {} seconds",
                    self.stop.as_secs_f64(),
                    self.timeout_seconds
                ),
            )
        });
        let cancelled = (*self.cancelled_at.lock().unwrap())
            .and_then(|at| at.checked_add(self.stop))
            .map(|at| {
                (
                    at,
                    format!(
                        "the provider didn't answer exec within {} seconds of its cancel",
                        self.stop.as_secs_f64()
                    ),
                )
            });
        [timed_out, cancelled]
            .into_iter()
            .flatten()
            .min_by_key(|(at, _)| *at)
    }

    /// Waits up to `timeout`, or up to `CANCEL_POLL` when `None`, for the command's next output
    /// or answer; past [`Running::given_up`], the answer is `no_response`, and a late one is
    /// ignored.
    fn receive(&self, timeout: Option<Duration>) -> Received {
        let mut receiving = self.receiving.lock().unwrap();
        if receiving.answer.is_some() {
            return Received::Ended;
        }
        let given_up = self.given_up();
        let left = given_up
            .as_ref()
            .map(|(at, _)| at.saturating_duration_since(Instant::now()));
        // Another thread may cancel meanwhile, which brings the end nearer, so even a wait for
        // ever looks again every CANCEL_POLL.
        let wait = [timeout, left, Some(CANCEL_POLL)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(CANCEL_POLL);
        let event = receiving.events.recv_timeout(wait);
        let event = match (event, given_up) {
            (Err(RecvTimeoutError::Timeout), Some((at, why))) if Instant::now() >= at => {
                self.connection
                    .calls
                    .lock()
                    .unwrap()
                    .waiting
                    .remove(&self.request_id);
                receiving.answer = Some(Err(self.connection.lost(&why)));
                return Received::Ended;
            }
            (event, _) => event,
        };
        match event {
            Ok(Event::Output(stream, data)) => Received::Output(stream, data),
            Ok(Event::Answer(answer)) => {
                receiving.answer = Some(answer);
                Received::Ended
            }
            Err(RecvTimeoutError::Timeout) => Received::Waiting,
            Err(RecvTimeoutError::Disconnected) => {
                receiving.answer = Some(Err(self.connection.no_response()));
                Received::Ended
            }
        }
    }
}

/// When a write's caller stops waiting for it: at `until`, or once `stop` returns true.
struct Bound<'a> {
    until: Option<Instant>,
    stop: &'a dyn Fn() -> bool,
}

impl Bound<'_> {
    fn over(&self) -> bool {
        self.until.is_some_and(|until| Instant::now() >= until) || (self.stop)()
    }
}

/// The provider's stdin and stdout, and the calls waiting for answers.
struct Connection {
    stdin: Mutex<Stdin>,
    next_id: AtomicU64,
    calls: Mutex<Calls>,
    stderr: Arc<Stderr>,
}

/// The provider's stdin, which one write at a time takes.
enum Stdin {
    /// No write has it.
    Ready(ChildStdin),
    /// A write has it, its caller's or one going on after its caller stopped waiting.
    Busy,
    /// The provider is being shut down, or its connection closed.
    Closed,
}

/// How a write ended.
enum Wrote {
    All,
    /// The pipe failed, or the stdin was closed meanwhile.
    Broken,
    /// The provider read none of it for [`WRITE_STALL`].
    Stalled,
    /// Its caller stopped waiting before any of it was out.
    Unsent,
    /// Its caller stopped waiting with part of it out.
    Left,
}

#[derive(Default)]
struct Calls {
    /// Each request not yet answered, by id.
    waiting: HashMap<u64, Sender<Event>>,
    /// Why no answer will come any more, once that is so.
    closed: Option<String>,
}

/// What the reader routes to a call: its output, for an `exec`, then its answer.
enum Event {
    Output(Stream, Vec<u8>),
    Answer(Result<Value, Error>),
}

impl Connection {
    /// Sends a request and waits for its answer, failing with `no_response` when none comes
    /// within `deadline`. The request stops waiting then, so a late answer is noted and ignored.
    fn call_within<T: DeserializeOwned>(
        self: &Arc<Self>,
        method: &str,
        params: impl Serialize,
        deadline: Duration,
    ) -> Result<T, Error> {
        self.call_until(method, params, deadline, &|| false)
    }

    /// [`Connection::call_within`], which also stops, failing with kind `provider` and message
    /// `cancelled`, once `cancelled`, asked every 200 ms, returns true.
    fn call_until<T: DeserializeOwned>(
        self: &Arc<Self>,
        method: &str,
        params: impl Serialize,
        deadline: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<T, Error> {
        // A deadline too far off to add to the clock is none.
        let end = Instant::now().checked_add(deadline);
        let timed_out = || {
            self.lost(&format!(
                "the provider didn't answer {method} within {} seconds",
                deadline.as_secs_f64()
            ))
        };
        let bound = Bound {
            until: end,
            stop: cancelled,
        };
        let (id, events) = match self.send_within(method, params, &bound) {
            Err(_) if cancelled() => return Err(error(ErrorKind::Provider, "cancelled")),
            Err(e) if e.kind == ErrorKind::NoResponse && bound.over() => return Err(timed_out()),
            Err(e) => return Err(e),
            Ok(sent) => sent,
        };
        loop {
            let left = end.map_or(Duration::MAX, |end| {
                end.saturating_duration_since(Instant::now())
            });
            if cancelled() {
                self.calls.lock().unwrap().waiting.remove(&id);
                return Err(error(ErrorKind::Provider, "cancelled"));
            }
            match events.recv_timeout(left.min(CANCEL_POLL)) {
                Ok(Event::Answer(answer)) => return decode(method, answer?),
                Ok(Event::Output(..)) => {}
                Err(RecvTimeoutError::Timeout) if left > CANCEL_POLL => {}
                Err(RecvTimeoutError::Timeout) => {
                    self.calls.lock().unwrap().waiting.remove(&id);
                    return Err(timed_out());
                }
                Err(RecvTimeoutError::Disconnected) => return Err(self.no_response()),
            }
        }
    }

    /// Sends a request and returns its id and the channel its output and answer come on.
    fn send(
        self: &Arc<Self>,
        method: &str,
        params: impl Serialize,
    ) -> Result<(u64, Receiver<Event>), Error> {
        let never = || false;
        self.send_within(
            method,
            params,
            &Bound {
                until: None,
                stop: &never,
            },
        )
    }

    /// [`Connection::send`], whose write stops by `bound`.
    fn send_within(
        self: &Arc<Self>,
        method: &str,
        params: impl Serialize,
        bound: &Bound,
    ) -> Result<(u64, Receiver<Event>), Error> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, events) = channel();
        let closed = {
            let mut calls = self.calls.lock().unwrap();
            if calls.closed.is_none() {
                calls.waiting.insert(id, sender);
            }
            calls.closed.is_some()
        };
        if closed {
            return Err(self.no_response());
        }
        let sent = self.write(
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }),
            bound,
            None,
        );
        if let Err(e) = sent {
            self.calls.lock().unwrap().waiting.remove(&id);
            return Err(e);
        }
        Ok((id, events))
    }

    /// Writes one message as one line, waiting on the provider to read it, until `bound` stops
    /// waiting: as the module's docs say, a line none of which is out then isn't sent, and one
    /// partly out goes on out on a thread of its own, the caller getting `no_response`. A write
    /// that stalls with part of its line out, or that finds the provider's stdin closed, closes
    /// the connection.
    fn write(
        self: &Arc<Self>,
        message: &Value,
        bound: &Bound,
        behind: Option<&StdinBehind>,
    ) -> Result<(), Error> {
        let mut line = serde_json::to_vec(message).expect("contract types encode to JSON");
        line.push(b'\n');
        let mut stdin = self.take_stdin(bound)?;
        let mut written = 0;
        let ended = self.pump(&mut stdin, &line, &mut written, Some(bound));
        match ended {
            Wrote::All => {
                self.give_back(stdin);
                Ok(())
            }
            Wrote::Left => {
                let connection = Arc::clone(self);
                let behind = behind.cloned();
                if let Some(behind) = &behind {
                    behind.0.store(true, Ordering::SeqCst);
                }
                std::thread::spawn(move || {
                    let mut stdin = stdin;
                    let mut written = written;
                    match connection.pump(&mut stdin, &line, &mut written, None) {
                        Wrote::All => connection.give_back(stdin),
                        _ => {
                            drop(stdin);
                            connection.close(STOPPED_READING.to_string());
                        }
                    }
                    if let Some(behind) = behind {
                        behind.0.store(false, Ordering::SeqCst);
                    }
                });
                Err(self.lost(
                    "the client stopped waiting for the provider to read a message; the rest of \
                     it goes on out",
                ))
            }
            Wrote::Stalled if written > 0 => {
                // Part of a line is in the provider's stdin: nothing can follow it.
                drop(stdin);
                self.close(STOPPED_READING.to_string());
                Err(self.no_response())
            }
            // The provider closed its stdin, or the client did: nothing can reach it again.
            Wrote::Broken => {
                drop(stdin);
                self.close(CLOSED_STDIN.to_string());
                Err(self.no_response())
            }
            Wrote::Unsent => {
                self.give_back(stdin);
                Err(self.lost(
                    "the client stopped waiting before the provider read any of a message, which \
                     wasn't sent",
                ))
            }
            Wrote::Stalled => {
                self.give_back(stdin);
                Err(self.lost(&format!(
                    "the provider read none of a message for {} seconds",
                    WRITE_STALL.as_secs()
                )))
            }
        }
    }

    /// Writes `line` to `stdin` from `written` on, waiting on the provider through `poll`, until
    /// it is all out, the pipe fails or the stdin is closed, the provider has read none of it
    /// for [`WRITE_STALL`], or `bound` stops waiting.
    fn pump(
        &self,
        stdin: &mut ChildStdin,
        line: &[u8],
        written: &mut usize,
        bound: Option<&Bound>,
    ) -> Wrote {
        let mut progress = Instant::now();
        loop {
            if *written == line.len() {
                return Wrote::All;
            }
            match stdin.write(&line[*written..]) {
                Ok(0) => return Wrote::Broken,
                Ok(n) => {
                    *written += n;
                    progress = Instant::now();
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return Wrote::Broken,
            }
            if matches!(*self.lock_stdin(), Stdin::Closed) {
                return Wrote::Broken;
            }
            if progress.elapsed() >= WRITE_STALL {
                return Wrote::Stalled;
            }
            if bound.is_some_and(Bound::over) {
                return match *written {
                    0 => Wrote::Unsent,
                    _ => Wrote::Left,
                };
            }
            let mut poll = libc::pollfd {
                fd: stdin.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            unsafe { libc::poll(&mut poll, 1, WRITE_POLL.as_millis() as libc::c_int) };
        }
    }

    fn lock_stdin(&self) -> MutexGuard<'_, Stdin> {
        self.stdin.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The provider's stdin, once no other write has it, or `no_response` once it is closed or
    /// `bound` stops waiting first.
    fn take_stdin(&self, bound: &Bound) -> Result<ChildStdin, Error> {
        loop {
            {
                let mut stdin = self.lock_stdin();
                match std::mem::replace(&mut *stdin, Stdin::Busy) {
                    Stdin::Ready(taken) => return Ok(taken),
                    Stdin::Closed => {
                        *stdin = Stdin::Closed;
                        return Err(self.no_response());
                    }
                    Stdin::Busy => {}
                }
            }
            if bound.over() {
                return Err(self.lost(
                    "the client stopped waiting to write to the provider's stdin, which another \
                     message held",
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Hands the stdin a write took back for the next, unless it was closed meanwhile.
    fn give_back(&self, taken: ChildStdin) {
        let mut stdin = self.lock_stdin();
        if matches!(*stdin, Stdin::Busy) {
            *stdin = Stdin::Ready(taken);
        }
    }

    /// Closes the provider's stdin, which tells it to stop its commands; a write that has it
    /// closes it within 50 ms. Every later write fails with `no_response`.
    fn close_stdin(&self) {
        drop(std::mem::replace(&mut *self.lock_stdin(), Stdin::Closed));
    }

    /// Reads the provider's stdout until it closes, routing each line, then fails every waiting
    /// call with `no_response`.
    fn read(&self, stdout: ChildStdout) {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match stdout.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => self.route(&line),
            }
        }
        self.stderr.wait_for_end(STDERR_GRACE);
        self.close(EXITED.to_string());
    }

    /// Fails every waiting call, and every later one, with `no_response` saying `reason`, and
    /// closes the provider's stdin, which tells it to stop its commands. Only the first close
    /// counts.
    fn close(&self, reason: String) {
        let waiting = {
            let mut calls = self.calls.lock().unwrap();
            if calls.closed.is_some() {
                return;
            }
            calls.closed = Some(reason);
            std::mem::take(&mut calls.waiting)
        };
        for sender in waiting.into_values() {
            let _ = sender.send(Event::Answer(Err(self.no_response())));
        }
        self.close_stdin();
    }

    fn route(&self, line: &[u8]) {
        if line.trim_ascii().is_empty() {
            return;
        }
        let Ok(Value::Object(mut message)) = serde_json::from_slice::<Value>(line) else {
            return self.stderr.note(&format!(
                "ignored a stdout line that isn't JSON-RPC: {}",
                quote_line(line)
            ));
        };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if method == "exec/output" && !message.contains_key("id") {
                self.output(message.remove("params").unwrap_or_default());
            } else {
                self.stderr
                    .note(&format!("ignored the provider's {method} message"));
            }
            return;
        }
        let is_answer = message.contains_key("result") || message.contains_key("error");
        let id = message.get("id");
        let id = match (id.and_then(Value::as_u64), id) {
            (Some(id), _) => id,
            // The contract's answer to a line the provider couldn't read, which no call awaits.
            (None, Some(Value::Null))
                if message.contains_key("error") && !message.contains_key("result") =>
            {
                let reason = message["error"]
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message");
                return self.stderr.note(&format!(
                    "the provider couldn't read a message from the client: {reason}"
                ));
            }
            // An answer whose call can't be told, which leaves that call waiting for ever and
            // every later answer in doubt.
            _ if is_answer => {
                return self.close(format!(
                    "the provider answered with an id that names no request, so the client can't \
                     tell which call it answers: {}",
                    quote_line(line)
                ));
            }
            _ => {
                return self.stderr.note(&format!(
                    "ignored a stdout line that isn't JSON-RPC: {}",
                    quote_line(line)
                ));
            }
        };
        let answer = match (message.remove("result"), message.remove("error")) {
            (_, Some(object)) => Err(contract_error(object)),
            (Some(result), None) => Ok(result),
            (None, None) => Err(error(
                ErrorKind::Provider,
                "the provider answered with neither a result nor an error",
            )),
        };
        let Some(sender) = self.calls.lock().unwrap().waiting.remove(&id) else {
            return self.stderr.note(&format!(
                "ignored the provider's answer to unknown request {id}"
            ));
        };
        let _ = sender.send(Event::Answer(answer));
    }

    /// Routes an `exec/output` notification to its `exec`. Output that isn't base64 fails it.
    fn output(&self, params: Value) {
        let Ok(output) = serde_json::from_value::<ExecOutput>(params) else {
            return self
                .stderr
                .note("ignored an exec/output notification that doesn't fit the contract");
        };
        let data = BASE64.decode(&output.data_base64);
        let mut calls = self.calls.lock().unwrap();
        match data {
            Ok(data) => {
                if let Some(sender) = calls.waiting.get(&output.request_id) {
                    let _ = sender.send(Event::Output(output.stream, data));
                }
            }
            Err(_) => {
                if let Some(sender) = calls.waiting.remove(&output.request_id) {
                    let _ = sender.send(Event::Answer(Err(error(
                        ErrorKind::Provider,
                        "the provider sent output that isn't base64",
                    ))));
                }
            }
        }
    }

    /// The error of every call made or waiting once the connection has closed.
    fn no_response(&self) -> Error {
        let reason = self.calls.lock().unwrap().closed.clone();
        self.lost(reason.as_deref().unwrap_or(EXITED))
    }

    fn lost(&self, what: &str) -> Error {
        error(
            ErrorKind::NoResponse,
            format!("{what}{}", self.stderr.quote()),
        )
    }
}

/// The last 64 KiB of the provider's stderr, for error messages.
#[derive(Default)]
struct Stderr {
    state: Mutex<StderrState>,
    ended: Condvar,
}

#[derive(Default)]
struct StderrState {
    ring: VecDeque<u8>,
    /// The provider's stderr has closed.
    ended: bool,
}

impl Stderr {
    fn read(&self, mut pipe: ChildStderr) {
        let mut buffer = [0; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut buffer) {
            let mut state = self.state.lock().unwrap();
            keep_last(&mut state.ring, &buffer[..n], STDERR_RING);
        }
        self.state.lock().unwrap().ended = true;
        self.ended.notify_all();
    }

    /// Adds a line about something the client ignored, quoting only what the provider wrote.
    fn note(&self, text: &str) {
        let line = format!("eevee-sandbox client: {text}\n");
        keep_last(
            &mut self.state.lock().unwrap().ring,
            line.as_bytes(),
            STDERR_RING,
        );
    }

    fn wait_for_end(&self, timeout: Duration) {
        let state = self.state.lock().unwrap();
        let _unused = self
            .ended
            .wait_timeout_while(state, timeout, |state| !state.ended);
    }

    /// The end of the provider's stderr, to append to an error message.
    fn quote(&self) -> String {
        let mut state = self.state.lock().unwrap();
        let text = String::from_utf8_lossy(state.ring.make_contiguous());
        let text = text.trim_end();
        if text.is_empty() {
            "; the provider wrote nothing to stderr".to_string()
        } else {
            format!("; the provider's stderr ends:\n{text}")
        }
    }
}

/// Why calls fail once the provider has gone.
const EXITED: &str = "the provider exited or closed its stdout";

/// Up to 1 KiB of a stdout line, quoted, for a note or an error.
fn quote_line(line: &[u8]) -> String {
    let quoted = &line[..line.len().min(BAD_LINE_QUOTE)];
    format!("{:?}", String::from_utf8_lossy(quoted).trim_end())
}

/// Appends `data` to `ring`, keeping only its last `limit` bytes.
fn keep_last(ring: &mut VecDeque<u8>, data: &[u8], limit: usize) {
    ring.extend(data);
    let excess = ring.len().saturating_sub(limit);
    ring.drain(..excess);
}

/// A JSON-RPC error object as a contract error. A provider built on a JSON-RPC library can answer
/// with another code, such as -32601 for an unknown method; that becomes kind `provider`.
fn contract_error(object: Value) -> Error {
    serde_json::from_value(object.clone()).unwrap_or_else(|_| {
        let message = object
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no message");
        let code = object.get("code").cloned().unwrap_or_default();
        error(
            ErrorKind::Provider,
            format!("the provider answered with JSON-RPC error {code}: {message}"),
        )
    })
}

fn decode<T: DeserializeOwned>(method: &str, result: Value) -> Result<T, Error> {
    serde_json::from_value(result).map_err(|e| {
        error(
            ErrorKind::Provider,
            format!("the provider's answer to {method} doesn't fit the contract: {e}"),
        )
    })
}

fn error(kind: ErrorKind, message: impl Into<String>) -> Error {
    Error {
        kind,
        message: message.into(),
        retry_after_seconds: None,
    }
}
