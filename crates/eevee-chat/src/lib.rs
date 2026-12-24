//! eevee's chat layer: one way for every product to keep a conversation with an agent on an
//! eevee [`eevee::session::Session`], instead of each product building its own.
//!
//! Three parts run in the product's own processes:
//!
//! - The product's actions call [`actions`]: [`actions::new_chat`] makes a chat holding the
//!   product's own settings (a JSON value, such as which CLI and model it runs) and, if the
//!   product gives one, its context, a line saying what the chat is for, which the text
//!   confirming each answer names,
//!   [`actions::send`] adds the user's message, or queues it while a turn runs,
//!   [`actions::steer`], [`actions::stop`], and the `queue_*` actions change the running turn
//!   and the queue, [`actions::answer_text`] and [`actions::answer_apply`] answer the agent's
//!   approvals and questions once the user has confirmed the answer, [`actions::read`]
//!   returns the chat in the format its page renders ([`format::Chat`],
//!   `bindings/chat-format.ts`), [`actions::read_window`] returns it with only a window of its
//!   items, the newest first and older ones as the page asks ([`format::ChatWindow`]), and
//!   [`actions::list`] returns a page of the product's chats, newest activity first
//!   ([`format::ChatList`]).
//! - A [`store::Store`] keeps every chat. [`store::FileStore`] keeps them as files in the
//!   product's state folder; a product with its own database implements the trait over its
//!   tables. The store is the only place a chat lives: actions and the host share nothing else.
//! - [`host::run`] polls the store, claims each chat with a message waiting, and runs it on a
//!   thread of its own, which keeps the chat's eevee session between messages and writes what
//!   the agent says back to the store. One process at a time hosts a store, the one holding its
//!   host lock ([`store::Store::host_lock`]): the product's long-lived process calls it to serve
//!   while it runs ([`host::Until::Stopped`]), and a command that has sent a message calls it to
//!   serve until the store is idle, if no host does ([`host::Until::Idle`]). The host
//!   takes only what holds for every chat ([`Host`]: how many run at once, how often it polls);
//!   the product's [`Product`] gives each chat's session its own [`Plan`] as it opens (its spec,
//!   tools, how long it lives, what it says) and hears when it closes.
//!
//! - The product's own tools ([`tools`]), which the agent calls without asking, are served
//!   over MCP from the product's binary, with a built-in `propose` that points the user at one
//!   of the page's buttons. A read-only command preset ([`reads`]) and a base deny list
//!   ([`deny`]) set what else runs without asking and what never runs, around the chat's level.
//!   Every session's environment marks the chat's agent ([`eevee_os::agent::AGENT_VAR`]), so a
//!   product's confirmed action can refuse a run the agent started
//!   ([`eevee_os::agent::started_by_agent`]).
//!
//! - The user chooses each chat's AI, model, and effort on the page ([`choice`]), from the lists
//!   [`choices`] reads from each CLI and keeps; [`actions::choices`] returns a list and
//!   [`actions::choose`] changes a chat's model and effort, which its next message runs with.
//!   The product's [`Product::open`] makes the spec run the choice with [`choice::apply`].
//!   [`actions::set_setting`] changes one of the product's own settings in a chat, such as its
//!   level, which its next message runs with the same way.
//!
//! - An agent job that isn't a chat, such as a review's or a fix's agent, which the product runs
//!   on its own session, has its approvals and questions wait for the user's confirmed answer
//!   the same way ([`approvals`]): [`approvals::Job`] writes each to a folder of the product's
//!   state and holds it, and the product's status and answer action read and answer it there
//!   ([`approvals::Folder`]). The chat's host uses the same code for its own.
//!
//! Like the rest of eevee, it is blocking and runs no async runtime.

pub mod actions;
pub mod approvals;
pub mod choice;
pub mod choices;
pub mod deny;
pub mod format;
pub mod host;
mod plan;
pub mod reads;
pub mod store;
pub mod tools;

pub use plan::{Closed, Keep, Opening, Plan, Product};

use std::fmt;
use std::io::Read;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A chat's id: 128 random bits as 32 lowercase hex digits. It names the chat's folder in a
/// [`store::FileStore`], so [`ChatId::from_str`] takes nothing else, such as a path.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChatId(String);

impl ChatId {
    /// A new random id.
    pub fn new() -> Result<ChatId> {
        Ok(ChatId(random_hex(16)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ChatId {
    type Err = Error;

    /// Refused unless `text` is 32 lowercase hex digits.
    fn from_str(text: &str) -> Result<ChatId> {
        let hex = text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if text.len() != 32 || !hex {
            return Err(Error::refused(format!("{text:?} isn't a chat id")));
        }
        Ok(ChatId(text.to_string()))
    }
}

impl fmt::Display for ChatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One host's hold on a store ([`host::run`]): 128 random bits as hex, new each time a host takes
/// the store's host lock. A chat's claim names the host that holds it, and the store refuses another run's writes to the chat's turn
/// ([`store::Change::Host`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostId(String);

impl HostId {
    /// A new random id.
    pub fn new() -> Result<HostId> {
        Ok(HostId(random_hex(16)?))
    }
}

/// What a host runs every chat with; what differs between chats is each one's [`Plan`].
#[derive(Clone, Debug)]
pub struct Host {
    /// How many chats the host runs at once, each holding its session (at least 1). Another
    /// chat with a message waiting waits until a running one ends its turn and gives up its
    /// session.
    pub concurrency: usize,
    /// How often the host checks the store for changes ([`store::Store::changes`]), so a
    /// message waits up to this long for its turn to start: add a wake signal on top of the
    /// polling if a delay people notice ever traces back to it.
    pub poll: Duration,
    /// How long a chat's thread waits for the agent's next event before it checks whether the
    /// host is stopping, and the longest the agent's text waits before it is written to the
    /// store.
    pub tick: Duration,
}

impl Default for Host {
    /// One chat at a time, polling the store every 250 ms, with a 50 ms tick.
    fn default() -> Host {
        Host {
            concurrency: 1,
            poll: Duration::from_millis(250),
            tick: Duration::from_millis(50),
        }
    }
}

/// A failed chat operation: its kind and a message for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
}

/// What kind of failure an [`Error`] is. New kinds may come, so a `match` on it needs a `_` arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// No chat has that id.
    NotFound,
    /// The chat's rules don't allow it now, such as editing a queued message already sent, or
    /// the input isn't valid.
    Refused,
    /// The store failed, such as a file that can't be written; the message says why.
    Failed,
}

impl Error {
    pub fn new(kind: Kind, message: String) -> Error {
        Error { kind, message }
    }

    pub fn not_found(message: String) -> Error {
        Error::new(Kind::NotFound, message)
    }

    pub fn refused(message: String) -> Error {
        Error::new(Kind::Refused, message)
    }

    pub fn failed(message: String) -> Error {
        Error::new(Kind::Failed, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// `bytes` random bytes from `/dev/urandom`, as lowercase hex.
fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut buffer))
        .map_err(|e| Error::failed(format!("can't read /dev/urandom: {e}")))?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

/// A test's temporary folder, named for what it holds, and removed with everything in it once
/// dropped; [`Temp::new`] only names it.
#[cfg(test)]
pub(crate) struct Temp(pub(crate) std::path::PathBuf);

#[cfg(test)]
impl Temp {
    pub(crate) fn new(what: &str) -> Temp {
        let name = format!("eevee-chat-{what}-{}", random_hex(8).unwrap());
        Temp(std::env::temp_dir().join(name))
    }
}

#[cfg(test)]
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}
