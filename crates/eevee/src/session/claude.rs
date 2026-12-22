//! Claude Code's interactive print mode as a session speaks it: one `claude` process per turn,
//! JSON objects one per line on its stdin and stdout, as the session it is ported from runs it
//! (→ client to Claude, ← Claude to client):
//!
//! ```text
//! → {type: "control_request", request_id, request: {subtype: "initialize", hooks: null,
//!    forwardSubagentText: true}}                       ← {type: "control_response",
//!                                                         response: {subtype: "success", request_id, response}}
//! → {type: "control_request", request_id, request: {subtype: "get_settings"}}  (when asked)
//!                                                       ← {..., response: {applied: {model, effort},
//!                                                          effective, errors, ...}}
//! → {type: "user", message: {role: "user", content}, parent_tool_use_id: null, session_id}
//! ← the turn's stream-json lines (system, stream_event, assistant, user, ...), then its result
//! ← {type: "control_request", request_id, request: {subtype: "can_use_tool", tool_name, input,
//!    tool_use_id, ...}}                                → {type: "control_response", response:
//!                                                         {subtype: "success", request_id, response:
//!                                                         {behavior: "allow", updatedInput} or
//!                                                         {behavior: "deny", message}}}
//! → {type: "control_request", request_id, request: {subtype: "interrupt"}}
//! ```
//!
//! The command line is the source's: `--print --input-format stream-json --output-format
//! stream-json --verbose [--include-partial-messages] --no-chrome --permission-mode <mode>
//! --permission-prompt-tool stdio`, then the settings, `--session-id=<id>` for a new session (a
//! UUID eevee makes, or [`ClaudeOptions::session_id`]) or `--resume=<id>`, and `--model`. The
//! levels:
//!
//! - `ask`: `--permission-mode default`, which asks before commands, anything outside the
//!   workspace, and workspace edits.
//! - `auto`: `--permission-mode auto`, Claude's auto mode, where its classifier runs the calls
//!   it judges safe; what it asks about comes to the person answering, unlike `run_once`'s auto,
//!   where nobody can (`--permission-prompts none`).
//! - `full` (only with [`crate::spec::RunSpec::allow_full_locally`] on this machine):
//!   `--permission-mode bypassPermissions --allow-dangerously-skip-permissions`, as Claude's SDK
//!   passes it.
//!
//! `settings: none` is the source's form: no setting sources (`--setting-sources=`) and only
//! the spec's MCP servers (`--strict-mcp-config --mcp-config <json>`), so it loads no settings
//! files, a workdir's own `.claude/settings.json` included, and starts in any workdir (unlike
//! `run_once`'s `--setting-sources project`), on a provider too, where the start check
//! (`provider::run`'s `START_CHECK`) looks for none of Claude's settings unless the spec has
//! `extra_args_unchecked`, which could load them after all; `settings: user` loads the user's
//! settings, with the spec's MCP servers added. Effort goes in `CLAUDE_CODE_EFFORT_LEVEL`, as
//! the source sets it (`--effort` can persist as the user's preference), and
//! [`ClaudeOptions::context_budget`] in `--settings` and the environment, as the source sets
//! them; the other shared settings and [`ClaudeOptions`] map as in `run_once`.
//!
//! Each `can_use_tool` prompt becomes an [`Event::ApprovalRequested`] offering `allow` (allowing
//! the call's input as it was) and `deny`, its operation the tool, its scope the file the input
//! names, and its particulars a command's (`Bash`) or a file change's (`Write`, `Edit`), as the
//! source reads them; `AskUserQuestion`'s becomes an [`Event::QuestionAsked`], each question's
//! id its text, whose answers (text in order, or [`Answer::Answers`] by question, one each) go
//! in the tool's input (`answers`, by question) as an allowing answer. Questions eevee can't read, or a multi-select one, which one answer
//! per question can't answer, are denied at once, as the source refuses them. Anything that
//! isn't an allowing answer, a cancel, a turn's end, or an interrupt included, denies. Other
//! control requests get an error. As in the source, Claude withdrawing a prompt that still
//! waits (`control_cancel_request`), or reusing a request id within a turn, fails the turn
//! (`Protocol`) and stops Claude.
//!
//! The turn's lines become events as `run_once` reads them ([`ClaudeStream`]). Its `result`
//! ends it, interrupted when Claude says it aborted; a completed one first waits, as the source
//! does, for every sub-agent the turn started (`task_started`) to finish
//! (`task_notification`), since a sub-agent running in the background can finish after the
//! result. A message an interrupt cut off gets its final [`Event::Message`] at the turn's end.
//!
//! Before the turn's message, when [`ClaudeOptions::report_settings`] asks or the turn has its
//! own options ([`super::TurnOptions`]), Claude's settings are read (`get_settings`). The source
//! reads them before every message; eevee reads them only then, on purpose, since a session
//! that neither reports them nor sets a turn's options (Golem's, Whooper's) has no use for
//! them and would wait for one more answer from Claude each turn. They give the model and effort
//! it applied, with the efforts that model supports from
//! `initialize`'s `models` ([`super::Session::claude_settings`]), and whether its effective
//! settings apply the turn's context budget. A turn whose own options ([`super::TurnOptions`])
//! ask for an effort Claude doesn't apply, or its model doesn't support, or a context budget its
//! effective settings don't have (or that they hold errors beside), is refused before its
//! message, Claude stopped. The spec's own effort and budget aren't checked this way, so a
//! session that sets them runs as it did before the check: a turn whose options ask for neither
//! runs whatever the settings say, or when they can't be read.
//!
//! One Claude process runs each turn, as the source runs it: the turn starts it, initializes
//! it, and sends its message; once the turn is over (after its sub-agents) it is stopped, its
//! process group and every group below it killed, before the turn's `TurnEnded` and its wait,
//! so between turns no Claude runs, and nothing Claude does on its own after a turn reaches any
//! turn. A turn opens the session with its id (`--session-id`) until a
//! message has been sent to it, which saves it, and resumes it (`--resume`) after; a steered
//! turn's message starts the next turn's process once the interrupted turn has ended. Each
//! turn's process reads the spec afresh, its model and effort included, with the turn's
//! [`super::TurnOptions`] (effort and context budget) in place of the spec's, which a turn it
//! steers to keeps. Since each turn
//! resumes the session the one before saved, a Claude session needs `keep_session: true`.
//!
//! On a provider, [`open`] sets up the session's environment (`super::remote::Remote`), where
//! each turn's Claude starts, as the agent's own user, its output through the redactor; ending
//! a turn's Claude there also stops every process of the agent's user, as the process groups
//! here are killed, and stopping the session deletes the environment. Without session carry the
//! session lives as long as the environment: `keep_session` keeps it for the turns, not past the
//! stop.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};

use serde_json::{Map, Value, json};

use super::remote::Remote;
use super::{
    Answer, Conn, Done, Link, Pending as Waiting, Reader as AnyReader, Session, State, TurnOptions,
    Wire, check_options, failed, refused, text_block, transcript_in,
};
use crate::env::{parent_of, run_env_from};
use crate::error::{Error, Kind};
use crate::events::{
    AgentInfo, ApprovalKind, ApprovalOption, EndReason, Event, Question, labelled,
};
use crate::home::{RunHome, user_home_in};
use crate::once::claude::effort_value;
use crate::once::{CommandLine, Transcript};
use crate::process::run_folder;
use crate::registry::Cli;
use crate::spec::{Agent, CLAUDE_WEB_TOOLS, ClaudeOptions, Level, Placement, RunSpec, Settings};
use crate::streams::Stream;
use crate::streams::claude::{AGENT, ClaudeStream, raw, tool_title};

/// What answers a denied permission prompt, as the source words it.
const DENIED: &str = "User denied; do not retry";
/// What answers AskUserQuestion's questions when eevee can't read them.
const UNREADABLE: &str = "eevee couldn't read these questions. Ask 1 to 8 questions, each with \
                          its question text, multiSelect, and options with labels, if any.";
/// What answers a question eevee's answers can't hold.
const UNANSWERABLE: &str =
    "eevee supports single-select questions and free text. Please ask single-select questions.";
const ALLOW: &str = "allow";
const DENY: &str = "deny";

/// The session Claude opens: a new one, with an id eevee made, or one it resumes.
pub(super) enum Opening {
    New(String),
    Resume(String),
}

/// Opens a Claude session on `spec`, new or resuming `resume`. No Claude runs until a turn:
/// each turn starts its own ([`Host::turn`]).
pub(super) fn open(
    spec: &RunSpec,
    resume: Option<&str>,
    resumed: Option<&Transcript>,
) -> Result<Session, Error> {
    if spec.placement == Placement::Local {
        // Claude must be there, as a turn would find out.
        let parent = parent_of(spec);
        let home = RunHome::user_at(&user_home_in(&parent));
        let env = run_env_from(&home, Cli::Claude, &spec.additions, &parent);
        let binary =
            Cli::Claude.check(env.get("PATH").map(String::as_str).unwrap_or("").as_ref())?;
        // Refused now rather than at the first turn; each turn's Claude is checked again, from
        // the cache unless Claude was updated. A start gives the check its own limit, not a
        // turn's timeout, as `Conn::spawn` does.
        crate::version::check_run(
            Cli::Claude,
            &binary,
            &env,
            crate::version::TIMEOUT,
            &AtomicBool::new(false),
        )?;
    }
    let chosen = match &spec.agent {
        Agent::Claude { options, .. } => options.session_id.as_deref(),
        _ => None,
    };
    let id = match (resume, chosen) {
        (Some(_), Some(_)) => {
            return Err(refused(
                "claude: session_id names a new session's id; it can't go with resume".into(),
            ));
        }
        (Some(id), None) => id.to_string(),
        (None, Some(id)) if is_session_id(id) => id.to_string(),
        (None, Some(id)) => {
            return Err(refused(format!(
                "claude: session_id must be a lowercase UUID, not {id:?}"
            )));
        }
        (None, None) => new_session_id()?,
    };
    // A session resumed in place goes on in its transcript.
    let (folder, transcript) = match resumed.and_then(|t| Some((t.raw.parent()?, t))) {
        Some((folder, transcript)) => (folder.to_path_buf(), transcript.clone()),
        None => {
            let folder = run_folder(spec, Cli::Claude.binary())?;
            let transcript = transcript_in(&folder);
            for path in [&transcript.raw, &transcript.events, &transcript.stderr] {
                File::create(path)
                    .map_err(|e| failed(format!("can't write {}: {e}", path.display())))?;
            }
            (folder, transcript)
        }
    };
    // On a provider, the session's environment, where each turn's Claude starts.
    let remote = match &spec.placement {
        Placement::Provider(placement) => Some(
            Remote::open(
                spec,
                placement,
                Cli::Claude,
                |_| Ok(CommandLine::default()),
                &folder,
            )
            .map_err(|error| error.with_transcript(&transcript))?
            .0,
        ),
        Placement::Local => None,
    };
    let host = Arc::new_cyclic(|me| Host {
        remote: Mutex::new(remote),
        me: me.clone(),
        spec: spec.clone(),
        transcript: transcript.clone(),
        session_id: id.clone(),
        resumed: resume.is_some(),
        steering: AtomicBool::new(false),
        interrupted: AtomicBool::new(false),
        options: Mutex::new(TurnOptions::default()),
        applied: Mutex::new(None),
        state: Mutex::new(HostState::default()),
    });
    let mut session = Session::new(Link::Claude(host), transcript);
    session.id = id;
    Ok(session)
}

/// A Claude session: its spec, its transcript, and the process of its latest turn. Each turn
/// starts its own Claude, as the source does, which is ended, after the turn's sub-agents, before
/// the turn's `TurnEnded` and its wait: between turns no Claude runs.
pub(crate) struct Host {
    me: Weak<Host>,
    /// On a provider, the session's environment, until the session stops.
    remote: Mutex<Option<Arc<Remote>>>,
    spec: RunSpec,
    transcript: Transcript,
    session_id: String,
    /// Whether the session was resumed, so Claude has it saved from the first turn.
    resumed: bool,
    /// Set while a steered turn's process is about to start.
    steering: AtomicBool,
    /// An interrupt that came while a turn's process started, which cancels the turn once its
    /// message is sent. An atomic, so a steered start, which a reader holding its process's
    /// state begins, can clear it without the session's lock.
    interrupted: AtomicBool,
    /// The running turn's options, which a turn it steers to starts with too.
    options: Mutex<TurnOptions>,
    /// The model and effort Claude applied at the latest turn's start, when it said.
    applied: Mutex<Option<ClaudeApplied>>,
    state: Mutex<HostState>,
}

#[derive(Default)]
struct HostState {
    /// The latest turn's process: running its turn, or stopped once the turn ended.
    conn: Option<Arc<Conn>>,
    /// While a turn's process starts, before its message is sent.
    starting: bool,
    stopped: bool,
}

/// What a turn's process takes over from the last: whether a message went to the session, the
/// turn count, Claude's name and version, and the stream's reader.
struct Carry {
    dispatched: bool,
    turns: u32,
    agent: AgentInfo,
    reader: AnyReader,
}

impl Host {
    fn lock(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a turn runs, or its process is starting.
    pub(super) fn busy(&self) -> bool {
        let host = self.lock();
        host.starting
            || self.steering.load(Ordering::SeqCst)
            || host.conn.as_ref().is_some_and(|c| c.lock().turn.is_some())
    }

    /// On a provider, the session's environment, until the session stops.
    pub(super) fn remote(&self) -> Option<Arc<Remote>> {
        self.remote
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The latest turn's process.
    pub(super) fn current(&self) -> Option<Arc<Conn>> {
        self.lock().conn.clone()
    }

    /// Starts a turn of `input` with `options`: its own Claude, initialized, then its message.
    /// Refused while another turn runs or starts, or once the session has stopped; the error
    /// when Claude can't start or open the session.
    pub(super) fn turn(
        &self,
        input: &str,
        options: &TurnOptions,
    ) -> Result<(mpsc::Receiver<Event>, Arc<Done>), Error> {
        check_options(Wire::Claude, Cli::Claude.binary(), options)?;
        {
            let mut host = self.lock();
            if host.stopped {
                return Err(refused("the session has stopped".into()));
            }
            // The old process's turn is read before `steering`: a steer sets `steering` while it
            // holds that process's lock, after clearing its turn, so a check that waited for the
            // lock there then sees the flag. Read the other way round, the check could see
            // neither, and start a second Claude beside the steered one.
            let running = host.starting
                || host.conn.as_ref().is_some_and(|c| c.lock().turn.is_some())
                || self.steering.load(Ordering::SeqCst);
            if running {
                return Err(refused(
                    "a turn is running; interrupt or steer it, or wait for it to end".into(),
                ));
            }
            host.starting = true;
            self.interrupted.store(false, Ordering::SeqCst);
            *self.options.lock().unwrap_or_else(|e| e.into_inner()) = *options;
        }
        let (sender, events) = mpsc::channel();
        let done = Arc::new(Done::default());
        let started = self.begin(vec![text_block(input)], sender, Arc::clone(&done));
        self.lock().starting = false;
        started.map(|()| (events, done))
    }

    /// Starts the steered turn of `text` once the turn it interrupted has ended, in a thread of
    /// its own; its events follow on the same channel, and a start that fails ends it.
    pub(super) fn steer(
        host: &Weak<Host>,
        text: String,
        sender: mpsc::Sender<Event>,
        done: Arc<Done>,
    ) {
        let Some(host) = host.upgrade() else {
            done.set(Ok(EndReason::Interrupted));
            return;
        };
        // Cleared before the start is announced: an interrupt from here on holds.
        host.interrupted.store(false, Ordering::SeqCst);
        host.steering.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            {
                let mut state = host.lock();
                state.starting = true;
                host.steering.store(false, Ordering::SeqCst);
            }
            let started = host.begin(vec![text_block(&text)], sender.clone(), Arc::clone(&done));
            host.lock().starting = false;
            if let Err(error) = started {
                host.fail_start(sender, done, error);
            }
        });
    }

    /// Notes an interrupt that came while a turn's process starts, which cancels the turn once
    /// its message is sent.
    pub(super) fn interrupt_starting(&self) {
        let host = self.lock();
        if host.starting || self.steering.load(Ordering::SeqCst) {
            self.interrupted.store(true, Ordering::SeqCst);
        }
    }

    /// Stops the session: the running turn's Claude, if any, and every turn after.
    pub(super) fn stop(&self) {
        let conn = {
            let mut host = self.lock();
            host.stopped = true;
            host.conn.clone()
        };
        if let Some(conn) = &conn {
            conn.shutdown();
        }
        // The last holder deletes the environment; what its delete notes goes in the record.
        let remote = self.remote.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(remote) = remote {
            let notes = remote.notes();
            drop(remote);
            if let Some(conn) = conn {
                let mut state = conn.lock();
                for text in notes.take() {
                    state.write(&Event::Status { text });
                }
            }
        }
    }

    /// Starts a turn's Claude in place of the last turn's, which is stopped first: resuming
    /// the session (`--resume`) once a message was sent to it, else opening it with its id
    /// (`--session-id`). It sends `blocks` as the turn, whose events go to `sender`.
    fn begin(
        &self,
        blocks: Vec<Value>,
        sender: mpsc::Sender<Event>,
        done: Arc<Done>,
    ) -> Result<(), Error> {
        let carry = match self.current() {
            Some(old) => {
                old.shutdown();
                old.carry()
            }
            None => Carry {
                dispatched: self.resumed,
                turns: 0,
                agent: AgentInfo {
                    name: AGENT.into(),
                    version: None,
                },
                reader: AnyReader::Claude(Box::default()),
            },
        };
        // A session stopped while the last turn's Claude stopped starts no Claude.
        if self.lock().stopped {
            return Err(refused("the session has stopped".into()));
        }
        let id = self.session_id.clone();
        let opening = if carry.dispatched {
            Opening::Resume(id.clone())
        } else {
            Opening::New(id.clone())
        };
        let remote = self
            .remote
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if self.spec.placement != Placement::Local && remote.is_none() {
            return Err(refused("the session has stopped".into()));
        }
        // Fail closed: a turn never starts beside what the last one left running.
        if let Some(why) = remote.as_ref().and_then(|remote| remote.broken()) {
            return Err(failed(format!(
                "claude can't start the next turn there: {why}; stop the session"
            )));
        }
        let spec = self.turn_spec();
        let (conn, _) = Conn::spawn(
            &spec,
            Some(Cli::Claude),
            Some(&opening),
            remote.as_ref(),
            Some(&self.transcript),
        )?;
        let _ = conn.host.set(self.me.clone());
        {
            let mut state = conn.lock();
            state.session_id = id;
            state.dispatched = carry.dispatched;
            state.turns = carry.turns;
            state.agent = carry.agent;
            state.reader = carry.reader;
        }
        {
            let mut host = self.lock();
            if host.stopped {
                drop(host);
                conn.shutdown();
                return Err(refused("the session has stopped".into()));
            }
            host.conn = Some(Arc::clone(&conn));
        }
        let options = *self.options.lock().unwrap_or_else(|e| e.into_inner());
        let report = self.reports_settings();
        let checked = initialize(&conn, &opening).and_then(|models| {
            // Claude's settings are read only when the product asked for them or the turn's own
            // options need checking against them.
            if !report && options == TurnOptions::default() {
                return Ok(());
            }
            let answer = settings(&conn);
            let applied = match &answer {
                Ok(answer) => applied(&models, &answer["applied"]),
                Err(error) => Err(error.message.clone()),
            };
            if report {
                *self.applied.lock().unwrap_or_else(|e| e.into_inner()) = applied.clone().ok();
            }
            check_applied(&options, &answer, &applied)
        });
        if let Err(error) = checked {
            conn.shutdown();
            return Err(error);
        }
        {
            let mut state = conn.lock();
            if state.stopped || state.closed.is_some() {
                let why = state.closed.clone();
                drop(state);
                conn.shutdown();
                return Err(failed(
                    why.unwrap_or_else(|| "the session has stopped".into()),
                ));
            }
            conn.prompt(&mut state, blocks, sender, done);
        }
        if self.interrupted.swap(false, Ordering::SeqCst) {
            let mut state = conn.lock();
            conn.cancel(&mut state);
        }
        Ok(())
    }

    /// Whether the spec asked for Claude's settings at each turn ([`ClaudeOptions::report_settings`]).
    fn reports_settings(&self) -> bool {
        matches!(
            &self.spec.agent,
            Agent::Claude { options, .. } if options.report_settings
        )
    }

    /// The model and effort Claude applied at the latest turn's start, when it said.
    pub(super) fn applied(&self) -> Option<ClaudeApplied> {
        self.applied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The spec the running turn's Claude starts with: the session's, with the turn's options
    /// in place of its effort and context budget.
    fn turn_spec(&self) -> RunSpec {
        let options = *self.options.lock().unwrap_or_else(|e| e.into_inner());
        let mut spec = self.spec.clone();
        if let Some(effort) = options.effort {
            spec.profile.effort = Some(effort);
        }
        if let (Some(tokens), Agent::Claude { options, .. }) =
            (options.context_budget, &mut spec.agent)
        {
            options.context_budget = Some(tokens);
        }
        spec
    }

    /// Ends a steered turn whose Claude didn't start: interrupted when the session stopped,
    /// else failed with `error`.
    fn fail_start(&self, sender: mpsc::Sender<Event>, done: Arc<Done>, error: Error) {
        let Some(conn) = self.current() else {
            done.set(Err(error));
            return;
        };
        let (reason, why, result) = if self.lock().stopped {
            (
                EndReason::Interrupted,
                "the session stopped".to_string(),
                Ok(EndReason::Interrupted),
            )
        } else {
            (EndReason::Failed, error.message.clone(), Err(error))
        };
        let mut state = conn.lock();
        state.turns += 1;
        let started = Event::TurnStarted {
            turn_id: format!("turn-{}", state.turns),
            session_id: Some(state.session_id.clone()),
            agent: Some(state.agent_info()),
        };
        let _ = sender.send(started.clone());
        state.write(&started);
        let ended = Event::TurnEnded {
            reason,
            error: Some(why),
        };
        let _ = sender.send(ended.clone());
        state.write(&ended);
        done.set(result);
    }
}

impl Conn {
    /// What the next turn's process takes over from this one, which has stopped.
    fn carry(&self) -> Carry {
        let mut state = self.lock();
        Carry {
            dispatched: state.dispatched,
            turns: state.turns,
            agent: state.agent.clone(),
            reader: std::mem::replace(&mut state.reader, AnyReader::Claude(Box::default())),
        }
    }
}

/// Initializes Claude, as the source does before its first message: its answer's `models`.
fn initialize(conn: &Conn, opening: &Opening) -> Result<Value, Error> {
    conn.request("initialize", |id| {
        control_request(
            format!("initialize-{id}"),
            json!({"subtype": "initialize", "hooks": null, "forwardSubagentText": true}),
        )
    })
    .map(|answer| answer["models"].clone())
    .map_err(|e| match opening {
        Opening::Resume(id) => Error::new(
            e.kind,
            format!("claude couldn't resume the session {id}: {}", e.message),
        ),
        Opening::New(_) => e,
    })
}

/// The model and effort Claude applied to a turn, and the efforts its model supports, as its
/// settings (`get_settings`) and its models (`initialize`) say ([`super::Session::claude_settings`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeApplied {
    /// The model the turn runs, as Claude resolved it.
    pub model: String,
    /// The effort Claude applied, in its own words (such as `high`); `None` when it applies none.
    pub effort: Option<String>,
    /// The efforts the model supports, in Claude's order; empty when it supports none.
    pub supported_efforts: Vec<String>,
}

/// Claude's settings once initialized (`get_settings`, as the source asks before its message):
/// its answer, or why it gave none. Only what [`applied`] and [`budget_applied`] read of it is
/// used; its other settings, such as the account's, aren't kept.
fn settings(conn: &Conn) -> Result<Value, Error> {
    conn.request("get_settings", |id| {
        control_request(
            format!("get_settings-{id}"),
            json!({"subtype": "get_settings"}),
        )
    })
    // An error Claude answered with leaves its options unchecked, so a turn asking for them is
    // refused; Claude exiting, a timeout, or a stop keeps its own kind.
    .map_err(|error| {
        let state = conn.lock();
        match error.kind {
            Kind::Failed if state.closed.is_none() && !state.stopped => {
                Error::new(Kind::Refused, error.message)
            }
            _ => error,
        }
    })
}

/// Refuses a turn whose own options ([`TurnOptions`]) Claude doesn't apply, as the source
/// refuses them before its message: a context budget its effective settings (`answer`) don't
/// have, or an effort it doesn't apply (`applied`, which holds only an effort its model
/// supports); or either when it didn't say, with the kind of the request's own error when it
/// gave none (Claude exiting fails the turn, as it would at its message). A turn asking for neither runs whatever Claude
/// says, the spec's own effort and budget included, as before the source's check came.
fn check_applied(
    options: &TurnOptions,
    answer: &Result<Value, Error>,
    applied: &Result<ClaudeApplied, String>,
) -> Result<(), Error> {
    let unanswered = |what: String| match answer {
        Err(error) => Some(Error::new(
            error.kind,
            format!("claude: can't tell whether {what}: {}", error.message),
        )),
        Ok(_) => None,
    };
    if let Some(tokens) = options.context_budget {
        if let Some(error) = unanswered(format!(
            "its settings apply the context budget of {tokens} tokens"
        )) {
            return Err(error);
        }
        match answer {
            Ok(answer) if !budget_applied(answer, tokens) => {
                return Err(refused(format!(
                    "claude's settings don't apply the context budget of {tokens} tokens"
                )));
            }
            _ => {}
        }
    }
    let Some(effort) = options.effort.map(effort_value).transpose()? else {
        return Ok(());
    };
    if let Some(error) = unanswered(format!("it applies effort {effort}")) {
        return Err(error);
    }
    match applied {
        Err(why) => Err(refused(format!(
            "claude: can't tell whether it applies effort {effort}: {why}"
        ))),
        Ok(applied) if applied.effort.as_deref() != Some(effort) => Err(refused(format!(
            "claude applies effort {} to {}, which supports {}, not the effort {effort} asked",
            applied.effort.as_deref().unwrap_or("none"),
            applied.model,
            match applied.supported_efforts.as_slice() {
                [] => "none".to_string(),
                efforts => efforts.join(", "),
            }
        ))),
        Ok(_) => Ok(()),
    }
}

/// Whether Claude's effective settings apply a context budget of `tokens`, with no settings
/// errors, as the source checks them.
fn budget_applied(answer: &Value, tokens: u32) -> bool {
    let effective = &answer["effective"];
    let env = &effective["env"];
    let no_errors = match answer.get("errors") {
        None => true,
        Some(Value::Array(errors)) => errors.is_empty(),
        _ => false,
    };
    effective["autoCompactEnabled"].as_bool() == Some(true)
        && effective["autoCompactWindow"].as_u64() == Some(u64::from(tokens))
        && env["DISABLE_COMPACT"].as_str() == Some("0")
        && env["DISABLE_AUTO_COMPACT"].as_str() == Some("0")
        && env["CLAUDE_CODE_AUTO_COMPACT_WINDOW"].as_str() == Some("")
        && no_errors
}

/// What Claude applied (`applied`: `model`, `effort`), with the efforts its model supports from
/// `models`, read as the source reads them: 1 to 256 models, names of 1 to 256 bytes, levels of
/// letters, digits, `_`, and `-`, at most 32 per model and none twice; every model resolving to
/// the applied one agreeing on its levels; and an applied effort the model supports.
fn applied(models: &Value, applied: &Value) -> Result<ClaudeApplied, String> {
    let level = |level: &str| {
        !level.is_empty()
            && level.len() <= 64
            && level
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    let levels_ok = |levels: &[String]| {
        levels.len() <= 32
            && levels.iter().all(|l| level(l))
            && levels.iter().collect::<BTreeSet<_>>().len() == levels.len()
    };
    let name = |name: &str| !name.is_empty() && name.len() <= 256;
    let models = models
        .as_array()
        .filter(|models| (1..=256).contains(&models.len()))
        .ok_or("claude listed no models eevee can read")?;
    let model = applied["model"]
        .as_str()
        .filter(|model| name(model))
        .ok_or("claude's settings name no model")?;
    let effort = match applied.get("effort") {
        Some(Value::Null) => None,
        Some(Value::String(effort)) if level(effort) => Some(effort.clone()),
        _ => return Err("claude's settings name no effort eevee can read".into()),
    };
    let mut supported: Option<Vec<String>> = None;
    for entry in models {
        let text = |key: &str| match entry.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if name(text) => Ok(Some(text.as_str())),
            _ => Err(format!("a model whose {key} eevee can't read")),
        };
        let (value, resolved) = (text("value")?, text("resolvedModel")?);
        let levels = match entry.get("supportedEffortLevels") {
            None | Some(Value::Null) => None,
            Some(levels) => Some(
                serde_json::from_value::<Vec<String>>(levels.clone())
                    .ok()
                    .filter(|levels| levels_ok(levels))
                    .ok_or("a model whose effort levels eevee can't read")?,
            ),
        };
        let supports = match entry.get("supportsEffort") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(supports)) => Some(*supports),
            _ => return Err("a model whose supportsEffort isn't true or false".into()),
        };
        if resolved.or(value) != Some(model) {
            continue;
        }
        let mut levels = match (supports, levels) {
            (Some(true), Some(levels)) if !levels.is_empty() => levels,
            (Some(false), None) => Vec::new(),
            (Some(false), Some(levels)) if levels.is_empty() => levels,
            _ => return Err(format!("claude doesn't say which efforts {model} supports")),
        };
        // Several names can resolve to the model: they must agree, in any order.
        match &supported {
            Some(earlier) => {
                let mut earlier = earlier.clone();
                earlier.sort();
                levels.sort();
                if levels != earlier {
                    return Err(format!("claude's models disagree on {model}'s efforts"));
                }
            }
            None => supported = Some(levels),
        }
    }
    let supported_efforts =
        supported.ok_or_else(|| format!("claude lists no model {model} resolves to"))?;
    if effort
        .as_ref()
        .is_some_and(|effort| !supported_efforts.contains(effort))
    {
        return Err(format!("claude applies an effort {model} doesn't support"));
    }
    Ok(ClaudeApplied {
        model: model.to_string(),
        effort,
        supported_efforts,
    })
}

/// Claude's command line and the variables it adds for `spec`, opening `opening`.
pub(super) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &ClaudeOptions,
    opening: &Opening,
) -> Result<CommandLine, Error> {
    let profile = &spec.profile;
    let mut args: Vec<String> = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ]
    .map(String::from)
    .to_vec();
    if options.partial_messages {
        args.push("--include-partial-messages".into());
    }
    args.push("--no-chrome".into());
    let mode: &[&str] = match profile.level {
        Level::Ask => &["--permission-mode", "default"],
        Level::Auto => &["--permission-mode", "auto"],
        Level::Full => &[
            "--permission-mode",
            "bypassPermissions",
            "--allow-dangerously-skip-permissions",
        ],
        Level::None | Level::ReadOnly => {
            return Err(Error::new(
                Kind::Refused,
                format!(
                    "claude: a session has no level {} yet",
                    profile.level.name()
                ),
            ));
        }
    };
    args.extend(mode.iter().map(|a| a.to_string()));
    args.extend(["--permission-prompt-tool".into(), "stdio".into()]);
    let servers = mcp_config(spec);
    match profile.settings {
        Settings::None => args.extend([
            "--setting-sources=".into(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            servers,
        ]),
        Settings::User if !spec.additions.mcp_servers.is_empty() => {
            args.extend(["--mcp-config".into(), servers]);
        }
        Settings::User => {}
    }
    args.push(match opening {
        Opening::New(id) => format!("--session-id={id}"),
        Opening::Resume(id) => format!("--resume={id}"),
    });
    if let Some(model) = model {
        args.push(format!("--model={model}"));
    }
    // As the source writes them (its JSON's keys sorted), and mirrored in the environment,
    // which Claude's startup can apply again.
    if let Some(tokens) = options.context_budget {
        args.extend([
            "--settings".into(),
            format!(
                r#"{{"autoCompactEnabled":true,"autoCompactWindow":{tokens},"env":{{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"","DISABLE_AUTO_COMPACT":"0","DISABLE_COMPACT":"0"}}}}"#
            ),
        ]);
    }
    let mut disallowed = options.disallowed_tools.clone();
    match &options.tools {
        Some(tools) => args.extend(["--tools".into(), tools.join(",")]),
        None if !profile.web => disallowed.extend(CLAUDE_WEB_TOOLS.map(String::from)),
        None => {}
    }
    if !profile.folders.is_empty() {
        args.push("--add-dir".into());
        args.extend(profile.folders.iter().map(|f| f.display().to_string()));
    }
    if !options.allowed_tools.is_empty() {
        args.push("--allowedTools".into());
        args.extend(options.allowed_tools.iter().cloned());
    }
    if !disallowed.is_empty() {
        args.push("--disallowedTools".into());
        args.extend(disallowed);
    }
    if let Some(budget) = options.budget_usd {
        args.extend(["--max-budget-usd".into(), budget.to_string()]);
    }
    // An empty system prompt leaves Claude's own.
    if let Some(system) = spec.system_prompt.as_ref().filter(|s| !s.is_empty()) {
        args.push(format!("--system-prompt={system}"));
    }
    args.extend(options.extra_args_unchecked.iter().cloned());

    let mut env = BTreeMap::new();
    if options.context_budget.is_some() {
        for (key, value) in [
            ("DISABLE_COMPACT", "0"),
            ("DISABLE_AUTO_COMPACT", "0"),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", ""),
        ] {
            env.insert(key.to_string(), value.to_string());
        }
    }
    if let Some(effort) = profile.effort {
        env.insert(
            "CLAUDE_CODE_EFFORT_LEVEL".into(),
            effort_value(effort)?.into(),
        );
    }
    if options.disable_auto_memory {
        env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    }
    if options.disable_project_instructions {
        env.insert("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into());
    }
    Ok(CommandLine {
        args,
        env,
        ..CommandLine::default()
    })
}

/// The spec's MCP servers as `--mcp-config` takes them: `{"mcpServers": {name: {command, args,
/// env}}}`.
fn mcp_config(spec: &RunSpec) -> String {
    let servers: Map<String, Value> = spec
        .additions
        .mcp_servers
        .iter()
        .map(|server| {
            (
                server.name.clone(),
                json!({
                    "command": server.command.first().cloned().unwrap_or_default(),
                    "args": server.command.iter().skip(1).collect::<Vec<_>>(),
                    "env": server.env,
                }),
            )
        })
        .collect();
    json!({"mcpServers": servers}).to_string()
}

/// Whether `id` is a lowercase UUID, as [`ClaudeOptions::session_id`] takes.
fn is_session_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(at, c)| match at {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_digit() || ('a'..='f').contains(&c),
        })
}

/// A new session id: a random (version 4) UUID, which `--session-id` takes.
fn new_session_id() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|e| failed(format!("can't make a session id: {e}")))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// A control request of the client's, named `key`, as `(key, message)`.
fn control_request(key: String, request: Value) -> (String, Value) {
    let message = json!({"type": "control_request", "request_id": key, "request": request});
    (key, message)
}

/// The message that interrupts the running turn, request `id`.
pub(super) fn interrupt(id: i64) -> Value {
    control_request(format!("interrupt-{id}"), json!({"subtype": "interrupt"})).1
}

/// The user message that sends `blocks` to the session `session_id`: one text block's text as
/// it is, as the source sends a prompt, and any other blocks as a list.
pub(super) fn user_message(session_id: &str, blocks: Vec<Value>) -> Value {
    let content = match blocks.as_slice() {
        [block] if block["type"] == "text" && block["text"].is_string() => block["text"].clone(),
        _ => Value::Array(blocks),
    };
    json!({"type": "user", "message": {"role": "user", "content": content},
           "parent_tool_use_id": null, "session_id": session_id})
}

/// A successful control response to Claude's request `request_id`.
fn success(request_id: &str, response: Value) -> Value {
    json!({"type": "control_response",
           "response": {"subtype": "success", "request_id": request_id, "response": response}})
}

/// Reads a session's lines into events, as `run_once` reads them, and keeps what the running
/// turn needs to know to end.
#[derive(Default)]
pub(crate) struct Reader {
    stream: ClaudeStream,
    /// The control requests Claude made this turn, by id: reusing one is a protocol error.
    asked: HashSet<String>,
    /// The turn's sub-agents (tasks), by task id, and whether each has said it finished.
    tasks: BTreeMap<String, bool>,
    /// The turn's result, once it came while sub-agents still run: its end, error, and usage.
    held: Option<(EndReason, Option<String>, Option<Event>)>,
    /// Each message streamed this turn, in order, with the text its deltas made so far.
    streamed: Vec<(String, String)>,
    /// The text each message's last [`Event::Message`] said.
    shown: HashMap<String, String>,
}

impl Reader {
    /// Notes what `events` stream and show of the turn's messages.
    fn note(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::MessageDelta { message_id, text } => {
                    match self.streamed.iter_mut().find(|(id, _)| id == message_id) {
                        Some((_, streamed)) => streamed.push_str(text),
                        None => self.streamed.push((message_id.clone(), text.clone())),
                    }
                }
                Event::Message { message_id, text } => {
                    self.shown.insert(message_id.clone(), text.clone());
                }
                _ => {}
            }
        }
    }

    /// Notes a sub-agent's start or finish (`task_started`, `task_notification`).
    fn task(&mut self, line: &Value) {
        let Some(id) = line["task_id"].as_str() else {
            return;
        };
        match line["subtype"].as_str() {
            Some("task_started") => {
                self.tasks.entry(id.to_string()).or_insert(false);
            }
            Some("task_notification")
                if matches!(
                    line["status"].as_str(),
                    Some("completed" | "failed" | "stopped")
                ) =>
            {
                self.tasks.insert(id.to_string(), true);
            }
            _ => {}
        }
    }

    /// Whether a sub-agent the turn started still runs.
    fn waiting(&self) -> bool {
        self.tasks.values().any(|finished| !finished)
    }

    /// The events the turn's end closes, as an ACP session's end closes its message: each
    /// message streamed further than its last [`Event::Message`] (one an interrupt cut off) gets
    /// its final one. Forgets the turn.
    pub(super) fn finish(&mut self) -> Vec<Event> {
        let events = std::mem::take(&mut self.streamed)
            .into_iter()
            .filter(|(id, text)| {
                !text.is_empty()
                    && self
                        .shown
                        .get(id)
                        .is_none_or(|shown| shown.len() < text.len())
            })
            .map(|(message_id, text)| Event::Message { message_id, text })
            .collect();
        self.shown.clear();
        self.asked.clear();
        self.tasks.clear();
        self.held = None;
        events
    }
}

/// The running turn's held result's usage, taking it, when the turn waits only for its
/// sub-agents; `None` when it doesn't.
pub(super) fn take_held(state: &mut State) -> Option<Option<Event>> {
    state.turn.as_ref()?;
    reader(state).held.take().map(|(_, _, usage)| usage)
}

/// A permission prompt waiting for the user's answer: Claude's request id, the call's input, and
/// the question texts when it asks questions (`AskUserQuestion`).
#[derive(Debug)]
pub(crate) struct Pending {
    request_id: String,
    input: Value,
    questions: Option<Vec<String>>,
}

impl Pending {
    /// The control response that answers the prompt with `answer`, or why `answer` doesn't fit.
    pub(super) fn reply(&self, answer: &Answer) -> Result<Value, String> {
        match (&self.questions, answer) {
            (_, Answer::Cancel) => Ok(self.denied()),
            (None, Answer::Option(id)) if id == ALLOW => Ok(self.allowed(self.input.clone())),
            (None, Answer::Option(id)) if id == DENY => Ok(self.denied()),
            (None, Answer::Option(id)) => Err(format!(
                "{id} isn't one of the request's options: {ALLOW}, {DENY}"
            )),
            (None, Answer::Text(_)) => {
                Err("an approval is answered with one of its options".into())
            }
            (None, Answer::Answers(_)) => {
                Err("an approval is answered with one of its options".into())
            }
            (Some(_), Answer::Option(_)) => {
                Err("a question is answered with text, one per question".into())
            }
            // As the source takes them: every question's, one non-empty answer each.
            (Some(questions), Answer::Answers(given)) => {
                if given.len() != questions.len()
                    || questions.iter().any(|q| !given.contains_key(q))
                {
                    return Err(format!(
                        "the request asks {} questions, by their texts; the answers name others",
                        questions.len()
                    ));
                }
                let mut answers = Map::new();
                for question in questions {
                    match given[question].as_slice() {
                        [text] if !text.trim().is_empty() => {
                            answers.insert(question.clone(), Value::String(text.clone()));
                        }
                        _ => {
                            return Err(format!(
                                "claude takes one non-empty answer to each question; {question:?} \
                                 has another"
                            ));
                        }
                    }
                }
                let mut input = self.input.clone();
                input["answers"] = Value::Object(answers);
                Ok(self.allowed(input))
            }
            (Some(questions), Answer::Text(texts)) => {
                if texts.is_empty() || texts.len() > questions.len() {
                    return Err(format!(
                        "the request asks {} questions, and the answer answers {}",
                        questions.len(),
                        texts.len()
                    ));
                }
                if texts.iter().any(|text| text.trim().is_empty()) {
                    return Err("an answer can't be empty".into());
                }
                // Fewer answers answer the first questions.
                let answers: Map<String, Value> = questions
                    .iter()
                    .zip(texts)
                    .map(|(question, text)| (question.clone(), Value::String(text.clone())))
                    .collect();
                let mut input = self.input.clone();
                input["answers"] = Value::Object(answers);
                Ok(self.allowed(input))
            }
        }
    }

    /// The control response that denies the prompt.
    pub(super) fn denied(&self) -> Value {
        success(
            &self.request_id,
            json!({"behavior": "deny", "message": DENIED}),
        )
    }

    fn allowed(&self, input: Value) -> Value {
        success(
            &self.request_id,
            json!({"behavior": "allow", "updatedInput": input}),
        )
    }
}

/// The `can_use_tool` request `request_id` as the user sees it, AskUserQuestion's questions or
/// an approval of the call, with what waits for the answer; or, when nobody can answer it, the
/// denial that answers it now.
fn asked(request_id: &str, request: &Value) -> Result<(Event, Pending), Value> {
    let tool = request["tool_name"].as_str().unwrap_or_default();
    let input = match &request["input"] {
        Value::Object(input) => Value::Object(input.clone()),
        _ => Value::Object(Map::new()),
    };
    if tool == "AskUserQuestion" {
        let Some(questions) = questions(&input) else {
            return Err(success(
                request_id,
                json!({"behavior": "deny", "message": UNREADABLE}),
            ));
        };
        let texts: Vec<String> = questions.iter().map(|q| q.question.clone()).collect();
        let distinct = texts.iter().collect::<BTreeSet<_>>().len() == texts.len();
        if !distinct || questions.iter().any(|q| q.multiple) {
            return Err(success(
                request_id,
                json!({"behavior": "deny", "message": UNANSWERABLE}),
            ));
        }
        return Ok((
            Event::QuestionAsked {
                request_id: request_id.to_string(),
                questions,
            },
            Pending {
                request_id: request_id.to_string(),
                input,
                questions: Some(texts),
            },
        ));
    }
    let title = match request["title"].as_str() {
        Some(title) => title.to_string(),
        None if tool.is_empty() => "Claude asks to use a tool".into(),
        None => tool_title(tool, &input),
    };
    let option = |id: &str, label: &str, kind| ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    };
    // The particulars the source reads from Bash's, Write's, and Edit's input.
    let text = |key: &str| input[key].as_str().filter(|t| !t.trim().is_empty());
    let details = match (tool, text("command"), text("file_path")) {
        ("Bash", Some(command), _) => json!({"kind": "commandExecution", "command": command,
                                            "cwd": input["cwd"].as_str()}),
        ("Write" | "Edit", _, Some(path)) => json!({"kind": "fileChange",
            "changes": [{"path": path, "change": {"kind": "update", "move_path": null}}],
            "grant_root": null, "reason": null}),
        _ => Value::Null,
    };
    Ok((
        Event::ApprovalRequested {
            request_id: request_id.to_string(),
            title,
            detail: serde_json::to_string_pretty(&input).ok(),
            options: vec![
                option(ALLOW, "Allow", ApprovalKind::AllowOnce),
                option(DENY, "Deny", ApprovalKind::RejectOnce),
            ],
            plan: None,
            operation: Some(tool.to_string()).filter(|tool| !tool.is_empty()),
            scope: input["file_path"].as_str().map(str::to_string),
            details,
        },
        Pending {
            request_id: request_id.to_string(),
            input,
            questions: None,
        },
    ))
}

/// AskUserQuestion's questions, read as the source reads them: 1 to 8, each with its text and
/// `multiSelect`, and its options, when it has any, a list of up to 32 with distinct labels.
/// `None` when they can't be read.
fn questions(input: &Value) -> Option<Vec<Question>> {
    let list = input["questions"]
        .as_array()
        .filter(|list| (1..=8).contains(&list.len()))?;
    list.iter()
        .map(|item| {
            let question = item["question"].as_str().filter(|q| !q.trim().is_empty())?;
            let multiple = item["multiSelect"].as_bool()?;
            let options = match item.get("options") {
                None => Vec::new(),
                Some(options) => {
                    let options = options.as_array().filter(|o| (1..=32).contains(&o.len()))?;
                    let labels: Vec<String> = options
                        .iter()
                        .map(|o| {
                            o["label"]
                                .as_str()
                                .filter(|l| !l.trim().is_empty())
                                .map(str::to_string)
                        })
                        .collect::<Option<_>>()?;
                    if labels.iter().collect::<BTreeSet<_>>().len() != labels.len() {
                        return None;
                    }
                    labels
                }
            };
            Some(Question {
                id: question.to_string(),
                question: question.to_string(),
                options: labelled(options),
                multiple,
            })
        })
        .collect()
}

fn reader(state: &mut State) -> &mut Reader {
    match &mut state.reader {
        AnyReader::Claude(reader) => reader,
        _ => unreachable!("a Claude line on another session"),
    }
}

impl Conn {
    /// One line Claude wrote.
    pub(super) fn claude_line(&self, state: &mut State, text: &str) {
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            self.claude_events(state, text);
            return;
        };
        match line["type"].as_str() {
            Some("control_response") => self.claude_response(state, line),
            Some("control_request") => self.claude_request(state, line),
            Some("control_cancel_request") => self.claude_withdrawn(state, line),
            Some("result") => self.claude_result(state, text, &line),
            _ => {
                if line["type"] == "system"
                    && line["subtype"] == "init"
                    && let Some(version) = line["claude_code_version"].as_str()
                {
                    state.agent.version = Some(version.to_string());
                }
                let task = line["type"] == "system"
                    && matches!(
                        line["subtype"].as_str(),
                        Some("task_started" | "task_notification")
                    );
                if task && state.turn.is_some() {
                    reader(state).task(&line);
                }
                self.claude_events(state, text);
                if task {
                    self.claude_done(state);
                }
            }
        }
    }

    /// The events a line of the turn's stream says, without the stream's own turn start and
    /// end, which the session says; nothing outside a turn.
    fn claude_events(&self, state: &mut State, text: &str) {
        if state.turn.is_none() {
            return;
        }
        let reader = reader(state);
        let events: Vec<Event> = reader
            .stream
            .line(text)
            .into_iter()
            .filter(|e| !matches!(e, Event::TurnStarted { .. } | Event::TurnEnded { .. }))
            .collect();
        reader.note(&events);
        state.emit_all(events);
    }

    /// The turn ends once its result came and none of its sub-agents still runs, as the source
    /// ends it: a result can come before a sub-agent running in the background finishes.
    fn claude_done(&self, state: &mut State) {
        if state.turn.is_none() || reader(state).waiting() {
            return;
        }
        if let Some((reason, error, usage)) = reader(state).held.take() {
            self.turn_over(state, reason, error, usage);
        }
    }

    /// The answer to one of the client's control requests: a call's result, or an interrupt's
    /// acknowledgement, which matters only when it failed.
    fn claude_response(&self, state: &mut State, line: Value) {
        let response = &line["response"];
        let succeeded = response["subtype"] == "success";
        match response["request_id"]
            .as_str()
            .and_then(|key| state.calls.remove(key))
        {
            Some(sender) => {
                let outcome = if succeeded {
                    Ok(response.get("response").cloned().unwrap_or(Value::Null))
                } else {
                    let error = response["error"]
                        .as_str()
                        .map_or_else(|| response.to_string(), str::to_string);
                    Err(json!({"message": error}))
                };
                let _ = sender.send(outcome);
            }
            None if !succeeded && state.turn.is_some() => state.emit(raw(line)),
            None => {}
        }
    }

    /// A control request of Claude's: a permission prompt waits for [`super::Turn::respond`],
    /// or is denied when no turn can take it; any other gets an error. A request id the turn
    /// already had is a protocol error, as in the source.
    fn claude_request(&self, state: &mut State, line: Value) {
        let Some(id) = line["request_id"].as_str().map(str::to_string) else {
            if state.turn.is_some() {
                state.emit(raw(line));
            }
            return;
        };
        if state.turn.is_some() && !reader(state).asked.insert(id.clone()) {
            self.claude_failed(
                state,
                format!("claude reused the request id {id} in one turn"),
            );
            return;
        }
        let request = &line["request"];
        if request["subtype"] != "can_use_tool" {
            self.send(json!({"type": "control_response",
                             "response": {"subtype": "error", "request_id": id,
                                          "error": "Unsupported control request"}}));
            if state.turn.is_some() {
                state.emit(raw(line));
            }
            return;
        }
        let taking = state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_none());
        match asked(&id, request) {
            Ok((_, pending)) if !taking => self.send(pending.denied()),
            Ok((event, pending)) => {
                state
                    .turn
                    .as_mut()
                    .expect("taking")
                    .pending
                    .insert(id, Waiting::Claude(pending));
                state.emit(event);
            }
            Err(reply) => {
                self.send(reply);
                if state.turn.is_some() {
                    state.emit(raw(line));
                }
            }
        }
    }

    /// Claude withdrew one of its requests (`control_cancel_request`). One still waiting for
    /// the user fails the turn, as in the source, so no approval is left that nobody can answer.
    fn claude_withdrawn(&self, state: &mut State, line: Value) {
        let Some(active) = state.turn.as_mut() else {
            return;
        };
        let id = line["request_id"].as_str().unwrap_or_default().to_string();
        if active.pending.remove(&id).is_some() {
            self.claude_failed(
                state,
                format!("claude withdrew its request {id} while it waited for an answer"),
            );
        } else {
            state.emit(raw(line));
        }
    }

    /// Claude broke its protocol: the turn fails, and Claude is stopped, as the source stops
    /// it; the next turn starts it again ([`restart`]).
    fn claude_failed(&self, state: &mut State, why: String) {
        state.closed = Some(why.clone());
        state.calls.clear();
        self.process.kill();
        self.end_turn(
            state,
            EndReason::Failed,
            Some(why.clone()),
            None,
            Err(Error::new(Kind::Protocol, why)),
        );
    }

    /// The turn's result: the turn is over, interrupted when Claude says it aborted, or when it
    /// was cancelled and didn't complete. A completed one waits for the sub-agents it started.
    fn claude_result(&self, state: &mut State, text: &str, line: &Value) {
        if state.turn.is_none() {
            return;
        }
        let mut usage = None;
        let (mut reason, mut error) = (EndReason::Completed, None);
        for event in reader(state).stream.line(text) {
            match event {
                Event::Usage { .. } => usage = Some(event),
                Event::TurnEnded {
                    reason: ended,
                    error: why,
                } => (reason, error) = (ended, why),
                other => state.emit(other),
            }
        }
        let cancelled = state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_some());
        let aborted = matches!(
            line["terminal_reason"].as_str(),
            Some("aborted_streaming" | "aborted_tools")
        ) || line["stop_reason"]
            .as_str()
            .is_some_and(|stop| stop.contains("interrupt"));
        let deferred = line["stop_reason"] == "tool_deferred"
            || line["terminal_reason"] == "tool_deferred"
            || line
                .get("deferred_tool_use")
                .is_some_and(|call| !call.is_null());
        let (reason, error) = if aborted || (cancelled && reason != EndReason::Completed) {
            (EndReason::Interrupted, None)
        } else if deferred {
            (
                EndReason::Failed,
                Some("claude deferred a tool call, which a session doesn't take up".into()),
            )
        } else {
            (reason, error)
        };
        if reason == EndReason::Completed && !cancelled && reader(state).waiting() {
            reader(state).held = Some((reason, error, usage));
            return;
        }
        self.turn_over(state, reason, error, usage);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fewer_answers_answer_the_first_questions() {
        let pending = Pending {
            request_id: "r".into(),
            input: json!({"questions": []}),
            questions: Some(vec!["Color?".into(), "Size?".into()]),
        };
        let reply = pending.reply(&Answer::Text(vec!["Blue".into()])).unwrap();
        assert_eq!(
            reply["response"]["response"]["updatedInput"]["answers"],
            json!({"Color?": "Blue"})
        );
        for refused in [Vec::new(), vec!["a".into(), "b".into(), "c".into()]] {
            assert!(pending.reply(&Answer::Text(refused)).is_err());
        }
    }
}
