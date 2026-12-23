//! One `codex app-server` shared by many sessions, each a thread on it, as the source runs one
//! app-server for all of its chats ([`CodexServer`]), and the models it offers
//! ([`CodexServer::models`]).
//!
//! [`CodexServer::start`] starts `codex app-server` on this machine with its spec's command line,
//! home, and environment, as a session's own app-server starts (`session/codex.rs`), and
//! initializes it once: `initialize`, then `initialized`. [`super::Session::start_on`] opens a
//! session on it: `thread/start` (or `thread/resume`) with the session spec's own `cwd` (its
//! workdir), level policy, `ephemeral`, context budget, and MCP servers, as a session's own
//! app-server opens its thread, so each session has its own MCP servers; the session's turns,
//! requests, steers, and interrupts then go as on its own app-server. What the app-server's
//! command line and environment fix is the server's: a session whose spec would start a
//! different app-server (another model, network, writable folders, web search, MCP servers
//! turned off, extra arguments, settings, login, additions but its MCP servers, or parent
//! environment) is refused, as is one on a provider, where each session runs its own. A thread another session on the server holds can't be resumed by a second one.
//!
//! The server routes the app-server's lines to the session they are about: an answer by the id
//! of the request it answers (each session's ids are its own, renumbered on the way out, and
//! its transcript keeps its own numbers), and a notification or request by its `threadId`, to
//! the session whose thread, or whose turn's sub-agent, it is; `thread/started` by its
//! `parentThreadId`. A line naming no thread, or one that isn't JSON, goes to every session, as
//! a session's own app-server's would reach it. A request no session owns is answered with the
//! error a session would send ("Request owner is not active", or "Unsupported server request"
//! for one eevee doesn't take), never approved; a notification no session owns is left in the
//! server's transcript. The app-server's stderr goes to every session's stderr too.
//!
//! Stopping a session ([`super::Session::stop`], or dropping it) leaves the app-server running:
//! its running turn is interrupted, as the source interrupts a turn its owner drops, and Codex
//! must end it within the cancel's 30 s grace (a turn not yet named, once `turn/start`'s answer
//! names it), and its sub-agents' turns within 1 s, as when a turn ends; until then the server
//! keeps the stopped session's thread, and stops the app-server when Codex doesn't. What stops
//! a session's own app-server on a fault (a broken protocol, an interrupt eevee sent on its own
//! left unconfirmed, a turn that doesn't end within the grace of its cancel) stops the shared one,
//! as the source stops its one app-server: every session on it then fails as when its own
//! app-server exits, its stderr saying that eevee stopped it for another session. The app-server
//! runs until [`CodexServer::stop`], or until the last session on it and the product's last
//! [`Arc`] of it are dropped.
//!
//! [`CodexServer::configured_effort`] asks `config/read` for a folder, as the source does for a
//! turn that keeps Codex's configured effort, and reads only `config.model_reasoning_effort`.
//!
//! [`CodexServer::models`] asks `model/list` as the source does, `{includeHidden: true, limit:
//! 100, cursor}` from a `null` cursor, at most 16 pages, and reads each row as it reads its
//! model's: `model`, `supportedReasoningEfforts[].reasoningEffort`, `defaultReasoningEffort`,
//! with the source's bounds (at most 100 rows a page, 32 efforts a model, each effort 1 to 64
//! letters, digits, `_`, or `-` and named once, a model's id 1 to 256 bytes, a cursor 1 to 1024
//! bytes never seen before): anything else is `Protocol`, never a partial list. A session reads
//! its app-server's list the same way ([`super::Session::codex_models`]), on this machine or on
//! a provider, and checks a turn's effort against it (`session/codex.rs`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::time::Instant;

use serde_json::{Value, json};

use super::process::AgentProcess;
use super::{Conn, SETUP_TIMEOUT, Started, TranscriptFiles, codex, failed, protocol, refused};
use crate::error::{Error, Kind, tail};
use crate::home::RunHome;
use crate::once::{Transcript, run_folder};
use crate::registry::Cli;
use crate::spec::{Additions, Agent, Placement, RunSpec};
use crate::version::Checked;
use eevee_os::process::{GRACE, POLL};

/// What eevee writes to every other session's stderr when it stops the shared app-server for
/// one session's fault.
const STOPPED_FOR_ANOTHER: &str = "eevee stopped codex's shared app-server for another session \
                                   on it, whose transcript says why\n";
/// What eevee writes to every session's stderr when the product stops the app-server.
const STOPPED: &str = "eevee stopped codex's shared app-server (CodexServer::stop)\n";
/// At most this many pages of `model/list`, as the source reads.
const MODEL_PAGES: usize = 16;
/// At most this many models a page, as the source asks and reads.
const MODEL_PAGE: usize = 100;
/// At most this many efforts a model, as the source reads.
const MODEL_EFFORTS: usize = 32;

/// A model Codex's app-server offers ([`CodexServer::models`]), as `model/list` says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    /// The model's id (`model`), which the spec's model names.
    pub id: String,
    /// Its name for people (`displayName`); `None` when Codex gives none.
    pub display_name: Option<String>,
    /// The reasoning efforts it supports, in Codex's names and order (such as `low`,
    /// `medium`, `high`, `xhigh`); empty when Codex lists none. A turn's [`crate::spec::Effort`]
    /// goes to Codex by the same names: `xhigh` for `XHigh`, `max` for `Max`, `ultra` for `Ultra`;
    /// a session refuses one its thread's model doesn't list here.
    pub supported_efforts: Vec<String>,
    /// The effort Codex uses for it when a turn names none; `None` when Codex says none.
    pub default_effort: Option<String>,
    /// Whether Codex hides it from its own model picker (`hidden`).
    pub hidden: bool,
    /// Whether it is Codex's default model (`isDefault`).
    pub is_default: bool,
}

/// One `codex app-server` that many sessions share, each a thread on it
/// ([`super::Session::start_on`]). The module docs say what it shares and what each session
/// keeps. It stops on [`CodexServer::stop`], or once the product's last [`Arc`] of it and the
/// last session on it are dropped.
pub struct CodexServer {
    process: Box<dyn AgentProcess>,
    state: Mutex<ServerState>,
    /// The app-server's lines both ways, as they went.
    raw: Mutex<File>,
    transcript: Transcript,
    /// The spec it started with, which a session's must match where the app-server's command
    /// line and environment depend on it.
    spec: RunSpec,
    /// Its command line's arguments.
    args: Vec<String>,
    /// Its version, as eevee read it before starting it.
    checked: Option<Checked>,
    /// What `initialize` said it is.
    user_agent: OnceLock<String>,
    /// Its home, removed (when isolated) once it has stopped.
    home: Mutex<Option<RunHome>>,
    /// The end of its stderr.
    stderr: Mutex<Vec<u8>>,
    me: Weak<CodexServer>,
}

#[derive(Default)]
struct ServerState {
    /// The next id a request to the app-server goes out as.
    next_id: i64,
    /// Requests waiting for their answers, by the id they went out as.
    routes: HashMap<i64, Route>,
    /// The sessions on it, by number.
    sessions: BTreeMap<u64, Attached>,
    next_session: u64,
    /// Threads a session is resuming now.
    claimed: HashSet<String>,
    /// Why it takes no more sessions or requests.
    closed: Option<String>,
    stopped: bool,
    /// Whether its stdout has ended (or its exit was taken as its end).
    ended: bool,
    /// Whether what it left running has been killed since it exited.
    swept: bool,
    exited_at: Option<Instant>,
}

/// A request waiting for its answer: the server's own, or a session's under its own id.
enum Route {
    Own(mpsc::Sender<Result<Value, Value>>),
    Session(u64, Value),
}

/// A session on the server.
struct Attached {
    conn: Weak<Conn>,
    /// Dropped to end the session's stdout: the app-server is gone, or the session let go.
    eof: Option<mpsc::Sender<()>>,
    /// The session's stderr, a copy of the app-server's.
    stderr: Option<mpsc::Sender<Vec<u8>>>,
    /// A stopped session kept until Codex confirms the interrupts its stop sent.
    lingering: Option<Arc<Conn>>,
}

impl CodexServer {
    /// Starts `codex app-server` for `spec` on this machine and initializes it. The spec's
    /// command line, home, environment, workdir (where the app-server starts), and
    /// `transcript_dir` (the server's own transcript) are the server's; its thread settings
    /// (level policy, `keep_session`, context budget, effort, system prompt, timeout) are only
    /// checked here, since each session's own spec sets them. Refused as a session's spec
    /// would be, and on a provider, or with `resume` set.
    pub fn start(spec: &RunSpec) -> Result<Arc<CodexServer>, Error> {
        spec.check()?;
        let Agent::Codex { model, options } = &spec.agent else {
            return Err(refused(
                "a shared app-server runs Codex; this spec runs another agent".into(),
            ));
        };
        if !matches!(spec.placement, Placement::Local) {
            return Err(refused(
                "codex: a shared app-server runs only on this machine; on a provider each \
                 session runs its own"
                    .into(),
            ));
        }
        super::refuse(spec)?;
        if spec.resume.is_some() {
            return Err(refused(
                "codex: a shared app-server opens no thread; resume one with \
                 Session::start_on"
                    .into(),
            ));
        }
        let (started, transcript, files) = super::local_start(spec, Some(Cli::Codex), None, None)?;
        let Started {
            mut process,
            home,
            checked,
            ..
        } = started;
        let TranscriptFiles {
            raw,
            stderr: mut stderr_file,
            ..
        } = files;
        let mut stdout = process.take_stdout();
        let mut errors = process.take_stderr();
        let server = Arc::new_cyclic(|me| CodexServer {
            process,
            state: Mutex::default(),
            raw: Mutex::new(raw),
            transcript: transcript.clone(),
            spec: spec.clone(),
            args: codex::command_line(spec, model.as_deref(), options),
            checked,
            user_agent: OnceLock::new(),
            home: Mutex::new(home),
            stderr: Mutex::default(),
            me: me.clone(),
        });
        let reading = Arc::downgrade(&server);
        std::thread::spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                match stdout.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => match reading.upgrade() {
                        Some(server) => server.incoming(&line),
                        None => return,
                    },
                }
            }
            if let Some(server) = reading.upgrade() {
                server.ended();
            }
        });
        let reading = Arc::downgrade(&server);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(read @ 1..) = errors.read(&mut chunk) {
                let _ = stderr_file.write_all(&chunk[..read]);
                match reading.upgrade() {
                    Some(server) => server.stderr_chunk(&chunk[..read]),
                    None => return,
                }
            }
            if let Some(server) = reading.upgrade() {
                server.stderr_ended();
            }
        });
        let watched = Arc::downgrade(&server);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(POLL);
                match watched.upgrade() {
                    Some(server) if server.watch() => {}
                    _ => return,
                }
            }
        });
        match server.call("initialize", codex::initialize_params()) {
            Ok(initialized) => {
                let agent = initialized["userAgent"].as_str().unwrap_or_default();
                let _ = server.user_agent.set(agent.to_string());
                server.write(&json!({"method": "initialized", "params": {}}));
                Ok(server)
            }
            Err(error) => {
                server.stop();
                Err(error.with_transcript(&transcript))
            }
        }
    }

    /// The models the app-server offers, hidden ones included, as `model/list` lists them
    /// (the module docs say how it is read); `Protocol` when a page doesn't read, `Failed`
    /// when the app-server refuses or has stopped.
    pub fn models(&self) -> Result<Vec<ModelInfo>, Error> {
        read_models(|params| self.call("model/list", params))
    }

    /// The reasoning effort Codex's config names for a thread in `cwd`
    /// (`model_reasoning_effort`), as the source reads it for a turn that keeps the provider's
    /// default: `config/read` with `{cwd, includeLayers: false}`, of whose answer only that key
    /// is read; `None` when the config names none, so the model's default effort applies
    /// ([`ModelInfo::default_effort`]). `Protocol` when the answer has no `config` object or the
    /// key isn't `null` or an effort's name as [`CodexServer::models`] reads one, `Failed` when
    /// the app-server refuses or has stopped.
    pub fn configured_effort(&self, cwd: &std::path::Path) -> Result<Option<String>, Error> {
        let answer = self.call(
            "config/read",
            json!({"cwd": cwd.display().to_string(), "includeLayers": false}),
        )?;
        let config = answer["config"]
            .as_object()
            .ok_or_else(|| protocol("codex's config/read answered without a config".into()))?;
        match config.get("model_reasoning_effort") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(effort)) if effort_name(effort) => Ok(Some(effort.clone())),
            Some(_) => Err(protocol(
                "codex's config/read named a model_reasoning_effort that isn't an effort's name"
                    .into(),
            )),
        }
    }

    /// Stops the app-server and everything it started. Every session on it fails as when its
    /// own app-server exits, a running turn ending failed; later sessions are refused.
    pub fn stop(&self) {
        {
            let mut state = self.lock();
            if state.stopped {
                return;
            }
            state.stopped = true;
            state.closed.get_or_insert_with(|| "it was stopped".into());
            for attached in state.sessions.values() {
                if let Some(stderr) = &attached.stderr {
                    let _ = stderr.send(STOPPED.as_bytes().to_vec());
                }
            }
        }
        self.process.stop();
        self.ended();
        self.home.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Whether the app-server still takes sessions and requests: not stopped, not exited.
    pub fn running(&self) -> bool {
        self.lock().closed.is_none()
    }

    /// The app-server's version, as its `initialize` said it (`codex-cli/<version>`).
    pub fn version(&self) -> Option<String> {
        codex::version(self.user_agent())
    }

    /// The server's transcript: the app-server's lines both ways as they went, every session's
    /// included, and its stderr; its events file stays empty, each session keeping its own.
    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// What the app-server's `initialize` said it is.
    pub(super) fn user_agent(&self) -> &str {
        self.user_agent.get().map_or("", String::as_str)
    }

    fn lock(&self) -> MutexGuard<'_, ServerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Refuses a session whose spec would start another app-server than this one.
    fn fits(&self, spec: &RunSpec) -> Result<(), Error> {
        let Agent::Codex { model, options } = &spec.agent else {
            unreachable!("a Codex spec");
        };
        let args = codex::command_line(spec, model.as_deref(), options);
        if args != self.args {
            return Err(refused(format!(
                "codex: a session on a shared app-server can't change its command line: it runs \
                 `codex {}`, and this spec needs `codex {}`",
                self.args.join(" "),
                args.join(" ")
            )));
        }
        let server = &self.spec;
        // A session's MCP servers go in its own thread's config.
        let thread_only = |spec: &RunSpec| Additions {
            mcp_servers: Vec::new(),
            ..spec.additions.clone()
        };
        if spec.profile.settings != server.profile.settings
            || spec.login != server.login
            || thread_only(spec) != thread_only(server)
            || spec.parent_env != server.parent_env
        {
            return Err(refused(
                "codex: a session on a shared app-server can't change its environment: its \
                 settings, login, additions but its MCP servers, and parent environment must be \
                 the server's"
                    .into(),
            ));
        }
        Ok(())
    }

    /// A session for `spec` on the app-server: its connection, which talks to the app-server
    /// through the server, and its transcript, in a folder of its own.
    pub(super) fn attach(&self, spec: &RunSpec) -> Result<(Arc<Conn>, Transcript), Error> {
        self.fits(spec)?;
        let me = self.me.upgrade().expect("a server in use");
        let folder = run_folder(spec, Cli::Codex.binary())?;
        let (transcript, files) = super::transcript_files(&folder, false)?;
        let (eof, stdout) = mpsc::channel();
        let (errors, stderr) = mpsc::channel();
        let number = {
            let mut state = self.lock();
            if let Some(why) = &state.closed {
                return Err(failed(format!(
                    "codex's shared app-server takes no more sessions: {why}"
                ))
                .with_transcript(&transcript));
            }
            let number = state.next_session;
            state.next_session += 1;
            state.sessions.insert(
                number,
                Attached {
                    conn: Weak::new(),
                    eof: Some(eof),
                    stderr: Some(errors),
                    lingering: None,
                },
            );
            number
        };
        let process = SharedProcess {
            server: me,
            number,
            stdout: Mutex::new(Some(stdout)),
            stderr: Mutex::new(Some(stderr)),
            closed: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        };
        let started = Started {
            process: Box::new(process),
            name: Cli::Codex.binary().to_string(),
            cwd: spec.workdir.clone(),
            cleanup: None,
            home: None,
            checked: self.checked.clone(),
        };
        let conn = Conn::attach(spec, Some(Cli::Codex), started, files);
        if let Some(attached) = self.lock().sessions.get_mut(&number) {
            attached.conn = Arc::downgrade(&conn);
        }
        Ok((conn, transcript))
    }

    /// Claims the thread `id` for `conn`'s session to resume: refused while another session on
    /// the server holds it or resumes it. The claim lasts until the guard drops.
    pub(super) fn claim(&self, id: &str, conn: &Arc<Conn>) -> Result<Claim<'_>, Error> {
        let held = self
            .conns()
            .into_iter()
            .any(|(_, other)| !Arc::ptr_eq(&other, conn) && other.codex_knows(id));
        if held || !self.lock().claimed.insert(id.to_string()) {
            return Err(refused(format!(
                "codex: the thread {id} already has a session on this app-server"
            )));
        }
        Ok(Claim {
            server: self,
            id: id.to_string(),
        })
    }

    /// The sessions on the server, by number, lingering ones included.
    fn conns(&self) -> Vec<(u64, Arc<Conn>)> {
        self.lock()
            .sessions
            .iter()
            .filter_map(|(number, attached)| attached.conn.upgrade().map(|conn| (*number, conn)))
            .collect()
    }

    /// The session whose thread, or whose turn's sub-agent, `thread` is.
    fn owner(&self, thread: &str) -> Option<Arc<Conn>> {
        self.conns()
            .into_iter()
            .map(|(_, conn)| conn)
            .find(|conn| conn.codex_knows(thread))
    }

    /// Writes `message` to the app-server and the transcript.
    fn write(&self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.write_line(line);
    }

    fn write_line(&self, line: String) {
        let _ = self
            .raw
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(line.as_bytes());
        self.process.write_line(line);
    }

    /// A line session `number` writes: a request goes out under the server's next id, which its
    /// answer comes back to the session under its own; anything else goes as it is. Nothing
    /// goes once the session has let go of the server, but a stopped session's lines go while
    /// it lingers: its interrupts, and its answers to Codex's requests.
    fn forward(&self, number: u64, line: String) {
        let mut state = self.lock();
        if !state.sessions.contains_key(&number) {
            return;
        }
        let request = serde_json::from_str::<Value>(&line)
            .ok()
            .filter(|message| message.get("method").is_some() && message.get("id").is_some());
        let Some(mut message) = request else {
            self.write_line(line);
            return;
        };
        let id = state.next_id;
        state.next_id += 1;
        let own = std::mem::replace(&mut message["id"], json!(id));
        state.routes.insert(id, Route::Session(number, own));
        self.write(&message);
    }

    /// Sends the server's own request `method` and waits at most [`SETUP_TIMEOUT`] for its
    /// result.
    fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let (sender, answer) = mpsc::channel();
        let id = {
            let mut state = self.lock();
            if let Some(why) = &state.closed {
                return Err(failed(format!(
                    "codex's shared app-server takes no more requests: {why}"
                )));
            }
            let id = state.next_id;
            state.next_id += 1;
            state.routes.insert(id, Route::Own(sender));
            self.write(&json!({"method": method, "id": id, "params": params}));
            id
        };
        match answer.recv_timeout(SETUP_TIMEOUT) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(failed(format!(
                "codex's app-server refused {method}: {}",
                super::acp::error_text(&error)
            ))),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.lock().routes.remove(&id);
                Err(Error::new(
                    Kind::Timeout,
                    format!(
                        "codex's app-server didn't answer {method} within {} s",
                        SETUP_TIMEOUT.as_secs()
                    ),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let why = self.lock().closed.clone().unwrap_or_default();
                Err(failed(format!(
                    "codex's app-server stopped before answering {method}: {why}"
                )))
            }
        }
    }

    /// One line the app-server wrote, for the session it is about.
    fn incoming(&self, bytes: &[u8]) {
        let _ = self
            .raw
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(bytes);
        let text = String::from_utf8_lossy(bytes);
        let Ok(mut message) = serde_json::from_str::<Value>(text.trim_end_matches(['\n', '\r']))
        else {
            self.to_all(bytes);
            return;
        };
        let method = message["method"].as_str().map(str::to_string);
        let has_id = message.get("id").is_some();
        match method {
            None if has_id => {
                let route = message["id"]
                    .as_i64()
                    .and_then(|id| self.lock().routes.remove(&id));
                match route {
                    Some(Route::Own(sender)) => {
                        let outcome = match message.get("error") {
                            Some(error) => Err(error.clone()),
                            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = sender.send(outcome);
                    }
                    Some(Route::Session(number, own)) => {
                        message["id"] = own;
                        let conn = self
                            .lock()
                            .sessions
                            .get(&number)
                            .and_then(|attached| attached.conn.upgrade());
                        if let Some(conn) = conn {
                            conn.incoming(&line_of(&message));
                        }
                    }
                    None => {}
                }
            }
            None => self.to_all(bytes),
            Some(method) if has_id || codex::KNOWN_REQUESTS.contains(&method.as_str()) => {
                let thread = message["params"]["threadId"].as_str().unwrap_or_default();
                match self.owner(thread) {
                    Some(conn) => conn.incoming(bytes),
                    None => self.unowned(&method, &message),
                }
            }
            Some(method) => {
                let params = &message["params"];
                let thread = if method == "thread/started" {
                    params["thread"]["parentThreadId"].as_str()
                } else {
                    params["threadId"].as_str()
                };
                match thread {
                    Some(thread) => {
                        if let Some(conn) = self.owner(thread) {
                            conn.incoming(bytes);
                        }
                    }
                    None if method == "thread/started" => {}
                    None => self.to_all(bytes),
                }
            }
        }
    }

    /// Answers a request of the app-server's that no session owns, with the error a session
    /// would answer it with.
    fn unowned(&self, method: &str, message: &Value) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let params = &message["params"];
        let (id, code, text) = if codex::request_key(&id).is_none() {
            (Value::Null, -32600, "Invalid request")
        } else if !codex::KNOWN_REQUESTS.contains(&method) {
            (id, -32601, "Unsupported server request")
        } else if params["threadId"].as_str().is_none_or(str::is_empty)
            || params["turnId"].as_str().is_none_or(str::is_empty)
        {
            (id, -32602, "Missing request owner")
        } else {
            (id, -32003, "Request owner is not active")
        };
        self.write(&codex::rejection(&id, code, text));
    }

    /// Gives `bytes` to every session.
    fn to_all(&self, bytes: &[u8]) {
        for (_, conn) in self.conns() {
            conn.incoming(bytes);
        }
    }

    /// A chunk of the app-server's stderr, for every session's.
    fn stderr_chunk(&self, chunk: &[u8]) {
        {
            let mut all = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
            all.extend_from_slice(chunk);
            let excess = all.len().saturating_sub(64 * 1024);
            all.drain(..excess);
        }
        for attached in self.lock().sessions.values() {
            if let Some(stderr) = &attached.stderr {
                let _ = stderr.send(chunk.to_vec());
            }
        }
    }

    /// The app-server's stderr ended: so do the sessions'.
    fn stderr_ended(&self) {
        let gone: Vec<Attached> = {
            let mut state = self.lock();
            for attached in state.sessions.values_mut() {
                attached.stderr = None;
            }
            let ended: Vec<u64> = state
                .sessions
                .iter()
                .filter(|(_, attached)| attached.eof.is_none())
                .map(|(number, _)| *number)
                .collect();
            ended
                .iter()
                .filter_map(|number| state.sessions.remove(number))
                .collect()
        };
        drop(gone);
    }

    /// The app-server's stdout ended, or its exit was taken as its end: every session's ends,
    /// and the server's own requests fail.
    fn ended(&self) {
        let mut gone: Vec<Arc<Conn>> = Vec::new();
        let routes = {
            let mut state = self.lock();
            if state.ended {
                return;
            }
            state.ended = true;
            let stderr = tail(&self.stderr.lock().unwrap_or_else(|e| e.into_inner()));
            state
                .closed
                .get_or_insert_with(|| format!("it exited: {stderr}"));
            for attached in state.sessions.values_mut() {
                attached.eof = None;
                gone.extend(attached.lingering.take());
            }
            std::mem::take(&mut state.routes)
        };
        drop(routes);
        drop(gone);
    }

    /// Session `number` let go: kept while Codex hasn't confirmed what its stop interrupted,
    /// let go at once otherwise.
    fn retire(&self, number: u64) {
        let conn = self
            .lock()
            .sessions
            .get(&number)
            .and_then(|attached| attached.conn.upgrade());
        let lingers = conn.as_ref().is_some_and(|conn| conn.codex_lingers());
        let gone = {
            let mut state = self.lock();
            let ended = state.ended;
            match state.sessions.get_mut(&number) {
                Some(attached) if lingers && !ended => {
                    attached.lingering = conn;
                    None
                }
                _ => Some(Self::detach(&mut state, number)),
            }
        };
        // Dropped once the server's state is let go: a session's last reference may go here.
        drop(gone);
    }

    /// Takes session `number` off the server: its stdout and stderr end, and its requests'
    /// answers go nowhere. What it returns is dropped once the server's state is let go.
    fn detach(state: &mut ServerState, number: u64) -> Option<Attached> {
        state
            .routes
            .retain(|_, route| !matches!(route, Route::Session(n, _) if *n == number));
        state.sessions.remove(&number)
    }

    /// Stops the app-server for session `number`'s fault, telling the other sessions.
    fn kill_for(&self, number: u64) {
        if !self.process.exited() {
            let mut state = self.lock();
            state
                .closed
                .get_or_insert_with(|| "eevee stopped it for a session on it".into());
            for (_, attached) in state.sessions.iter().filter(|(n, _)| **n != number) {
                if let Some(stderr) = &attached.stderr {
                    let _ = stderr.send(STOPPED_FOR_ANOTHER.as_bytes().to_vec());
                }
            }
        }
        self.process.kill();
    }

    /// One look at the app-server: kills what it left running once it has exited, takes its
    /// exit as its stdout's end past a grace, and holds each stopped session's thread to the
    /// interrupts its stop sent. False once it has stopped.
    fn watch(&self) -> bool {
        let lingering: Vec<(u64, Arc<Conn>)> = {
            let mut state = self.lock();
            if state.stopped {
                return false;
            }
            if !state.swept && self.process.exited() {
                state.swept = true;
                state.exited_at = Some(Instant::now());
                self.process.kill();
            }
            state
                .sessions
                .iter()
                .filter_map(|(number, a)| a.lingering.clone().map(|conn| (*number, conn)))
                .collect()
        };
        // A child it left, out of reach of its tree, can hold its stdout open.
        let exited_at = self.lock().exited_at;
        if exited_at.is_some_and(|at| at.elapsed() >= GRACE) {
            self.ended();
        }
        for (number, conn) in lingering {
            let overdue = {
                let mut state = conn.lock();
                conn.codex_overdue(&mut state)
            };
            if !overdue && !conn.codex_lingers() {
                let gone = Self::detach(&mut self.lock(), number);
                drop(gone);
            }
        }
        true
    }
}

impl Drop for CodexServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A thread a session resumes on the server, claimed until it drops.
pub(super) struct Claim<'a> {
    server: &'a CodexServer,
    id: String,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.server.lock().claimed.remove(&self.id);
    }
}

/// A session's view of the shared app-server, as the session's protocol code uses an agent
/// process: what it writes goes out through the server, which gives it the lines about its
/// thread; its stdout ends when the app-server's does or the session lets go.
struct SharedProcess {
    server: Arc<CodexServer>,
    number: u64,
    stdout: Mutex<Option<mpsc::Receiver<()>>>,
    stderr: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// Set once the session writes no more.
    closed: AtomicBool,
    /// Set once the session let go.
    stopped: AtomicBool,
}

impl AgentProcess for SharedProcess {
    fn write_line(&self, line: String) {
        if !self.closed.load(Ordering::SeqCst) {
            self.server.forward(self.number, line);
        }
    }

    fn close_stdin(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn take_stdout(&mut self) -> Box<dyn BufRead + Send> {
        Box::new(std::io::BufReader::new(Ends(
            self.stdout
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("stdout is taken once"),
        )))
    }

    fn take_stderr(&mut self) -> Box<dyn Read + Send> {
        Box::new(Chunks {
            chunks: self
                .stderr
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("stderr is taken once"),
            held: Vec::new(),
        })
    }

    fn exited(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || self.server.process.exited()
    }

    /// Stops the app-server, every session's: Codex can't be bounded for this one.
    fn kill(&self) {
        self.server.kill_for(self.number);
    }

    fn end(&self) {
        self.server.kill_for(self.number);
    }

    /// Lets the app-server go, which runs on for the other sessions: at once, or once Codex has
    /// confirmed what the session's stop interrupted, the session writing until then.
    fn stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.server.retire(self.number);
        }
    }

    fn shared(&self) -> bool {
        true
    }
}

/// A stdout that gives nothing and ends when its sender drops: the server hands the session its
/// lines itself.
struct Ends(mpsc::Receiver<()>);

impl Read for Ends {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        while self.0.recv().is_ok() {}
        Ok(0)
    }
}

/// A stderr of the chunks its sender sends, ending when it drops.
struct Chunks {
    chunks: mpsc::Receiver<Vec<u8>>,
    held: Vec<u8>,
}

impl Read for Chunks {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        while self.held.is_empty() {
            match self.chunks.recv() {
                Ok(chunk) => self.held = chunk,
                Err(_) => return Ok(0),
            }
        }
        let count = into.len().min(self.held.len());
        into[..count].copy_from_slice(&self.held[..count]);
        self.held.drain(..count);
        Ok(count)
    }
}

/// `message` as a line.
fn line_of(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// The models an app-server offers, its `model/list` pages asked through `call` (the module docs
/// say how they are read), for [`CodexServer::models`] and a session's own app-server
/// ([`super::Session::codex_models`]).
pub(super) fn read_models(
    mut call: impl FnMut(Value) -> Result<Value, Error>,
) -> Result<Vec<ModelInfo>, Error> {
    let mut models = Vec::new();
    let mut cursors: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MODEL_PAGES {
        let page = call(json!({"includeHidden": true, "limit": MODEL_PAGE, "cursor": cursor}))?;
        let rows = page["data"]
            .as_array()
            .filter(|rows| rows.len() <= MODEL_PAGE)
            .ok_or_else(|| unreadable("a page without data, or with too many models"))?;
        for row in rows {
            models.push(model_info(row)?);
        }
        match page.get("nextCursor") {
            None | Some(Value::Null) => return Ok(models),
            Some(Value::String(next))
                if !next.is_empty() && next.len() <= 1024 && !cursors.contains(next) =>
            {
                cursors.push(next.clone());
                cursor = Some(next.clone());
            }
            Some(_) => return Err(unreadable("a cursor that is invalid or came before")),
        }
    }
    Err(unreadable(&format!("more than {MODEL_PAGES} pages")))
}

/// One row of `model/list`, read as the source reads its model's.
fn model_info(row: &Value) -> Result<ModelInfo, Error> {
    let id = row["model"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .ok_or_else(|| unreadable("a model without a valid id"))?
        .to_string();
    let mut supported_efforts: Vec<String> = Vec::new();
    match row.get("supportedReasoningEfforts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(efforts)) if efforts.len() <= MODEL_EFFORTS => {
            for effort in efforts {
                let effort = effort["reasoningEffort"]
                    .as_str()
                    .filter(|effort| effort_name(effort))
                    .ok_or_else(|| unreadable(&format!("{id}: an effort that isn't valid")))?;
                if supported_efforts.iter().any(|known| known == effort) {
                    return Err(unreadable(&format!("{id}: the effort {effort} twice")));
                }
                supported_efforts.push(effort.to_string());
            }
        }
        Some(_) => return Err(unreadable(&format!("{id}: its efforts don't read"))),
    }
    let default_effort = match row.get("defaultReasoningEffort") {
        None | Some(Value::Null) => None,
        Some(Value::String(effort)) if effort_name(effort) => Some(effort.clone()),
        Some(_) => return Err(unreadable(&format!("{id}: its default effort isn't valid"))),
    };
    Ok(ModelInfo {
        id,
        display_name: row["displayName"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        supported_efforts,
        default_effort,
        hidden: row["hidden"].as_bool().unwrap_or(false),
        is_default: row["isDefault"].as_bool().unwrap_or(false),
    })
}

/// Whether `effort` is an effort's name as the source takes one.
fn effort_name(effort: &str) -> bool {
    !effort.is_empty()
        && effort.len() <= 64
        && effort
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn unreadable(what: &str) -> Error {
    protocol(format!("codex's model/list doesn't read: {what}"))
}
