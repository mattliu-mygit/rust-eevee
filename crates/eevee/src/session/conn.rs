//! The connection to a session's agent ([`Conn`]): its process, the threads that read its
//! stdout and stderr and watch it, its requests and their answers, and the turn running on it;
//! one connection per ACP agent or Codex app-server, and one per turn's Claude. Each protocol's
//! own handling of the agent's lines is in `acp.rs`, `claude.rs`, and `codex.rs`.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::process::AgentProcess;
use super::remote::Remote;
use super::start::{Started, TranscriptFiles, local_start, remote_start};
use super::{Answer, SETUP_TIMEOUT, acp, cancel_grace, claude, codex, text_block};
use crate::error::{Error, Kind, tail};
use crate::events::{AgentInfo, EndReason, Event};
use crate::home::RunHome;
use crate::once::{Transcript, devin};
use crate::spec::{Agent, Placement, RunSpec};
use eevee_os::process::{GRACE, POLL};

/// How a turn ended, once it has.
#[derive(Default)]
pub(super) struct Done {
    pub(super) result: Mutex<Option<Result<EndReason, Error>>>,
    ready: Condvar,
    /// Set when its [`Turn`] was dropped before the turn ended.
    pub(super) abandoned: AtomicBool,
    /// Set when the agent had exited, or eevee had stopped it, by the time the turn ended, so a
    /// carried session knows the turn didn't end with its agent running on.
    pub(super) agent_gone: AtomicBool,
}

impl Done {
    pub(super) fn set(&self, result: Result<EndReason, Error>) {
        let mut held = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = Some(result);
        }
        self.ready.notify_all();
    }

    pub(super) fn is_set(&self) -> bool {
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Whether the agent had exited, or eevee had stopped it, by the time the turn ended.
    pub(super) fn agent_gone(&self) -> bool {
        self.agent_gone.load(Ordering::SeqCst)
    }

    pub(super) fn wait(&self) -> Result<EndReason, Error> {
        let mut held = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(result) = held.as_ref() {
                return result.clone();
            }
            held = self.ready.wait(held).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits up to `limit` for the turn to end.
    pub(super) fn wait_for(&self, limit: Duration) {
        let held = self.result.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .ready
            .wait_timeout_while(held, limit, |result| result.is_none());
    }
}

/// The agent's process and connection, which the session, its turns, and its threads share.
pub(super) struct Conn {
    pub(super) state: Mutex<State>,
    pub(super) raw: Mutex<File>,
    /// The agent, released only when the session stops.
    pub(super) process: Box<dyn AgentProcess>,
    /// The end of the agent's stderr.
    pub(super) stderr: StderrTail,
    /// The agent's name in messages.
    pub(super) name: String,
    /// The folder the agent started in, where it is: on a provider, in its environment.
    pub(super) cwd: PathBuf,
    /// The protocol the agent speaks.
    pub(super) wire: Wire,
    pub(super) timeout: Duration,
    /// What runs once the agent has stopped, such as deleting a Devin session nobody keeps.
    pub(super) cleanup: Mutex<Option<Cleanup>>,
    /// The agent's home, removed (when isolated) once it has stopped.
    pub(super) home: Mutex<Option<RunHome>>,
    /// Held while the agent stops, so a second stop waits for the first.
    stopping: Mutex<()>,
    pub(super) me: Weak<Conn>,
    /// What starts a steered turn in a process of its own once this one's turn has ended, for
    /// an agent that runs a process per turn (Claude's session sets it); without it, the
    /// steered turn's prompt goes to this process.
    pub(super) next_turn: OnceLock<NextTurn>,
}

/// Starts a steered turn of the text, its events going to the sender and its end to the
/// [`Done`]: [`Conn::next_turn`].
pub(super) type NextTurn = Box<dyn Fn(String, mpsc::Sender<Event>, Arc<Done>) + Send + Sync>;

/// Deletes a Devin session nobody keeps: Devin's binary, the run's environment, and the folder
/// `devin rm` runs in.
pub(super) struct Cleanup {
    pub(super) binary: PathBuf,
    pub(super) env: BTreeMap<String, String>,
    pub(super) folder: PathBuf,
}

/// The protocol a session's agent speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wire {
    /// ACP: Devin, Cursor, and custom ACP commands.
    Acp,
    /// Claude Code's interactive print mode.
    Claude,
    /// Codex's app-server.
    Codex,
}

impl Agent {
    /// The protocol a session of it speaks.
    pub(super) fn wire(&self) -> Wire {
        match self {
            Agent::Claude { .. } => Wire::Claude,
            Agent::Codex { .. } => Wire::Codex,
            Agent::Devin { .. } | Agent::Cursor { .. } | Agent::Acp { .. } => Wire::Acp,
        }
    }
}

/// What reads the agent's lines into events, for its protocol.
pub(super) enum Reader {
    Acp(acp::Updates),
    Claude(Box<claude::Reader>),
    Codex(Box<codex::Reader>),
}

impl Reader {
    /// ACP's reader; the session's protocol is ACP wherever this is called.
    pub(super) fn acp(&mut self) -> &mut acp::Updates {
        match self {
            Reader::Acp(updates) => updates,
            _ => unreachable!("an ACP message on another session"),
        }
    }

    /// The events the turn's end closes.
    pub(super) fn finish(&mut self) -> Vec<Event> {
        match self {
            Reader::Acp(updates) => updates.finish(),
            Reader::Claude(reader) => reader.finish(),
            Reader::Codex(reader) => reader.finish(),
        }
    }
}

/// A request of the agent's waiting for the user's answer.
#[derive(Debug)]
pub(super) enum Pending {
    Acp(acp::Pending),
    Claude(claude::Pending),
    Codex(codex::Pending),
}

impl Pending {
    /// The message that answers the request with `answer`, or why `answer` doesn't fit it.
    pub(super) fn reply(&self, answer: &Answer) -> Result<Value, String> {
        match self {
            Pending::Acp(pending) => {
                let result = pending.answer(answer)?;
                Ok(json!({"jsonrpc": "2.0", "id": pending.rpc_id, "result": result}))
            }
            Pending::Claude(pending) => pending.reply(answer),
            Pending::Codex(pending) => pending.reply(answer),
        }
    }

    /// The message that answers the request when nobody did: cancelled (ACP) or denied
    /// (Claude), never approved.
    pub(super) fn cancelled(&self) -> Value {
        match self {
            Pending::Acp(pending) => {
                json!({"jsonrpc": "2.0", "id": pending.rpc_id, "result": acp::cancelled()})
            }
            Pending::Claude(pending) => pending.denied(),
            Pending::Codex(pending) => pending.cancelled(),
        }
    }
}

pub(super) struct State {
    pub(super) next_id: i64,
    /// The client's requests waiting for their responses, by the id their responses name.
    pub(super) calls: HashMap<String, mpsc::Sender<Result<Value, Value>>>,
    pub(super) session_id: String,
    pub(super) agent: AgentInfo,
    pub(super) reader: Reader,
    /// Whether a message has gone to the session, so Claude has saved it.
    pub(super) dispatched: bool,
    pub(super) events: File,
    pub(super) turns: u32,
    pub(super) turn: Option<Active>,
    /// While `session/load` replays the session's history, which isn't a turn's.
    pub(super) loading: bool,
    /// Why the agent takes no more requests: it exited, or was stopped mid-turn.
    pub(super) closed: Option<String>,
    pub(super) stopped: bool,
    /// Whether what the agent left running in its group, and below it, has been killed since it
    /// exited.
    pub(super) swept: bool,
    /// When the agent's process was seen to have exited, which its stdout's end may not follow:
    /// a child it left running can hold the pipe open.
    pub(super) exited_at: Option<Instant>,
    /// What a new session's first prompt opens with.
    pub(super) preamble: Vec<Value>,
    /// The CLI's version as eevee read it before starting it, for the turns' `agent` when the
    /// CLI doesn't say its own; `None` for a custom ACP command.
    cli_version: Option<String>,
    /// The warning that the CLI is newer than eevee last tested, sent in the session's first
    /// turn.
    version_warning: Option<String>,
}

/// The turn running now.
pub(super) struct Active {
    pub(super) prompt_id: i64,
    pub(super) sender: mpsc::Sender<Event>,
    pub(super) done: Arc<Done>,
    /// The requests waiting for the user's answer, by request id.
    pub(super) pending: BTreeMap<String, Pending>,
    pub(super) cancelled_at: Option<Instant>,
    /// The text to send as the next turn once this one ends.
    pub(super) steer: Option<String>,
    /// When the turn runs past the spec's timeout; `None` for a timeout too far off to say.
    pub(super) deadline: Option<Instant>,
    pub(super) timed_out: bool,
}

impl State {
    /// The CLI running the session, with the version eevee read when the CLI didn't say its
    /// own.
    pub(super) fn agent_info(&self) -> AgentInfo {
        let mut agent = self.agent.clone();
        if agent.version.is_none() {
            agent.version.clone_from(&self.cli_version);
        }
        agent
    }

    /// Writes `event` to the events file.
    pub(super) fn write(&mut self, event: &Event) {
        if let Ok(mut json) = serde_json::to_vec(event) {
            json.push(b'\n');
            let _ = self.events.write_all(&json);
        }
    }

    /// Sends `event` to the running turn and the events file.
    pub(super) fn emit(&mut self, event: Event) {
        self.write(&event);
        if let Some(active) = &self.turn {
            let _ = active.sender.send(event);
        }
    }

    pub(super) fn emit_all(&mut self, events: Vec<Event>) {
        for event in events {
            self.emit(event);
        }
    }
}

impl Conn {
    /// Starts the agent `spec` names, on this machine or on the spec's provider, and the threads that talk to it; Claude opening the session `claude`, on
    /// a provider in the session's environment `remote`.
    /// Its transcript goes in a new folder, or is appended to `resumed`, the transcript of the
    /// process it replaces.
    pub(super) fn spawn(
        spec: &RunSpec,
        claude: Option<&claude::Opening>,
        remote: Option<&Arc<Remote>>,
        resumed: Option<&Transcript>,
    ) -> Result<(Arc<Conn>, Transcript), Error> {
        let (started, transcript, files) = match &spec.placement {
            Placement::Provider(placement) => {
                let cli = (spec.agent.cli()).expect("a session on a provider runs a preset CLI");
                remote_start(spec, placement, cli, claude.zip(remote), resumed)?
            }
            Placement::Local => local_start(spec, claude, resumed)?,
        };
        Ok((Conn::attach(spec, started, files), transcript))
    }

    /// The connection to `started`, an agent just started for `spec`, its transcript written
    /// to `files`, with the threads that read its stdout and
    /// stderr and watch it.
    pub(super) fn attach(spec: &RunSpec, started: Started, files: TranscriptFiles) -> Arc<Conn> {
        let wire = spec.agent.wire();
        let Started {
            mut process,
            name,
            cwd,
            cleanup,
            home,
            checked,
        } = started;
        let TranscriptFiles {
            raw,
            events,
            stderr: stderr_file,
        } = files;
        let stdout = process.take_stdout();
        let stderr = process.take_stderr();
        let conn = Arc::new_cyclic(|me| Conn {
            state: Mutex::new(State {
                // Codex's requests count from 0, as the source's do.
                next_id: if wire == Wire::Codex { 0 } else { 1 },
                calls: HashMap::new(),
                session_id: String::new(),
                agent: AgentInfo {
                    name: name.clone(),
                    version: None,
                },
                dispatched: false,
                reader: match wire {
                    Wire::Claude => Reader::Claude(Box::default()),
                    Wire::Codex => Reader::Codex(Box::default()),
                    Wire::Acp => Reader::Acp(acp::Updates::default()),
                },
                events,
                turns: 0,
                turn: None,
                loading: false,
                closed: None,
                stopped: false,
                swept: false,
                exited_at: None,
                preamble: Vec::new(),
                cli_version: checked.as_ref().map(|checked| checked.version.clone()),
                version_warning: checked.and_then(|checked| checked.warning),
            }),
            raw: Mutex::new(raw),
            process,
            stderr: StderrTail::default(),
            name,
            cwd,
            wire,
            timeout: spec.timeout,
            cleanup: Mutex::new(cleanup),
            home: Mutex::new(home),
            stopping: Mutex::new(()),
            me: me.clone(),
            next_turn: OnceLock::new(),
        });
        // The connection is held until the agent's stdout ends, so its exit always ends the
        // turn it was running.
        serve(&conn, Hold::UntilEnd, stdout, stderr, stderr_file);
        conn
    }
}

impl Conn {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why the agent takes no more requests, `why`: the provider's own error when the provider
    /// ended the agent's command.
    pub(super) fn closed_error(&self, why: String) -> Error {
        self.process.lost().unwrap_or_else(|| Error::failed(why))
    }

    /// Writes `message` to the agent and the raw transcript.
    pub(super) fn send(&self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        let _ = self
            .raw
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(line.as_bytes());
        self.process.write_line(line);
    }

    /// Sends the JSON-RPC request `method` and waits at most [`SETUP_TIMEOUT`] for its result;
    /// its error's message when it fails.
    pub(super) fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.request(method, |id| {
            (
                acp::request_key(&json!(id)),
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            )
        })
    }

    /// Sends the request `message` makes from the next id, as `(the id its response names, the
    /// message)`, and waits at most [`SETUP_TIMEOUT`] for its result; `what` names it in errors.
    pub(super) fn request(
        &self,
        what: &str,
        message: impl FnOnce(i64) -> (String, Value),
    ) -> Result<Value, Error> {
        let (sender, receiver) = mpsc::channel();
        let (key, message) = {
            let mut state = self.lock();
            // A stop clears the requests waiting then; one made after it would never be sent,
            // nor answered.
            if state.stopped {
                return Err(Error::new(
                    Kind::Cancelled,
                    format!("the session stopped before {what} was sent"),
                ));
            }
            if let Some(why) = &state.closed {
                return Err(self.closed_error(why.clone()));
            }
            let id = state.next_id;
            state.next_id += 1;
            let (key, message) = message(id);
            state.calls.insert(key.clone(), sender);
            (key, message)
        };
        self.send(message);
        awaited(
            &receiver,
            &self.name,
            what,
            || {
                self.lock().calls.remove(&key);
            },
            || {
                let state = self.lock();
                if state.stopped {
                    return Error::new(
                        Kind::Cancelled,
                        format!("the session stopped before {} answered {what}", self.name),
                    );
                }
                let why = state.closed.clone();
                self.closed_error(
                    why.unwrap_or_else(|| format!("{} stopped before answering {what}", self.name)),
                )
            },
        )
    }

    /// Opens a session with `session/new` or `session/load`. When that fails because the agent
    /// wants a login and it offers `login` (Cursor's), signs in with `authenticate` and asks once
    /// more; an agent already signed in never gets `authenticate`.
    pub(super) fn open(
        &self,
        login: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, Error> {
        match (self.call(method, params.clone()), login) {
            (Err(error), Some(login)) if acp::needs_login(&error.message) => {
                self.call("authenticate", json!({"methodId": login}))
                    .map_err(|e| {
                        Error::failed(format!(
                            "{}; authenticate with {login}: {}",
                            error.message, e.message
                        ))
                    })?;
                self.call(method, params)
            }
            (result, _) => result,
        }
    }

    /// Sends a prompt of `blocks` as a new turn, whose events go to `sender`.
    pub(super) fn prompt(
        &self,
        state: &mut State,
        blocks: Vec<Value>,
        sender: mpsc::Sender<Event>,
        done: Arc<Done>,
    ) {
        state.turns += 1;
        let prompt_id = state.next_id;
        state.next_id += 1;
        state.turn = Some(Active {
            prompt_id,
            sender,
            done,
            pending: BTreeMap::new(),
            cancelled_at: None,
            steer: None,
            deadline: Instant::now().checked_add(self.timeout),
            timed_out: false,
        });
        // The session's first turn says first when its CLI is newer than eevee last tested, as
        // `run_once` does.
        if state.turns == 1
            && let Some(warning) = state.version_warning.take()
        {
            state.emit(Event::Status { text: warning });
        }
        let started = Event::TurnStarted {
            turn_id: format!("turn-{}", state.turns),
            session_id: Some(state.session_id.clone()),
            agent: Some(state.agent_info()),
        };
        state.emit(started);
        state.dispatched = true;
        let message = match self.wire {
            Wire::Acp => json!({"jsonrpc": "2.0", "id": prompt_id, "method": "session/prompt",
                                "params": {"sessionId": state.session_id, "prompt": blocks}}),
            Wire::Claude => claude::user_message(&state.session_id, blocks),
            Wire::Codex => codex::turn_start(state, prompt_id, blocks),
        };
        self.send(message);
    }

    /// Cancels the running turn once: `session/cancel` (Claude's `interrupt`), and the requests
    /// still waiting answered cancelled (denied).
    pub(super) fn cancel(&self, state: &mut State) {
        if self.wire == Wire::Codex {
            self.codex_cancel(state);
            return;
        }
        let Some(active) = state.turn.as_mut() else {
            return;
        };
        if active.cancelled_at.is_some() {
            return;
        }
        active.cancelled_at = Some(Instant::now());
        let pending = std::mem::take(&mut active.pending);
        match self.wire {
            Wire::Acp => self.send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                                          "params": {"sessionId": state.session_id}})),
            Wire::Claude => {
                let id = state.next_id;
                state.next_id += 1;
                self.send(claude::interrupt(id));
            }
            Wire::Codex => unreachable!("cancelled above"),
        }
        for (_, asked) in pending {
            self.send(asked.cancelled());
        }
        // A Claude turn whose result came, waiting only for its sub-agents, ends now.
        if self.wire == Wire::Claude
            && let Some(usage) = claude::take_held(state)
        {
            self.turn_over(state, EndReason::Interrupted, None, usage);
        }
    }

    /// One line the agent wrote.
    pub(super) fn incoming(&self, bytes: &[u8]) {
        let _ = self
            .raw
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(bytes);
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim_end_matches(['\n', '\r']);
        let mut state = self.lock();
        if self.wire == Wire::Claude {
            self.claude_line(&mut state, text);
            return;
        }
        if self.wire == Wire::Codex {
            self.codex_line(&mut state, text);
            return;
        }
        let Some(message) = acp::parse_line(text) else {
            if state.turn.is_some() && !text.trim().is_empty() {
                let events = state.reader.acp().other(Value::String(text.to_string()));
                state.emit_all(events);
            }
            return;
        };
        match message {
            acp::Incoming::Response { id, outcome } => {
                if let Some(sender) = state.calls.remove(&acp::request_key(&id)) {
                    let _ = sender.send(outcome);
                } else if id.is_i64() && state.turn.as_ref().map(|a| a.prompt_id) == id.as_i64() {
                    self.end_prompt(&mut state, outcome);
                }
            }
            acp::Incoming::Request { id, method, params } => {
                self.acp_request(&mut state, id, &method, params);
            }
            acp::Incoming::Notification { method, params } => {
                if state.loading || state.turn.is_none() {
                    return;
                }
                let updates = state.reader.acp();
                let events = match method.as_str() {
                    "session/update" => updates.update(&params),
                    acp::CONNECTION_RETRY => updates.retry(&params),
                    _ => updates.other(json!({"method": method, "params": params})),
                };
                state.emit_all(events);
            }
        }
    }

    /// A request of the agent's: one the user answers waits for [`Turn::respond`], or is
    /// cancelled when no turn can take it; any other is refused.
    fn acp_request(&self, state: &mut State, id: Value, method: &str, params: Value) {
        let taking = state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_none());
        let key = acp::request_key(&id);
        if state
            .turn
            .as_ref()
            .is_some_and(|active| active.pending.contains_key(&key))
        {
            // The earlier request with this id still waits for its answer; this one is refused
            // rather than put in its place, as Codex's app-server refuses one.
            self.send(json!({"jsonrpc": "2.0", "id": id,
                             "error": {"code": acp::INVALID_REQUEST,
                                       "message": "Duplicate request id"}}));
            return;
        }
        let asked = state.reader.acp().asked(&id, method, &params);
        match asked {
            Some(_) if !taking => {
                self.send(json!({"jsonrpc": "2.0", "id": id, "result": acp::cancelled()}));
            }
            Some((event, pending)) => {
                let mut events = state.reader.acp().interrupted();
                events.push(event);
                state
                    .turn
                    .as_mut()
                    .expect("taking")
                    .pending
                    .insert(key, Pending::Acp(pending));
                state.emit_all(events);
            }
            None => {
                let message = format!("the client doesn't offer {method}");
                self.send(json!({"jsonrpc": "2.0", "id": id,
                                 "error": {"code": acp::METHOD_NOT_FOUND, "message": message}}));
                if state.turn.is_some() {
                    let events = state
                        .reader
                        .acp()
                        .other(json!({"id": id, "method": method, "params": params}));
                    state.emit_all(events);
                }
            }
        }
    }

    /// The prompt's response (ACP): the turn is over.
    fn end_prompt(&self, state: &mut State, outcome: Result<Value, Value>) {
        let (reason, error, usage) = match &outcome {
            Ok(result) => {
                state.reader.acp().prompt_usage(result);
                let (reason, error) = acp::stop_reason(result);
                (reason, error, acp::usage(result))
            }
            Err(error) => (
                EndReason::Failed,
                Some(format!("the turn failed: {}", acp::error_text(error))),
                None,
            ),
        };
        self.turn_over(state, reason, error, usage);
    }

    /// The agent says its turn is over, ending `reason` with `error` and `usage`: the turn ends
    /// (interrupted, when it ran past its timeout), and a steered turn's next prompt goes out.
    pub(super) fn turn_over(
        &self,
        state: &mut State,
        reason: EndReason,
        error: Option<String>,
        usage: Option<Event>,
    ) {
        let timed_out = state.turn.as_ref().is_some_and(|a| a.timed_out);
        if timed_out {
            let error = format!("timed out after {}s", self.timeout.as_secs_f64());
            self.end_turn(
                state,
                EndReason::Interrupted,
                Some(error.clone()),
                usage,
                Err(Error::new(Kind::Timeout, format!("{} {error}", self.name))),
            );
            return;
        }
        let steer = state.turn.as_mut().and_then(|a| a.steer.take());
        match steer {
            Some(text) if state.closed.is_none() && !state.stopped => {
                let active = state.turn.as_ref().expect("a turn");
                let (sender, done) = (active.sender.clone(), Arc::clone(&active.done));
                self.close_turn(state, reason, error, usage);
                match self.next_turn.get() {
                    Some(next_turn) => next_turn(text, sender, done),
                    None => self.prompt(state, vec![text_block(&text)], sender, done),
                }
            }
            _ => self.end_turn(state, reason, error, usage, Ok(reason)),
        }
    }

    /// Ends the running turn with `reason` and `error`, and its wait with `result`.
    pub(super) fn end_turn(
        &self,
        state: &mut State,
        reason: EndReason,
        error: Option<String>,
        usage: Option<Event>,
        result: Result<EndReason, Error>,
    ) {
        if let Some(done) = self.close_turn(state, reason, error, usage) {
            done.agent_gone
                .store(state.closed.is_some(), Ordering::SeqCst);
            done.set(result);
        }
    }

    /// The running turn's last events: what the turn's end closes, its usage, and its
    /// [`Event::TurnEnded`], after answering the requests still waiting cancelled.
    fn close_turn(
        &self,
        state: &mut State,
        reason: EndReason,
        error: Option<String>,
        usage: Option<Event>,
    ) -> Option<Arc<Done>> {
        let pending = std::mem::take(&mut state.turn.as_mut()?.pending);
        for (_, asked) in pending {
            self.send(asked.cancelled());
        }
        let events = state.reader.finish();
        state.emit_all(events);
        if let Some(usage) = usage {
            state.emit(usage);
        }
        // A Claude process runs one turn, its sub-agents' included: it is ended before the
        // turn's end is told, so no Claude runs once a turn has ended. (Kept until the session
        // stops, after this.)
        if self.wire == Wire::Claude {
            self.process.end();
        }
        state.emit(Event::TurnEnded { reason, error });
        if self.wire == Wire::Codex {
            self.codex_turn_closed(state);
        }
        // The rest of its stop: its stdin, and what it leaves.
        if self.wire == Wire::Claude && !state.stopped {
            let me = self.me.clone();
            std::thread::spawn(move || {
                if let Some(conn) = me.upgrade() {
                    conn.shutdown();
                }
            });
        }
        state.turn.take().map(|active| active.done)
    }

    /// The agent closed its stdout: it exited.
    pub(super) fn exited(&self) {
        // Its last stderr, briefly.
        self.stderr.wait_end(GRACE);
        let mut state = self.lock();
        if state.stopped {
            return;
        }
        self.closed_by_exit(&mut state);
    }

    /// Closes the session on the agent's exit, failing a running turn, saying what its stderr
    /// last said.
    fn closed_by_exit(&self, state: &mut State) {
        // A provider that ended the agent's command says so, as its own error.
        if let Some(lost) = self.process.lost() {
            state.closed.get_or_insert(lost.message.clone());
            state.calls.clear();
            let error = format!("{} during the turn", lost.message);
            self.end_turn(
                state,
                EndReason::Failed,
                Some(error.clone()),
                None,
                Err(Error::new(lost.kind, error)),
            );
            return;
        }
        let stderr = self.stderr.text();
        let why = format!("{} exited: {stderr}", self.name);
        state.closed.get_or_insert(why.clone());
        state.calls.clear();
        let error = format!("{} exited during the turn: {stderr}", self.name);
        self.end_turn(
            state,
            EndReason::Failed,
            Some(error.clone()),
            None,
            Err(Error::failed(error)),
        );
    }

    /// One look at the agent: kills what it left running once it has exited, cancels a turn
    /// past its deadline, and stops an agent that doesn't end its turn within
    /// [`cancel_grace`] of a cancel. False once the session has stopped.
    pub(super) fn watch(&self) -> bool {
        let mut state = self.lock();
        if state.stopped {
            return false;
        }
        for text in self.process.notes() {
            state.emit(Event::Status { text });
        }
        if !state.swept && self.process.exited() {
            state.swept = true;
            state.exited_at = Some(Instant::now());
            self.process.kill();
        }
        // Its stdout's end, which normally follows, with the lines before it: a child the agent
        // left, out of reach of its tree, can hold the pipe open, so past a grace its exit
        // closes the session by itself.
        if state.closed.is_none() && state.exited_at.is_some_and(|at| at.elapsed() >= GRACE) {
            self.closed_by_exit(&mut state);
            return true;
        }
        // An interrupt Codex had to confirm and didn't: it is stopped.
        if self.wire == Wire::Codex && self.codex_overdue(&mut state) {
            return true;
        }
        let Some(active) = state.turn.as_mut() else {
            return true;
        };
        if !active.timed_out && active.deadline.is_some_and(|at| Instant::now() >= at) {
            active.timed_out = true;
            active.steer = None;
            self.cancel(&mut state);
            return true;
        }
        let Some(cancelled_at) = active.cancelled_at else {
            return true;
        };
        if cancelled_at.elapsed() <= cancel_grace() {
            return true;
        }
        let timed_out = active.timed_out;
        let why = format!(
            "{} didn't end its turn within {} s of the cancel, so eevee stopped it",
            self.name,
            cancel_grace().as_secs_f64()
        );
        state.closed = Some(why.clone());
        state.calls.clear();
        self.process.kill();
        let result = if timed_out {
            Err(Error::new(
                Kind::Timeout,
                format!(
                    "{} timed out after {}s; {why}",
                    self.name,
                    self.timeout.as_secs_f64()
                ),
            ))
        } else {
            Ok(EndReason::Interrupted)
        };
        self.end_turn(&mut state, EndReason::Interrupted, Some(why), None, result);
        true
    }

    /// Stops the agent and everything it started, once: ends a running turn interrupted, closes
    /// its stdin, stops its process group, and runs the cleanup.
    pub(super) fn shutdown(&self) {
        let _stopping = self.stopping.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut state = self.lock();
            if state.stopped {
                return;
            }
            state.stopped = true;
            state.calls.clear();
            if self.wire == Wire::Codex {
                self.codex_stopping(&mut state);
            }
            self.end_turn(
                &mut state,
                EndReason::Interrupted,
                Some("the session stopped".into()),
                None,
                Ok(EndReason::Interrupted),
            );
        }
        self.process.stop();
        // What its environment's delete noted, for the record: no turn runs now.
        let notes = self.process.notes();
        let mut state = self.lock();
        for text in notes {
            state.write(&Event::Status { text });
        }
        drop(state);
        let session_id = self.lock().session_id.clone();
        if let Some(cleanup) = self
            .cleanup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            && !session_id.is_empty()
        {
            let _ = devin::quietly(
                &cleanup.binary,
                &["rm", &session_id, "--force"],
                &cleanup.env,
                &cleanup.folder,
            );
        }
        self.home.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl Served for Conn {
    fn line(&self, bytes: &[u8]) {
        self.incoming(bytes);
    }

    fn stdout_ended(&self) {
        self.exited();
    }

    fn stderr_tail(&self) -> &StderrTail {
        &self.stderr
    }

    fn watch(&self) -> bool {
        Conn::watch(self)
    }
}

/// Waits at most [`SETUP_TIMEOUT`] for `answer`, the answer to the request `what` sent to
/// `who`: its result, or its error answer as `Failed`; `Timeout` once the wait runs out,
/// `forget` dropping the request first, whose answer would then come to no one; and `gone()`'s
/// error when what would have answered it is gone.
pub(super) fn awaited(
    answer: &mpsc::Receiver<Result<Value, Value>>,
    who: &str,
    what: &str,
    forget: impl FnOnce(),
    gone: impl FnOnce() -> Error,
) -> Result<Value, Error> {
    match answer.recv_timeout(SETUP_TIMEOUT) {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(error)) => Err(Error::failed(format!(
            "{what} failed: {}",
            acp::error_text(&error)
        ))),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            forget();
            Err(Error::new(
                Kind::Timeout,
                format!(
                    "{who} didn't answer {what} within {} s",
                    SETUP_TIMEOUT.as_secs()
                ),
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(gone()),
    }
}

/// What the threads that read an agent's stdout and stderr, and watch it, tell: a session's
/// connection ([`Conn`]), or a shared Codex app-server, which hands its lines on to the
/// sessions on it.
pub(super) trait Served: Send + Sync + 'static {
    /// One line of the agent's stdout, its newline included.
    fn line(&self, bytes: &[u8]);
    /// The agent's stdout ended: it exited, or closed it.
    fn stdout_ended(&self);
    /// Where the end of the agent's stderr is kept.
    fn stderr_tail(&self) -> &StderrTail;
    /// A chunk of the agent's stderr, once its transcript and its tail have it.
    fn stderr(&self, _chunk: &[u8]) {}
    /// The agent's stderr ended.
    fn stderr_ended(&self) {}
    /// One look at the agent, every [`POLL`]: false once it has stopped.
    fn watch(&self) -> bool;
}

/// How long the thread reading an agent's stdout holds what it serves.
pub(super) enum Hold {
    /// Until the stdout ends, so the agent's exit is always told: a session's connection.
    UntilEnd,
    /// While another holds it: a shared app-server, which stops once its last holder lets go.
    WhileHeld,
}

/// Starts the threads that read an agent's `stdout` and `stderr` for `served`, the stderr also
/// to `stderr_file` and its tail, and the one that watches the agent every [`POLL`] until it
/// has stopped or `served` is gone.
pub(super) fn serve<S: Served>(
    served: &Arc<S>,
    hold: Hold,
    mut stdout: Box<dyn BufRead + Send>,
    mut stderr: Box<dyn Read + Send>,
    mut stderr_file: File,
) {
    let reach: Box<dyn Fn() -> Option<Arc<S>> + Send> = match hold {
        Hold::UntilEnd => {
            let held = Arc::clone(served);
            Box::new(move || Some(Arc::clone(&held)))
        }
        Hold::WhileHeld => {
            let weak = Arc::downgrade(served);
            Box::new(move || weak.upgrade())
        }
    };
    std::thread::spawn(move || {
        let mut line = Vec::new();
        loop {
            line.clear();
            match stdout.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => match reach() {
                    Some(served) => served.line(&line),
                    None => return,
                },
            }
        }
        if let Some(served) = reach() {
            served.stdout_ended();
        }
    });
    let reading = Arc::downgrade(served);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(read @ 1..) = stderr.read(&mut chunk) {
            let _ = stderr_file.write_all(&chunk[..read]);
            if let Some(served) = reading.upgrade() {
                served.stderr_tail().add(&chunk[..read]);
                served.stderr(&chunk[..read]);
            }
        }
        if let Some(served) = reading.upgrade() {
            served.stderr_tail().end();
            served.stderr_ended();
        }
    });
    let watched = Arc::downgrade(served);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(POLL);
            match watched.upgrade() {
                Some(served) if served.watch() => {}
                _ => return,
            }
        }
    });
}

/// The end of an agent's stderr, its last 64 KiB, which errors quote, and whether it has
/// ended.
#[derive(Default)]
pub(super) struct StderrTail {
    kept: Mutex<(Vec<u8>, bool)>,
    ended: Condvar,
}

impl StderrTail {
    fn add(&self, chunk: &[u8]) {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        kept.0.extend_from_slice(chunk);
        let excess = kept.0.len().saturating_sub(64 * 1024);
        kept.0.drain(..excess);
    }

    fn end(&self) {
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.ended.notify_all();
    }

    /// Waits up to `limit` for the stderr to end.
    fn wait_end(&self, limit: Duration) {
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.ended.wait_timeout_while(kept, limit, |kept| !kept.1);
    }

    /// The tail as text, as an error quotes it.
    pub(super) fn text(&self) -> String {
        tail(&self.kept.lock().unwrap_or_else(|e| e.into_inner()).0)
    }
}
