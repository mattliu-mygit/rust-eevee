//! The host: runs chats' turns on eevee sessions, in whichever of the product's processes
//! serves the store.
//!
//! # Who hosts a store
//!
//! One process at a time serves a store: the one holding an exclusive lock (flock) on the file
//! the store names ([`Store::host_lock`]), which the OS lets go when that process exits or dies.
//! Every process that wants the store's chats served calls [`run`], and eevee-chat decides
//! whether it hosts, so the product doesn't:
//!
//! ```text
//! the product's long-lived process   run(.., Until::Stopped, &stop)  waits for the lock, serves until stop
//! a command that has sent a message  run(.., Until::Idle, &stop)     serves only if no host does, until idle
//! ```
//!
//! A command, such as one sending a message from a terminal while the long-lived process is
//! down, sends first, then calls [`run`] with [`Until::Idle`]. If a host already serves the
//! store, it returns [`Hosted::Elsewhere`] at once: that host sees the message at its next
//! poll. Otherwise it serves every chat of the store, not only the caller's, until the store
//! has no work ([`Until::Idle`] says what that is), and returns [`Hosted::Served`]. The
//! long-lived process, started meanwhile, waits for the lock and serves from then on.
//!
//! Handing over can't lose a message. A host ending idle lets the lock go and then reads the
//! store once more: a message sent after it found the store idle, whose sender's [`run`] found
//! the lock still held and returned, shows there, and the host takes the lock again and serves
//! it, unless the lock has another host by then, which serves it. A message sent after that last
//! read finds the lock free, so its sender serves it.
//!
//! [`run`] polls the store's change counter every [`Host::poll`]. When it moves, the host
//! lists the active chats ([`Store::active`]). Of the chats with a message waiting, it wakes the
//! thread of each one it already holds, and claims each other one ([`Store::claim`]) while it
//! holds fewer than [`Host::concurrency`], starting a thread for it. The rest stay
//! waiting; to make room, the host asks one of its idle chats to give up its claim, and claims
//! the waiting chat once that chat's thread has ended.
//!
//! A chat's thread owns the chat's eevee [`Session`] and each [`eevee::session::Turn`]. For each
//! waiting message it starts the turn, writes the agent's messages and tool steps to the store
//! as they come (each as it starts, then at most once a [`Host::tick`]), and ends the turn with
//! how it ended, each step keeping the last status its CLI reported.
//!
//! A session opens at a turn when the chat has none open. The thread asks the product for the
//! session's [`Plan`] ([`Product::open`]), the progress it shows meanwhile a note of the turn;
//! then it resumes the session id the store keeps, else starts one and records its id, and
//! records the working folder it runs in ([`Head::workdir`]). As it opens, the plan's notes go
//! into the chat after the user's message, and the agent reads the plan's agent note before the
//! message, which the chat keeps as the user sent it. A session resumed in another working
//! folder than its last turn's also tells the agent first: "Your working folder is now \<folder\>;
//! paths from earlier in this conversation may no longer exist." When the agent can't resume
//! the session, or start a turn on it, such as a session its CLI no longer has, the thread asks
//! the product again, saying why ([`Opening::resume_failed`]): the plan it returns runs the
//! message on a new session, with a note saying the earlier messages are gone, and an `Err`
//! fails the message, the stored session kept for the next. A CLI that isn't installed fails
//! the turn.
//!
//! The settings a session opened with stay its own: once the chat's change, as when the user
//! chooses another model or effort ([`crate::actions::choose`]) or the product sets one of its
//! own settings ([`crate::actions::set_setting`]), the next turn closes the
//! session ([`Closed::Rechosen`]) and opens it again as the product plans it from the new
//! settings, resuming the session id the store keeps, so the change applies from that message
//! on, and a turn running keeps its model: Claude's turn runs `--resume` with the new
//! `--model` and `CLAUDE_CODE_EFFORT_LEVEL`, Codex's app-server starts with the new model and resumes its
//! thread, and Devin's session loads and switches to the new model, thought level, and speed.
//! A turn that fails with an error naming the chosen model drops the AI's model list
//! ([`crate::Plan::choices`]).
//!
//! A turn that runs past its spec's `timeout`, which eevee ends interrupted, as a stop, ends
//! failed instead, its error saying "timed out after 30 min", so a product doesn't take it for
//! the user's stop.
//!
//! A session closes, stopping its agent, as its plan keeps it ([`Keep`]): once a turn ends with
//! no message waiting, once it has been idle for a while, or not until the host stops; and after
//! a turn the user stopped when the plan says so ([`Plan::close_on_stop`]). It closes too after
//! a turn that failed or couldn't start, when the host needs the chat's place for another chat
//! while it is idle, when the host stops, and when the store fails, which also interrupts its
//! turn and leaves the chat as the failure found it, such as still running. Each close tells the
//! product why ([`Product::closed`]), once the agent has stopped. The next message opens the
//! session again. A thread with no session open gives up its claim once no message waits.
//!
//! When the user stops or steers a running turn, the store says the chat is stopping
//! ([`Change::Stop`], [`Change::Steer`]): the polling loop tells the chat's thread, which
//! interrupts the turn ([`eevee::session::Turn::interrupt`]) and ends it. The store's rules
//! then run the queue's front message next, or hold the queue ([`Step::End`]). A steer
//! interrupts the turn this way on every CLI but Codex, and the steered message runs as a turn
//! of its own. Codex takes it into the running turn instead ([`Turn::steer`], Codex's
//! `turn/steer`): the thread first moves it from the queue into the turn ([`Step::Steered`]),
//! then sends it, and the turn runs on. Should Codex not take it, a note says so and the
//! message is steered again, this time by interrupting the turn.
//!
//! When the agent asks to approve a call or asks the user a question, the chat's thread adds it
//! to the chat ([`Step::Ask`]), which then waits on the user, and keeps the request as the agent
//! asked it in memory, less an approval's options that would allow such calls from then on
//! (`allow_always`), which a chat doesn't offer. The user's answer comes through the store
//! ([`Change::Answer`]): the polling loop tells the thread, which sends the answer to the agent
//! only when its fingerprint is that of the text it makes from the request it holds and the
//! chat's context in the store ([`crate::approvals`] says why), and otherwise drops it with a
//! note, the request still waiting. A guided answer rejects the call
//! once, then steers the turn with the user's guidance. A request nobody answered is denied:
//! when the user stops the turn, or the host does, the interrupt answers it cancelled, and so
//! does the turn's end.
//!
//! The agent's [`Event::Status`] lines, such as a provider session's "resuming: starting the
//! environment", don't reach the chat: they also carry an ACP agent's plan at each change,
//! retries, and compaction, which would crowd the chat with notes, and a provider session's
//! "paused" comes between turns, where no turn reads it. A product whose session takes long to
//! open says so with [`Opening::progress`].
//!
//! How full the session's context is goes to the chat's head as the agent says it
//! ([`Event::ContextSize`], [`Step::Context`]), at most once a tick, with the budget the session
//! opened with as where it compacts; a compaction ([`Event::Compacted`]) makes it 0 until the
//! agent says the new size. Each turn's usage ([`Event::Usage`]) goes there too, as the chat's
//! last turn and added to its turns' total, with a size of 0 when the agent hasn't said one. A
//! session whose spec and choice set no budget, on a model the plan's lists ([`Plan::choices`])
//! give a window of 1 000 000 tokens or more, opens with the default
//! ([`choice::default_budget`]).
//!
//! A turn the host's stop interrupted ends with a note saying so, its queue held. A host stopped
//! any other way, such as a crash, leaves its chats claimed, and the next host to take the lock
//! takes them back ([`run`]). A message sent while the long-lived host is stopping, whose
//! [`run`] found the lock still held, waits for the next host: the long-lived process's next
//! start, or the next command's [`run`].

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::{Duration, Instant};

use eevee::events::{EndReason, Event};
use eevee::session::{Session, Turn};
use eevee::spec::{Agent, RunSpec};

use crate::approvals::{Answered, Asker, Requests};
use crate::choice::{self, Choice};
use crate::choices;
use crate::format::{ContextTokens, Item, QueueItem, Status, Tokens};
use crate::store::{Change, Head, STOPPED, Steer, Step, Store, note};
use crate::{
    ChatId, Closed, Error, Host, HostId, Keep, Kind, Opening, Plan, Product, Result, now_ms,
    random_hex,
};

/// Serves the store's chats as [`crate::host`] describes, each session as `product` plans it, if
/// no other host serves the store, for as long as `until` says, and says whether it served.
///
/// The host holds an exclusive lock on the store's [`Store::host_lock`] file while it serves, so
/// two hosts never serve one store. With [`Until::Idle`], a store another host serves returns
/// [`Hosted::Elsewhere`] at once: that host picks up the caller's message, as it polls the
/// store. Otherwise it serves until the store has no work, then lets the lock go, and looks at
/// the store once more: work that came meanwhile, whose sender found the lock still held, it
/// serves again, unless another host has taken the lock since. So a caller writes its message
/// before it calls `run`. With [`Until::Stopped`], it waits for the lock while another host
/// holds it, then serves until `stop` is set.
///
/// Once `stop` is set, the host interrupts every running turn, waits for each to end, gives up
/// every claim, lets the lock go, and returns `Ok`. A store that fails while the host polls it
/// ends the host the same way, returning the store's error.
///
/// A host that takes the lock takes every chat another host claimed as left by a host that
/// died, since none can run while it holds the lock ([`Change::Recover`]): a turn left running
/// ends with a note, and a waiting message runs here.
pub fn run(
    store: &dyn Store,
    product: &dyn Product,
    config: &Host,
    until: Until,
    stop: &AtomicBool,
) -> Result<Hosted> {
    if config.concurrency == 0 {
        return Err(Error::refused(
            "a host runs at least one chat at a time".into(),
        ));
    }
    let path = store.host_lock();
    let mut hosted = Hosted::Elsewhere;
    loop {
        let taken = match until {
            Until::Idle => try_lock(&path)?,
            Until::Stopped => wait_lock(&path, config.poll, stop)?,
        };
        // Dropped, which lets the lock go, once every chat's thread has ended.
        let Some(lock) = taken else {
            return Ok(hosted);
        };
        hosted = Hosted::Served;
        serve(store, product, config, until, stop)?;
        drop(lock);
        // A message sent after the host found the store idle, by a caller that found the lock
        // still held, waits for this look.
        if until == Until::Stopped || stop.load(Ordering::SeqCst) || !has_work(store)? {
            return Ok(hosted);
        }
    }
}

/// How long [`run`] serves a store once it holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Until {
    /// Until the store has no work, for a process that wants its chats served now, such as a
    /// command that has just sent a message while the product's long-lived process may be
    /// down. The store has no work once no chat has a message waiting or a turn running (a turn
    /// waiting on the user's answer runs), and no session is open but those its plan keeps only
    /// while the host runs ([`Keep::WhileHostRuns`]), which close then: a session kept for an
    /// idle time ([`Keep::UntilIdle`]) keeps the host until that time passes, so a follow-up
    /// within it reuses the session. A command that must not wait that long calls [`run`] from
    /// a process of its own. Returns once `stop` is set too.
    Idle,
    /// Until `stop` is set, waiting first for the lock while another host holds it: for the
    /// product's long-lived process, which serves while it runs.
    Stopped,
}

/// Whether [`run`] served the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hosted {
    /// This call held the lock and served the store, for at least a while.
    Served,
    /// Another host held the lock throughout, and serves the store; or, with [`Until::Stopped`],
    /// `stop` was set before the lock came free.
    Elsewhere,
}

/// Serves the store while this process holds its host lock, as [`run`] says.
fn serve(
    store: &dyn Store,
    product: &dyn Product,
    config: &Host,
    until: Until,
    stop: &AtomicBool,
) -> Result<()> {
    for (chat, _) in store.active()? {
        store.update(&chat, Change::Recover)?;
    }
    let shared = Shared {
        store,
        product,
        config,
        host: HostId::new()?,
        // Set once the polling ends, for whatever reason: every chat's thread then ends.
        halt: AtomicBool::new(false),
    };
    std::thread::scope(|scope| {
        let result = poll(scope, &shared, until, stop);
        shared.halt.store(true, Ordering::SeqCst);
        result
    })
}

/// Whether a chat in the store has a message waiting or a turn running, which a host serves.
fn has_work(store: &dyn Store) -> Result<bool> {
    let active = store.active()?;
    Ok(active.iter().any(|(_, head)| head.status != Status::Idle))
}

/// The lock on the file at `path`, created for the user alone when missing, taken without
/// waiting: `None` while another host holds it. The OS lets it go once the file closes, also
/// when the process dies; the file closes on exec, so no agent the host starts holds it.
fn try_lock(path: &Path) -> Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let failed = |what: &str, e: std::io::Error| {
        Error::failed(format!("can't {what} {}: {e}", path.display()))
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| failed("open", e))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(failed("lock", e)),
    }
}

/// The lock on the file at `path` ([`try_lock`]), trying again every `poll` while another host
/// holds it: `None` once `stop` is set first.
fn wait_lock(path: &Path, poll: Duration, stop: &AtomicBool) -> Result<Option<File>> {
    while !stop.load(Ordering::SeqCst) {
        if let Some(lock) = try_lock(path)? {
            return Ok(Some(lock));
        }
        std::thread::sleep(poll);
    }
    Ok(None)
}

/// What the polling loop and every chat's thread share.
struct Shared<'a> {
    store: &'a dyn Store,
    product: &'a dyn Product,
    config: &'a Host,
    host: HostId,
    halt: AtomicBool,
}

/// A chat this host holds, and its thread.
struct Held<'scope> {
    chat: ChatId,
    /// Tells the thread the chat has a message waiting.
    wake: SyncSender<()>,
    signals: Arc<Signals>,
    thread: ScopedJoinHandle<'scope, ()>,
}

/// What a chat's thread and the polling loop tell each other.
#[derive(Default)]
struct Signals {
    /// Set by the thread while no turn runs.
    idle: AtomicBool,
    /// Set by the thread while no turn runs and its session stays open only while the host
    /// runs ([`Keep::WhileHostRuns`]), so a host serving [`Until::Idle`] may end.
    parked: AtomicBool,
    /// Set by the polling loop: give up the chat once idle.
    release: AtomicBool,
    /// Set by the polling loop when the store says the chat's turn is stopping.
    stop: AtomicBool,
    /// Set by the polling loop when the store holds an answer to one of the turn's requests.
    answered: AtomicBool,
}

fn poll<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    shared: &'env Shared<'env>,
    until: Until,
    stop: &AtomicBool,
) -> Result<()> {
    let store = shared.store;
    let mut held: Vec<Held<'scope>> = Vec::new();
    let mut seen = None;
    // Whether the last listing found a chat with a message waiting or a turn running.
    let mut busy = true;
    while !stop.load(Ordering::SeqCst) {
        let before = held.len();
        held.retain(|chat| !chat.thread.is_finished());
        // Read before listing, so a write while the host lists shows at the next poll. A chat
        // that gave up its claim wrote, but its thread may end only after that poll, so a
        // thread's end makes the host list again too.
        let changes = store.changes()?;
        if seen != Some(changes) || held.len() < before {
            seen = Some(changes);
            let active = store.active()?;
            busy = active.iter().any(|(_, head)| head.status != Status::Idle);
            for (chat, head) in active {
                match (head.status, held.iter().find(|h| h.chat == chat)) {
                    (Status::Stopping, Some(holding)) => {
                        holding.signals.stop.store(true, Ordering::SeqCst);
                    }
                    (Status::NeedsYou, Some(holding))
                        if head.waiting.iter().any(|waiting| waiting.answer.is_some()) =>
                    {
                        holding.signals.answered.store(true, Ordering::SeqCst);
                    }
                    (Status::Waiting, Some(holding)) => {
                        // Full when a wake is already pending, which is enough.
                        let _ = holding.wake.try_send(());
                    }
                    (Status::Waiting, None) if held.len() < shared.config.concurrency => {
                        if store.claim(&chat, &shared.host)? {
                            held.push(start(scope, shared, chat));
                        }
                    }
                    (Status::Waiting, None) => {
                        let releasing =
                            (held.iter()).any(|h| h.signals.release.load(Ordering::SeqCst));
                        let idle = held.iter().find(|h| h.signals.idle.load(Ordering::SeqCst));
                        if let (false, Some(idle)) = (releasing, idle) {
                            idle.signals.release.store(true, Ordering::SeqCst);
                        }
                    }
                    _ => {}
                }
            }
        }
        // Idle: nothing waits or runs, every session left is kept only while the host runs,
        // and nothing was written since the listing that said so.
        let parked = (held.iter())
            .all(|h| h.thread.is_finished() || h.signals.parked.load(Ordering::SeqCst));
        if until == Until::Idle && !busy && parked && store.changes()? == changes {
            break;
        }
        std::thread::sleep(shared.config.poll);
    }
    Ok(())
}

/// Starts the thread of `chat`, which this host has just claimed.
fn start<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    shared: &'env Shared<'env>,
    chat: ChatId,
) -> Held<'scope> {
    let (wake, woken) = mpsc::sync_channel(1);
    let signals = Arc::new(Signals::default());
    let thread = scope.spawn({
        let (chat, signals) = (chat.clone(), Arc::clone(&signals));
        move || {
            let chat = Chat { shared, id: &chat };
            // A store that fails here would most likely fail the release too, and nothing
            // reads this thread's errors, so the chat stays as the failure left it.
            let _ = chat.hold(&woken, &signals);
            let _ = chat.step(Step::Release);
        }
    });
    Held {
        chat,
        wake,
        signals,
        thread,
    }
}

/// A chat this host holds, as its thread sees it.
struct Chat<'a> {
    shared: &'a Shared<'a>,
    id: &'a ChatId,
}

/// A chat's session while it is open, and whether the product holds a plan it hasn't been told
/// the close of ([`Product::closed`]).
#[derive(Default)]
struct Life {
    open: Option<Open>,
    planned: bool,
    /// The folder of the model lists the last plan named ([`Plan::choices`]).
    choices: Option<PathBuf>,
}

impl Chat<'_> {
    fn step(&self, step: Step) -> Result<()> {
        let host = self.shared.host.clone();
        self.shared
            .store
            .update(self.id, Change::Host { host, step })
    }

    fn halted(&self) -> bool {
        self.shared.halt.load(Ordering::SeqCst)
    }

    /// Closes the chat's session, if one is open, stopping its agent, and tells the product
    /// `why`, if it holds a plan.
    fn close(&self, life: &mut Life, why: Closed) {
        life.open = None;
        if std::mem::take(&mut life.planned) {
            self.shared.product.closed(self.id, why);
        }
    }

    /// Runs each waiting message's turn until the host halts or wants the chat back, or the
    /// chat has no session open and no message waits, closing the session as it returns,
    /// before the claim is given up.
    fn hold(&self, woken: &Receiver<()>, signals: &Signals) -> Result<()> {
        let mut life = Life::default();
        let held = self.turns(&mut life, woken, signals);
        // Each way `turns` returns `Ok` has closed the session already.
        if let Err(error) = &held {
            let why = match error.kind {
                Kind::NotFound => Closed::Gone,
                _ => Closed::Failed,
            };
            self.close(&mut life, why);
        }
        held
    }

    fn turns(&self, life: &mut Life, woken: &Receiver<()>, signals: &Signals) -> Result<()> {
        let release = || signals.release.load(Ordering::SeqCst);
        loop {
            // Checked before each turn too, so a chat the host wants back for another waiting
            // chat gives it up after its turn even when its own next message is waiting.
            if self.halted() {
                self.close(life, Closed::HostStopped);
                return Ok(());
            }
            if release() {
                self.close(life, Closed::Displaced);
                return Ok(());
            }
            let head = self.shared.store.head(self.id)?;
            if head.claim.as_ref() != Some(&self.shared.host) {
                self.close(life, Closed::HostStopped);
                return Ok(());
            }
            if head.status == Status::Waiting {
                signals.idle.store(false, Ordering::SeqCst);
                signals.parked.store(false, Ordering::SeqCst);
                self.take_turn(life, signals)?;
                continue;
            }
            let Some(open) = &life.open else {
                return Ok(());
            };
            let deadline = match open.keep {
                Keep::UntilTurnEnds => {
                    let why = match open.stopped {
                        true => Closed::Stopped,
                        false => Closed::TurnEnded,
                    };
                    self.close(life, why);
                    return Ok(());
                }
                Keep::UntilIdle(idle) => Some(open.ended + idle),
                Keep::WhileHostRuns => None,
            };
            signals.idle.store(true, Ordering::SeqCst);
            signals.parked.store(deadline.is_none(), Ordering::SeqCst);
            loop {
                match woken.recv_timeout(self.shared.config.tick) {
                    Ok(()) => break,
                    // The polling loop has ended, so the host is stopping.
                    Err(RecvTimeoutError::Disconnected) => {
                        self.close(life, Closed::HostStopped);
                        return Ok(());
                    }
                    Err(RecvTimeoutError::Timeout) if self.halted() || release() => break,
                    Err(RecvTimeoutError::Timeout)
                        if deadline.is_some_and(|at| Instant::now() >= at) =>
                    {
                        self.close(life, Closed::Idle);
                        return Ok(());
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        }
    }

    /// Runs the turn of the chat's waiting message on its session, opening one if none is
    /// open, and keeps it open unless the turn failed, or the user stopped it and the plan
    /// closes the session on a stop. Nothing when the message no longer waits, as the user
    /// stopped it.
    fn take_turn(&self, life: &mut Life, signals: &Signals) -> Result<()> {
        match self.step(Step::Start) {
            Err(error) if error.kind == Kind::Refused => return Ok(()),
            started => started?,
        }
        // Read once started, so the message is the one the turn runs.
        let stored = self.shared.store.read(self.id)?;
        let text = stored.items.iter().rev().find_map(|item| match item {
            Item::User { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let failed = |life: &mut Life, error: String| {
            forget_refused(life, &stored.head.settings, &error);
            let ended = self.step(Step::End {
                reason: EndReason::Failed,
                error: Some(error),
            });
            self.close(life, Closed::Failed);
            ended
        };
        // Only a store that broke its rules waits with no message; the turn ends, so the chat
        // isn't claimed and started again at every poll.
        let Some(text) = text else {
            return failed(life, "no message waits".into());
        };
        // A session opened with other settings, such as another model the user chose since,
        // opens again with the chat's, resuming it.
        let mut open = life.open.take();
        if open
            .as_ref()
            .is_some_and(|open| open.settings != stored.head.settings)
        {
            drop(open.take());
            self.close(life, Closed::Rechosen);
        }
        let (mut open, turn, renewed) = match open {
            Some(open) => match open.session.turn(text) {
                Ok(turn) => (open, turn, None),
                Err(error) => {
                    drop(open);
                    return failed(life, error.to_string());
                }
            },
            None => match self.open(life, &stored.head, text) {
                Ok(opened) => opened,
                Err(error) => return failed(life, error),
            },
        };
        if let Some(why) = renewed {
            self.step(Step::Item(note(&why)?))?;
        }
        // Recorded once the turn has started: a new Claude session's id names nothing Claude
        // can resume until its first message is sent.
        if stored.head.session_id.as_deref() != Some(open.session.id()) {
            self.step(Step::Session(open.session.id().to_string()))?;
        }
        if stored.head.workdir.as_ref() != Some(&open.workdir) {
            self.step(Step::Workdir(open.workdir.clone()))?;
        }
        let context = (open.budget, stored.head.context_tokens);
        let (mut reason, mut error, halted) = self.drain(&turn, open.steers, context, signals)?;
        // eevee ends a turn past its spec's timeout interrupted, as a stop, which a product reads
        // as the user's; the chat ends it failed, saying so. Such a turn's end came with an
        // error, and its wait, which says it timed out, is over once its end is told.
        if reason == EndReason::Interrupted
            && error.is_some()
            && turn
                .wait()
                .is_err_and(|e| e.kind == eevee::error::Kind::Timeout)
        {
            reason = EndReason::Failed;
            error = Some(format!("timed out after {}", span(open.timeout)));
        }
        if halted && reason == EndReason::Interrupted {
            self.step(Step::Item(note(STOPPED)?))?;
        }
        // A turn stopping for a steer is the steered message's to follow; any other the store
        // has stopping is the user's stop.
        let stopped = !halted && reason == EndReason::Interrupted && {
            let head = self.shared.store.head(self.id)?;
            head.status == Status::Stopping && !head.steering
        };
        drop(turn);
        if let Some(error) = error.as_deref().filter(|_| reason == EndReason::Failed) {
            forget_refused(life, &stored.head.settings, error);
        }
        self.step(Step::End { reason, error })?;
        if reason == EndReason::Failed {
            drop(open);
            self.close(life, Closed::Failed);
            return Ok(());
        }
        (open.ended, open.stopped) = (Instant::now(), stopped);
        let close = stopped && open.close_on_stop;
        life.open = Some(open);
        if close {
            self.close(life, Closed::Stopped);
        }
        Ok(())
    }

    /// The plan the product gives `chat`'s session, with the progress it shows meanwhile in
    /// one note of the turn, and its notes written; once the product has returned one, `life`
    /// holds its plan.
    fn plan(
        &self,
        life: &mut Life,
        head: &Head,
        resuming: bool,
        resume_failed: Option<&eevee::error::Error>,
        progress: &dyn Fn(&str),
    ) -> std::result::Result<Plan, String> {
        let plan = self.shared.product.open(&Opening {
            chat: self.id,
            settings: &head.settings,
            resuming,
            resume_failed,
            last_workdir: head.workdir.as_deref(),
            progress,
        })?;
        life.planned = true;
        life.choices = plan.choices.clone();
        for said in &plan.notes {
            let said = note(said).and_then(|item| self.step(Step::Item(item)));
            said.map_err(|e| e.message)?;
        }
        Ok(plan)
    }

    /// The chat's session, opened as the product plans it, with the turn of `text` started on
    /// it: the one its head names, resumed, else a new one. When resuming it or starting its
    /// turn fails, but for a CLI that isn't installed, a new one as the product plans it again,
    /// and the note saying why. The agent reads the plan's agent note before `text`, and before
    /// both, on a session resumed in another working folder than its last turn's, a line saying
    /// so ([`moved`]).
    fn open(
        &self,
        life: &mut Life,
        head: &Head,
        text: &str,
    ) -> std::result::Result<(Open, Turn, Option<String>), String> {
        // The progress note: one item, which each call replaces. A store that fails to write
        // it fails the turn's next write too.
        let shown = random_hex(8).map_err(|e| e.message)?;
        let progress = |said: &str| {
            let item = Item::Note {
                id: shown.clone(),
                text: said.to_string(),
            };
            let _ = self.step(Step::Item(item));
        };
        let Some(id) = &head.session_id else {
            let plan = self.plan(life, head, false, None, &progress)?;
            let (open, turn) = begin(&plan, head, self.id, text)?;
            return Ok((open, turn, None));
        };
        let plan = self.plan(life, head, true, None, &progress)?;
        let spec = spec_for(&plan, head, self.id)?;
        let elsewhere = head.workdir.as_ref().filter(|was| **was != spec.workdir);
        let line = elsewhere.map(|_| moved(&spec.workdir));
        let resumed = Session::resume(&spec, id)
            .and_then(|session| opened(&plan, head, &spec, session, line.as_deref(), text));
        let error = match resumed {
            Ok((open, turn)) => return Ok((open, turn, None)),
            Err(error) if error.kind == eevee::error::Kind::CliMissing => {
                return Err(error.to_string());
            }
            Err(error) => error,
        };
        let plan = self.plan(life, head, false, Some(&error), &progress)?;
        let (open, turn) = begin(&plan, head, self.id, text)?;
        let why = format!(
            "The agent couldn't resume this chat's session ({}), so this message starts a new \
             one, without the earlier messages.",
            error.message.trim()
        );
        Ok((open, turn, Some(why)))
    }

    /// Writes the turn's messages, tool steps, approvals, and questions to the store until it
    /// ends, and how full the context is, from the session's budget and the chat's last
    /// `context`; sends the user's answers, interrupts it once the host halts or the store says
    /// it is stopping, unless it `steers` a steered message into the turn, and returns how it
    /// ended and whether the host's halt interrupted it.
    fn drain(
        &self,
        turn: &Turn,
        mut steers: bool,
        (budget, context): (Option<u64>, Option<ContextTokens>),
        signals: &Signals,
    ) -> Result<(EndReason, Option<String>, bool)> {
        let mut pieces = Pieces {
            context,
            total_before: context.map(|known| known.turns_total).unwrap_or_default(),
            ..Pieces::default()
        };
        let mut asked = Requests::default();
        let (mut interrupted, mut halted) = (false, false);
        let mut written = Instant::now();
        let (reason, error) = loop {
            if !interrupted {
                halted = self.halted();
                interrupted = halted;
                // The polling loop's signal may be from an earlier turn's stop, so the store
                // has the last word.
                if !halted && signals.stop.swap(false, Ordering::SeqCst) {
                    let head = self.shared.store.head(self.id)?;
                    let steered = (head.queue.first()).filter(|_| steers && head.steering);
                    match steered {
                        Some(message) => {
                            if !self.steer(turn, message)? {
                                // Steered again, to stop the turn: the next check does.
                                steers = false;
                                signals.stop.store(true, Ordering::SeqCst);
                            }
                        }
                        None => interrupted = head.status == Status::Stopping,
                    }
                }
                if interrupted {
                    // Always `Ok`. It answers every request still waiting cancelled, which
                    // denies it; the turn's end, interrupted, follows as its last event.
                    let _ = turn.interrupt();
                }
            }
            match turn.events().recv_timeout(self.shared.config.tick) {
                Ok(Event::TurnEnded { reason, error }) => break (reason, error),
                Ok(Event::MessageDelta { message_id, text }) => {
                    if let Item::Assistant {
                        text: said,
                        streaming,
                        ..
                    } = pieces.get(Source::Message(message_id), assistant)?
                    {
                        said.push_str(&text);
                        *streaming = true;
                    }
                }
                Ok(Event::Message { message_id, text }) => {
                    if let Item::Assistant {
                        text: said,
                        streaming,
                        ..
                    } = pieces.get(Source::Message(message_id), assistant)?
                    {
                        (*said, *streaming) = (text, false);
                    }
                }
                Ok(Event::ToolStep {
                    step_id,
                    kind: tool,
                    title,
                    status,
                    detail,
                    ..
                }) => {
                    let item = pieces.get(Source::Step(step_id), |id| Item::Step {
                        id,
                        tool,
                        title: String::new(),
                        detail: None,
                        status,
                        started_at: now_ms(),
                    })?;
                    if let Item::Step {
                        tool: was_tool,
                        title: was_title,
                        detail: was_detail,
                        status: was_status,
                        ..
                    } = item
                    {
                        (*was_tool, *was_title, *was_detail, *was_status) =
                            (tool, title, detail, status);
                    }
                }
                // A chat offers no option that widens what the agent may do past the level the
                // product chose ([`crate::approvals`]).
                Ok(event @ (Event::ApprovalRequested { .. } | Event::QuestionAsked { .. })) => {
                    if let Some(item) = asked.ask(&event)? {
                        self.step(Step::Ask(item))?;
                    }
                }
                // A window the agent didn't say this time is the one it said before.
                Ok(Event::ContextSize {
                    used_tokens,
                    window_tokens,
                }) => pieces.sized(used_tokens, window_tokens, budget),
                // The context shrank to a size the agent's next report says.
                Ok(Event::Compacted { .. }) => pieces.sized(0, None, budget),
                Ok(Event::Usage { tokens, .. }) => pieces.turn_used((&tokens).into(), budget),
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    break (
                        EndReason::Failed,
                        Some("the turn ended without saying how".into()),
                    );
                }
            }
            if !interrupted && signals.answered.swap(false, Ordering::SeqCst) {
                self.answer(turn, &mut asked, signals)?;
            }
            // A piece that started is written at once, so it stands before what the turn adds
            // next, such as the approval of its call or the card its call proposes.
            if pieces.started || written.elapsed() >= self.shared.config.tick {
                pieces.write(self)?;
                written = Instant::now();
            }
        };
        pieces.finish();
        pieces.write(self)?;
        Ok((reason, error, halted))
    }

    /// Sends the agent each answer the store holds to a request in `asked` whose fingerprint is
    /// that of the text made from the request as the agent asked it and the chat's context as
    /// the store holds it, and drops every other answer with a note ([`Requests::answer`]). A
    /// guided answer then steers the turn with the user's guidance.
    fn answer(&self, turn: &Turn, asked: &mut Requests, signals: &Signals) -> Result<()> {
        let head = self.shared.store.head(self.id)?;
        let context = head.context.as_deref();
        for waiting in head.waiting {
            let Some(given) = waiting.answer else {
                continue;
            };
            let why = match asked.answer(turn, &waiting.id, &given, Asker::Chat(self.id), context) {
                Answered::Sent { item, guidance } => {
                    self.step(Step::Settle(item))?;
                    // The guidance is the user's message steering the turn: the turn stops, and
                    // the guidance runs next.
                    if let Some(text) = guidance {
                        self.shared
                            .store
                            .update(self.id, Change::Steer(Steer::Text(text)))?;
                        signals.stop.store(true, Ordering::SeqCst);
                    }
                    continue;
                }
                Answered::NotTaken { item, why } => {
                    self.step(Step::Settle(item))?;
                    self.step(Step::Item(note(&why)?))?;
                    continue;
                }
                Answered::NotConfirmed { .. } => NOT_CONFIRMED,
                Answered::NotAsked { .. } => NOT_ASKED,
            };
            let (request, why) = (waiting.id, why.to_string());
            self.step(Step::Discard {
                request,
                given,
                why,
            })?;
        }
        Ok(())
    }

    /// Moves the steered `message` from the queue into the running turn and sends it to the
    /// agent, which takes it into the turn ([`Turn::steer`]); `true` unless the agent didn't
    /// take it, which steers it again, as a message that runs once the turn has stopped. Does
    /// nothing when the store no longer steers it, as the user stopped the turn or steered
    /// another message since: that change makes the polling loop tell the thread again.
    fn steer(&self, turn: &Turn, message: &QueueItem) -> Result<bool> {
        match self.step(Step::Steered(message.id.clone())) {
            Err(error) if error.kind == Kind::Refused => return Ok(true),
            steered => steered?,
        }
        let Err(error) = turn.steer(&message.text) else {
            return Ok(true);
        };
        let why = format!(
            "The agent didn't take this message into its turn ({}), so it runs once the turn \
             has stopped.",
            error.message
        );
        self.step(Step::Item(note(&why)?))?;
        let again = Steer::Text(message.text.clone());
        self.shared.store.update(self.id, Change::Steer(again))?;
        Ok(false)
    }
}

/// A chat's open session, whether its agent takes a steered message into its running turn
/// (Codex), rather than stopping it, the working folder it runs in, its turns' time limit, how
/// its plan keeps it, the chat's settings it opened with, and when its last turn ended and
/// whether the user stopped it.
struct Open {
    session: Session,
    steers: bool,
    workdir: PathBuf,
    timeout: Duration,
    keep: Keep,
    close_on_stop: bool,
    /// The chat's settings it opened with.
    settings: serde_json::Value,
    /// The context budget it opened with, where the agent compacts.
    budget: Option<u64>,
    ended: Instant,
    stopped: bool,
}

/// `plan`'s spec for `chat`'s session ([`Plan::session_spec`]), compacting at the default budget
/// ([`choice::default_budget`]) when neither the spec nor the chat's choice sets one and the
/// chosen model's window, in the lists [`Plan::choices`] names, is 1 000 000 tokens or more.
fn spec_for(plan: &Plan, head: &Head, chat: &ChatId) -> std::result::Result<RunSpec, String> {
    let mut spec = plan.session_spec(chat)?;
    if choice::budget_of(&spec.agent).is_none()
        && let Some(lists) = &plan.choices
        && let Some(tokens) = choice::default_for(&head.settings, lists)
    {
        choice::set_budget(&mut spec.agent, tokens);
    }
    Ok(spec)
}

/// `plan`'s new session for `chat`, with the turn of `text` started on it.
fn begin(
    plan: &Plan,
    head: &Head,
    chat: &ChatId,
    text: &str,
) -> std::result::Result<(Open, Turn), String> {
    let spec = spec_for(plan, head, chat)?;
    Session::start(&spec)
        .and_then(|session| opened(plan, head, &spec, session, None, text))
        .map_err(|e| e.to_string())
}

/// `session`, opened with `plan`'s `spec` for the chat whose head is `head`, with the turn of
/// `text` started on it, which the agent reads after `line`, when there is one, and the plan's
/// agent note.
fn opened(
    plan: &Plan,
    head: &Head,
    spec: &RunSpec,
    session: Session,
    line: Option<&str>,
    text: &str,
) -> std::result::Result<(Open, Turn), eevee::error::Error> {
    let turn = session.turn(&told(&[line, plan.agent_note.as_deref()], text))?;
    let open = Open {
        session,
        steers: matches!(spec.agent, Agent::Codex { .. }),
        workdir: spec.workdir.clone(),
        timeout: spec.timeout,
        keep: plan.keep,
        close_on_stop: plan.close_on_stop,
        settings: head.settings.clone(),
        budget: choice::budget_of(&spec.agent).map(u64::from),
        ended: Instant::now(),
        stopped: false,
    };
    Ok((open, turn))
}

/// Drops the model list the chat's choice was made from ([`Plan::choices`]) when `error`, a
/// failed turn's, names the chosen model, as a CLI refusing a model it no longer has does, so
/// the page's next read lists the models the CLI has now.
fn forget_refused(life: &Life, settings: &serde_json::Value, error: &str) {
    let (Some(lists), Ok(Some(choice))) = (&life.choices, Choice::of(settings)) else {
        return;
    };
    if choice
        .model
        .as_ref()
        .is_some_and(|model| error.contains(model.as_str()))
    {
        let _ = choices::forget(choice.ai, lists);
    }
}

/// `limit` for people: whole minutes as "30 min", any other as seconds, "90 s".
fn span(limit: Duration) -> String {
    match limit.as_secs() {
        secs if secs >= 60 && secs % 60 == 0 => format!("{} min", secs / 60),
        secs => format!("{secs} s"),
    }
}

/// The line the agent reads before the user's message when the chat's session resumes in
/// another working folder than its last turn ran in, such as a product's checkout taken again
/// in another place: Devin's and Codex's sessions get no system prompt on resume, so nothing
/// else tells the agent its earlier paths may be gone.
fn moved(workdir: &Path) -> String {
    format!(
        "Your working folder is now {}; paths from earlier in this conversation may no longer \
         exist.",
        workdir.display()
    )
}

/// The user's message `text` as the agent reads it: after each of `lines` that is there, and a
/// blank line.
fn told(lines: &[Option<&str>], text: &str) -> String {
    let mut told: Vec<&str> = lines.iter().flatten().copied().collect();
    if told.is_empty() {
        return text.to_string();
    }
    told.extend(["", text]);
    told.join("\n")
}

/// The note of an answer whose fingerprint isn't that of the text made from the request the host
/// holds: one the user didn't confirm, or whose request or guidance changed since.
const NOT_CONFIRMED: &str =
    "An answer wasn't the one you confirmed, so it answered nothing; the request still waits.";

/// The note of an answer to a request the turn's agent didn't ask, such as one written into the
/// store.
const NOT_ASKED: &str =
    "An answer came for a request the agent didn't ask, so it answered nothing.";

/// The turn's items that come in pieces, the agent's messages and its tool steps, in the order
/// they started, as they are since the store last had them.
#[derive(Default)]
struct Pieces {
    all: Vec<Piece>,
    /// Whether a piece started since they were last written.
    started: bool,
    /// How full the context is, and the tokens the turns used, as the chat last had them or the
    /// agent last said.
    context: Option<ContextTokens>,
    /// The chat's turns' total before this turn.
    total_before: Tokens,
    /// Whether the agent said it since it was last written.
    resized: bool,
}

struct Piece {
    source: Source,
    item: Item,
    /// Whether it changed since it was last written.
    unwritten: bool,
}

/// The agent's id for a piece: a message's, or a tool call's.
#[derive(PartialEq)]
enum Source {
    Message(String),
    Step(String),
}

/// A new, empty message of the agent's, its item's id `id`.
fn assistant(id: String) -> Item {
    Item::Assistant {
        id,
        text: String::new(),
        streaming: false,
    }
}

impl Pieces {
    /// The item of `source`, made by `new` with a new id the first time, to be written.
    fn get(&mut self, source: Source, new: impl FnOnce(String) -> Item) -> Result<&mut Item> {
        let at = match self.all.iter().position(|piece| piece.source == source) {
            Some(at) => at,
            None => {
                let item = new(random_hex(8)?);
                self.all.push(Piece {
                    source,
                    item,
                    unwritten: false,
                });
                self.started = true;
                self.all.len() - 1
            }
        };
        let piece = &mut self.all[at];
        piece.unwritten = true;
        Ok(&mut piece.item)
    }

    /// Ends every piece as the turn ends: no message streams. A tool step keeps the last status
    /// its CLI reported, such as running for a call the turn's end cut off: the chat doesn't
    /// know how the call ended.
    fn finish(&mut self) {
        for piece in &mut self.all {
            if let Item::Assistant { streaming, .. } = &mut piece.item
                && *streaming
            {
                *streaming = false;
                piece.unwritten = true;
            }
        }
    }

    /// Notes that the context holds `used` tokens, in a window of `window`, else the one known
    /// before, compacting at `budget`.
    fn sized(&mut self, used: u64, window: Option<u64>, budget: Option<u64>) {
        let context = self.known(budget);
        context.used = used;
        context.window = window.or(context.window);
    }

    /// Notes that the turn has used `turn` so far, compacting at `budget`.
    fn turn_used(&mut self, turn: Tokens, budget: Option<u64>) {
        let total = self.total_before.plus(turn);
        let context = self.known(budget);
        context.last_turn = Some(turn);
        context.turns_total = total;
    }

    /// The context as known, empty when nothing is, compacting at `budget`, to be written.
    fn known(&mut self, budget: Option<u64>) -> &mut ContextTokens {
        self.resized = true;
        let context = self.context.get_or_insert(ContextTokens {
            used: 0,
            window: None,
            compacts_at: budget,
            last_turn: None,
            turns_total: Tokens::default(),
        });
        context.compacts_at = budget;
        context
    }

    /// Writes each piece that changed since it was last written, and the context's size and
    /// tokens.
    fn write(&mut self, chat: &Chat) -> Result<()> {
        for piece in self.all.iter_mut().filter(|piece| piece.unwritten) {
            chat.step(Step::Item(piece.item.clone()))?;
            piece.unwritten = false;
        }
        if let Some(context) = self.context.filter(|_| self.resized) {
            chat.step(Step::Context(context))?;
            self.resized = false;
        }
        self.started = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_limit_reads_in_whole_minutes_else_seconds() {
        let said = [1, 60, 90, 1800].map(|secs| span(Duration::from_secs(secs)));
        assert_eq!(said, ["1 s", "1 min", "90 s", "30 min"]);
    }
}
