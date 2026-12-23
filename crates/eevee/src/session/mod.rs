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
//! session runs the spec's model only when its `model` config option offers that name, or the
//! model of a variant's base (such as `claude-opus-5-5-medium` for `claude-opus-5-5-xhigh-fast`):
//! `session/set_config_option` then switches that same session to it, if it runs another, and
//! to the variant's thought level and speed ([`crate::models::DevinModel`]). Then it sets the mode the spec's
//! level needs:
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
//!
//! What every protocol shares is in `session/conn.rs` (the connection to the agent: its
//! process, the threads that read and watch it, its requests and the turn running on it) and
//! `session/start.rs` (how the agent starts, on this machine or on a provider).

mod acp;
mod claude;

pub use claude::ClaudeApplied;
pub(crate) mod codex;
mod codex_server;
mod pause;

pub use codex_server::{CodexServer, ModelInfo};
mod conn;
mod process;
mod remote;
mod start;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Error, Kind};
use crate::events::{AgentInfo, EndReason, Event};
use crate::models::DevinModel;
use crate::once::Transcript;
use crate::registry::Cli;
use crate::spec::check::{Usage, check_context_budget};
use crate::spec::{Agent, Effort, Level, Placement, RunSpec};
use conn::{Conn, Done, Wire};
use eevee_os::process::GRACE;
use remote::Remote;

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
        spec.check_for(Usage::Shared)?;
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
            return Err(Error::refused("the session has stopped"));
        }
        if let Some(why) = &state.closed {
            return Err(conn.closed_error(why.clone()));
        }
        if state.turn.is_some() {
            return Err(Error::refused(
                "a turn is running; interrupt or steer it, or wait for it to end",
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
            _ => Err(Error::refused(
                "model/list is Codex's: this session runs another agent",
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
                return Err(Error::refused(
                    "the session has stopped, and its outputs went with the run's folder: \
                     Session::finish reads them only while the session runs",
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
            spec.check_for(Usage::Session)?;
            return pause::open(spec);
        }
        Session::open_in(spec, None)
    }

    /// Opens `spec`'s session, its transcript going on in `resumed` when given.
    fn open_in(spec: &RunSpec, resumed: Option<&Transcript>) -> Result<Session, Error> {
        spec.check_for(Usage::Session)?;
        let preset = spec.agent.cli();
        let mut session = match preset {
            Some(Cli::Claude) => claude::open(spec, resumed)?,
            Some(Cli::Codex) => codex::open(spec, resumed)?,
            _ => {
                let (conn, transcript) = Conn::spawn(spec, None, None, resumed)?;
                // From here on, dropping the session stops the agent.
                let mut session = Session::new(Link::Agent(Arc::clone(&conn)), transcript);
                session
                    .open_acp(spec, preset, &conn)
                    .map_err(|error| error.with_transcript(&session.transcript))?;
                session
            }
        };
        session.in_product_environment = matches!(
            &spec.placement,
            Placement::Provider(placement) if placement.environment.is_some()
        );
        Ok(session)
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
                    return Err(Error::refused(format!(
                        "{name} can't load an earlier session"
                    )));
                }
                conn.lock().loading = true;
                let loaded = conn.open(
                    login,
                    "session/load",
                    json!({"sessionId": id, "cwd": workdir, "mcpServers": servers}),
                );
                conn.lock().loading = false;
                let loaded = loaded.map_err(|e| {
                    Error::failed(format!("{name} couldn't load the session {id}: {e}"))
                })?;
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
        let ended = || Error::refused("the turn has ended; start the next one with Session::turn");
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
            return Err(Error::refused(
                "the turn has ended; start the next one with Session::turn",
            ));
        };
        if active.timed_out {
            return Err(Error::refused(format!(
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
            return Err(Error::refused(format!(
                "no request {request_id} is waiting: the session is paused, its environment \
                 deleted until the next turn"
            )));
        }
        let conn = self
            .link
            .conn()
            .ok_or_else(|| Error::refused(format!("no request {request_id} is waiting")))?;
        let mut state = conn.lock();
        let active = state
            .turn
            .as_mut()
            .filter(|a| Arc::ptr_eq(&a.done, &self.done))
            .ok_or_else(|| Error::refused(format!("no request {request_id} is waiting")))?;
        let pending = active
            .pending
            .get(request_id)
            .ok_or_else(|| Error::refused(format!("no request {request_id} is waiting")))?;
        let reply = pending.reply(&answer).map_err(Error::refused)?;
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

/// Refuses what `options` asks that a turn of `wire`'s CLI, named `name`, can't take, before
/// anything starts: what depends only on the options. What depends on the session (Claude's
/// applied settings, Codex's thread) is checked as the turn starts.
fn check_options(wire: Wire, name: &str, options: &TurnOptions) -> Result<(), Error> {
    check_context_budget(
        &format!("{name}: a turn's context_budget"),
        options.context_budget,
    )?;
    match wire {
        Wire::Claude => {
            if let Some(effort) = options.effort {
                crate::cli::claude::effort_value(effort)?;
            }
        }
        Wire::Codex => {}
        Wire::Acp => {
            if options.effort.is_some() {
                return Err(Error::refused(format!(
                    "{name}: a turn takes no effort; its model's name carries it"
                )));
            }
            if options.context_budget.is_some() {
                return Err(Error::refused(format!(
                    "{name}: a turn takes no context_budget; it compacts its context on its own"
                )));
            }
        }
    }
    Ok(())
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
        return Err(Error::refused(format!(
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
        Error::refused(format!(
            "{name} refused the mode {mode} that level {} needs: {}",
            level.name(),
            e.message
        ))
    })
}

/// Switches the loaded Devin session `id`, whose `session/load` result is `loaded`, to `model`.
/// `devin acp --model` sets only a new session's model, and takes the fuzzy names Devin's
/// `/model` does (a family, an alias, part of a name, a variant such as
/// `claude-opus-5-5-xhigh-fast`), which only Devin resolves, while `session/set_config_option`
/// takes only an offered value, and Devin 3000.11.234 offers one `model` value a family (such as
/// `claude-opus-5-5-medium`), with the variant's thought level and speed as options of their
/// own (`thought_level`, `speed`). So the session switches to the offered model `model` names
/// ([`DevinModel`]): `model` itself, else the one of the same base; then to the thought
/// level `model` ends in, and to its speed (`fast`, else `standard`), each when offered and not
/// already the session's (Devin resets both to the new model's defaults on a switch). A name
/// whose model isn't offered, such as an alias, leaves the session's model, thought level, and
/// speed as they were; a switch that fails leaves the rest as they were.
fn switch_model(conn: &Conn, id: &str, model: &str, loaded: &Value) {
    let wanted = DevinModel::parse(model);
    let value = match acp::offers(loaded, "model", model) {
        true => Some(model),
        false => acp::offered(loaded, "model")
            .find(|offered| DevinModel::parse(offered).base == wanted.base),
    };
    let Some(value) = value else {
        return;
    };
    let set = |option: &str, value: &str| {
        conn.call(
            "session/set_config_option",
            json!({"sessionId": id, "configId": option, "value": value}),
        )
    };
    let mut configuration = loaded.clone();
    if acp::config_value(&configuration, "model").as_deref() != Some(value) {
        match set("model", value) {
            Ok(answered) => configuration = answered,
            Err(_) => return,
        }
    }
    let speed = if wanted.fast { "fast" } else { "standard" };
    for (option, wanted) in [("thought_level", wanted.effort), ("speed", Some(speed))] {
        if let Some(wanted) = wanted
            && acp::offers(&configuration, option, wanted)
            && acp::config_value(&configuration, option).as_deref() != Some(wanted)
            && set(option, wanted).is_err()
        {
            return;
        }
    }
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

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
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
        use crate::spec::{Additions, Login, Profile, Settings};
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
        let fixture = crate::fake::stand_ins(&root.join("stand-ins"))
            .unwrap()
            .acp_agent;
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
