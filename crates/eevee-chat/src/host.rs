//! The host: runs chats' turns on eevee sessions, inside the product's long-lived process.
//!
//! [`run`] polls the store's change counter every [`ChatConfig::poll`]. When it moves, the host
//! lists the active chats ([`Store::active`]). Of the chats with a message waiting, it wakes the
//! thread of each one it already holds, and claims each other one ([`Store::claim`]) while it
//! holds fewer than [`ChatConfig::concurrency`], starting a thread for it. The rest stay
//! waiting; to make room, the host asks one of its idle chats to give up its claim, and claims
//! the waiting chat once that chat's thread has ended.
//!
//! A chat's thread owns the chat's eevee [`Session`] and each [`eevee::session::Turn`], and
//! keeps the session between messages, so an agent that runs one process for its session
//! (Devin's, Cursor's) isn't started and loaded again for each message. For each waiting
//! message it starts the turn, writes the agent's messages and tool steps to the store as they
//! come (each as it starts, then at most once a [`ChatConfig::tick`]), and ends the turn with
//! how it ended, each step keeping the last status its CLI reported. A session opens at the chat's first turn on
//! this thread: it resumes the session id the store keeps, else starts one and records its id,
//! and records the working folder it runs in ([`Head::workdir`]). As it opens, the product's
//! notes ([`crate::Opening`]) go into the chat after the user's message, and the agent reads
//! the opening's agent note before the message, which the chat keeps as the user sent it. A
//! session resumed in another working folder than its last turn's also tells the agent first:
//! "Your working folder is now <folder>; paths from earlier in this conversation may no longer
//! exist."
//! When the agent can't resume the session, or start a turn on it, such as a session its CLI no
//! longer has, the message runs on a new session instead, with a note saying the earlier
//! messages are gone; a CLI that isn't installed fails the turn.
//! A turn that runs past its spec's `timeout`, which eevee ends interrupted, as a stop, ends
//! failed instead, its error saying "timed out after 30 min", so a product doesn't take it for
//! the user's stop. A session whose turn fails, or that couldn't start a turn, is dropped, and
//! the next message opens it again.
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
//! chat's context in the store ([`crate::actions`] says why), and otherwise drops it with a
//! note, the request still waiting. A guided answer rejects the call
//! once, then steers the turn with the user's guidance. A request nobody answered is denied:
//! when the user stops the turn, or the host does, the interrupt answers it cancelled, and so
//! does the turn's end.
//!
//! A chat's thread gives up its claim, stopping its session, when the host stops, when the host
//! needs its place for another chat while it is idle, as soon as a turn ends with no message
//! waiting when [`ChatConfig::release_idle`] says so, and when the store fails, which also
//! interrupts its turn and leaves the chat as the failure found it, such as still running. A
//! turn the host's stop interrupted ends with a note saying so, its queue held. A host stopped
//! any other way, such as a crash, leaves its chats claimed, and the next host to start takes
//! them back ([`run`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::{Duration, Instant};

use eevee::events::{ApprovalKind, EndReason, Event};
use eevee::session::{Answer, Session, Turn};
use eevee::spec::Agent;

use crate::format::{Asked, Item, QueueItem, Status};
use crate::store::{Change, Head, Reply, STOPPED, Steer, Step, Store, note};
use crate::{
    ChatConfig, ChatId, Error, HostId, Kind, Opening, Result, actions, now_ms, random_hex,
};

/// Runs the store's chats as [`crate::host`] describes until `stop` is set, then interrupts
/// every running turn, waits for each to end, gives up every claim, and returns `Ok`. A store
/// that fails while the host polls it ends the host the same way, returning the store's error.
///
/// A store has one host at a time, as each product runs one in its long-lived process. So a
/// host that starts takes every chat another host claimed as left by a host that died
/// ([`Change::Recover`]): a turn left running ends with a note, and a waiting message runs
/// here. A second host on the same store would take the first one's chats from under it, so
/// a product that ever runs two needs a lock that keeps the second from starting.
pub fn run(store: &dyn Store, config: &ChatConfig, stop: &AtomicBool) -> Result<()> {
    if config.concurrency == 0 {
        return Err(Error::refused(
            "a host runs at least one chat at a time".into(),
        ));
    }
    for (chat, _) in store.active()? {
        store.update(&chat, Change::Recover)?;
    }
    let host = HostId::new()?;
    // Set once the polling ends, for whatever reason: every chat's thread then ends.
    let halt = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let result = poll(scope, store, config, stop, &host, &halt);
        halt.store(true, Ordering::SeqCst);
        result
    })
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
    /// Set by the polling loop: give up the chat once idle.
    release: AtomicBool,
    /// Set by the polling loop when the store says the chat's turn is stopping.
    stop: AtomicBool,
    /// Set by the polling loop when the store holds an answer to one of the turn's requests.
    answered: AtomicBool,
}

fn poll<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    store: &'env dyn Store,
    config: &'env ChatConfig,
    stop: &AtomicBool,
    host: &'env HostId,
    halt: &'env AtomicBool,
) -> Result<()> {
    let mut held: Vec<Held<'scope>> = Vec::new();
    let mut seen = None;
    while !stop.load(Ordering::SeqCst) {
        let before = held.len();
        held.retain(|chat| !chat.thread.is_finished());
        // Read before listing, so a write while the host lists shows at the next poll. A chat
        // that gave up its claim wrote, but its thread may end only after that poll, so a
        // thread's end makes the host list again too.
        let changes = store.changes()?;
        if seen != Some(changes) || held.len() < before {
            seen = Some(changes);
            for (chat, head) in store.active()? {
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
                    (Status::Waiting, None) if held.len() < config.concurrency => {
                        if store.claim(&chat, host)? {
                            held.push(start(scope, store, config, host, halt, chat));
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
        std::thread::sleep(config.poll);
    }
    Ok(())
}

/// Starts the thread of `chat`, which this host has just claimed.
fn start<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    store: &'env dyn Store,
    config: &'env ChatConfig,
    host: &'env HostId,
    halt: &'env AtomicBool,
    chat: ChatId,
) -> Held<'scope> {
    let (wake, woken) = mpsc::sync_channel(1);
    let signals = Arc::new(Signals::default());
    let thread = scope.spawn({
        let (chat, signals) = (chat.clone(), Arc::clone(&signals));
        move || {
            let chat = Chat {
                store,
                config,
                host,
                id: &chat,
            };
            // A store that fails here would most likely fail the release too, and nothing
            // reads this thread's errors, so the chat stays as the failure left it.
            let _ = chat.hold(&woken, &signals, halt);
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
    store: &'a dyn Store,
    config: &'a ChatConfig,
    host: &'a HostId,
    id: &'a ChatId,
}

impl Chat<'_> {
    fn step(&self, step: Step) -> Result<()> {
        let host = self.host.clone();
        self.store.update(self.id, Change::Host { host, step })
    }

    /// Runs each waiting message's turn until the host halts or wants the chat back, or, with
    /// [`ChatConfig::release_idle`], until no message waits. The session stops as this returns,
    /// before the claim is given up.
    fn hold(&self, woken: &Receiver<()>, signals: &Signals, halt: &AtomicBool) -> Result<()> {
        let leaving = || halt.load(Ordering::SeqCst) || signals.release.load(Ordering::SeqCst);
        let mut session: Option<Open> = None;
        // Checked before each turn too, so a chat the host wants back for another waiting chat
        // gives it up after its turn even when its own next message is waiting.
        while !leaving() {
            let head = self.store.read(self.id)?.head;
            if head.claim.as_ref() != Some(self.host) {
                return Ok(());
            }
            if head.status == Status::Waiting {
                signals.idle.store(false, Ordering::SeqCst);
                self.take_turn(&mut session, signals, halt)?;
                continue;
            }
            if self.config.release_idle {
                return Ok(());
            }
            signals.idle.store(true, Ordering::SeqCst);
            loop {
                match woken.recv_timeout(self.config.tick) {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Timeout) if !leaving() => {}
                    Err(_) => return Ok(()),
                }
            }
        }
        Ok(())
    }

    /// Runs the turn of the chat's waiting message on `session`, opening it if there is none,
    /// and leaves it there unless the turn failed. Nothing when the message no longer waits, as
    /// the user stopped it.
    fn take_turn(
        &self,
        session: &mut Option<Open>,
        signals: &Signals,
        halt: &AtomicBool,
    ) -> Result<()> {
        match self.step(Step::Start) {
            Err(error) if error.kind == Kind::Refused => return Ok(()),
            started => started?,
        }
        // Read once started, so the message is the one the turn runs.
        let stored = self.store.read(self.id)?;
        let text = stored.items.iter().rev().find_map(|item| match item {
            Item::User { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let failed = |error: String| {
            self.step(Step::End {
                reason: EndReason::Failed,
                error: Some(error),
            })
        };
        // Only a store that broke its rules waits with no message; the turn ends, so the chat
        // isn't claimed and started again at every poll.
        let Some(text) = text else {
            return failed("no message waits".into());
        };
        let (open, turn, renewed) = match session.take() {
            Some(open) => match open.session.turn(text) {
                Ok(turn) => (open, turn, None),
                Err(error) => return failed(error.to_string()),
            },
            None => {
                let opening = match self.config.session_spec(self.id, &stored.head.settings) {
                    Ok(opening) => opening,
                    Err(error) => return failed(error),
                };
                for said in &opening.notes {
                    self.step(Step::Item(note(said)?))?;
                }
                match self.open(&stored.head, opening, text) {
                    Ok(opened) => opened,
                    Err(error) => return failed(error),
                }
            }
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
        let (mut reason, mut error, halted) = self.drain(&turn, open.steers, signals, halt)?;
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
        self.step(Step::End { reason, error })?;
        if reason != EndReason::Failed {
            *session = Some(open);
        }
        Ok(())
    }

    /// The chat's session, opened as `opening` says, with the turn of `text` started on it: the
    /// one its head names, resumed, else a new one. When resuming it or starting its turn
    /// fails, but for a CLI that isn't installed, a new one, and the note saying why. The agent
    /// reads the opening's agent note before `text`, and before both, on a session resumed in
    /// another working folder than its last turn's, a line saying so ([`moved`]).
    fn open(
        &self,
        head: &Head,
        opening: Opening,
        text: &str,
    ) -> Result<(Open, Turn, Option<String>), String> {
        let Opening {
            spec, agent_note, ..
        } = opening;
        let opened = |session: Session, text: &str| {
            let turn = session.turn(text)?;
            let open = Open {
                session,
                steers: matches!(spec.agent, Agent::Codex { .. }),
                workdir: spec.workdir.clone(),
                timeout: spec.timeout,
            };
            Ok::<_, eevee::error::Error>((open, turn))
        };
        let fresh = told(&[agent_note.as_deref()], text);
        let Some(id) = &head.session_id else {
            let (open, turn) = Session::start(&spec)
                .and_then(|session| opened(session, &fresh))
                .map_err(|e| e.to_string())?;
            return Ok((open, turn, None));
        };
        let elsewhere = head.workdir.as_ref().filter(|was| **was != spec.workdir);
        let line = elsewhere.map(|_| moved(&spec.workdir));
        let resumed = told(&[line.as_deref(), agent_note.as_deref()], text);
        let error = match Session::resume(&spec, id).and_then(|s| opened(s, &resumed)) {
            Ok((open, turn)) => return Ok((open, turn, None)),
            Err(error) if error.kind == eevee::error::Kind::CliMissing => {
                return Err(error.to_string());
            }
            Err(error) => error,
        };
        let (open, turn) = Session::start(&spec)
            .and_then(|session| opened(session, &fresh))
            .map_err(|e| e.to_string())?;
        let why = format!(
            "The agent couldn't resume this chat's session ({}), so this message starts a new \
             one, without the earlier messages.",
            error.message.trim()
        );
        Ok((open, turn, Some(why)))
    }

    /// Writes the turn's messages, tool steps, approvals, and questions to the store until it
    /// ends, sends the user's answers, interrupts it once the host halts or the store says it is
    /// stopping, unless it `steers` a steered message into the turn, and returns how it ended and
    /// whether the host's halt interrupted it.
    fn drain(
        &self,
        turn: &Turn,
        mut steers: bool,
        signals: &Signals,
        halt: &AtomicBool,
    ) -> Result<(EndReason, Option<String>, bool)> {
        let mut pieces = Pieces::default();
        let mut asked: Vec<Request> = Vec::new();
        let (mut interrupted, mut halted) = (false, false);
        let mut written = Instant::now();
        let (reason, error) = loop {
            if !interrupted {
                halted = halt.load(Ordering::SeqCst);
                interrupted = halted;
                // The polling loop's signal may be from an earlier turn's stop, so the store
                // has the last word.
                if !halted && signals.stop.swap(false, Ordering::SeqCst) {
                    let head = self.store.read(self.id)?.head;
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
            match turn.events().recv_timeout(self.config.tick) {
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
                Ok(Event::ApprovalRequested {
                    request_id,
                    title,
                    detail,
                    mut options,
                    ..
                }) => {
                    // A chat offers no option that widens what the agent may do past the level
                    // the product chose, such as Devin's "always allow `rm` in this project" or
                    // "switch to bypass mode": only the call at hand is allowed or rejected. The
                    // item the host holds has the same options, so an answer naming a hidden one
                    // is refused like any other option the request doesn't offer. Should no
                    // allow option be left, the user can only reject.
                    options.retain(|option| option.kind != ApprovalKind::AllowAlways);
                    let item = Item::Approval {
                        id: random_hex(16)?,
                        title,
                        detail,
                        options,
                        status: Asked::Waiting,
                        answer: None,
                    };
                    self.step(Step::Ask(item.clone()))?;
                    asked.push(Request { request_id, item });
                }
                Ok(Event::QuestionAsked {
                    request_id,
                    questions,
                }) => {
                    let item = Item::Question {
                        id: random_hex(16)?,
                        questions,
                        status: Asked::Waiting,
                        answers: Vec::new(),
                    };
                    self.step(Step::Ask(item.clone()))?;
                    asked.push(Request { request_id, item });
                }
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
            if pieces.started || written.elapsed() >= self.config.tick {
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
    /// the store holds it, and drops every other answer with a note. A guided answer then
    /// steers the turn with the user's guidance.
    fn answer(&self, turn: &Turn, asked: &mut Vec<Request>, signals: &Signals) -> Result<()> {
        let head = self.store.read(self.id)?.head;
        for waiting in head.waiting {
            let Some(given) = waiting.answer else {
                continue;
            };
            let held = (asked.iter()).position(|request| request.item.id() == waiting.id);
            let confirmed = held.filter(|&at| {
                actions::shown(
                    self.id,
                    head.context.as_deref(),
                    &asked[at].item,
                    &given.reply,
                )
                .is_ok_and(|text| actions::fingerprint(&text) == given.fingerprint)
            });
            let Some(at) = confirmed else {
                let why = if held.is_some() {
                    NOT_CONFIRMED
                } else {
                    NOT_ASKED
                };
                let (request, why) = (waiting.id, why.to_string());
                self.step(Step::Discard {
                    request,
                    given,
                    why,
                })?;
                continue;
            };
            let Request { request_id, item } = asked.remove(at);
            let answer = match &given.reply {
                Reply::Option { option, .. } => Answer::Option(option.clone()),
                Reply::Answers(answers) => Answer::Text(answers.clone()),
            };
            if let Err(error) = turn.respond(&request_id, answer) {
                // So the agent doesn't wait on it still, when it does.
                let _ = turn.respond(&request_id, Answer::Cancel);
                self.step(Step::Settle(settled(item, None)))?;
                let why = format!("The agent took no answer: {}", error.message);
                self.step(Step::Item(note(&why)?))?;
                continue;
            }
            let guided = match (&item, &given.reply) {
                (
                    Item::Approval { title, .. },
                    Reply::Option {
                        guidance: Some(guidance),
                        ..
                    },
                ) => Some(format!(
                    "I rejected the call you asked to make ({title}). My guidance: {guidance}"
                )),
                _ => None,
            };
            self.step(Step::Settle(settled(item, Some(&given.reply))))?;
            // The guidance is the user's message steering the turn: the turn stops, and the
            // guidance runs next.
            if let Some(text) = guided {
                self.store
                    .update(self.id, Change::Steer(Steer::Text(text)))?;
                signals.stop.store(true, Ordering::SeqCst);
            }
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
        self.store.update(self.id, Change::Steer(again))?;
        Ok(false)
    }
}

/// A chat's open session, whether its agent takes a steered message into its running turn
/// (Codex), rather than stopping it, the working folder it runs in, and its turns' time limit.
struct Open {
    session: Session,
    steers: bool,
    workdir: PathBuf,
    timeout: Duration,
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

/// An approval or a question the turn waits on: eevee's id for it, and its item as the agent
/// asked it, which answers are checked against.
struct Request {
    request_id: String,
    item: Item,
}

/// The approval or question `item` answered with `reply`, or cancelled when there is none.
fn settled(mut item: Item, reply: Option<&Reply>) -> Item {
    match (&mut item, reply) {
        (Item::Approval { status, answer, .. }, Some(Reply::Option { option, .. })) => {
            (*status, *answer) = (Asked::Answered, Some(option.clone()));
        }
        (
            Item::Question {
                status, answers, ..
            },
            Some(Reply::Answers(given)),
        ) => {
            (*status, *answers) = (Asked::Answered, given.clone());
        }
        (Item::Approval { status, .. } | Item::Question { status, .. }, _) => {
            *status = Asked::Cancelled;
        }
        _ => {}
    }
    item
}

/// The turn's items that come in pieces, the agent's messages and its tool steps, in the order
/// they started, as they are since the store last had them.
#[derive(Default)]
struct Pieces {
    all: Vec<Piece>,
    /// Whether a piece started since they were last written.
    started: bool,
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

    /// Writes each piece that changed since it was last written.
    fn write(&mut self, chat: &Chat) -> Result<()> {
        for piece in self.all.iter_mut().filter(|piece| piece.unwritten) {
            chat.step(Step::Item(piece.item.clone()))?;
            piece.unwritten = false;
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
