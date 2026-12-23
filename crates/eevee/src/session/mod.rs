//! Sessions: an agent that stays up between turns, over ACP (the Agent Client Protocol), for
//! Devin (`devin [--config <file>] acp [--model=M]`), Cursor (`agent [--model=M] acp`), and any
//! ACP command ([`Agent::Acp`]); over Claude Code's interactive print mode (`claude --print
//! --input-format stream-json ...`) for Claude, which `session/claude.rs` describes, with its
//! command line per level; and over `codex app-server` for Codex, which `session/codex.rs`
//! describes, with its thread's policy per level. The protocols share everything below but the
//! messages on the wire and how the agent's lines become events. On Claude a `can_use_tool`
//! permission prompt is the request the user answers, `interrupt` is the cancel, a request left
//! unanswered is denied, and each turn runs a Claude process of its own, stopped once the turn
//! has ended. On Codex one app-server runs the session ([`CodexServer`] shares one between
//! sessions, each a thread on it, which [`Session::start_on`] opens), its requests (approvals and user input)
//! are the requests the user answers, `turn/interrupt` is the cancel, a request left unanswered
//! gets an error, and [`Turn::steer`] is Codex's own `turn/steer`, which adds to the running turn
//! rather than cancelling it.
//!
//! [`Session::start`] checks the spec ([`RunSpec::check`]) and, for a preset, the CLI's version
//! (`README.md`'s "CLI versions": older than the minimum is refused, newer than last tested
//! warns in the first turn; a custom ACP command isn't checked), starts the agent in its
//! workdir, in a process group of its own, with the run's minimal environment ([`crate::env`]),
//! and opens a session: `initialize`, then `session/new` (or `session/load` to resume), after
//! `authenticate` when Cursor asks for its login, waiting up to 180 s for each answer
//! (`SETUP_TIMEOUT`). Devin's `--model` sets only a new session's model, so a loaded Devin
//! session runs the spec's model only when its `model` config option offers that exact name:
//! `session/set_config_option` then switches that same session to it, if it runs another. Then
//! it sets the mode the spec's level needs:
//!
//! | Level  | Devin          | Cursor  | Custom ACP command   |
//! | ------ | -------------- | ------- | -------------------- |
//! | `ask`  | `accept-edits` | `agent` | its default mode     |
//! | `auto` | `smart`        | refused | its default mode     |
//! | `full` | `bypass`       | refused | its default mode     |
//!
//! `ask` is each CLI's default mode, which asks before what its permissions don't allow:
//! Devin's and Cursor's still run reads and edits in the workspace without asking. `auto` is
//! Devin's smart mode, where a fast model runs the calls it judges safe; Cursor has no such
//! mode. `full` (only with [`RunSpec::allow_full_locally`] on this machine) is Devin's bypass
//! mode, which approves every call its organization's policy doesn't make it ask about; on a
//! provider it opens in a workdir holding the repository's own `.devin/`, which loads, as a
//! `run_once` at `full` does ([`crate::spec::Settings::None`]), and below `full` that workdir is
//! refused. Levels
//! `none` and `read_only` have no session yet. eevee can't know a custom command's modes, so it
//! runs in its own default mode whatever the level, nor its settings, so it runs only when the
//! spec asks for none it would have to turn off ([`Agent::Acp`]). An agent that doesn't offer the mode a
//! level needs, or refuses it, is refused (`Refused`) and stopped, rather than run in another.
//!
//! [`Session::turn`] sends a prompt ([`Session::turn_with`] with [`TurnOptions`] in place of
//! the spec's effort and context budget, which an ACP agent's turn refuses); its [`Turn`] streams the turn's events (`session/acp.rs`
//! says how `session/update`s become events). Every `session/request_permission` becomes an
//! [`Event::ApprovalRequested`] and Cursor's questions an [`Event::QuestionAsked`], which wait
//! for [`Turn::respond`]. [`Turn::interrupt`] cancels the turn (`session/cancel`), and
//! [`Turn::steer`] cancels it and sends its text as the next turn once the cancel lands. A turn
//! ending by a cancel, a timeout, or the session's stop answers the requests still waiting
//! `cancelled`, never as an approval. Each turn ends with exactly one [`Event::TurnEnded`]. A
//! turn that runs past the spec's `timeout` is cancelled and ends interrupted, and
//! [`Turn::wait`] says `Timeout`; an agent that doesn't end its turn within 30 s of a cancel is
//! stopped.
//!
//! The session keeps its transcript in a folder of its own in the spec's `transcript_dir`:
//! every JSON-RPC line both ways (`stream.jsonl`), the turns' events (`events.jsonl`), and the
//! agent's stderr. [`Session::stop`], or dropping the session, stops the agent and everything it
//! started: `SIGTERM` to its process group, `SIGKILL` after a 2 s grace to that group and every
//! group below it, such as a command the agent detached with `setsid`.
//!
//! With a provider placement, a Devin, Claude, or Codex session's agent runs in an environment
//! of its own there, set up as a run's is, as a user of its own, its messages going in on its
//! stdin and its stdout and stderr coming back a line at a time through the redactor there
//! (`session/remote.rs`); stopping the session deletes the environment. Claude's turns each
//! start a `claude` in that one environment. Cursor's and custom ACP agents' sessions run only
//! on this machine for now.
//!
//! A session there that carries its session (`ProviderPlacement::session`) pauses when idle,
//! deleting its environment, and resumes at its next turn (`session/pause.rs`).
//!
//! A session without carry may instead run in the product's own environment
//! (`ProviderPlacement::environment`), as a `run_once` there does: nothing is created or
//! deleted, it never pauses, and it is set up there as a run's is (its own run folder, the login
//! written, the agent's own user readied, the start checks; services are refused, as for a run).
//! [`Session::finish`] stops the agent, stops every process of the agent's user there, runs the
//! spec's after commands as that user, and reads the placement's `outputs` back once, through
//! the redaction, into [`Finished::outputs`], as `run_once`'s come back in
//! [`crate::once::Outcome::outputs`]; then the run's folder and the outputs the session made are
//! removed and the environment is left to the product. [`Session::stop`], or dropping the
//! session, ends it the same way but runs no after commands and reads nothing back. The agent's
//! user owns the snapshot's folder from then on, as its setup gave it the folder.
//!
//! With `settings: user` the agent runs in the user's home with the user's own config. Devin's
//! [`crate::spec::DevinOptions::allow`] and `deny` rules, when given, go in a copy of the user's
//! config (`--config`), as in `run_once`, and its `sessions_dir` moves its session store. A
//! Devin session that doesn't keep its session (`keep_session: false`) deletes it once stopped;
//! one that does asks Devin to keep it before its first prompt.

mod acp;
mod claude;

pub use claude::ClaudeApplied;
mod codex;
mod codex_server;
mod pause;

pub(crate) use codex::effort_value as codex_effort;
pub(crate) use codex::{check_listed as codex_check_listed, unchecked as codex_unchecked};
pub use codex_server::{CodexServer, ModelInfo};
mod process;
mod remote;

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::env::{acp_env_from, parent_of, run_env_from};
use crate::error::{Error, Kind, tail};
use crate::events::{AgentInfo, EndReason, Event};
use crate::home::{RunHome, user_home_in};
use crate::once::devin;
use crate::once::{CommandLine, Transcript, run_folder};
use crate::registry::{Cli, which};
use crate::spec::{Agent, Effort, Level, Placement, RunSpec, Settings};
use eevee_os::process::{GRACE, POLL};
use process::{AgentProcess, LocalProcess};
use remote::{ProviderProcess, Remote};

/// How long the agent may take to answer each of eevee's requests: `initialize`,
/// `authenticate`, `session/new` or `session/load`, setting the mode or a config option, and
/// Codex's thread requests and `turn/start`. 180 s, since the agent may connect the user's MCP
/// servers or sign in first.
const SETUP_TIMEOUT: Duration = Duration::from_secs(180);
/// How long the agent may take to end its turn after `session/cancel`: 30 s
/// (`Timing::session_cancel_grace`, which a test process may shorten).
fn cancel_grace() -> Duration {
    crate::timing::get().session_cancel_grace
}

/// The user's answer to an [`Event::ApprovalRequested`] or an [`Event::QuestionAsked`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// One of an approval's options, by its `option_id`.
    Option(String),
    /// A question request's answers, in order: one per question, or fewer, which answer the
    /// first questions (the rest go unanswered); at least one. Where a question has options, an
    /// answer names one of them, by its `option_id` or its label; an `option_id` wins over
    /// another option's label that reads the same.
    Text(Vec<String>),
    /// A question request's answers by question id ([`crate::events::Question::id`]): every
    /// question's, as the source answers them. Codex takes several per question; Claude, one
    /// non-empty answer per question.
    Answers(BTreeMap<String, Vec<String>>),
    /// No answer: the request is cancelled.
    Cancel,
}

/// What one turn asks for besides its prompt, in place of the spec's for that turn only
/// ([`Session::turn_with`]). The default asks for nothing, so the turn runs as the spec says.
///
/// | CLI    | `effort`                             | `context_budget`                         |
/// | ------ | ------------------------------------ | ---------------------------------------- |
/// | Claude | the turn's Claude runs with it       | the turn's Claude runs with it           |
/// | Codex  | `turn/start`'s `effort`, if listed   | only the thread's own (the spec's)       |
/// | ACP    | refused: the model's name carries it | refused: the agent compacts on its own  |
///
/// What a CLI can't take for one turn is refused (`Refused`) before anything is sent. Claude's
/// turn also refuses an effort or a context budget its settings don't apply
/// ([`Session::claude_settings`]); Codex's, a turn naming no effort after a turn that named one
/// when the spec names none, since Codex may keep the last turn's, and an effort (the turn's,
/// else the spec's) that `model/list` doesn't list for the thread's model
/// ([`Session::codex_models`]), since Codex would take it without an error; a list that can't
/// be read fails such a turn with its own error, saying so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnOptions {
    /// The model's reasoning effort, instead of the spec's `profile.effort`.
    pub effort: Option<Effort>,
    /// The context window auto-compaction keeps the session within, in tokens (200 000,
    /// 300 000, 400 000, or 500 000), instead of the CLI options' `context_budget`.
    pub context_budget: Option<u32>,
}

/// What a session's [`Session::finish`] brought back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Finished {
    /// In the product's own environment (`crate::spec::ProviderPlacement::environment`), each of
    /// [`crate::spec::ProviderPlacement::outputs`] there once the agent stopped and the after
    /// commands ran, by its path there: its contents as the redaction printed them, the login
    /// replaced, as [`crate::once::Outcome::outputs`]. A file that isn't there is absent. Empty
    /// elsewhere: a carried session's come back at each save, into
    /// [`crate::spec::SessionCarry::outputs`].
    pub outputs: BTreeMap<PathBuf, Vec<u8>>,
    /// On a provider, the `env_path` of each socket bridge ([`crate::spec::SocketBridge`]) that
    /// broke before the session finished, in the spec's order, as
    /// [`crate::once::Outcome::bridges_failed`]: a relay that ended, or broke the bridges'
    /// protocol, ends every bridge at once, so each is listed then. Empty on this machine, when
    /// none broke, and while a carried session is paused.
    pub bridges_failed: Vec<String>,
}

/// A running agent and its session. Dropping it stops the agent ([`Session::stop`]).
pub struct Session {
    link: Link,
    id: String,
    transcript: Transcript,
    /// Whether it runs in the product's own environment on a provider
    /// (`ProviderPlacement::environment`), whose outputs come back at [`Session::finish`].
    in_product_environment: bool,
    /// How the last turn handed out ends, so the next turn can wait for a dropped one.
    last_turn: Mutex<Option<Arc<Done>>>,
    /// Set once its link was taken ([`Session::into_link`]): dropping it then stops nothing.
    detached: bool,
}

/// One turn of a session, from [`Session::turn`] until the agent ends it, through any turns
/// [`Turn::steer`] starts after it. Dropping it before then interrupts it ([`Turn::interrupt`],
/// dropping a steer not yet sent) and returns at once; the session's next [`Session::turn`]
/// waits for the dropped turn to end.
pub struct Turn {
    link: Link,
    events: mpsc::Receiver<Event>,
    done: Arc<Done>,
    /// The session's transcript, which the turn's errors name.
    transcript: Transcript,
}

/// What a session's turns run on: one process for the session (an ACP agent's, or Codex's
/// app-server), Claude's process per turn, or, for a session on a provider that carries its
/// session, whichever of those runs it now, none while it is paused (`session/pause.rs`).
#[derive(Clone)]
enum Link {
    Agent(Arc<Conn>),
    Claude(Arc<claude::Host>),
    Carried(Arc<pause::Pausable>),
}

impl Link {
    /// The process the session's turn runs on now (for Claude, the last turn's, which has
    /// stopped once that turn ended); `None` before a Claude session's first turn, and while a
    /// carried session is paused.
    fn conn(&self) -> Option<Arc<Conn>> {
        match self {
            Link::Agent(conn) => Some(Arc::clone(conn)),
            Link::Claude(host) => host.current(),
            Link::Carried(carried) => carried.current()?.conn(),
        }
    }

    /// The link the session runs on now: itself, or a carried session's, `None` while paused.
    fn current(&self) -> Option<Link> {
        match self {
            Link::Carried(carried) => carried.current(),
            _ => Some(self.clone()),
        }
    }

    /// Whether it is a carried session's, paused now.
    fn paused(&self) -> bool {
        matches!(self, Link::Carried(carried) if carried.current().is_none())
    }

    /// The environment it runs in, on a provider.
    fn remote(&self) -> Option<Arc<Remote>> {
        match self {
            Link::Agent(conn) => conn.process.remote(),
            Link::Claude(host) => host.remote(),
            Link::Carried(carried) => carried.current()?.remote(),
        }
    }

    /// Stops what it runs on.
    fn halt(&self) {
        match self {
            Link::Agent(conn) => conn.shutdown(),
            Link::Claude(host) => host.stop(),
            Link::Carried(carried) => {
                let _ = carried.stop();
            }
        }
    }
}

impl Session {
    /// Starts `spec`'s agent and opens a new session, or resumes `spec.resume` when it names
    /// one. Claude starts only for each turn (`session/claude.rs`). A Devin, Claude, or Codex
    /// session with a provider placement runs in an environment there (`session/remote.rs`);
    /// Cursor's and custom ACP agents' are refused there.
    pub fn start(spec: &RunSpec) -> Result<Session, Error> {
        Session::open(spec)
    }

    /// Opens a Codex session on the shared app-server `server`: a thread on it, new, or
    /// `spec.resume` when it names one, which no other session on it holds. Refused as
    /// [`Session::start`] refuses the spec, on a provider, and when the spec would start
    /// another app-server than `server` (`session/codex_server.rs` says what must match).
    /// Stopping or dropping the session interrupts its running turn and leaves the app-server
    /// running for the others.
    pub fn start_on(server: &Arc<CodexServer>, spec: &RunSpec) -> Result<Session, Error> {
        spec.check()?;
        if refuse(spec)? != Some(Cli::Codex) {
            return Err(refused(
                "a shared app-server runs Codex sessions; this spec runs another agent".into(),
            ));
        }
        if !matches!(spec.placement, Placement::Local) {
            return Err(refused(
                "codex: a session on a shared app-server runs only on this machine; on a \
                 provider each session runs its own"
                    .into(),
            ));
        }
        codex::open_on(server, spec)
    }

    /// Resumes the thread `session_id` on the shared app-server `server`:
    /// [`Session::start_on`] with `spec.resume` set to it.
    pub fn resume_on(
        server: &Arc<CodexServer>,
        spec: &RunSpec,
        session_id: &str,
    ) -> Result<Session, Error> {
        Session::start_on(
            server,
            &RunSpec {
                resume: Some(session_id.to_string()),
                ..spec.clone()
            },
        )
    }

    /// Starts `spec`'s agent and loads its session `session_id`: [`Session::start`] with
    /// `spec.resume` set to it, so it refuses what resuming can't keep. A Claude session finds
    /// out whether Claude has it at its first turn.
    pub fn resume(spec: &RunSpec, session_id: &str) -> Result<Session, Error> {
        Session::start(&RunSpec {
            resume: Some(session_id.to_string()),
            ..spec.clone()
        })
    }

    /// The agent's session id, which [`Session::resume`] takes. A new Claude session's id is
    /// one eevee chose (`--session-id`): Claude saves the session only once its first turn's
    /// message is sent, so until then the id names nothing [`Session::resume`] can load. (A
    /// Claude session needs `keep_session: true`, since each turn resumes the one before.)
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The session's transcript files, written as it goes.
    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// On Claude, the model and effort Claude applied at the latest turn's start, and the
    /// efforts that model supports, as its settings said (`get_settings`, asked once Claude is
    /// initialized, before the turn's message); `None` when the spec's
    /// [`crate::spec::ClaudeOptions::report_settings`] is off, before the first turn, when
    /// Claude's settings couldn't be read, while a carried session is paused, and on the other CLIs. A turn that asked for an effort Claude
    /// doesn't apply was refused before its message, and this says what Claude applies instead.
    pub fn claude_settings(&self) -> Option<ClaudeApplied> {
        match self.link.current()? {
            Link::Claude(host) => host.applied(),
            _ => None,
        }
    }

    /// On Codex, the models the session's app-server offers, hidden ones included, as
    /// [`CodexServer::models`] reads them: on this machine, on a shared app-server, or in the
    /// session's environment on a provider, where each session runs its own app-server and
    /// signs in with its own login. A paused carried session resumes first, as its next turn
    /// would, and that turn's events start with the resume's statuses. `Protocol` when a page
    /// doesn't read, `Failed` when the app-server refuses or has stopped, so a product can say
    /// that the list couldn't be had and decide what to offer; refused on another CLI. A turn's
    /// effort is checked against the same list ([`TurnOptions`]).
    pub fn codex_models(&self) -> Result<Vec<ModelInfo>, Error> {
        self.link
            .codex_models()
            .map_err(|error| error.with_transcript(&self.transcript))
    }

    /// Sends `input` as the next turn's prompt. A new session's first prompt opens with the
    /// spec's system prompt. Refused while another turn runs or after the session stopped;
    /// `Failed` once an ACP agent or Codex has exited, but in a carried session that can resume
    /// losing no turn but the one the agent exited in, which resumes in a new environment. A
    /// Claude turn starts its own Claude,
    /// resuming the session once a message was sent to it (`--resume`), as its source does;
    /// `Failed` when Claude can't start or open the session. A Codex turn returns once Codex has
    /// named it (`turn/start`'s result), as its source waits; a turn Codex refuses ends failed.
    ///
    /// When the last turn was dropped before it ended, this first waits for it to end, at most
    /// the cancel's 30 s grace (after which the agent is stopped) and a little more, without
    /// holding the session's state; a turn still running then is refused as any running turn is.
    pub fn turn(&self, input: &str) -> Result<Turn, Error> {
        self.turn_with(input, &TurnOptions::default())
    }

    /// [`Session::turn`], with `options` in place of the spec's for this turn ([`TurnOptions`]
    /// says what each CLI takes).
    pub fn turn_with(&self, input: &str, options: &TurnOptions) -> Result<Turn, Error> {
        let abandoned = self
            .last_turn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|done| done.abandoned.load(Ordering::SeqCst));
        if let Some(done) = abandoned {
            done.wait_for(cancel_grace() + 2 * GRACE);
        }
        let turn = self
            .start_turn(input, options)
            .map_err(|error| error.with_transcript(&self.transcript))?;
        *self.last_turn.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&turn.done));
        Ok(turn)
    }

    fn start_turn(&self, input: &str, options: &TurnOptions) -> Result<Turn, Error> {
        let (events, done) = match &self.link {
            Link::Carried(carried) => carried.turn(input, options)?,
            link => link.turn(input, options)?,
        };
        Ok(Turn {
            link: self.link.clone(),
            events,
            done,
            transcript: self.transcript.clone(),
        })
    }

    /// A session on `link`, its transcript `transcript`, its id not yet known.
    fn new(link: Link, transcript: Transcript) -> Session {
        Session {
            link,
            id: String::new(),
            transcript,
            last_turn: Mutex::default(),
            detached: false,
            in_product_environment: false,
        }
    }

    /// Its link and id, which go on after it: dropping it then stops nothing.
    fn into_link(mut self) -> (Link, String) {
        self.detached = true;
        (self.link.clone(), std::mem::take(&mut self.id))
    }
}

impl Link {
    /// Starts a turn of `input` with `options` on the agent or Claude session it runs: its
    /// events and how it ends.
    fn turn(
        &self,
        input: &str,
        options: &TurnOptions,
    ) -> Result<(mpsc::Receiver<Event>, Arc<Done>), Error> {
        let conn = match self {
            Link::Agent(conn) => conn,
            Link::Claude(host) => return host.turn(input, options),
            Link::Carried(carried) => return carried.turn(input, options),
        };
        if conn.wire == Wire::Codex {
            return codex::turn(conn, input, options);
        }
        check_options(Wire::Acp, &conn.name, options)?;
        let mut state = conn.lock();
        if state.stopped {
            return Err(refused("the session has stopped".into()));
        }
        if let Some(why) = &state.closed {
            return Err(conn.closed_error(why.clone()));
        }
        if state.turn.is_some() {
            return Err(refused(
                "a turn is running; interrupt or steer it, or wait for it to end".into(),
            ));
        }
        let (sender, events) = mpsc::channel();
        let done = Arc::new(Done::default());
        let mut blocks = std::mem::take(&mut state.preamble);
        blocks.push(text_block(input));
        conn.prompt(&mut state, blocks, sender, Arc::clone(&done));
        drop(state);
        Ok((events, done))
    }

    /// The models the Codex app-server it runs on offers ([`Session::codex_models`]).
    fn codex_models(&self) -> Result<Vec<ModelInfo>, Error> {
        match self {
            Link::Agent(conn) if conn.wire == Wire::Codex => codex::models(conn),
            Link::Carried(carried) => carried.codex_models(),
            _ => Err(refused(
                "model/list is Codex's: this session runs another agent".into(),
            )),
        }
    }

    /// Whether the agent it runs on has exited or was stopped, so it takes no more turns. Never
    /// for Claude's, which starts its process at each turn.
    fn exited(&self) -> bool {
        match self {
            Link::Claude(_) => false,
            link => link.conn().is_some_and(|conn| conn.lock().closed.is_some()),
        }
    }

    /// Whether a turn runs on it, or a Claude turn's process is starting.
    fn busy(&self) -> bool {
        match self {
            Link::Claude(host) => host.busy(),
            link => link.conn().is_some_and(|conn| conn.lock().turn.is_some()),
        }
    }
}

impl Session {
    /// Stops the agent and everything it started, ending a running turn interrupted. A request
    /// still waiting for the agent, such as a steer's, fails at once as `Cancelled`, as does
    /// one made after the stop, which is never sent; a steered turn still starting ends
    /// interrupted, and a Claude turn still starting (in [`Session::turn`] on another thread)
    /// sends no message. Takes `&self`, so a product that shares the session between threads
    /// can stop it while another thread waits in one of its calls; later turns are refused.
    pub fn stop(&self) -> Result<(), Error> {
        match &self.link {
            Link::Carried(carried) => carried.stop(),
            link => {
                link.halt();
                Ok(())
            }
        }
    }

    /// Stops the session as [`Session::stop`] does and says what its end brought back. In the
    /// product's own environment on a provider (`ProviderPlacement::environment`), once the
    /// agent has stopped, it stops every process of the agent's user there, runs the spec's
    /// after commands as that user, within the spec's `timeout`, and reads the placement's
    /// outputs through the redaction into [`Finished::outputs`]; then the run's folder goes and
    /// the environment stays the product's. Anywhere on a provider it lists the socket bridges
    /// that broke ([`Finished::bridges_failed`]). An after command that fails or runs past its
    /// time, or a redaction that fails, fails it, as in a `run_once`: the session has stopped
    /// all the same. In the product's environment, refused (`Refused`) once the session has
    /// stopped, whose outputs it can no longer read.
    pub fn finish(&self) -> Result<Finished, Error> {
        let remote = self.link.remote();
        let Some(remote) = remote.filter(|_| self.in_product_environment) else {
            if self.in_product_environment {
                return Err(refused(
                    "the session has stopped, and its outputs went with the run's folder: \
                     Session::finish reads them only while the session runs"
                        .into(),
                ));
            }
            let bridges_failed = (self.link.remote())
                .and_then(|remote| remote.finish().ok())
                .map(|finished| finished.bridges_failed)
                .unwrap_or_default();
            self.stop()?;
            return Ok(Finished {
                outputs: BTreeMap::new(),
                bridges_failed,
            });
        };
        // The environment stays while this holds it: the agent stops, then its outputs come back.
        self.link.halt();
        let finished = remote.finish();
        let notes = remote.notes();
        // The last holder: the run's folder goes, and what that notes goes in the record.
        drop(remote);
        if let Some(conn) = self.link.conn() {
            let mut state = conn.lock();
            for text in notes.take() {
                state.write(&Event::Status { text });
            }
        }
        finished.map_err(|error| error.with_transcript(&self.transcript))
    }

    fn halt(&self) {
        if !self.detached {
            self.link.halt();
        }
    }

    fn open(spec: &RunSpec) -> Result<Session, Error> {
        if let Placement::Provider(placement) = &spec.placement
            && placement.session.is_some()
        {
            spec.check()?;
            refuse(spec)?;
            return pause::open(spec);
        }
        let mut session = Session::open_in(spec, None)?;
        session.in_product_environment = matches!(
            &spec.placement,
            Placement::Provider(placement) if placement.environment.is_some()
        );
        Ok(session)
    }

    /// Opens `spec`'s session, its transcript going on in `resumed` when given.
    fn open_in(spec: &RunSpec, resumed: Option<&Transcript>) -> Result<Session, Error> {
        spec.check()?;
        let preset = refuse(spec)?;
        if let Placement::Provider(_) = &spec.placement
            && !matches!(preset, Some(Cli::Devin | Cli::Claude | Cli::Codex))
        {
            return Err(refused(format!(
                "{}: its sessions run only on this machine yet; on a provider, Devin's, \
                 Claude's, and Codex's do",
                preset.map_or("a custom ACP agent", Cli::binary)
            )));
        }
        if preset == Some(Cli::Claude) {
            return claude::open(spec, spec.resume.as_deref(), resumed);
        }
        if preset == Some(Cli::Codex) {
            return codex::open(spec, spec.resume.as_deref(), resumed);
        }
        let (conn, transcript) = Conn::spawn(spec, preset, None, None, resumed)?;
        // From here on, dropping the session stops the agent.
        let mut session = Session::new(Link::Agent(Arc::clone(&conn)), transcript);
        match session.open_acp(spec, preset, &conn) {
            Ok(()) => Ok(session),
            Err(error) => Err(error.with_transcript(&session.transcript)),
        }
    }

    /// Opens the session on the ACP agent `conn` has started: `initialize`, then `session/new`
    /// or `session/load`, and the level's mode.
    fn open_acp(
        &mut self,
        spec: &RunSpec,
        preset: Option<Cli>,
        conn: &Arc<Conn>,
    ) -> Result<(), Error> {
        let resume = spec.resume.as_deref();
        let workdir = conn.cwd.display().to_string();
        let name = conn.name.clone();
        let hello = json!({
            "protocolVersion": acp::PROTOCOL_VERSION,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false},
                                   "terminal": false},
            "clientInfo": {"name": "eevee", "version": env!("CARGO_PKG_VERSION")},
        });
        let initialized = conn.call("initialize", hello)?;
        let info = &initialized["agentInfo"];
        let version = info["version"].as_str().map(str::to_string);
        let agent = match preset {
            Some(Cli::Cursor) => "cursor-agent".to_string(),
            Some(cli) => cli.binary().to_string(),
            None => info["name"].as_str().unwrap_or(&name).to_string(),
        };
        let login = acp::login_method(&initialized);
        let servers = mcp_servers(spec);
        let opened = match resume {
            Some(id) => {
                if initialized["agentCapabilities"]["loadSession"] != json!(true) {
                    return Err(refused(format!("{name} can't load an earlier session")));
                }
                conn.lock().loading = true;
                let loaded = conn.open(
                    login,
                    "session/load",
                    json!({"sessionId": id, "cwd": workdir, "mcpServers": servers}),
                );
                conn.lock().loading = false;
                let loaded = loaded
                    .map_err(|e| failed(format!("{name} couldn't load the session {id}: {e}")))?;
                if preset == Some(Cli::Devin)
                    && let Agent::Devin {
                        model: Some(model), ..
                    } = &spec.agent
                {
                    switch_model(conn, id, model, &loaded);
                }
                self.id = id.to_string();
                loaded
            }
            None => {
                let mut params = json!({"cwd": workdir, "mcpServers": servers});
                if preset == Some(Cli::Devin) && spec.profile.keep_session {
                    params["_meta"] = json!({"cognition.ai/persistOnCreate": true});
                }
                let created = conn.open(login, "session/new", params)?;
                self.id = created["sessionId"]
                    .as_str()
                    .ok_or_else(|| protocol(format!("{name} created a session without an id")))?
                    .to_string();
                created
            }
        };
        if let Some(mode) = mode(preset, spec.profile.level) {
            set_mode(conn, &self.id, spec.profile.level, mode, &opened)?;
        }
        let mut state = conn.lock();
        state.session_id = self.id.clone();
        state.agent = AgentInfo {
            name: agent,
            version,
        };
        if resume.is_none()
            && let Some(system) = spec.system_prompt.as_deref().filter(|s| !s.is_empty())
        {
            state.preamble = vec![text_block(system)];
        }
        drop(state);
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.halt();
    }
}

impl Turn {
    /// The turn's events as the agent reports them, through the last turn's
    /// [`Event::TurnEnded`].
    pub fn events(&self) -> &mpsc::Receiver<Event> {
        &self.events
    }

    /// Cancels the turn and sends `text` as the next turn's prompt once the cancel lands; the
    /// next turn's events follow on this turn's channel. Text steered twice before then is
    /// sent together. Refused once the turn has ended or timed out, when nothing would send it,
    /// and while a steered Claude turn's process starts. On Codex, `text` goes into the running
    /// turn instead (`turn/steer`), which goes on: this waits for Codex to take it, and is
    /// refused while the turn is being interrupted; `Failed` when Codex doesn't take it, and
    /// `Cancelled` at once when the session stops before Codex answers.
    pub fn steer(&self, text: &str) -> Result<(), Error> {
        self.steer_turn(text)
            .map_err(|error| error.with_transcript(&self.transcript))
    }

    fn steer_turn(&self, text: &str) -> Result<(), Error> {
        let ended = || refused("the turn has ended; start the next one with Session::turn".into());
        let conn = self.link.conn().ok_or_else(ended)?;
        if conn.wire == Wire::Codex {
            return conn.codex_steer(&self.done, text);
        }
        let mut state = conn.lock();
        let Some(active) = state
            .turn
            .as_mut()
            .filter(|a| Arc::ptr_eq(&a.done, &self.done))
        else {
            return Err(refused(
                "the turn has ended; start the next one with Session::turn".into(),
            ));
        };
        if active.timed_out {
            return Err(refused(format!(
                "the turn timed out after {}s and is ending; start the next one with \
                 Session::turn once it has",
                conn.timeout.as_secs_f64()
            )));
        }
        active.steer = Some(match active.steer.take() {
            Some(held) => format!("{held}\n\n{text}"),
            None => text.to_string(),
        });
        conn.cancel(&mut state);
        Ok(())
    }

    /// Answers the waiting request `request_id` (an [`Event::ApprovalRequested`]'s or an
    /// [`Event::QuestionAsked`]'s). Refused for a request that isn't waiting, or an answer that
    /// doesn't fit it.
    pub fn respond(&self, request_id: &str, answer: Answer) -> Result<(), Error> {
        if self.link.paused() {
            return Err(refused(format!(
                "no request {request_id} is waiting: the session is paused, its environment \
                 deleted until the next turn"
            )));
        }
        let conn = self
            .link
            .conn()
            .ok_or_else(|| refused(format!("no request {request_id} is waiting")))?;
        let mut state = conn.lock();
        let active = state
            .turn
            .as_mut()
            .filter(|a| Arc::ptr_eq(&a.done, &self.done))
            .ok_or_else(|| refused(format!("no request {request_id} is waiting")))?;
        let pending = active
            .pending
            .get(request_id)
            .ok_or_else(|| refused(format!("no request {request_id} is waiting")))?;
        let reply = pending.reply(&answer).map_err(refused)?;
        active.pending.remove(request_id);
        conn.send(reply);
        Ok(())
    }

    /// Cancels the turn, which ends interrupted; nothing once it has ended. A steer not yet sent
    /// is dropped, so the steered turn never starts. A Claude turn whose process is still
    /// starting is cancelled as soon as its message is sent.
    pub fn interrupt(&self) -> Result<(), Error> {
        if self.done.is_set() {
            return Ok(());
        }
        let cancel_running = || {
            if let Some(conn) = self.link.conn() {
                let mut state = conn.lock();
                if let Some(active) = state
                    .turn
                    .as_mut()
                    .filter(|a| Arc::ptr_eq(&a.done, &self.done))
                {
                    // A steer not yet sent is dropped: the steer already cancelled the turn, so
                    // the cancel below changes nothing, and the turn then ends interrupted.
                    active.steer = None;
                    conn.cancel(&mut state);
                }
            }
        };
        match self.link.current() {
            // A steered Claude turn passes from the old process, whose reader ends the turn and
            // then marks the steered start while holding that process's lock, to a new process.
            // Checked once before the old process's turn, the start could be marked only after;
            // checked again after it, the mark is seen. A turn its start already sent is then
            // running in the latest process, where the second cancel finds it.
            Some(Link::Claude(host)) => {
                host.interrupt_starting();
                cancel_running();
                host.interrupt_starting();
                cancel_running();
            }
            Some(_) => cancel_running(),
            // Paused: no turn runs.
            None => {}
        }
        Ok(())
    }

    /// Waits for the turn, and any turn steered after it, to end, and says how the last one
    /// ended: `Timeout` when it ran past the spec's `timeout`, `Failed` when the agent exited
    /// during it.
    pub fn wait(&self) -> Result<EndReason, Error> {
        self.done
            .wait()
            .map_err(|error| error.with_transcript(&self.transcript))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.done.is_set() {
            return;
        }
        // A steer not yet sent would start a turn nobody reads.
        if let Some(conn) = self.link.conn() {
            let mut state = conn.lock();
            if let Some(active) = state
                .turn
                .as_mut()
                .filter(|a| Arc::ptr_eq(&a.done, &self.done))
            {
                active.steer = None;
            }
        }
        // The next turn waits for this one to end; the drop itself doesn't wait.
        self.done.abandoned.store(true, Ordering::SeqCst);
        let _ = self.interrupt();
    }
}

/// How a turn ended, once it has.
#[derive(Default)]
struct Done {
    result: Mutex<Option<Result<EndReason, Error>>>,
    ready: Condvar,
    /// Set when its [`Turn`] was dropped before the turn ended.
    abandoned: AtomicBool,
    /// Set when the agent had exited, or eevee had stopped it, by the time the turn ended, so a
    /// carried session knows the turn didn't end with its agent running on.
    agent_gone: AtomicBool,
}

impl Done {
    fn set(&self, result: Result<EndReason, Error>) {
        let mut held = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = Some(result);
        }
        self.ready.notify_all();
    }

    fn is_set(&self) -> bool {
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Whether the agent had exited, or eevee had stopped it, by the time the turn ended.
    fn agent_gone(&self) -> bool {
        self.agent_gone.load(Ordering::SeqCst)
    }

    fn wait(&self) -> Result<EndReason, Error> {
        let mut held = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(result) = held.as_ref() {
                return result.clone();
            }
            held = self.ready.wait(held).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits up to `limit` for the turn to end.
    fn wait_for(&self, limit: Duration) {
        let held = self.result.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .ready
            .wait_timeout_while(held, limit, |result| result.is_none());
    }
}

/// The agent's process and connection, which the session, its turns, and its threads share.
struct Conn {
    state: Mutex<State>,
    raw: Mutex<File>,
    /// The agent, released only when the session stops.
    process: Box<dyn AgentProcess>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_done: Mutex<mpsc::Receiver<()>>,
    /// The agent's name in messages.
    name: String,
    /// The folder the agent started in, where it is: on a provider, in its environment.
    cwd: PathBuf,
    /// The protocol the agent speaks.
    wire: Wire,
    timeout: Duration,
    /// What runs once the agent has stopped, such as deleting a Devin session nobody keeps.
    cleanup: Mutex<Option<Cleanup>>,
    /// The agent's home, removed (when isolated) once it has stopped.
    home: Mutex<Option<RunHome>>,
    /// Held while the agent stops, so a second stop waits for the first.
    stopping: Mutex<()>,
    me: Weak<Conn>,
    /// The Claude session whose turn this process runs, which starts a steered turn's process.
    host: OnceLock<Weak<claude::Host>>,
}

/// Deletes a Devin session nobody keeps: Devin's binary, the run's environment, and the folder
/// `devin rm` runs in.
struct Cleanup {
    binary: PathBuf,
    env: BTreeMap<String, String>,
    folder: PathBuf,
}

/// The protocol a session's agent speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    /// ACP: Devin, Cursor, and custom ACP commands.
    Acp,
    /// Claude Code's interactive print mode.
    Claude,
    /// Codex's app-server.
    Codex,
}

/// What reads the agent's lines into events, for its protocol.
enum Reader {
    Acp(acp::Updates),
    Claude(Box<claude::Reader>),
    Codex(Box<codex::Reader>),
}

impl Reader {
    /// ACP's reader; the session's protocol is ACP wherever this is called.
    fn acp(&mut self) -> &mut acp::Updates {
        match self {
            Reader::Acp(updates) => updates,
            _ => unreachable!("an ACP message on another session"),
        }
    }

    /// The events the turn's end closes.
    fn finish(&mut self) -> Vec<Event> {
        match self {
            Reader::Acp(updates) => updates.finish(),
            Reader::Claude(reader) => reader.finish(),
            Reader::Codex(reader) => reader.finish(),
        }
    }
}

/// A request of the agent's waiting for the user's answer.
#[derive(Debug)]
enum Pending {
    Acp(acp::Pending),
    Claude(claude::Pending),
    Codex(codex::Pending),
}

impl Pending {
    /// The message that answers the request with `answer`, or why `answer` doesn't fit it.
    fn reply(&self, answer: &Answer) -> Result<Value, String> {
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
    fn cancelled(&self) -> Value {
        match self {
            Pending::Acp(pending) => {
                json!({"jsonrpc": "2.0", "id": pending.rpc_id, "result": acp::cancelled()})
            }
            Pending::Claude(pending) => pending.denied(),
            Pending::Codex(pending) => pending.cancelled(),
        }
    }
}

struct State {
    next_id: i64,
    /// The client's requests waiting for their responses, by the id their responses name.
    calls: HashMap<String, mpsc::Sender<Result<Value, Value>>>,
    session_id: String,
    agent: AgentInfo,
    reader: Reader,
    /// Whether a message has gone to the session, so Claude has saved it.
    dispatched: bool,
    events: File,
    turns: u32,
    turn: Option<Active>,
    /// While `session/load` replays the session's history, which isn't a turn's.
    loading: bool,
    /// Why the agent takes no more requests: it exited, or was stopped mid-turn.
    closed: Option<String>,
    stopped: bool,
    /// Whether what the agent left running in its group, and below it, has been killed since it
    /// exited.
    swept: bool,
    /// When the agent's process was seen to have exited, which its stdout's end may not follow:
    /// a child it left running can hold the pipe open.
    exited_at: Option<Instant>,
    /// What a new session's first prompt opens with.
    preamble: Vec<Value>,
    /// The CLI's version as eevee read it before starting it, for the turns' `agent` when the
    /// CLI doesn't say its own; `None` for a custom ACP command.
    cli_version: Option<String>,
    /// The warning that the CLI is newer than eevee last tested, sent in the session's first
    /// turn.
    version_warning: Option<String>,
}

/// The turn running now.
struct Active {
    prompt_id: i64,
    sender: mpsc::Sender<Event>,
    done: Arc<Done>,
    /// The requests waiting for the user's answer, by request id.
    pending: BTreeMap<String, Pending>,
    cancelled_at: Option<Instant>,
    /// The text to send as the next turn once this one ends.
    steer: Option<String>,
    /// When the turn runs past the spec's timeout; `None` for a timeout too far off to say.
    deadline: Option<Instant>,
    timed_out: bool,
}

impl State {
    /// The CLI running the session, with the version eevee read when the CLI didn't say its
    /// own.
    fn agent_info(&self) -> AgentInfo {
        let mut agent = self.agent.clone();
        if agent.version.is_none() {
            agent.version.clone_from(&self.cli_version);
        }
        agent
    }

    /// Writes `event` to the events file.
    fn write(&mut self, event: &Event) {
        if let Ok(mut json) = serde_json::to_vec(event) {
            json.push(b'\n');
            let _ = self.events.write_all(&json);
        }
    }

    /// Sends `event` to the running turn and the events file.
    fn emit(&mut self, event: Event) {
        self.write(&event);
        if let Some(active) = &self.turn {
            let _ = active.sender.send(event);
        }
    }

    fn emit_all(&mut self, events: Vec<Event>) {
        for event in events {
            self.emit(event);
        }
    }
}

impl Conn {
    /// Starts the agent `spec` names (`preset`, else its ACP command), on this machine or on the
    /// spec's provider, and the threads that talk to it; Claude opening the session `claude`, on
    /// a provider in the session's environment `remote`.
    /// Its transcript goes in a new folder, or is appended to `resumed`, the transcript of the
    /// process it replaces.
    fn spawn(
        spec: &RunSpec,
        preset: Option<Cli>,
        claude: Option<&claude::Opening>,
        remote: Option<&Arc<Remote>>,
        resumed: Option<&Transcript>,
    ) -> Result<(Arc<Conn>, Transcript), Error> {
        let (started, transcript, files) = match &spec.placement {
            Placement::Provider(placement) => {
                let cli = preset.expect("a provider session runs a preset");
                remote_start(spec, placement, cli, claude.zip(remote), resumed)?
            }
            Placement::Local => local_start(spec, preset, claude, resumed)?,
        };
        Ok((Conn::attach(spec, preset, started, files), transcript))
    }

    /// The connection to `started`, an agent just started for `spec` (`preset`, else an ACP
    /// command), its transcript written to `files`, with the threads that read its stdout and
    /// stderr and watch it.
    fn attach(
        spec: &RunSpec,
        preset: Option<Cli>,
        started: Started,
        files: TranscriptFiles,
    ) -> Arc<Conn> {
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
            stderr: mut stderr_file,
        } = files;
        let mut stdout = process.take_stdout();
        let mut errors = process.take_stderr();
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let (stderr_tx, stderr_done) = mpsc::channel();
        let collected = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(read @ 1..) = errors.read(&mut chunk) {
                let _ = stderr_file.write_all(&chunk[..read]);
                let mut all = collected.lock().unwrap_or_else(|e| e.into_inner());
                all.extend_from_slice(&chunk[..read]);
                let excess = all.len().saturating_sub(64 * 1024);
                all.drain(..excess);
            }
            let _ = stderr_tx.send(());
        });
        let conn = Arc::new_cyclic(|me| Conn {
            state: Mutex::new(State {
                // Codex's requests count from 0, as the source's do.
                next_id: if preset == Some(Cli::Codex) { 0 } else { 1 },
                calls: HashMap::new(),
                session_id: String::new(),
                agent: AgentInfo {
                    name: name.clone(),
                    version: None,
                },
                dispatched: false,
                reader: match preset {
                    Some(Cli::Claude) => Reader::Claude(Box::default()),
                    Some(Cli::Codex) => Reader::Codex(Box::default()),
                    _ => Reader::Acp(acp::Updates::default()),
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
            stderr,
            stderr_done: Mutex::new(stderr_done),
            name,
            cwd,
            wire: match preset {
                Some(Cli::Claude) => Wire::Claude,
                Some(Cli::Codex) => Wire::Codex,
                _ => Wire::Acp,
            },
            timeout: spec.timeout,
            cleanup: Mutex::new(cleanup),
            home: Mutex::new(home),
            stopping: Mutex::new(()),
            me: me.clone(),
            host: OnceLock::new(),
        });
        let reader = Arc::clone(&conn);
        std::thread::spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                match stdout.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => reader.incoming(&line),
                }
            }
            reader.exited();
        });
        let watched = Arc::downgrade(&conn);
        std::thread::spawn(move || watch(watched));
        conn
    }
}

/// An agent just started, with what its session needs of it.
struct Started {
    process: Box<dyn AgentProcess>,
    /// The agent's name in messages.
    name: String,
    /// The folder it started in, where it is.
    cwd: PathBuf,
    cleanup: Option<Cleanup>,
    /// Its home on this machine.
    home: Option<RunHome>,
    /// Its version, as eevee read it before starting it.
    checked: Option<crate::version::Checked>,
}

/// A session's transcript files, open to write.
struct TranscriptFiles {
    raw: File,
    events: File,
    stderr: File,
}

/// The transcript in `folder`, its files created, or appended to when `resumed`.
fn transcript_files(folder: &Path, resumed: bool) -> Result<(Transcript, TranscriptFiles), Error> {
    let transcript = transcript_in(folder);
    let create = |path: &Path| {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(resumed)
            .truncate(!resumed)
            .open(path)
            .map_err(|e| failed(format!("can't write {}: {e}", path.display())))
    };
    let files = TranscriptFiles {
        raw: create(&transcript.raw)?,
        events: create(&transcript.events)?,
        stderr: create(&transcript.stderr)?,
    };
    Ok((transcript, files))
}

/// Starts `cli` on the spec's provider: Devin's `--config <file> acp [--model=M]`, its config
/// the one a run on a provider gets at a level with tools, in the environment's home
/// ([`devin::tools_home_file`]), or Codex's `app-server` ([`codex::command_line`]), each in an
/// environment of its own ([`Remote::open`]); or a Claude turn's process opening `claude`'s
/// session in the session's environment, which outlives it.
fn remote_start(
    spec: &RunSpec,
    placement: &crate::spec::ProviderPlacement,
    cli: Cli,
    claude: Option<(&claude::Opening, &Arc<Remote>)>,
    resumed: Option<&Transcript>,
) -> Result<(Started, Transcript, TranscriptFiles), Error> {
    let name = cli.binary().to_string();
    let folder = match resumed.and_then(|t| t.raw.parent()) {
        Some(folder) => folder.to_path_buf(),
        None => run_folder(spec, &name)?,
    };
    let (transcript, files) = transcript_files(&folder, resumed.is_some())?;
    let with_transcript = |error: Error| error.with_transcript(&transcript);
    let (remote, line) = match claude {
        Some((opening, remote)) => {
            let Agent::Claude { model, options } = &spec.agent else {
                unreachable!("a Claude spec");
            };
            let line = claude::command_line(spec, model.as_deref(), options, opening)
                .map_err(with_transcript)?;
            (Arc::clone(remote), line)
        }
        None => Remote::open(
            spec,
            placement,
            cli,
            |home| remote_line(spec, home),
            &folder,
        )
        .map_err(with_transcript)?,
    };
    let process =
        ProviderProcess::start(&remote, cli, &line, claude.is_some()).map_err(with_transcript)?;
    let started = Started {
        process: Box::new(process),
        name,
        cwd: remote.start_folder().to_path_buf(),
        cleanup: None,
        home: None,
        checked: None,
    };
    Ok((started, transcript, files))
}

/// The command line of a session's own agent on a provider, for its `home` there: Devin's or
/// Codex's.
fn remote_line(spec: &RunSpec, home: &Path) -> Result<CommandLine, Error> {
    let mut line = CommandLine::default();
    match &spec.agent {
        Agent::Devin { model, options } => {
            let (config, text) = devin::tools_home_file(home, spec, options)?;
            line.files.push((config.clone(), text.into_bytes()));
            if let Some((hook, text)) = devin::reject_file(&config, &options.reject) {
                line.files.push((hook, text.into_bytes()));
            }
            line.args.extend([
                "--config".into(),
                config.display().to_string(),
                "acp".into(),
            ]);
            line.args.extend(devin_acp_model(model.as_deref()));
            line.args
                .extend(options.extra_args_unchecked.iter().cloned());
            if let Some(dir) = &options.sessions_dir {
                line.env
                    .insert(devin::SESSIONS_DIR.into(), dir.display().to_string());
            }
        }
        Agent::Codex { model, options } => {
            line.args = codex::command_line(spec, model.as_deref(), options);
        }
        _ => unreachable!("refused before"),
    }
    Ok(line)
}

/// `devin acp`'s model flag, after `acp`: `devin --model=M acp` takes `--model` as the
/// interactive command's, and its ACP server then opens sessions on Devin's default model.
/// `--config`, which `devin acp` doesn't take, stays before `acp`, where its server reads it.
fn devin_acp_model(model: Option<&str>) -> Option<String> {
    model.map(|model| format!("--model={model}"))
}

/// Starts the agent on this machine, in its workdir, in a process group of its own.
fn local_start(
    spec: &RunSpec,
    preset: Option<Cli>,
    claude: Option<&claude::Opening>,
    resumed: Option<&Transcript>,
) -> Result<(Started, Transcript, TranscriptFiles), Error> {
    // Claude always runs in the user's home, its settings turned off by flags. The user's
    // home is the one the parent environment names.
    let parent = parent_of(spec);
    let user_home = user_home_in(&parent);
    let home = match (preset, spec.profile.settings) {
        (Some(Cli::Claude), _) => RunHome::user_at(&user_home),
        (Some(cli), Settings::None) => RunHome::isolated_from(&parent, cli, &spec.workdir)?,
        _ => RunHome::user_at(&user_home),
    };
    let mut env = match (&spec.agent, preset) {
        (Agent::Acp { env, .. }, _) => acp_env_from(&home, env, &spec.additions, &parent),
        (_, Some(cli)) => run_env_from(&home, cli, &spec.additions, &parent),
        _ => unreachable!("refused before"),
    };
    let path = env.get("PATH").cloned().unwrap_or_default();
    let (binary, name) = match (&spec.agent, preset) {
        (Agent::Acp { command, .. }, _) => {
            let program = &command[0];
            let binary = if program.contains('/') {
                PathBuf::from(program)
            } else {
                which(program, path.as_ref()).ok_or_else(|| {
                    Error::new(Kind::CliMissing, format!("`{program}` isn't on PATH"))
                })?
            };
            let name = Path::new(program)
                .file_name()
                .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned());
            (binary, name)
        }
        (_, Some(cli)) => (cli.check(path.as_ref())?, cli.binary().to_string()),
        _ => unreachable!("refused before"),
    };
    // A custom ACP command's version isn't checked: eevee doesn't know its versions.
    // Starting a session isn't a turn, which `timeout` bounds: its version check has its own.
    let checked = match preset {
        Some(cli) => Some(crate::version::check_run(
            cli,
            &binary,
            &env,
            crate::version::TIMEOUT,
            &AtomicBool::new(false),
        )?),
        None => None,
    };
    let folder = match resumed.and_then(|t| t.raw.parent()) {
        Some(folder) => folder.to_path_buf(),
        None => run_folder(spec, if preset.is_some() { &name } else { "acp" })?,
    };
    let mut args: Vec<String> = Vec::new();
    let mut cleanup = None;
    match &spec.agent {
        Agent::Devin { model, options } => {
            // The run's rules go in a copy of the user's config, which Devin may rewrite.
            if !options.allow.is_empty() || !options.deny.is_empty() || !options.reject.is_empty() {
                let user_home = PathBuf::from(env.get("HOME").cloned().unwrap_or_default());
                let file = folder.join(devin::CONFIG_FILE);
                let config =
                    devin::user_config(&user_home.join(devin::USER_CONFIG), &file, spec, options)?;
                let mut text = serde_json::to_string_pretty(&config)
                    .map_err(|e| failed(format!("can't write Devin's config: {e}")))?;
                text.push('\n');
                let hook = devin::reject_file(&file, &options.reject);
                for (path, text) in [(file.clone(), text)].into_iter().chain(hook) {
                    std::fs::write(&path, text)
                        .map_err(|e| failed(format!("can't write {}: {e}", path.display())))?;
                }
                args.extend(["--config".into(), file.display().to_string()]);
            }
            args.push("acp".into());
            args.extend(devin_acp_model(model.as_deref()));
            args.extend(options.extra_args_unchecked.iter().cloned());
            if let Some(dir) = &options.sessions_dir {
                env.insert(devin::SESSIONS_DIR.into(), dir.display().to_string());
            }
            if !spec.profile.keep_session {
                cleanup = Some(Cleanup {
                    binary: binary.clone(),
                    env: env.clone(),
                    folder: folder.clone(),
                });
            }
        }
        Agent::Cursor { model, options } => {
            if let Some(model) = model {
                args.push(format!("--model={model}"));
            }
            args.push("acp".into());
            args.extend(options.extra_args_unchecked.iter().cloned());
        }
        Agent::Acp { command, .. } => args.extend(command[1..].iter().cloned()),
        Agent::Claude { model, options } => {
            let opening = claude.expect("Claude opens a session");
            let line = claude::command_line(spec, model.as_deref(), options, opening)?;
            args = line.args;
            env.extend(line.env);
        }
        Agent::Codex { model, options } => {
            args = codex::command_line(spec, model.as_deref(), options);
        }
    }
    let (transcript, files) = transcript_files(&folder, resumed.is_some())?;
    let process = LocalProcess::spawn(&binary, &args, &env, &spec.workdir).map_err(|e| {
        failed(format!(
            "can't start {name} in {}: {e}",
            spec.workdir.display()
        ))
        .with_transcript(&transcript)
    })?;
    let started = Started {
        process: Box::new(process),
        name,
        cwd: spec.workdir.clone(),
        cleanup,
        home: Some(home),
        checked,
    };
    Ok((started, transcript, files))
}

impl Conn {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why the agent takes no more requests, `why`: the provider's own error when the provider
    /// ended the agent's command.
    fn closed_error(&self, why: String) -> Error {
        self.process.lost().unwrap_or_else(|| failed(why))
    }

    /// Writes `message` to the agent and the raw transcript.
    fn send(&self, message: Value) {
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
    fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.request(method, |id| {
            (
                acp::request_key(&json!(id)),
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            )
        })
    }

    /// Sends the request `message` makes from the next id, as `(the id its response names, the
    /// message)`, and waits at most [`SETUP_TIMEOUT`] for its result; `what` names it in errors.
    fn request(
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
        match receiver.recv_timeout(SETUP_TIMEOUT) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(failed(format!(
                "{what} failed: {}",
                acp::error_text(&error)
            ))),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.lock().calls.remove(&key);
                Err(Error::new(
                    Kind::Timeout,
                    format!(
                        "{} didn't answer {what} within {} s",
                        self.name,
                        SETUP_TIMEOUT.as_secs()
                    ),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let state = self.lock();
                if state.stopped {
                    return Err(Error::new(
                        Kind::Cancelled,
                        format!("the session stopped before {} answered {what}", self.name),
                    ));
                }
                let why = state.closed.clone();
                Err(self.closed_error(
                    why.unwrap_or_else(|| format!("{} stopped before answering {what}", self.name)),
                ))
            }
        }
    }

    /// Opens a session with `session/new` or `session/load`. When that fails because the agent
    /// wants a login and it offers `login` (Cursor's), signs in with `authenticate` and asks once
    /// more; an agent already signed in never gets `authenticate`.
    fn open(&self, login: Option<&str>, method: &str, params: Value) -> Result<Value, Error> {
        match (self.call(method, params.clone()), login) {
            (Err(error), Some(login)) if acp::needs_login(&error.message) => {
                self.call("authenticate", json!({"methodId": login}))
                    .map_err(|e| {
                        failed(format!(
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
    fn prompt(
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
    fn cancel(&self, state: &mut State) {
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
    fn incoming(&self, bytes: &[u8]) {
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
    fn turn_over(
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
                match self.host.get() {
                    // Claude's steered message starts the next turn's process, as its source
                    // starts one per turn, once this one has stopped.
                    Some(host) => claude::Host::steer(host, text, sender, done),
                    None => self.prompt(state, vec![text_block(&text)], sender, done),
                }
            }
            _ => self.end_turn(state, reason, error, usage, Ok(reason)),
        }
    }

    /// Ends the running turn with `reason` and `error`, and its wait with `result`.
    fn end_turn(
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
    fn exited(&self) {
        // Its last stderr, briefly.
        let _ = self
            .stderr_done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(GRACE);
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
        let stderr = tail(&self.stderr.lock().unwrap_or_else(|e| e.into_inner()));
        let why = format!("{} exited: {stderr}", self.name);
        state.closed.get_or_insert(why.clone());
        state.calls.clear();
        let error = format!("{} exited during the turn: {stderr}", self.name);
        self.end_turn(
            state,
            EndReason::Failed,
            Some(error.clone()),
            None,
            Err(failed(error)),
        );
    }

    /// One look at the agent: kills what it left running once it has exited, cancels a turn
    /// past its deadline, and stops an agent that doesn't end its turn within
    /// [`cancel_grace`] of a cancel. False once the session has stopped.
    fn watch(&self) -> bool {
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
    fn shutdown(&self) {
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

/// Looks at the agent every [`POLL`] until the session stops or is gone.
fn watch(conn: Weak<Conn>) {
    loop {
        std::thread::sleep(POLL);
        match conn.upgrade() {
            Some(conn) if conn.watch() => {}
            _ => return,
        }
    }
}

/// Refuses what `options` asks that a turn of `wire`'s CLI, named `name`, can't take, before
/// anything starts: what depends only on the options. What depends on the session (Claude's
/// applied settings, Codex's thread) is checked as the turn starts.
fn check_options(wire: Wire, name: &str, options: &TurnOptions) -> Result<(), Error> {
    if let Some(tokens) = options.context_budget
        && !crate::spec::CONTEXT_BUDGETS.contains(&tokens)
    {
        return Err(refused(format!(
            "{name}: a turn's context_budget must be 200000, 300000, 400000, or 500000 tokens, \
             not {tokens}"
        )));
    }
    match wire {
        Wire::Claude => {
            if let Some(effort) = options.effort {
                crate::once::claude::effort_value(effort)?;
            }
        }
        Wire::Codex => {}
        Wire::Acp => {
            if options.effort.is_some() {
                return Err(refused(format!(
                    "{name}: a turn takes no effort; its model's name carries it"
                )));
            }
            if options.context_budget.is_some() {
                return Err(refused(format!(
                    "{name}: a turn takes no context_budget; it compacts its context on its own"
                )));
            }
        }
    }
    Ok(())
}

/// The protocol `spec`'s agent speaks, and its name in messages.
fn wire_of(spec: &RunSpec) -> (Wire, &'static str) {
    match &spec.agent {
        Agent::Claude { .. } => (Wire::Claude, Cli::Claude.binary()),
        Agent::Codex { .. } => (Wire::Codex, Cli::Codex.binary()),
        Agent::Devin { .. } => (Wire::Acp, Cli::Devin.binary()),
        Agent::Cursor { .. } => (Wire::Acp, Cli::Cursor.binary()),
        _ => (Wire::Acp, "the ACP agent"),
    }
}

/// Refuses what a session can't run, before anything starts; the preset CLI it runs, `None` for
/// a custom ACP command.
fn refuse(spec: &RunSpec) -> Result<Option<Cli>, Error> {
    let preset = match &spec.agent {
        Agent::Devin { options, .. } => {
            if options.answer_file.is_some() {
                return Err(refused(
                    "devin: a session has no answer file; its turns' messages are its answers"
                        .into(),
                ));
            }
            Some(Cli::Devin)
        }
        Agent::Cursor { .. } => Some(Cli::Cursor),
        Agent::Acp { command, .. } => {
            if command
                .first()
                .is_none_or(|program| program.trim().is_empty())
            {
                return Err(refused("an ACP agent's command must name a program".into()));
            }
            None
        }
        // Each turn runs its own Claude, which resumes the session the last turn saved.
        Agent::Claude { .. } if !spec.profile.keep_session => {
            return Err(refused(
                "claude: a session needs keep_session: true: each turn runs a Claude of its own, \
                 which resumes the session the turn before saved"
                    .into(),
            ));
        }
        Agent::Claude { .. } => Some(Cli::Claude),
        Agent::Codex { .. } => {
            codex::refuse(spec)?;
            Some(Cli::Codex)
        }
    };
    if matches!(spec.profile.level, Level::None | Level::ReadOnly) {
        return Err(refused(format!(
            "a session runs levels ask, auto, and full; {} has no session yet",
            spec.profile.level.name()
        )));
    }
    if spec.answer_schema.is_some() {
        return Err(refused(
            "a session takes no answer_schema: its turns' messages are its answers".into(),
        ));
    }
    if !spec.additions.files.is_empty() {
        return Err(refused(
            "a session doesn't write additions.files yet".into(),
        ));
    }
    Ok(preset)
}

/// The mode a preset runs `level` in; `None` for a custom command, which runs in its default
/// mode. Levels a preset has no mode for were refused by [`RunSpec::check`].
fn mode(preset: Option<Cli>, level: Level) -> Option<&'static str> {
    match (preset?, level) {
        (Cli::Devin, Level::Ask) => Some("accept-edits"),
        (Cli::Devin, Level::Auto) => Some("smart"),
        (Cli::Devin, Level::Full) => Some("bypass"),
        (Cli::Cursor, Level::Ask) => Some("agent"),
        _ => None,
    }
}

/// Puts the session `id` in `mode`, which `level` needs: refused when the agent's session
/// (`opened`, its `session/new` or `session/load` result) offers other modes but not it, or the
/// agent refuses it.
fn set_mode(conn: &Conn, id: &str, level: Level, mode: &str, opened: &Value) -> Result<(), Error> {
    let name = &conn.name;
    let modes = acp::modes(opened);
    if !modes.offered.is_empty() && !modes.offered.iter().any(|m| m == mode) {
        return Err(refused(format!(
            "{name} doesn't offer the mode {mode} that level {} needs; it offers {}",
            level.name(),
            modes.offered.join(", ")
        )));
    }
    if modes.current.as_deref() == Some(mode) {
        return Ok(());
    }
    // Without a list of modes, only a mode config option, the option sets it; with neither,
    // the agent says whether it has the mode by setting it.
    let set = if modes.listed || modes.offered.is_empty() {
        conn.call("session/set_mode", json!({"sessionId": id, "modeId": mode}))
    } else {
        conn.call(
            "session/set_config_option",
            json!({"sessionId": id, "configId": "mode", "value": mode}),
        )
    };
    set.map(|_| ()).map_err(|e| {
        refused(format!(
            "{name} refused the mode {mode} that level {} needs: {}",
            level.name(),
            e.message
        ))
    })
}

/// Switches the loaded Devin session `id`, whose `session/load` result is `loaded`, to `model`
/// when the session offers it as a value of its `model` config option and runs another model.
/// `devin acp --model` sets only a new session's model, and takes the fuzzy names Devin's
/// `/model` does (a family, an alias, part of a name), which only Devin resolves, while
/// `session/set_config_option` takes only an offered value: a loaded session keeps its own
/// model under any other name, as it does in Devin. Devin resets the thought level and speed to
/// the new model's defaults. A switch that fails leaves the model as it was.
fn switch_model(conn: &Conn, id: &str, model: &str, loaded: &Value) {
    if !acp::offers(loaded, "model", model)
        || acp::config_value(loaded, "model").as_deref() == Some(model)
    {
        return;
    }
    let _ = conn.call(
        "session/set_config_option",
        json!({"sessionId": id, "configId": "model", "value": model}),
    );
}

/// The spec's MCP servers as `session/new` and `session/load` take them.
fn mcp_servers(spec: &RunSpec) -> Value {
    spec.additions
        .mcp_servers
        .iter()
        .map(|server| {
            let env: Vec<Value> = server
                .env
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            json!({
                "name": server.name,
                "command": server.command.first().cloned().unwrap_or_default(),
                "args": server.command.iter().skip(1).collect::<Vec<_>>(),
                "env": env,
            })
        })
        .collect()
}

/// A session's transcript files in `folder`.
fn transcript_in(folder: &Path) -> Transcript {
    Transcript {
        raw: folder.join("stream.jsonl"),
        events: folder.join("events.jsonl"),
        stderr: folder.join("stderr.log"),
        export: None,
    }
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

fn failed(message: String) -> Error {
    Error::new(Kind::Failed, message)
}

fn protocol(message: String) -> Error {
    Error::new(Kind::Protocol, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_made_after_the_session_stopped_fails_at_once() {
        // A steer, or a steered Claude turn's start, checks its turn and then makes its
        // request; a stop can come in between. That request is never sent, so it fails at
        // once, as a cancel, rather than wait SETUP_TIMEOUT for an answer.
        use crate::spec::{Additions, Login, Profile};
        let root = std::env::temp_dir().join(format!(
            "eevee-session-stopped-request-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let workdir = root.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let python = std::env::split_paths(&path)
            .map(|folder| folder.join("python3"))
            .find(|candidate| candidate.is_file())
            .expect("python3 on PATH");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp-agent");
        let spec = RunSpec {
            agent: Agent::Acp {
                command: vec![python.display().to_string(), fixture.display().to_string()],
                env: BTreeMap::new(),
            },
            profile: Profile {
                level: Level::Auto,
                settings: Settings::User,
                folders: Vec::new(),
                network: true,
                web: true,
                effort: None,
                keep_session: true,
            },
            workdir,
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions {
                env: BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]),
                ..Additions::default()
            },
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(60),
            transcript_dir: root.join("transcripts"),
            allow_full_locally: false,
            parent_env: None,
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        };
        let session = Session::start(&spec).unwrap();
        let conn = session.link.conn().unwrap();
        conn.shutdown();
        let (send, answered) = mpsc::channel();
        std::thread::spawn({
            let conn = Arc::clone(&conn);
            move || {
                let _ = send.send(conn.call("eevee/after_stop", json!({})));
            }
        });
        let error = answered
            .recv_timeout(Duration::from_secs(5))
            .expect("the request fails at once")
            .unwrap_err();
        assert_eq!(error.kind, Kind::Cancelled, "{error}");
        let raw = std::fs::read_to_string(&session.transcript().raw).unwrap();
        assert!(
            !raw.contains("eevee/after_stop"),
            "it was never sent: {raw}"
        );
        drop(session);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_waits_up_to_180_seconds_for_each_answer() {
        // An agent may connect the user's MCP servers or sign in before it answers.
        assert_eq!(SETUP_TIMEOUT, Duration::from_secs(180));
    }
}
