//! A session on a provider that carries its session (`ProviderPlacement::session`): it pauses
//! when idle and resumes at its next turn ([`Pausable`]).
//!
//! Between turns, once the session has sat `ProviderPlacement::idle` (15 minutes by default),
//! or once less than a turn's timeout and [`lifetime_margin`] (5 minutes) of its environment's
//! lifetime is left, eevee pauses
//! it: it writes `paused: the environment is deleted until the next message` to the session's
//! events, stops the agent, saves the session to the carry's archive
//! (`SessionEnvironment::save_session`, which first runs the spec's after commands and reads its
//! outputs back), and deletes the environment. The next
//! [`super::Session::turn`] resumes it before the turn starts: a new environment with the
//! archive restored, the agent opening the session again (`session/load`, `thread/resume`, or
//! Claude's `--resume`), its transcript going on in the same files. That turn's events start
//! with `resuming: starting the environment` and `resumed from the checkpoint after turn <n>`;
//! `turn` returns once the agent is back, which takes as long as a session's start. A Codex
//! session's [`super::Session::codex_models`] resumes it the same way, its statuses kept for the
//! next turn's events to start with.
//!
//! After each turn eevee saves the session to the archive while the agent runs (a checkpoint),
//! so an environment lost mid-turn (the provider's error ends the turn), or between turns, or an
//! agent that exited, costs only that turn: the next turn resumes from the checkpoint, in a new
//! environment, saying which turn it holds. After an agent exits, the next turn resumes when the
//! archive holds every turn that ended in that environment with the agent running on; otherwise
//! the first such turn saves the session, and when that fails the environment, which alone holds
//! those turns, stays and each turn fails at once, saying to stop the session, whose save can
//! still keep them. Until a save reaches the carry's archive, a resume
//! restores the archive the session started from. A session lost before its first checkpoint,
//! with no archive it started from, can't resume, and says so. An idle pause saves first, while the agent runs, unless the checkpoint after the last
//! turn holds the session already, and stays unpaused when that fails
//! or there is nothing to resume yet (no turn, no archive), so it never deletes the only copy;
//! a pause near the environment's end goes ahead regardless.
//!
//! One lock (`gate`) orders a turn's start, a pause, a resume, a checkpoint, and the stop, so
//! two turns started at once resume the session once, the second refused as any turn is while
//! another runs, and nothing writes to an environment a pause deleted. A paused session has no
//! turn to answer or interrupt: [`super::Turn::respond`] says it is paused. `stop` saves the
//! session one last time and deletes the environment; while paused there is none to delete.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};
use std::time::{Duration, Instant};

use super::conn::{Done, Wire};
use super::remote::Remote;
use super::{Link, Session, TurnOptions};
use crate::error::{Error, Kind};
use crate::events::Event;
use crate::once::Transcript;
use crate::spec::{Agent, DEFAULT_IDLE, Placement, RunSpec, SessionCarry};

/// How much of its environment's lifetime a session keeps in hand beyond a turn's timeout: less
/// left, and it pauses between turns, so a turn it starts can finish. 5 minutes
/// (`Timing::lifetime_margin`, which a test process may change).
fn lifetime_margin() -> Duration {
    crate::timing::get().lifetime_margin
}
/// How often the session looks whether to checkpoint or pause.
const LOOK: Duration = Duration::from_millis(200);

pub(crate) const PAUSED: &str = "paused: the environment is deleted until the next message";
pub(crate) const RESUMING: &str = "resuming: starting the environment";

/// A carried session: what it runs on now, and what pausing and resuming it need.
pub(crate) struct Pausable {
    spec: RunSpec,
    /// The spec's session carry.
    carry: SessionCarry,
    id: String,
    transcript: Transcript,
    idle: Duration,
    /// Held while a turn starts, and while the session pauses, resumes, saves, or stops.
    gate: Mutex<()>,
    state: Mutex<Carried>,
    stopped: AtomicBool,
    /// Whether a turn has named an effort of its own, which Codex may keep in the thread past a
    /// pause, where its app-server's own note of it ends.
    sent_effort: AtomicBool,
}

struct Carried {
    /// What the session runs on; `None` while paused, and once stopped.
    link: Option<Link>,
    /// Its environment, held so a pause can save the session once the agent has stopped.
    remote: Option<Arc<Remote>>,
    /// How the last turn ends.
    last: Option<Arc<Done>>,
    /// The turns started.
    turns: u32,
    /// The turn after which the archive holds the session: `Some(0)` for the archive the
    /// session started from; `None` before any.
    saved: Option<u32>,
    /// The archive that holds it: the one the session started from (`SessionCarry::restore`)
    /// until a save reaches `SessionCarry::save`.
    archive: Option<PathBuf>,
    /// The newest turn that ended in this environment with its agent still running, whatever it
    /// ended with, which a resume would lose unless the archive holds it; `None` before any, as in
    /// an environment just resumed.
    done: Option<u32>,
    /// Whether a send tried to save the session since its agent exited, so a save that fails or
    /// hangs holds up only the first send.
    exit_saved: bool,
    /// The last turn after which a checkpoint was tried.
    tried: u32,
    /// When the session last did something: opened, resumed, or ran a turn.
    active: Instant,
    /// The statuses of a resume no turn has reported yet, such as one for
    /// [`super::Session::codex_models`], which the next turn's events start with.
    said: Vec<String>,
}

/// Opens the carried session `spec` and starts looking after it.
pub(super) fn open(spec: &RunSpec) -> Result<Session, Error> {
    let Placement::Provider(placement) = &spec.placement else {
        unreachable!("a provider placement");
    };
    let carry = placement.session.as_ref().expect("session carry");
    // Every pause saves there: a folder that isn't there would lose the session at the first.
    if !(carry.save.parent()).is_some_and(|folder| folder.as_os_str().is_empty() || folder.is_dir())
    {
        return Err(Error::refused(format!(
            "the session's archive {} can't be saved: its folder isn't there",
            carry.save.display()
        )));
    }
    let session = Session::open_in(spec, None)?;
    let transcript = session.transcript.clone();
    let (link, id) = session.into_link();
    let pausable = Arc::new(Pausable {
        spec: spec.clone(),
        carry: carry.clone(),
        id: id.clone(),
        transcript: transcript.clone(),
        idle: placement.idle.unwrap_or(DEFAULT_IDLE),
        gate: Mutex::new(()),
        state: Mutex::new(Carried {
            remote: link.remote(),
            link: Some(link),
            last: None,
            turns: 0,
            saved: carry.restore.as_ref().map(|_| 0),
            archive: carry.restore.clone(),
            done: None,
            exit_saved: false,
            tried: 0,
            active: Instant::now(),
            said: Vec::new(),
        }),
        stopped: AtomicBool::new(false),
        sent_effort: AtomicBool::new(false),
    });
    let watched = Arc::downgrade(&pausable);
    std::thread::spawn(move || watch(watched));
    let mut session = Session::new(Link::Carried(pausable), transcript);
    session.id = id;
    Ok(session)
}

/// Looks after a carried session until it is stopped or gone: after each turn, a checkpoint;
/// when idle, or near its environment's end, a pause.
fn watch(pausable: Weak<Pausable>) {
    loop {
        std::thread::sleep(LOOK);
        let Some(pausable) = pausable.upgrade() else {
            return;
        };
        if pausable.stopped.load(Ordering::SeqCst) {
            return;
        }
        pausable.look();
    }
}

impl Pausable {
    fn lock(&self) -> MutexGuard<'_, Carried> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gate(&self) -> MutexGuard<'_, ()> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes that the save after `turn` reached the carry's archive.
    fn saved(&self, turn: u32) {
        let mut state = self.lock();
        state.saved = Some(turn);
        state.archive = Some(self.carry.save.clone());
    }

    /// What the session runs on now; `None` while paused.
    pub(super) fn current(&self) -> Option<Link> {
        self.lock().link.clone()
    }

    /// One look: a checkpoint after a turn that ended, then a pause when idle or near the
    /// environment's end. Nothing while a turn starts or runs, or another look's work does.
    fn look(&self) {
        let Ok(_gate) = self.gate.try_lock() else {
            return;
        };
        let (link, remote, checkpoint) = {
            let mut state = self.lock();
            let (Some(link), Some(remote)) = (state.link.clone(), state.remote.clone()) else {
                return;
            };
            let running = state.last.as_ref().is_some_and(|done| !done.is_set());
            if running || link.busy() {
                state.active = Instant::now();
                return;
            }
            // A turn the provider ended left no environment to save from.
            let checkpoint = state.turns > state.tried && !lost(&state);
            (link, remote, checkpoint.then_some(state.turns))
        };
        if let Some(turn) = checkpoint {
            match remote.save() {
                Ok(_) => self.saved(turn),
                Err(error) => note(
                    &link,
                    format!("couldn't save the session after turn {turn}: {error}"),
                ),
            }
            // Tried once per turn.
            self.lock().tried = turn;
        }
        let idle = self.lock().active.elapsed() >= self.idle;
        // A turn started now could run its whole timeout.
        let margin = self.spec.timeout.saturating_add(lifetime_margin());
        let ending = (remote.ends())
            .is_some_and(|ends| ends.saturating_duration_since(Instant::now()) < margin);
        if !(idle || ending) {
            return;
        }
        let (turns, nothing) = {
            let state = self.lock();
            (state.turns, state.turns == 0 && state.saved.is_none())
        };
        // Idle with nothing a resume could open (no turn yet, no archive it started from): it
        // stays, until its environment nears its end.
        if nothing && !ending {
            self.lock().active = Instant::now();
            return;
        }
        // A checkpoint first, while the agent runs, unless the one after the last turn was taken:
        // an idle session whose session can't be saved stays, rather than lose it with its
        // environment, and tries again when next idle.
        let checkpointed = self.lock().saved == Some(turns);
        if !nothing && !checkpointed {
            match remote.save() {
                Ok(_) => self.saved(turns),
                Err(error) if !ending => {
                    note(
                        &link,
                        format!("couldn't save the session, so it stays unpaused: {error}"),
                    );
                    self.lock().active = Instant::now();
                    return;
                }
                Err(error) => note(&link, format!("couldn't save the session: {error}")),
            }
        }
        self.pause(&link, remote);
    }

    /// Pauses the session (holding the gate): stops the agent, saves the session, and deletes
    /// the environment. A save that fails here leaves the checkpoint taken just before.
    fn pause(&self, link: &Link, remote: Arc<Remote>) {
        note(link, PAUSED.into());
        link.halt();
        let turns = self.lock().turns;
        match remote.save() {
            Ok(_) => {
                self.saved(turns);
                self.lock().tried = turns;
            }
            Err(error) => note(
                link,
                format!(
                    "couldn't save the session as it paused: {error}; it resumes from {}",
                    self.checkpoint_text()
                ),
            ),
        }
        let mut state = self.lock();
        state.link = None;
        state.remote = None;
        drop(state);
        release(link, remote);
    }

    /// Starts a turn of `input`, resuming the session first when it is paused or its
    /// environment was lost.
    pub(super) fn turn(
        &self,
        input: &str,
        options: &TurnOptions,
    ) -> Result<(mpsc::Receiver<Event>, Arc<Done>), Error> {
        // Refused before a paused session resumes for it.
        let wire = self.spec.agent.wire();
        let name = (self.spec.agent.cli()).map_or("the ACP agent", crate::registry::Cli::binary);
        super::check_options(wire, name, options)?;
        // Codex's own refusal of a turn naming no effort after one that named one, kept across
        // the app-servers a pause ends and a resume starts.
        if wire == Wire::Codex
            && options.effort.is_none()
            && self.spec.profile.effort.is_none()
            && self.sent_effort.load(Ordering::SeqCst)
        {
            return Err(Error::refused(super::codex::KEPT_EFFORT));
        }
        // And its thread's own context budget only, before a resume for a turn it refuses.
        if let (Some(tokens), crate::spec::Agent::Codex { options: codex, .. }) =
            (options.context_budget, &self.spec.agent)
            && codex.context_budget != Some(tokens)
        {
            return Err(Error::refused(super::codex::other_budget(
                codex.context_budget,
            )));
        }
        let _gate = self.gate();
        let mut said = Vec::new();
        let started = self.on_link(&mut said, |link| link.turn(input, options));
        let (link, (events, done)) = match started {
            Ok(started) => started,
            Err(error) => {
                // A resume this turn made still goes first in the next turn's events.
                self.lock().said.extend(said);
                return Err(error);
            }
        };
        let said = [std::mem::take(&mut self.lock().said), said].concat();
        if options.effort.is_some() {
            self.sent_effort.store(true, Ordering::SeqCst);
        }
        let mut state = self.lock();
        state.note_done();
        state.turns += 1;
        state.last = Some(Arc::clone(&done));
        state.active = Instant::now();
        drop(state);
        if said.is_empty() {
            return Ok((events, done));
        }
        // The statuses come first, then the turn's own events.
        let (sender, ahead) = mpsc::channel();
        for text in said {
            let status = Event::Status { text };
            note_event(&link, &status);
            let _ = sender.send(status);
        }
        std::thread::spawn(move || {
            for event in events {
                if sender.send(event).is_err() {
                    return;
                }
            }
        });
        Ok((ahead, done))
    }

    /// The models its Codex app-server offers ([`super::Session::codex_models`]), resuming the
    /// session first when it is paused, as a turn would; the resume's statuses go first in the
    /// next turn's events.
    pub(super) fn codex_models(&self) -> Result<Vec<super::ModelInfo>, Error> {
        if self.spec.agent.wire() != Wire::Codex {
            return Err(Error::refused(
                "model/list is Codex's: this session runs another agent",
            ));
        }
        let _gate = self.gate();
        let mut said = Vec::new();
        let models = self.on_link(&mut said, Link::codex_models);
        self.lock().said.extend(said);
        models.map(|(_, models)| models)
    }

    /// Does `act` on what the session runs on, the gate held: on the agent running now, or on
    /// one it resumes first when it is paused, its environment was lost, or its agent exited
    /// once the archive holds every turn that ended in that environment; and resumes once when
    /// `act` finds the environment gone. The resume's statuses go in `said`.
    fn on_link<T>(
        &self,
        said: &mut Vec<String>,
        act: impl Fn(&Link) -> Result<T, Error>,
    ) -> Result<(Link, T), Error> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(Error::refused("the session has stopped"));
        }
        // An environment the provider ended takes no turn, nor one whose agent has exited, once
        // the archive holds every turn that ended in it with the agent still running.
        let (link, ended, exited) = {
            let state = self.lock();
            let exited = (state.link.as_ref()).is_some_and(|link| link.exited() && !link.busy());
            (state.link.clone(), lost(&state), exited)
        };
        let gone = ended || exited && self.resumable_after_exit();
        // What a send to an agent that exited, in the environment that holds the only copy of its
        // latest turns, fails with.
        let kept = |error: Error| match exited && !gone {
            true => Error::new(
                error.kind,
                format!(
                    "{}; its environment holds what no archive does, so it stays: stop the \
                     session to save it",
                    error.message
                ),
            ),
            false => error,
        };
        match link {
            Some(link) if !gone || link.busy() => match act(&link) {
                // The environment went between turns: it resumes, as after a lost turn.
                Err(error) if matches!(error.kind, Kind::Sandbox(_)) => {
                    let link = self.resume_from(Some(link), said)?;
                    let acted = act(&link)?;
                    Ok((link, acted))
                }
                acted => {
                    let acted = acted.map_err(kept)?;
                    Ok((link, acted))
                }
            },
            stale => {
                let link = self.resume_from(stale, said)?;
                let acted = act(&link)?;
                Ok((link, acted))
            }
        }
    }

    /// Whether a session whose agent exited, in an environment that is still there, can resume
    /// losing nothing but the turn the agent exited in, if it exited in one:
    /// when the archive lacks a turn that ended with the agent running, or there is no archive, the
    /// first send after the exit saves the session, and when that fails the environment stays,
    /// each send fails at once, and `stop` can still save it.
    fn resumable_after_exit(&self) -> bool {
        let holds = |state: &Carried| {
            state.archive.is_some() && state.done.is_none_or(|done| state.saved >= Some(done))
        };
        let (turns, remote, link) = {
            let mut state = self.lock();
            state.note_done();
            if holds(&state) || state.exit_saved {
                return holds(&state);
            }
            state.exit_saved = true;
            (state.turns, state.remote.clone(), state.link.clone())
        };
        if let Some(remote) = remote {
            match remote.save() {
                Ok(_) => self.saved(turns),
                Err(error) => {
                    if let Some(link) = &link {
                        note(
                            link,
                            format!("couldn't save the session after its agent exited: {error}"),
                        );
                    }
                }
            }
        }
        holds(&self.lock())
    }

    /// Resumes the session, letting go of what is left of `stale`, a lost environment's link,
    /// and adds the statuses to `said`.
    fn resume_from(&self, stale: Option<Link>, said: &mut Vec<String>) -> Result<Link, Error> {
        if let Some(stale) = stale {
            // What is left of a lost environment goes, as a pause would take it.
            stale.halt();
            let mut state = self.lock();
            state.link = None;
            let remote = state.remote.take();
            drop(state);
            if let Some(remote) = remote {
                release(&stale, remote);
            }
        }
        said.push(RESUMING.to_string());
        let link = self.resume()?;
        said.push(format!("resumed from {}", self.checkpoint_text()));
        Ok(link)
    }

    /// Opens the session again in a new environment, from the archive, its transcript going on
    /// in the same files.
    fn resume(&self) -> Result<Link, Error> {
        let Some(archive) = self.lock().archive.clone() else {
            return Err(Error::failed(
                "the session's environment was lost before its first checkpoint, so it can't \
                 resume; start a new session",
            ));
        };
        let mut spec = self.spec.clone();
        spec.resume = Some(self.id.clone());
        // A new session's chosen id has done its work: the session resumes under it now.
        if let Agent::Claude { options, .. } = &mut spec.agent {
            options.session_id = None;
        }
        if let Placement::Provider(placement) = &mut spec.placement
            && let Some(carry) = &mut placement.session
        {
            carry.restore = Some(archive);
        }
        let session = Session::open_in(&spec, Some(&self.transcript))?;
        let (link, _) = session.into_link();
        let mut state = self.lock();
        state.remote = link.remote();
        state.link = Some(link.clone());
        state.last = None;
        state.done = None;
        state.exit_saved = false;
        state.active = Instant::now();
        Ok(link)
    }

    /// Which checkpoint the archive holds, as a status says it.
    fn checkpoint_text(&self) -> String {
        let state = self.lock();
        match state.saved {
            Some(0) if state.archive == self.carry.restore => {
                "the archive the session started from".into()
            }
            Some(0) => "the checkpoint before its first turn".into(),
            None => "no checkpoint, so it can't resume".into(),
            Some(turn) => format!("the checkpoint after turn {turn}"),
        }
    }

    /// Stops the session: the agent, then a last save, then the environment's delete. The
    /// save's error, when it fails, is written to the session's events and returned, as the
    /// archive then holds only the last checkpoint.
    pub(super) fn stop(&self) -> Result<(), Error> {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let _gate = self.gate();
        let (link, remote, gone) = {
            let mut state = self.lock();
            let gone = lost(&state);
            (state.link.take(), state.remote.take(), gone)
        };
        if let Some(link) = &link {
            link.halt();
        }
        let mut saved = Ok(());
        if let Some(remote) = remote {
            if !gone && let Err(error) = remote.save() {
                let why = format!(
                    "couldn't save the session as it stopped: {error}; the archive holds {}",
                    self.checkpoint_text()
                );
                if let Some(link) = &link {
                    note(link, why.clone());
                }
                saved = Err(Error::new(error.kind, why));
            }
            if let Some(link) = &link {
                release(link, remote);
            }
        }
        saved
    }
}

/// Lets `remote` go, so its last holder deletes the environment, waiting for the delete, and
/// writes what the delete noted to the session's events through `link`.
fn release(link: &Link, remote: Arc<Remote>) {
    let notes = remote.notes();
    drop(remote);
    for text in notes.take() {
        note(link, text);
    }
}

impl Carried {
    /// Notes the last turn as done in this environment once it ended with its agent running,
    /// whatever it ended with: a timeout, an interrupt, or a stop reason such as max_tokens.
    fn note_done(&mut self) {
        if (self.last.as_ref()).is_some_and(|last| last.is_set() && !last.agent_gone()) {
            self.done = Some(self.turns);
        }
    }
}

/// Whether the last turn ended with the provider's error, which leaves no environment.
fn lost(state: &Carried) -> bool {
    let Some(done) = &state.last else {
        return false;
    };
    let result = done.result.lock().unwrap_or_else(|e| e.into_inner());
    matches!(&*result, Some(Err(error)) if matches!(error.kind, Kind::Sandbox(_)))
}

/// Writes a status to the session's events, through the process it runs on.
fn note(link: &Link, text: String) {
    note_event(link, &Event::Status { text });
}

fn note_event(link: &Link, event: &Event) {
    if let Some(conn) = link.conn() {
        conn.lock().write(event);
    }
}
