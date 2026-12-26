//! Where chats live: the [`Store`] trait, the rules every change follows ([`Change::apply`]),
//! and [`FileStore`], which keeps chats as files in the product's state folder.
//!
//! A store keeps each chat as its [`Head`] (its settings, context, status, claim, session id and
//! workdir, queue, and the [`Summary`] a list of chats shows) and its
//! items, which only grow: an item that changes, such as an answer the agent is still writing,
//! is added again with the same id and replaces the earlier one where it stood. Each
//! [`Store::update`] is one step of the chat's rules, made atomically: the store reads the head,
//! runs [`Change::apply`] on it, adds the items it returns, and saves the head, all under one
//! lock or transaction, so the product's actions and the host never see half a step.

#[cfg(feature = "contract")]
pub mod contract;

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use eevee::events::EndReason;
use eevee_os::fs::write_atomic;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::choice::{CHOICE_KEYS, Choice, DEVIN_EFFORT, check_budget};
use crate::choices::Ai;
use crate::format::{ContextTokens, Item, QueueItem, Status};
use crate::{ChatId, Error, HostId, Result, now_ms, random_hex};

/// Storage for chats, shared by the product's actions and its host, which may run in different
/// processes. Every write is atomic, and every write moves [`Store::changes`].
///
/// A store's tests check it keeps these rules with `contract::suite` (feature `contract`).
pub trait Store: Send + Sync {
    /// A new idle chat holding the product's `settings` and `context`, its head made by
    /// [`Head::new`], whose refusal it returns unchanged, with nothing written.
    fn create(&self, settings: serde_json::Value, context: Option<String>) -> Result<ChatId>;
    /// The chat's head and its items, each item at its latest; `NotFound` for an unknown chat.
    fn read(&self, chat: &ChatId) -> Result<Stored>;
    /// The chat's head and the items of `window` ([`Window::range`]), each at its latest;
    /// `NotFound` for an unknown chat. The default reads the whole chat ([`Store::read`]) and
    /// keeps the window's items; a store that can read fewer items overrides it, returning the
    /// same.
    fn read_window(&self, chat: &ChatId, window: &Window) -> Result<StoredWindow> {
        let Stored { head, items } = self.read(chat)?;
        let total = items.len() as u64;
        let range = window.range(total);
        let items = (items.into_iter())
            .skip(range.start as usize)
            .take((range.end - range.start) as usize)
            .collect();
        Ok(StoredWindow {
            head,
            items,
            first_seq: range.start,
            total,
        })
    }
    /// The chat's head alone, without its items, which the host reads at every step of a turn;
    /// `NotFound` for an unknown chat.
    fn head(&self, chat: &ChatId) -> Result<Head>;
    /// Makes `change` to the chat: reads its head, runs [`Change::apply`], adds the items it
    /// returns in order, and saves the head, atomically. `apply`'s error is returned unchanged,
    /// with nothing written.
    fn update(&self, chat: &ChatId, change: Change) -> Result<()>;
    /// The chats a host has to look at, each with its head: those claimed, and those whose
    /// status isn't [`Status::Idle`].
    fn active(&self) -> Result<Vec<(ChatId, Head)>>;
    /// Every chat, each with its head, in no particular order, for a list of chats
    /// ([`crate::actions::list`]). A chat whose head can't be read is left out rather than
    /// failing the list.
    fn list(&self) -> Result<Vec<(ChatId, Head)>>;
    /// Claims the chat for `host` if no host holds it, and says whether it did.
    fn claim(&self, chat: &ChatId, host: &HostId) -> Result<bool>;
    /// A number that changes on every write to any chat, which the host polls.
    fn changes(&self) -> Result<u64>;
    /// The file whose exclusive lock the host serving this store holds ([`crate::host::run`]),
    /// so two hosts never serve it: the same path in every process that opens the store, on
    /// this machine's disk, such as one beside the store's database. The host creates it, for
    /// the user alone, when it is missing.
    fn host_lock(&self) -> PathBuf;
}

/// Everything a store keeps of a chat but its items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Head {
    /// The product's own settings, as [`Store::create`] got them.
    pub settings: serde_json::Value,
    /// A line saying what the chat is for, such as the user's request it works on, which the
    /// text the user confirms an answer with names ([`crate::actions::answer_text`]). Set once,
    /// as [`Store::create`] got it.
    pub context: Option<String>,
    pub status: Status,
    /// The host run that holds the chat, if one does.
    pub claim: Option<HostId>,
    /// The agent's session id, once the chat's session has started, which the next session
    /// resumes.
    pub session_id: Option<String>,
    /// The working folder of the session's last turn, once one has started: when the session
    /// resumes in another, the host tells the agent so ([`crate::host`]).
    pub workdir: Option<PathBuf>,
    /// The messages waiting for their turn, front first ([`crate::format::Chat::queue`]).
    pub queue: Vec<QueueItem>,
    /// Whether the queue waits for the user ([`crate::format::Chat::queue_held`]).
    pub queue_held: bool,
    /// The approvals and questions the running turn waits on, oldest first, each with the
    /// answer the user gave and the host hasn't taken yet.
    pub waiting: Vec<Waiting>,
    /// Whether the turn is stopping for a steer ([`Change::Steer`]) rather than a stop: the
    /// queue's front is the steered message, which an agent that takes a message into its running
    /// turn takes instead of stopping ([`Step::Steered`]).
    pub steering: bool,
    /// What a list of chats shows of it, kept as items are added ([`Change::apply`]).
    pub summary: Summary,
    /// How full the session's context is, as its agent last said ([`Step::Context`]); `None`
    /// until it has said.
    pub context_tokens: Option<ContextTokens>,
}

/// What a list of chats shows of one ([`crate::format::ChatSummary`]), kept on its head so a
/// list reads heads alone, never items.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// When the chat was made, in milliseconds since the Unix epoch.
    pub started_at: u64,
    /// When the chat last got an item, such as a message or a step of the agent's, else when
    /// it was made, in milliseconds since the Unix epoch.
    pub last_at: u64,
    /// The first line of the user's first message that isn't blank ([`title`]), once one is
    /// sent.
    pub title: Option<String>,
    /// How many messages the user has sent: a queued message counts once it is sent.
    pub messages: u32,
}

/// The most characters of a message a chat's title keeps ([`title`]).
pub const TITLE_MAX: usize = 80;

impl Summary {
    /// A new chat's, made at `at`.
    fn new(at: u64) -> Summary {
        Summary {
            started_at: at,
            last_at: at,
            title: None,
            messages: 0,
        }
    }

    /// Notes `items`, added at `at`: the chat's latest activity, and the user's messages.
    fn add(&mut self, items: &[Item], at: u64) {
        if items.is_empty() {
            return;
        }
        self.last_at = at;
        for item in items {
            if let Item::User { text, .. } = item {
                self.messages += 1;
                if self.title.is_none() {
                    self.title = title(text);
                }
            }
        }
    }
}

/// A chat's title from the user's message `text`: its first line that isn't blank, trimmed, cut
/// to [`TITLE_MAX`] characters with `…` after a cut; `None` for a blank message.
pub fn title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    if line.chars().count() <= TITLE_MAX {
        return Some(line.to_string());
    }
    let cut: String = line.chars().take(TITLE_MAX).collect();
    Some(format!("{}…", cut.trim_end()))
}

/// An approval or a question the running turn waits on ([`Step::Ask`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    /// Its item's id.
    pub id: String,
    /// The user's answer, until the host takes it.
    pub answer: Option<Given>,
}

/// An answer the user gave ([`Change::Answer`]): the reply, and the fingerprint of the text the
/// user confirmed ([`crate::actions::answer_text`]). The host sends the reply only when the
/// fingerprint is that of the text it makes from the request it holds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Given {
    pub reply: Reply,
    pub fingerprint: Fingerprint,
}

/// The fingerprint of a text the user confirmed: its SHA-256 as 64 lowercase hex digits, as
/// Prompting Time's confirm actions make it ([`crate::actions::fingerprint`]). Parsing or
/// decoding anything else is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Fingerprint(String);

impl Fingerprint {
    /// `text`'s fingerprint.
    pub(crate) fn of(text: &str) -> Fingerprint {
        Fingerprint(format!("{:x}", Sha256::digest(text)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Fingerprint {
    type Err = Error;

    fn from_str(text: &str) -> Result<Fingerprint> {
        let hex = (text.bytes()).all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if text.len() != 64 || !hex {
            return Err(Error::refused(format!(
                "{text:?} isn't a fingerprint: 64 lowercase hex digits"
            )));
        }
        Ok(Fingerprint(text.to_string()))
    }
}

impl TryFrom<String> for Fingerprint {
    type Error = Error;

    fn try_from(text: String) -> Result<Fingerprint> {
        text.parse()
    }
}

impl From<Fingerprint> for String {
    fn from(fingerprint: Fingerprint) -> String {
        fingerprint.0
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the user answers an approval or a question with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// One of an approval's options, by its id. With `guidance`, the option must reject the
    /// call once, and the guidance then runs next as the user's message, steering the turn.
    Option {
        option: String,
        guidance: Option<String>,
    },
    /// A question's answers, one per question in order, or fewer, which answer the first ones.
    Answers(Vec<String>),
}

/// The most characters a chat's context has ([`Head::new`]): a short line, which a
/// confirmation dialog shows whole.
pub const CONTEXT_MAX: usize = 200;

impl Head {
    /// A new chat's head: idle, unclaimed, no session yet, nothing queued. Refused when
    /// `context` is only white space, longer than [`CONTEXT_MAX`] characters, or holds a control
    /// character, such as a line break.
    pub fn new(settings: serde_json::Value, context: Option<String>) -> Result<Head> {
        check_context(context.as_deref())?;
        Ok(Head {
            settings,
            context,
            status: Status::Idle,
            claim: None,
            session_id: None,
            workdir: None,
            queue: Vec::new(),
            queue_held: false,
            waiting: Vec::new(),
            steering: false,
            summary: Summary::new(now_ms()),
            context_tokens: None,
        })
    }

    /// Makes `message` the user's item of the turn the chat then waits to run.
    fn run(&mut self, message: QueueItem) -> Item {
        self.status = Status::Waiting;
        Item::User {
            id: message.id,
            text: message.text,
            at: now_ms(),
        }
    }

    /// Runs the queue's front message next, if there is one.
    fn next(&mut self) -> Option<Item> {
        if self.queue.is_empty() {
            return None;
        }
        let front = self.queue.remove(0);
        Some(self.run(front))
    }

    /// Ends the turn as `reason` says: the chat is idle, and the approvals and questions it
    /// waited on wait no more. Returns the ended item, then, when the turn `moves_on` and the
    /// queue isn't held, the user's item of the queue's front message, which runs next. A turn
    /// that doesn't move on holds the queue; an empty queue holds nothing.
    fn end_turn(
        &mut self,
        reason: EndReason,
        error: Option<String>,
        moves_on: bool,
    ) -> Result<Vec<Item>> {
        self.queue_held = (self.queue_held || !moves_on) && !self.queue.is_empty();
        self.status = Status::Idle;
        self.waiting.clear();
        self.steering = false;
        let mut items = vec![Item::Ended {
            id: random_hex(8)?,
            reason,
            error,
        }];
        if !self.queue_held {
            items.extend(self.next());
        }
        Ok(items)
    }

    /// Where the queued message `id` is; refused when none is queued, such as one already sent.
    fn queued(&self, id: &str) -> Result<usize> {
        (self.queue.iter().position(|message| message.id == id)).ok_or_else(|| {
            Error::refused(format!("no message {id} is queued; it was sent or removed"))
        })
    }
}

/// Refused when `context`, a chat's or a job's ([`crate::approvals::Job`]), is only white space,
/// longer than [`CONTEXT_MAX`] characters, or holds a control character, such as a line break.
pub(crate) fn check_context(context: Option<&str>) -> Result<()> {
    if let Some(text) = context
        && (text.trim().is_empty()
            || text.chars().count() > CONTEXT_MAX
            || text.chars().any(char::is_control))
    {
        return Err(Error::refused(format!(
            "a context is one line of 1 to {CONTEXT_MAX} characters, and {text:?} isn't"
        )));
    }
    Ok(())
}

/// The note of a turn that ended because its host stopped, cleanly or by a crash.
pub(crate) const STOPPED: &str = "The plugin stopped during this turn, so it stopped.";

/// A new note item saying `text`.
pub(crate) fn note(text: &str) -> Result<Item> {
    Ok(Item::Note {
        id: random_hex(8)?,
        text: text.to_string(),
    })
}

/// A chat as [`Store::read`] returns it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub head: Head,
    pub items: Vec<Item>,
}

/// The most items a window holds ([`Window::range`]); a larger limit reads as this.
pub const WINDOW_MAX: usize = 500;

/// The limit a product's `chat-read` takes when the page names none: the newest 80 items, as
/// Prompting Time's own timeline first shows.
pub const WINDOW_DEFAULT: usize = 80;

/// Which of a chat's items a windowed read returns ([`Store::read_window`],
/// [`crate::actions::read_window`]), by their seqs.
///
/// An item's seq is its place in the chat's items, from 0: the chat's first item is 0, the next
/// 1, and so on. Items only grow, and an item that changes keeps its place, as it keeps its id
/// ([`crate::store`]), so an item's seq never changes, and every seq below the chat's count of
/// items names one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Only items before this seq, the newest `limit` of them; with neither this nor `after`,
    /// the newest `limit` items of the chat.
    pub before: Option<u64>,
    /// Only items after this seq, the oldest `limit` of them, for a page that has the items up
    /// to this one and wants those added since.
    pub after: Option<u64>,
    /// The most items the window holds, from 1; more than [`WINDOW_MAX`] reads as
    /// [`WINDOW_MAX`].
    pub limit: usize,
}

impl Window {
    /// The newest `limit` items of the chat.
    pub fn newest(limit: usize) -> Window {
        Window {
            before: None,
            after: None,
            limit,
        }
    }

    /// The seqs of the window's items in a chat of `total` items: with `after`, the oldest
    /// `limit` after it; else the newest `limit` before `before`, or before the end. A `before`
    /// past the end reads as the end, and an `after` at or past the last item gives an empty
    /// window at the end. With both, `after` wins; [`crate::actions::read_window`] refuses both.
    pub fn range(&self, total: u64) -> std::ops::Range<u64> {
        let limit = self.limit.min(WINDOW_MAX) as u64;
        match self.after {
            Some(after) => {
                let start = after.saturating_add(1).min(total);
                start..start.saturating_add(limit).min(total)
            }
            None => {
                let end = self.before.unwrap_or(total).min(total);
                end.saturating_sub(limit)..end
            }
        }
    }
}

/// A window of a chat as [`Store::read_window`] returns it: the head, the window's items, oldest
/// first, the seq of the first ([`Window`]), and how many items the chat has in all.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredWindow {
    pub head: Head,
    pub items: Vec<Item>,
    /// The seq of `items[0]`, each item after it one more; for an empty window, the seq its
    /// first item would have had.
    pub first_seq: u64,
    /// The chat's count of items, which is the seq of the next item it gets.
    pub total: u64,
}

/// One step of a chat's rules ([`Store::update`]). A step about a queued message names it by
/// its id; one the queue no longer holds, as it has been sent or removed, is refused.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// The user sends `text`: an idle chat runs it next, adding the user's item and waiting for
    /// a host; any other chat queues it at the back. Refused for empty text.
    Send { text: String },
    /// The user steers the chat: the message goes to the front of the queue, and the queue is no
    /// longer held. An idle chat runs it next; a running turn, or one waiting on the user, is
    /// stopping for the steer ([`Head::steering`]), and the message runs once its agent has
    /// stopped, unless the agent takes it into the running turn ([`Step::Steered`]); a waiting
    /// chat runs it after the waiting message.
    Steer(Steer),
    /// The user stops the chat: a running turn, or one waiting on the user, is stopping, and the
    /// queue is held until the user resumes it or steers. A waiting message is dropped with a
    /// note, the queue behind it held. A turn stopping for a steer stops instead, its queue,
    /// the steered message first, held. An idle chat stays as it is.
    Stop,
    /// The user changes a queued message's text. Refused for empty text.
    QueueEdit { id: String, text: String },
    /// The user drops a queued message; an empty queue is no longer held.
    QueueRemove { id: String },
    /// The user answers the approval or question `request` (its item's id), which the host
    /// takes at its next poll, replacing an answer it hasn't taken. Refused unless the chat's
    /// turn waits on that request.
    Answer { request: String, given: Given },
    /// The user lets a held queue go: an idle chat runs its front message next.
    QueueResume,
    /// The agent's `propose` tool ([`crate::tools::serve`]) adds a proposal item. Refused
    /// unless a turn runs, waits on the user, or is stopping, so a tool server, which a host
    /// doesn't hold, writes only into the turn whose agent called it; refused for an empty
    /// title or target.
    Propose {
        title: String,
        body: String,
        target: String,
    },
    /// The user chooses the chat's model, effort, and context budget
    /// ([`crate::actions::choose`]): its settings' `model`, `effort`, and `context_budget`
    /// become the choice's, each removed when the choice names none, for the host to run from
    /// the next turn. Settings with no `ai`, as a chat made before choices has, whose AI the
    /// product recorded elsewhere, take the choice's `ai` too, so the product's choice names
    /// the AI the chat runs; an `ai` the settings hold is never changed. Refused unless the
    /// settings' `ai` is the choice's or absent, as a chat keeps its AI, for settings that
    /// aren't an object, for an effort on Devin, and for a budget the AI doesn't take
    /// ([`crate::choice::check_budget`]).
    Choose(Choice),
    /// The product sets its own setting `key` in the chat's settings
    /// ([`crate::actions::set_setting`]) to `value`, or removes it for `null`, for the host to
    /// run from the next turn. Refused for a key a choice holds ([`CHOICE_KEYS`]), which only
    /// [`Change::Choose`] changes, and for settings that aren't an object.
    Set {
        key: String,
        value: serde_json::Value,
    },
    /// A host that starts takes the chat from the host that held it, which has stopped: the
    /// claim is released, and a turn left running, waiting on the user, or stopping ends with a
    /// note, the queue held, and its approvals and questions with it. A waiting message stays
    /// waiting, for this host to run.
    Recover,
    /// A step of the turn the host run `host` runs: refused unless `host` holds the chat's
    /// claim, so a host that lost its claim writes nothing.
    Host { host: HostId, step: Step },
}

/// The message a [`Change::Steer`] runs next.
#[derive(Clone, Debug, PartialEq)]
pub enum Steer {
    /// The queued message with this id.
    Queued(String),
    /// A new message with this text, refused when empty.
    Text(String),
}

/// A host's step in a chat it holds ([`Change::Host`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Starts the waiting message's turn: refused unless the chat is waiting; it runs.
    Start,
    /// Records the session id the chat's session runs.
    Session(String),
    /// Records the working folder the chat's session runs its turn in ([`Head::workdir`]).
    Workdir(PathBuf),
    /// Records how full the session's context is ([`Head::context_tokens`]).
    Context(ContextTokens),
    /// Adds an item, or replaces the one with its id.
    Item(Item),
    /// The running turn takes the steered message, the queue's front, whose id this is, as the
    /// user's message of the turn: refused unless the turn is stopping for a steer
    /// ([`Head::steering`]) of that message. The message leaves the queue as a user item, and
    /// the turn runs on, or waits on the user while a request still waits.
    Steered(String),
    /// Adds the approval or question `item`, which the turn waits on: a running turn then
    /// waits on the user. Refused for any other item.
    Ask(Item),
    /// Replaces the approval or question `item` with its answered or cancelled form: the turn
    /// no longer waits on it, and once nothing else waits, a turn waiting on the user runs on.
    /// Refused for any other item.
    Settle(Item),
    /// Drops `given`, the answer to `request` the host won't send, unless the user has replaced
    /// it since, and adds a note saying `why`. The request still waits.
    Discard {
        request: String,
        given: Given,
        why: String,
    },
    /// Ends the turn as `reason` says, adding an ended item; the approvals and questions it
    /// waited on wait no more, and read as cancelled. The queue's front message runs
    /// next after a turn that completed, or one a steer stopped, unless the queue is held. Any
    /// other end, such as a failure, an interrupt the user didn't ask for, or an error, holds
    /// the queue, as a stop does; otherwise the chat is idle.
    End {
        reason: EndReason,
        error: Option<String>,
    },
    /// Gives up the claim.
    Release,
}

impl Change {
    /// Makes the change to `head` and returns the items to add, in order, noting them in its
    /// [`Summary`]; refused when the chat's rules don't allow it now, with `head` unchanged.
    pub fn apply(self, head: &mut Head) -> Result<Vec<Item>> {
        let items = self.rules(head)?;
        head.summary.add(&items, now_ms());
        Ok(items)
    }

    /// [`Change::apply`] but for the summary.
    fn rules(self, head: &mut Head) -> Result<Vec<Item>> {
        match self {
            Change::Send { text } => {
                let message = QueueItem {
                    id: random_hex(8)?,
                    text: some_text(text)?,
                };
                if head.status == Status::Idle {
                    return Ok(vec![head.run(message)]);
                }
                head.queue.push(message);
                Ok(Vec::new())
            }
            Change::Steer(steer) => {
                let message = match steer {
                    Steer::Queued(id) => {
                        let at = head.queued(&id)?;
                        head.queue.remove(at)
                    }
                    Steer::Text(text) => QueueItem {
                        id: random_hex(8)?,
                        text: some_text(text)?,
                    },
                };
                head.queue.insert(0, message);
                head.queue_held = false;
                match head.status {
                    Status::Idle => Ok(head.next().into_iter().collect()),
                    Status::Running | Status::NeedsYou => {
                        head.status = Status::Stopping;
                        head.steering = true;
                        Ok(Vec::new())
                    }
                    _ => Ok(Vec::new()),
                }
            }
            Change::Stop => match head.status {
                Status::Waiting => {
                    head.status = Status::Idle;
                    head.queue_held = !head.queue.is_empty();
                    Ok(vec![note("Stopped before the agent read this message.")?])
                }
                Status::Running | Status::NeedsYou => {
                    head.status = Status::Stopping;
                    head.queue_held = true;
                    Ok(Vec::new())
                }
                Status::Stopping if head.steering => {
                    head.steering = false;
                    head.queue_held = true;
                    Ok(Vec::new())
                }
                _ => Ok(Vec::new()),
            },
            Change::QueueEdit { id, text } => {
                let text = some_text(text)?;
                let at = head.queued(&id)?;
                head.queue[at].text = text;
                Ok(Vec::new())
            }
            Change::QueueRemove { id } => {
                let at = head.queued(&id)?;
                head.queue.remove(at);
                head.queue_held &= !head.queue.is_empty();
                Ok(Vec::new())
            }
            Change::QueueResume => {
                head.queue_held = false;
                if head.status == Status::Idle {
                    return Ok(head.next().into_iter().collect());
                }
                Ok(Vec::new())
            }
            Change::Propose {
                title,
                body,
                target,
            } => {
                if !head.status.is_live() {
                    return Err(Error::refused(
                        "nothing proposed: no turn of the agent's runs".into(),
                    ));
                }
                if title.trim().is_empty() || target.trim().is_empty() {
                    return Err(Error::refused(
                        "nothing proposed: a proposal needs a title and a target".into(),
                    ));
                }
                Ok(vec![Item::Proposal {
                    id: random_hex(8)?,
                    title,
                    body,
                    target,
                }])
            }
            Change::Answer { request, given } => {
                let waiting = (head.waiting.iter_mut())
                    .find(|waiting| waiting.id == request)
                    .filter(|_| head.status == Status::NeedsYou)
                    .ok_or_else(|| {
                        Error::refused(format!("nothing answered: no request {request} waits"))
                    })?;
                waiting.answer = Some(given);
                Ok(Vec::new())
            }
            Change::Choose(choice) => {
                let settings = (head.settings.as_object_mut()).ok_or_else(|| {
                    Error::refused("nothing chosen: this chat's settings aren't an object".into())
                })?;
                // Settings with no `ai`, a chat's from before choices, take the choice's;
                // one they name is the chat's for good.
                if let Some(ai) = settings.get("ai") {
                    let ai = ai.as_str();
                    if ai != Some(choice.ai.name()) {
                        return Err(Error::refused(match ai {
                            Some(ai) => format!(
                                "this chat runs {ai}; start a new chat to run {}",
                                choice.ai.name()
                            ),
                            None => "this chat's settings hold an ai that names no AI".into(),
                        }));
                    }
                }
                if choice.ai == Ai::Devin && choice.effort.is_some() {
                    return Err(Error::refused(DEVIN_EFFORT.into()));
                }
                if let Some(why) =
                    (choice.context_budget).and_then(|tokens| check_budget(choice.ai, tokens))
                {
                    return Err(Error::refused(why));
                }
                let budget = choice.context_budget.map(serde_json::Value::from);
                settings
                    .entry("ai")
                    .or_insert_with(|| choice.ai.name().into());
                for (key, value) in [
                    ("model", choice.model.map(serde_json::Value::from)),
                    ("effort", choice.effort.map(serde_json::Value::from)),
                    ("context_budget", budget),
                ] {
                    match value {
                        Some(value) => settings.insert(key.into(), value),
                        None => settings.remove(key),
                    };
                }
                Ok(Vec::new())
            }
            Change::Set { key, value } => {
                if CHOICE_KEYS.contains(&key.as_str()) {
                    return Err(Error::refused(format!(
                        "nothing set: a chat's {key} is chosen, not set"
                    )));
                }
                let settings = (head.settings.as_object_mut()).ok_or_else(|| {
                    Error::refused("nothing set: this chat's settings aren't an object".into())
                })?;
                match value {
                    serde_json::Value::Null => settings.remove(&key),
                    value => settings.insert(key, value),
                };
                Ok(Vec::new())
            }
            Change::Recover => {
                head.claim = None;
                if !head.status.is_live() {
                    return Ok(Vec::new());
                }
                let mut items = vec![note(STOPPED)?];
                items.extend(head.end_turn(EndReason::Interrupted, None, false)?);
                Ok(items)
            }
            Change::Host { host, step } => {
                if head.claim.as_ref() != Some(&host) {
                    return Err(Error::refused("this host doesn't hold the chat".into()));
                }
                match step {
                    Step::Start if head.status != Status::Waiting => {
                        Err(Error::refused("no message is waiting".into()))
                    }
                    Step::Start => {
                        head.status = Status::Running;
                        Ok(Vec::new())
                    }
                    Step::Session(id) => {
                        head.session_id = Some(id);
                        Ok(Vec::new())
                    }
                    Step::Workdir(folder) => {
                        head.workdir = Some(folder);
                        Ok(Vec::new())
                    }
                    Step::Context(tokens) => {
                        head.context_tokens = Some(tokens);
                        Ok(Vec::new())
                    }
                    Step::Item(item) => Ok(vec![item]),
                    Step::Steered(id) => {
                        let front = head.queue.first().map(|message| message.id.as_str());
                        if !head.steering
                            || head.status != Status::Stopping
                            || front != Some(id.as_str())
                        {
                            return Err(Error::refused(format!(
                                "the turn isn't stopping for a steer of {id}"
                            )));
                        }
                        let message = head.queue.remove(0);
                        head.steering = false;
                        head.status = if head.waiting.is_empty() {
                            Status::Running
                        } else {
                            Status::NeedsYou
                        };
                        Ok(vec![Item::User {
                            id: message.id,
                            text: message.text,
                            at: now_ms(),
                        }])
                    }
                    Step::Ask(item) | Step::Settle(item)
                        if !matches!(item, Item::Approval { .. } | Item::Question { .. }) =>
                    {
                        Err(Error::refused(format!(
                            "{} isn't an approval or a question",
                            item.id()
                        )))
                    }
                    Step::Ask(item) => {
                        head.waiting.push(Waiting {
                            id: item.id().to_string(),
                            answer: None,
                        });
                        if head.status == Status::Running {
                            head.status = Status::NeedsYou;
                        }
                        Ok(vec![item])
                    }
                    Step::Settle(item) => {
                        head.waiting.retain(|waiting| waiting.id != item.id());
                        if head.status == Status::NeedsYou && head.waiting.is_empty() {
                            head.status = Status::Running;
                        }
                        Ok(vec![item])
                    }
                    Step::Discard {
                        request,
                        given,
                        why,
                    } => {
                        let answered = (head.waiting.iter_mut())
                            .find(|waiting| waiting.id == request)
                            .filter(|waiting| waiting.answer.as_ref() == Some(&given));
                        if let Some(waiting) = answered {
                            waiting.answer = None;
                        }
                        Ok(vec![note(&why)?])
                    }
                    Step::End { reason, error } => {
                        // A stop already held the queue, and a steer's stop moves on to the
                        // steered message.
                        let steered =
                            reason == EndReason::Interrupted && head.status == Status::Stopping;
                        let moves_on =
                            error.is_none() && (reason == EndReason::Completed || steered);
                        head.end_turn(reason, error, moves_on)
                    }
                    Step::Release => {
                        head.claim = None;
                        Ok(Vec::new())
                    }
                }
            }
        }
    }
}

/// `text`, refused when it is only white space.
fn some_text(text: String) -> Result<String> {
    if text.trim().is_empty() {
        return Err(Error::refused("a message needs some text".into()));
    }
    Ok(text)
}

/// Chats as files in a product's state folder:
///
/// ```text
/// <state>/chats/     # only the user may open it (0700)
/// ├── .lock          # every operation holds an exclusive flock on it
/// ├── .host          # the host serving the store holds an exclusive flock on it
/// ├── .changes       # the change counter, a decimal number, replaced whole on each write
/// ├── .active/       # an empty file named by each chat that is claimed or not idle
/// └── <chat-id>/
///     ├── chat.json  # the head, with answers the host hasn't taken, replaced whole on each write
///     └── items.jsonl  # one item per line, appended; a later line with an item's id replaces it
/// ```
///
/// The agent's approvals wait in these files, so the product keeps its agents from writing its
/// state folder, as an agent that could write an answer could approve its own calls.
///
/// One flock serializes every operation on every chat, the product's actions' and its host's.
/// Each holds it for a few small reads and writes, so a page re-reading a long chat delays the
/// host's next write by that read. Lock per chat if that delay ever shows.
///
/// A read of a window ([`Store::read_window`]) reads all of `items.jsonl`, as an item's seq is the
/// place of its first line, and any later line may replace any item, so neither which items a
/// window holds nor their seqs are known before every line is seen; it can't start from the
/// end. It decodes only each line's id, skipping the rest without keeping it, then decodes
/// only the window's items, each from its latest line. So a window of a long chat costs one
/// read of the file and a pass over its bytes, not decoding, holding, or sending every item;
/// [`Store::read`] makes the same pass and decodes every item. An index of each item's lines
/// beside the file would let a window read only its own lines, if the pass ever shows.
///
/// [`Store::active`], which the host calls at each poll that finds a change, reads only the
/// chats `.active/` names, not every chat the store has kept. Each save of a head, under the
/// lock, adds the chat's file there before writing an active head and removes it after writing
/// an idle one, so a crash between the two leaves a file too many, never one too few;
/// [`Store::active`] removes a file whose chat it finds idle and unclaimed.
#[derive(Clone, Debug)]
pub struct FileStore {
    chats: PathBuf,
}

impl FileStore {
    /// The store in `state`'s `chats/` folder, which it creates with `.active/` in it, for the user
    /// alone.
    ///
    /// Opening a store that is there writes nothing: the folder's mode is set only when it isn't
    /// already 0700, as a change of mode is a change to the folder, which a product's page that
    /// re-reads on every change to the state folder, as Prompting Time's does, would read as one
    /// more reason to read again, opening the store again.
    pub fn new(state: &Path) -> Result<FileStore> {
        use std::os::unix::fs::PermissionsExt;
        let chats = state.join("chats");
        fs::create_dir_all(&chats).map_err(|e| failed("create", &chats, e))?;
        let found = fs::metadata(&chats).map_err(|e| failed("read", &chats, e))?;
        if found.permissions().mode() & 0o7777 != 0o700 {
            fs::set_permissions(&chats, fs::Permissions::from_mode(0o700))
                .map_err(|e| failed("protect", &chats, e))?;
        }
        let active = chats.join(ACTIVE);
        fs::create_dir_all(&active).map_err(|e| failed("create", &active, e))?;
        Ok(FileStore { chats })
    }

    /// The chat's file in `.active/`.
    fn marker(&self, chat: &ChatId) -> PathBuf {
        self.chats.join(ACTIVE).join(chat.as_str())
    }

    /// The chat's folder, where a product may keep the chat's session transcripts
    /// (`transcript/`, as its spec's `transcript_dir`).
    pub fn folder(&self, chat: &ChatId) -> PathBuf {
        self.chats.join(chat.as_str())
    }

    /// An exclusive flock on `.lock`, held until the file drops and closes.
    fn lock(&self) -> Result<File> {
        use std::os::fd::AsRawFd;
        let path = self.chats.join(".lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| failed("open", &path, e))?;
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(failed("lock", &path, std::io::Error::last_os_error()));
        }
        Ok(file)
    }

    /// The chat's head, read from `chat.json` alone, under a lock the caller holds.
    fn read_head(&self, chat: &ChatId) -> Result<Head> {
        let path = self.folder(chat).join("chat.json");
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::not_found(format!("no chat {chat}")));
            }
            read => read.map_err(|e| failed("read", &path, e))?,
        };
        serde_json::from_str(&text)
            .map_err(|e| Error::failed(format!("{} isn't a chat: {e}", path.display())))
    }

    /// Saves the chat's head, and its file in `.active/` with it: added before an active head,
    /// removed after an idle one, so `.active/` never misses an active chat.
    fn save(&self, chat: &ChatId, head: &Head) -> Result<()> {
        let marker = self.marker(chat);
        let active = is_active(head);
        if active {
            File::create(&marker).map_err(|e| failed("create", &marker, e))?;
        }
        let json = serde_json::to_string_pretty(head).expect("a head encodes");
        replace(&self.folder(chat).join("chat.json"), json.as_bytes())?;
        if !active {
            unmark(&marker)?;
        }
        Ok(())
    }

    fn append(&self, chat: &ChatId, items: &[Item]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let path = self.folder(chat).join("items.jsonl");
        let mut lines = String::new();
        for item in items {
            lines.push_str(&serde_json::to_string(item).expect("an item encodes"));
            lines.push('\n');
        }
        // One write per change. A process killed mid-change doesn't split it; a full disk or a
        // power loss can leave a partial last line, which `read` then refuses: drop a partial
        // last line in `read` if that is ever seen.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(lines.as_bytes()))
            .map_err(|e| failed("write", &path, e))
    }

    /// The chat's items in `window`, each decoded from its latest line, the seq of the first,
    /// and the chat's count of items, under a lock the caller holds. Every line's id is
    /// decoded, to place each item; only the window's latest lines are decoded whole.
    fn items(&self, chat: &ChatId, window: Option<&Window>) -> Result<(Vec<Item>, u64, u64)> {
        let path = self.folder(chat).join("items.jsonl");
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            read => read.map_err(|e| failed("read", &path, e))?,
        };
        let bad = |n: usize, e: serde_json::Error| {
            Error::failed(format!("{} line {}: {e}", path.display(), n + 1))
        };
        // Each item's latest line, with its number, by seq.
        let mut latest: Vec<(usize, &str)> = Vec::new();
        let mut at: HashMap<std::borrow::Cow<'_, str>, usize> = HashMap::new();
        for (n, line) in text.lines().enumerate() {
            let id = serde_json::from_str::<Line<'_>>(line)
                .map_err(|e| bad(n, e))?
                .id;
            match at.get(id.as_ref()) {
                Some(&seq) => latest[seq] = (n, line),
                None => {
                    at.insert(id, latest.len());
                    latest.push((n, line));
                }
            }
        }
        let total = latest.len() as u64;
        let range = window.map_or(0..total, |window| window.range(total));
        let items = latest[range.start as usize..range.end as usize]
            .iter()
            .map(|&(n, line)| serde_json::from_str(line).map_err(|e| bad(n, e)))
            .collect::<Result<Vec<Item>>>()?;
        Ok((items, range.start, total))
    }

    /// Moves the change counter on, under the lock.
    fn bump(&self) -> Result<()> {
        let next = self.changes()? + 1;
        replace(&self.chats.join(".changes"), next.to_string().as_bytes())
    }
}

impl Store for FileStore {
    fn create(&self, settings: serde_json::Value, context: Option<String>) -> Result<ChatId> {
        let head = Head::new(settings, context)?;
        let _lock = self.lock()?;
        let chat = ChatId::new()?;
        let folder = self.folder(&chat);
        fs::create_dir(&folder).map_err(|e| failed("create", &folder, e))?;
        self.save(&chat, &head)?;
        self.bump()?;
        Ok(chat)
    }

    fn read(&self, chat: &ChatId) -> Result<Stored> {
        let _lock = self.lock()?;
        let head = self.read_head(chat)?;
        let (items, _, _) = self.items(chat, None)?;
        Ok(Stored { head, items })
    }

    /// Reads all of `items.jsonl`, decoding only the window's items whole ([`FileStore`]).
    fn read_window(&self, chat: &ChatId, window: &Window) -> Result<StoredWindow> {
        let _lock = self.lock()?;
        let head = self.read_head(chat)?;
        let (items, first_seq, total) = self.items(chat, Some(window))?;
        Ok(StoredWindow {
            head,
            items,
            first_seq,
            total,
        })
    }

    fn head(&self, chat: &ChatId) -> Result<Head> {
        let _lock = self.lock()?;
        self.read_head(chat)
    }

    fn update(&self, chat: &ChatId, change: Change) -> Result<()> {
        let _lock = self.lock()?;
        let mut head = self.read_head(chat)?;
        let items = change.apply(&mut head)?;
        // Items first: a crash before the head is saved leaves an item the head doesn't know
        // of yet, rather than a head that names a message no item holds.
        self.append(chat, &items)?;
        self.save(chat, &head)?;
        self.bump()
    }

    fn active(&self) -> Result<Vec<(ChatId, Head)>> {
        let _lock = self.lock()?;
        let mut active = Vec::new();
        for chat in ids(&self.chats.join(ACTIVE))? {
            let head = self.read_head(&chat)?;
            if is_active(&head) {
                active.push((chat, head));
            } else {
                // Left by a crash between saving the head and removing its file.
                unmark(&self.marker(&chat))?;
            }
        }
        active.sort_by(|(one, _), (two, _)| one.cmp(two));
        Ok(active)
    }

    /// Reads every chat's head, each a small file, under the lock: a list of N chats delays the
    /// host's next write by N such reads.
    fn list(&self) -> Result<Vec<(ChatId, Head)>> {
        let _lock = self.lock()?;
        let mut chats = Vec::new();
        for chat in ids(&self.chats)? {
            // A folder whose head is missing (a crash during create) or can't be read is left
            // out.
            let Ok(head) = self.read_head(&chat) else {
                continue;
            };
            chats.push((chat, head));
        }
        Ok(chats)
    }

    fn claim(&self, chat: &ChatId, host: &HostId) -> Result<bool> {
        let _lock = self.lock()?;
        let mut head = self.read_head(chat)?;
        if head.claim.is_some() {
            return Ok(false);
        }
        head.claim = Some(host.clone());
        self.save(chat, &head)?;
        self.bump()?;
        Ok(true)
    }

    fn changes(&self) -> Result<u64> {
        let path = self.chats.join(".changes");
        match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
            read => read
                .map_err(|e| failed("read", &path, e))?
                .trim()
                .parse()
                .map_err(|e| Error::failed(format!("{}: {e}", path.display()))),
        }
    }

    fn host_lock(&self) -> PathBuf {
        self.chats.join(".host")
    }
}

/// A line of `items.jsonl` as a window's pass reads it: its item's id alone, borrowed from the
/// line when it holds no escape, the rest of the line skipped unkept.
#[derive(Deserialize)]
struct Line<'a> {
    #[serde(borrow)]
    id: std::borrow::Cow<'a, str>,
}

/// The folder in `chats/` holding a file for each chat that is claimed or not idle.
const ACTIVE: &str = ".active";

/// Whether a host has to look at the chat ([`Store::active`]).
fn is_active(head: &Head) -> bool {
    head.claim.is_some() || head.status != Status::Idle
}

/// The chats `folder` names, leaving out every other entry, such as `.lock`, `.changes`, and a
/// write's temporary files.
fn ids(folder: &Path) -> Result<Vec<ChatId>> {
    let entries = fs::read_dir(folder).map_err(|e| failed("read", folder, e))?;
    let mut chats = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| failed("read", folder, e))?;
        if let Some(chat) = entry.file_name().to_str().and_then(|n| n.parse().ok()) {
            chats.push(chat);
        }
    }
    Ok(chats)
}

/// Removes the file `marker`, if it is there.
fn unmark(marker: &Path) -> Result<()> {
    match fs::remove_file(marker) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(failed("remove", marker, e)),
        _ => Ok(()),
    }
}

/// Replaces `path` with `contents` at once, its owner's alone ([`write_atomic`]).
fn replace(path: &Path, contents: &[u8]) -> Result<()> {
    write_atomic(path, contents, 0o600).map_err(|e| failed("replace", path, e))
}

fn failed(what: &str, path: &Path, error: std::io::Error) -> Error {
    Error::failed(format!("can't {what} {}: {error}", path.display()))
}
