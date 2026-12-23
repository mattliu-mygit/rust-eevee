//! The approvals and questions an agent asks the user, for every agent job of a product: a chat's,
//! whose host keeps them in the chat's store ([`crate::host`]), and a job that isn't a chat, such
//! as a review's or a fix's agent, which keeps them in a folder of the product's state with
//! [`Job`]. Both make each request's item, the text the user confirms, and the answer the agent
//! gets with the same code here, so both keep the same guarantees:
//!
//! - **Random ids.** Each request the agent asks is shown as an item ([`Item::Approval`],
//!   [`Item::Question`]) whose id is 128 random bits as hex, so no agent guesses the next one.
//!   An approval offers no option that widens what the agent may do past its level, such as
//!   Devin's "always allow `rm` in this project" (`allow_always`): only the call at hand is
//!   allowed or rejected, and an answer naming a hidden option is refused like any other option
//!   the request doesn't offer.
//! - **Confirmed answers.** The user confirms an answer as a text: who asks (the chat or the
//!   job, by id), its context, what the agent asks, and the answer, guidance included
//!   ([`crate::actions::answer_text`] for a chat's, [`Folder::answer_text`] for a job's), shown by
//!   Prompting Time's confirmation (`--print`). The answer carries that text's fingerprint
//!   (`--expect`, [`crate::actions::answer_apply`], [`Folder::answer_apply`]).
//! - **The request in memory.** The process running the agent holds each request as the agent
//!   asked it, and sends an answer only when its fingerprint is that of the text it makes again
//!   from that copy: an answer the user didn't confirm, one to a request rewritten where it
//!   waits, or one with other guidance than the user saw answers nothing, and the request still
//!   waits.
//! - **Answers wait in the product's state.** A chat's wait in `<state>/chats/`, a job's in
//!   `<state>/approvals/<job>/`, both only the user may open, and the deny list ([`crate::deny`])
//!   refuses every agent writes to both, even before they exist: an agent that could write an
//!   answer could approve its own calls.
//! - **Unanswered is denied.** eevee answers a request still waiting cancelled, which denies
//!   it, when its turn is interrupted or ends; the request's item then reads cancelled.
//!
//! An approval answered with guidance (its option that rejects the call once, with the user's
//! text) rejects the call, then the guidance goes to the agent as the user's next message
//! ([`Answered::Sent`]): a chat's host steers the turn with it, and a job sends it with
//! [`eevee::session::Turn::steer`], or as a turn of its own once the turn has ended.
//!
//! A job's folder:
//!
//! ```text
//! <state>/approvals/       # only the user may open it (0700)
//! └── <job>/               # likewise; the job's id, such as a review's run
//!     ├── <id>.json        # a request the job waits on, as Folder::waiting lists it
//!     │                    # (Pending), written by the job alone
//!     └── <id>.answer      # the user's confirmed answer (store::Given), until the job takes it
//! ```
//!
//! A job runs its agent's turns itself, as it runs them without approvals, and hands each
//! approval or question to its [`Job`], which writes its request and holds it; at each tick it
//! has the job send what the user answered:
//!
//! ```no_run
//! # use eevee::events::Event;
//! # use eevee_chat::approvals::{Answered, Job};
//! # fn review(session: &eevee::session::Session, state: &std::path::Path) -> eevee_chat::Result<()> {
//! let mut approvals = Job::new(state, "20261223T101500Z-4242", Some("Review of example-org/app#12"))?;
//! let turn = session.turn("Review the change.").expect("a turn");
//! loop {
//!     match turn.events().recv_timeout(std::time::Duration::from_millis(250)) {
//!         Ok(Event::TurnEnded { .. }) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
//!         Ok(event) => {
//!             approvals.ask(&turn, &event)?;
//!         }
//!         Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
//!     }
//!     for answered in approvals.answer(&turn)? {
//!         if let Answered::Sent { guidance: Some(text), .. } = answered {
//!             let _ = turn.steer(&text);
//!         }
//!     }
//! }
//! approvals.end_turn();
//! # Ok(())
//! # }
//! ```
//!
//! The product's status lists what waits ([`Folder::waiting`]) for its page, and its confirmed
//! answer action calls [`Folder::answer_text`] for `--print` and [`Folder::answer_apply`] for
//! `--expect`.

use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use eevee::events::{ApprovalKind, Event};
use eevee::session::{Answer, Turn};
use eevee_os::fs::write_atomic;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::format::{Asked, Item};
use crate::store::{Fingerprint, Given, Reply, check_context};
use crate::{ChatId, Error, Result, now_ms, random_hex};

/// The folder of the product's state where its jobs' approvals wait, one folder per job.
pub(crate) const FOLDER: &str = "approvals";

/// Who asks the user to answer a request, as the text the user confirms names it.
#[derive(Clone, Copy)]
pub(crate) enum Asker<'a> {
    Chat(&'a ChatId),
    Job(&'a str),
}

/// The text confirming `reply` to the approval or question `item` that `asker`, whose context is
/// `context`, waits on, as JSON, which the process running the agent makes again from the item
/// it holds to check an answer. Its keys come in a fixed order, `chat` or `job`, and `context`,
/// first. Refused when `reply` doesn't fit `item`: an option it doesn't offer, guidance that is
/// empty or goes with an option that doesn't reject the call once, or answers to a question that
/// are empty or more than its questions.
pub(crate) fn shown(
    asker: Asker,
    context: Option<&str>,
    item: &Item,
    reply: &Reply,
) -> Result<String> {
    let refused = |why: String| Err(Error::refused(format!("nothing answered: {why}")));
    let shown = match (item, reply) {
        (
            Item::Approval {
                id,
                title,
                detail,
                options,
                ..
            },
            Reply::Option { option, guidance },
        ) => {
            let Some(chosen) = options.iter().find(|offered| offered.option_id == *option) else {
                let ids: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
                return refused(format!("{option} isn't one of {}", ids.join(", ")));
            };
            let mut shown = serde_json::json!({
                "request": id,
                "agent_asks": title,
                "detail": detail,
                "answer": chosen.label,
                "option_id": option,
                "kind": chosen.kind,
            });
            if let Some(guidance) = guidance {
                if guidance.trim().is_empty() {
                    return refused("guidance needs the text the agent gets".into());
                }
                if chosen.kind != ApprovalKind::RejectOnce {
                    return refused(format!(
                        "guidance goes with the option that rejects the call once, and {option} doesn't"
                    ));
                }
                shown["guidance"] = guidance.as_str().into();
            }
            shown
        }
        (Item::Question { id, questions, .. }, Reply::Answers(answers)) => {
            if answers.is_empty() || answers.len() > questions.len() {
                return refused(format!(
                    "the agent asks {} questions, and the reply answers {}",
                    questions.len(),
                    answers.len()
                ));
            }
            if answers.iter().any(|answer| answer.trim().is_empty()) {
                return refused("an answer can't be empty".into());
            }
            let answered: Vec<_> = (questions.iter().zip(answers))
                .map(|(question, answer)| {
                    serde_json::json!({"question": question.question, "answer": answer})
                })
                .collect();
            serde_json::json!({"request": id, "agent_asks": answered})
        }
        (Item::Approval { .. }, Reply::Answers(_)) => {
            return refused("an approval is answered with one of its options".into());
        }
        (Item::Question { .. }, Reply::Option { .. }) => {
            return refused("a question is answered with text, one per question".into());
        }
        _ => return refused(format!("{} isn't an approval or a question", item.id())),
    };
    let serde_json::Value::Object(asked) = shown else {
        unreachable!("both arms make an object");
    };
    let mut text = serde_json::Map::new();
    match asker {
        Asker::Chat(chat) => text.insert("chat".into(), chat.as_str().into()),
        Asker::Job(job) => text.insert("job".into(), job.into()),
    };
    if let Some(context) = context {
        text.insert("context".into(), context.into());
    }
    text.extend(asked);
    Ok(serde_json::to_string_pretty(&text).expect("JSON encodes") + "\n")
}

/// What became of an answer the user gave to a request the agent asked ([`Job::answer`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Answered {
    /// The agent got the answer. `item` is the request, answered. `guidance` is the message
    /// that gives the agent the user's guidance, when the answer has some: the call is
    /// rejected, and this goes to the agent next, as the user's message.
    Sent {
        item: Item,
        guidance: Option<String>,
    },
    /// The agent took no answer, such as one whose turn had ended: `item` is the request,
    /// cancelled, and `why` says why, for people.
    NotTaken { item: Item, why: String },
    /// The answer's fingerprint isn't that of the text made from the request as the agent asked
    /// it: one the user didn't confirm, or whose request or guidance changed since. It answered
    /// nothing, and the request still waits.
    NotConfirmed { request: String },
    /// No request the agent asked has the answer's id, such as one an agent wrote where answers
    /// wait. It answered nothing.
    NotAsked { request: String },
}

/// The approvals and questions an agent's turn waits on, held as the agent asked them, which an
/// answer is checked against.
#[derive(Default)]
pub(crate) struct Requests {
    held: Vec<Request>,
}

/// A request the turn waits on: eevee's id for it, and its item as the agent asked it.
struct Request {
    request_id: String,
    item: Item,
}

impl Requests {
    /// The item showing the approval or question `event` asks, which this then holds: a new
    /// random id, waiting, and an approval's options less those that would allow such calls
    /// from then on. None for any other event.
    pub(crate) fn ask(&mut self, event: &Event) -> Result<Option<Item>> {
        let (request_id, item) = match event {
            Event::ApprovalRequested {
                request_id,
                title,
                detail,
                options,
                ..
            } => {
                // Should no allow option be left, the user can only reject.
                let options = (options.iter())
                    .filter(|option| option.kind != ApprovalKind::AllowAlways)
                    .cloned()
                    .collect();
                let item = Item::Approval {
                    id: random_hex(16)?,
                    title: title.clone(),
                    detail: detail.clone(),
                    options,
                    status: Asked::Waiting,
                    answer: None,
                };
                (request_id, item)
            }
            Event::QuestionAsked {
                request_id,
                questions,
            } => {
                let item = Item::Question {
                    id: random_hex(16)?,
                    questions: questions.clone(),
                    status: Asked::Waiting,
                    answers: Vec::new(),
                };
                (request_id, item)
            }
            _ => return Ok(None),
        };
        self.held.push(Request {
            request_id: request_id.clone(),
            item: item.clone(),
        });
        Ok(Some(item))
    }

    /// The item of the request held with the id `id`.
    fn item(&self, id: &str) -> Option<&Item> {
        let held = self.held.iter().find(|request| request.item.id() == id);
        held.map(|request| &request.item)
    }

    /// Sends `turn`'s agent the answer `given` to the request `id` when `given`'s fingerprint is
    /// that of the text `asker`, whose context is `context`, makes from the request as the agent
    /// asked it, and lets the request go; a request the agent took no answer to is cancelled.
    pub(crate) fn answer(
        &mut self,
        turn: &Turn,
        id: &str,
        given: &Given,
        asker: Asker,
        context: Option<&str>,
    ) -> Answered {
        let request = id.to_string();
        let Some(at) = self.held.iter().position(|held| held.item.id() == id) else {
            return Answered::NotAsked { request };
        };
        let confirmed = shown(asker, context, &self.held[at].item, &given.reply)
            .is_ok_and(|text| Fingerprint::of(&text) == given.fingerprint);
        if !confirmed {
            return Answered::NotConfirmed { request };
        }
        let Request { request_id, item } = self.held.remove(at);
        let answer = match &given.reply {
            Reply::Option { option, .. } => Answer::Option(option.clone()),
            Reply::Answers(answers) => Answer::Text(answers.clone()),
        };
        if let Err(error) = turn.respond(&request_id, answer) {
            // So the agent doesn't wait on it still, when it does.
            let _ = turn.respond(&request_id, Answer::Cancel);
            return Answered::NotTaken {
                item: settled(item, None),
                why: format!("The agent took no answer: {}", error.message),
            };
        }
        let guidance = match (&item, &given.reply) {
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
        Answered::Sent {
            item: settled(item, Some(&given.reply)),
            guidance,
        }
    }

    /// Answers the request `id` cancelled, which denies it, and lets it go.
    fn answer_cancelled(&mut self, turn: &Turn, id: &str) {
        if let Some(at) = self.held.iter().position(|held| held.item.id() == id) {
            let request = self.held.remove(at);
            let _ = turn.respond(&request.request_id, Answer::Cancel);
        }
    }

    /// Lets go of every request held, as its turn ends, and returns their items' ids.
    fn clear(&mut self) -> Vec<String> {
        let held = self.held.drain(..);
        held.map(|request| request.item.id().to_string()).collect()
    }
}

/// The approval or question `item` answered with `reply`, or cancelled when there is none.
pub(crate) fn settled(mut item: Item, reply: Option<&Reply>) -> Item {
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

/// An approval or question a job waits on, as [`Folder::waiting`] lists it for the product's
/// page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct Pending {
    /// The request, waiting, as a chat shows it ([`Item::Approval`] or [`Item::Question`]).
    pub item: Item,
    /// What the job is, as the text the user confirms names it ([`Job::new`]).
    pub context: Option<String>,
    /// When the agent asked it, in milliseconds since the Unix epoch.
    #[ts(type = "number")]
    pub asked_at: u64,
}

/// Where one job's approvals and questions wait for the user, `<state>/approvals/<job>/`, as
/// the product's status and its confirmed answer action see it. The job itself holds them with
/// [`Job`].
#[derive(Clone, Debug)]
pub struct Folder {
    path: PathBuf,
    job: String,
}

impl Folder {
    /// The folder of the approvals of `job`, an id of the product's for the job, such as a
    /// review's run, in the product's state folder `state`. Refused unless `job` is 1 to 100
    /// letters, digits, `-`, `_`, and `.`, not starting with `.`, so it names a folder there and
    /// nothing else. It creates nothing.
    pub fn new(state: &Path, job: &str) -> Result<Folder> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
        if job.is_empty() || job.len() > 100 || job.starts_with('.') || !job.bytes().all(plain) {
            return Err(Error::refused(format!(
                "{job:?} isn't a job's id: 1 to 100 letters, digits, -, _, and ., not starting \
                 with ."
            )));
        }
        Ok(Folder {
            path: state.join(FOLDER).join(job),
            job: job.to_string(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The requests the job waits on, oldest first; none when it waits on nothing. Fails on a
    /// request's file that can't be read, which only the job writes.
    pub fn waiting(&self) -> Result<Vec<Pending>> {
        let entries = match fs::read_dir(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries.map_err(|e| failed("read", &self.path, e))?,
        };
        let mut waiting = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| failed("read", &self.path, e))?;
            let name = entry.file_name();
            let id = name.to_str().and_then(|name| name.strip_suffix(".json"));
            if let Some(id) = id.filter(|id| is_id(id)) {
                waiting.extend(self.pending(id)?);
            }
        }
        waiting.sort_by(|one, two| {
            (one.asked_at.cmp(&two.asked_at)).then_with(|| one.item.id().cmp(two.item.id()))
        });
        Ok(waiting)
    }

    /// The text the user confirms to answer `request` (its item's id) with `reply`: the job, its
    /// context, what the agent asks, and the answer, guidance included. Refused when the job
    /// doesn't wait on `request`, or `reply` doesn't fit it, as
    /// [`crate::actions::answer_text`] refuses a chat's.
    pub fn answer_text(&self, request: &str, reply: &Reply) -> Result<String> {
        let pending = self.waits_on(request)?;
        let asker = Asker::Job(&self.job);
        shown(asker, pending.context.as_deref(), &pending.item, reply)
    }

    /// Records the user's answer to `request` with `fingerprint`, the fingerprint
    /// ([`crate::actions::fingerprint`]) of the [`Folder::answer_text`] the user confirmed, for
    /// the job to send, replacing an answer it hasn't taken. Refused when `fingerprint` isn't
    /// one, or the job doesn't wait on `request`.
    pub fn answer_apply(&self, request: &str, reply: Reply, fingerprint: &str) -> Result<()> {
        let fingerprint = (fingerprint.parse())
            .map_err(|e: Error| Error::refused(format!("nothing answered: {}", e.message)))?;
        self.waits_on(request)?;
        let given = Given { reply, fingerprint };
        let json = serde_json::to_string(&given).expect("an answer encodes");
        // A job that lets the request go meanwhile leaves this answer, which nothing reads, until
        // the folder goes ([`Folder::remove`]).
        replace(&self.file(request, ANSWER), json.as_bytes())
    }

    /// Removes the folder with everything in it, such as once every agent of the job has ended,
    /// or as a job starts again after a crash left requests and answers there.
    pub fn remove(&self) -> Result<()> {
        match fs::remove_dir_all(&self.path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(failed("remove", &self.path, e)),
            _ => Ok(()),
        }
    }

    /// The request `id` the job waits on; refused when it waits on none with that id.
    fn waits_on(&self, id: &str) -> Result<Pending> {
        let pending = is_id(id).then(|| self.pending(id)).transpose()?.flatten();
        pending.ok_or_else(|| Error::refused(format!("nothing answered: no request {id} waits")))
    }

    /// The request `id` the job waits on, if it does.
    fn pending(&self, id: &str) -> Result<Option<Pending>> {
        let path = self.file(id, REQUEST);
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            read => read.map_err(|e| failed("read", &path, e))?,
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::failed(format!("{} isn't a request: {e}", path.display())))
    }

    /// The answer the user gave to the request `id`, if any, which leaves the folder: moved
    /// aside first, so an answer written meanwhile stays for the next look. One that can't be
    /// read answers with nothing, which no request takes.
    fn take(&self, id: &str) -> Option<Option<Given>> {
        let (answer, taken) = (self.file(id, ANSWER), self.file(id, TAKEN));
        fs::rename(&answer, &taken).ok()?;
        let given = fs::read_to_string(&taken)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        let _ = fs::remove_file(&taken);
        Some(given)
    }

    /// Writes `pending`, which the job waits on, dropping any answer to it.
    fn ask(&self, pending: &Pending) -> Result<()> {
        let id = pending.item.id();
        let _ = fs::remove_file(self.file(id, ANSWER));
        let json = serde_json::to_string_pretty(pending).expect("a request encodes");
        replace(&self.file(id, REQUEST), json.as_bytes())
    }

    /// Removes the request `id` and its answer; the folder too, once nothing else is in it.
    fn settle(&self, id: &str) {
        for kind in [REQUEST, ANSWER, TAKEN] {
            let _ = fs::remove_file(self.file(id, kind));
        }
        let _ = fs::remove_dir(&self.path);
    }

    fn file(&self, id: &str, kind: &str) -> PathBuf {
        self.path.join(format!("{id}{kind}"))
    }

    /// Makes the folder, and `approvals/` above it, for the user alone.
    fn create(&self) -> Result<()> {
        let approvals = self.path.parent().expect("a job's folder is in approvals/");
        for folder in [approvals, &self.path] {
            (DirBuilder::new().recursive(true).mode(0o700).create(folder))
                .and_then(|()| fs::set_permissions(folder, fs::Permissions::from_mode(0o700)))
                .map_err(|e| failed("create", folder, e))?;
        }
        Ok(())
    }
}

/// A request's file, an answer's, and an answer the job is taking.
const REQUEST: &str = ".json";
const ANSWER: &str = ".answer";
const TAKEN: &str = ".answer.taken";

/// Whether `id` is a request's id, 32 lowercase hex digits, so it names a file in a job's
/// folder and nothing else.
fn is_id(id: &str) -> bool {
    id.len() == 32 && (id.bytes()).all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The approvals and questions of a job that isn't a chat, such as a review's or a fix's agent,
/// in the process running its agent: each request the agent asks is written to the job's
/// [`Folder`] for the user, and held in memory as the agent asked it, which the user's answers
/// are checked against.
///
/// Several of the job's agents, each with a `Job` of its own, may share the job's folder: each
/// reads and removes only its own requests' files.
pub struct Job {
    folder: Folder,
    context: Option<String>,
    requests: Requests,
}

impl Job {
    /// The approvals of `job` (an id [`Folder::new`] takes) in the product's state folder
    /// `state`, whose confirmation names `context`, a line saying what the job is, such as
    /// "Review of example-org/app#12". It creates the job's folder, and `approvals/` above it,
    /// for the user alone. Refused for a context that is only white space, longer than
    /// [`crate::store::CONTEXT_MAX`] characters, or more than one line, as a chat's.
    pub fn new(state: &Path, job: &str, context: Option<&str>) -> Result<Job> {
        check_context(context)?;
        let folder = Folder::new(state, job)?;
        folder.create()?;
        Ok(Job {
            folder,
            context: context.map(str::to_string),
            requests: Requests::default(),
        })
    }

    pub fn folder(&self) -> &Folder {
        &self.folder
    }

    /// Shows the user the approval or question `event` of `turn` asks, writing its request to
    /// the folder, and holds it as asked; returns its item, or none for any other event. A
    /// request that can't be written is denied at once, and the error returned.
    pub fn ask(&mut self, turn: &Turn, event: &Event) -> Result<Option<Item>> {
        let Some(item) = self.requests.ask(event)? else {
            return Ok(None);
        };
        let pending = Pending {
            item: item.clone(),
            context: self.context.clone(),
            asked_at: now_ms(),
        };
        if let Err(error) = self.folder.ask(&pending) {
            self.requests.answer_cancelled(turn, item.id());
            self.folder.settle(item.id());
            return Err(error);
        }
        Ok(Some(item))
    }

    /// Sends `turn`'s agent each answer the user gave to a request held whose fingerprint is
    /// that of the text made from the request as the agent asked it and the job's context, and
    /// lets that request go, its files with it. Every other answer answers nothing: the request
    /// still waits, written again from the copy held. Returns what became of each answer.
    pub fn answer(&mut self, turn: &Turn) -> Result<Vec<Answered>> {
        let ids: Vec<String> = (self.requests.held.iter())
            .map(|request| request.item.id().to_string())
            .collect();
        let mut answered = Vec::new();
        for id in ids {
            let Some(given) = self.folder.take(&id) else {
                continue;
            };
            let asker = Asker::Job(&self.folder.job);
            let context = self.context.as_deref();
            let outcome = match given {
                Some(given) => self.requests.answer(turn, &id, &given, asker, context),
                None => Answered::NotConfirmed {
                    request: id.clone(),
                },
            };
            match &outcome {
                Answered::Sent { .. } | Answered::NotTaken { .. } => self.folder.settle(&id),
                _ => {
                    let item = self.requests.item(&id).expect("a request held").clone();
                    let pending = self.folder.pending(&id).ok().flatten();
                    let pending = Pending {
                        item,
                        context: self.context.clone(),
                        asked_at: pending.map_or_else(now_ms, |pending| pending.asked_at),
                    };
                    self.folder.ask(&pending)?;
                }
            }
            answered.push(outcome);
        }
        Ok(answered)
    }

    /// The turn has ended, which denied every request still waiting: lets each go, its files
    /// with it, and the folder once nothing else is in it. A job that drops does the same.
    pub fn end_turn(&mut self) {
        for id in self.requests.clear() {
            self.folder.settle(&id);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.end_turn();
    }
}

/// Replaces `path` with `contents` at once, its owner's alone ([`write_atomic`]).
fn replace(path: &Path, contents: &[u8]) -> Result<()> {
    write_atomic(path, contents, 0o600).map_err(|e| failed("write", path, e))
}

fn failed(what: &str, path: &Path, error: std::io::Error) -> Error {
    Error::failed(format!("can't {what} {}: {error}", path.display()))
}
