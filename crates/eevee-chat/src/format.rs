//! Format 1: the chat as [`crate::actions::read`] returns it and the product's page renders it,
//! a window of its items as [`crate::actions::read_window`] returns it ([`ChatWindow`]), and the
//! list of chats [`crate::actions::list`] returns ([`ChatList`]).
//! `bindings/chat-format.ts` holds its TypeScript types, with those of the model lists
//! ([`crate::choices::Choices`]), a chat's choice ([`crate::choice::Choice`]), and a job's
//! request ([`crate::approvals::Pending`]), generated with
//! ts-rs; a unit test fails when they drift. A page refuses a `format` it doesn't know rather than misread it, so a change
//! that an older page would misread raises [`FORMAT`]; adding an item kind or a status doesn't.

use eevee::events::{ApprovalOption, EndReason, Question, StepStatus, ToolKind};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::ChatId;

/// The format [`Chat::format`] says.
pub const FORMAT: u32 = 1;

/// A chat: its status, everything said in it, in order, and the messages queued to go next.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct Chat {
    /// The format's number, [`FORMAT`]: 1.
    pub format: u32,
    #[ts(type = "string")]
    pub id: ChatId,
    pub status: Status,
    pub items: Vec<Item>,
    /// The messages the user sent while a turn waited or ran, front first: the front one is
    /// the next turn's once the turn ends, unless the queue is held.
    pub queue: Vec<QueueItem>,
    /// Whether the queue waits for the user: after a stop, or a turn that ended any way but
    /// completed or steered, until the user resumes it or steers.
    pub queue_held: bool,
    /// How full the session's context is, as its agent last said, and the tokens its turns used
    /// ([`ContextTokens`]); `null` until a turn's agent has said either. A page shows it as how
    /// far the chat is from its next compaction.
    pub context: Option<ContextTokens>,
}

/// A window of a chat ([`crate::actions::read_window`]): the chat as [`Chat`] holds it, its
/// queue, status, and context whole, but its items only some of them, oldest first, as a long
/// chat's page shows its newest items first and older ones as the user asks. Its JSON is a
/// [`Chat`]'s with four fields more, so a page that renders a chat renders a window.
///
/// An item's seq is its place in the chat's items, from 0, which it keeps as it changes
/// ([`crate::store::Window`]): `items[i]`'s is `first_seq + i`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct ChatWindow {
    #[serde(flatten)]
    pub chat: Chat,
    /// The seq of the window's first item, `items[0]`; for an empty window, the seq its first
    /// item would have had. A page passes it as `before` to read the window before this one.
    #[ts(type = "number")]
    pub first_seq: u64,
    /// Whether the chat has items before this window's: `first_seq` is above 0.
    pub has_older: bool,
    /// Whether the chat has items after this window's last: an older window has, and so has
    /// one read `after` a seq that stopped at its limit.
    pub has_newer: bool,
    /// How many items the chat has in all, which is the seq of the next item it gets.
    #[ts(type = "number")]
    pub total: u64,
}

/// How many tokens a chat's context holds, as its agent says after each model call or turn
/// ([`eevee::events::Event::ContextSize`]), where it compacts, and the tokens its turns used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ContextTokens {
    /// Tokens the context holds now; 0 right after the agent compacted it, or when it said its
    /// turn's usage but not yet the context's size, until it says the size.
    #[ts(type = "number")]
    pub used: u64,
    /// The model's context window, when the agent has said it.
    #[ts(type = "number | null")]
    pub window: Option<u64>,
    /// The size at which the agent compacts the context: the budget the session opened with
    /// (the chat's choice's `context_budget`, the product's, or the default for a model whose
    /// window is 1 000 000 tokens or more, [`crate::choice::default_budget`]); `null` when the
    /// session set none and the CLI compacts at its own size.
    #[ts(type = "number | null")]
    pub compacts_at: Option<u64>,
    /// The tokens of the last turn whose agent said its usage ([`eevee::events::Event::Usage`]):
    /// the latest the turn said, as each says the turn's usage so far; `null` until a turn has
    /// said. A turn that said none leaves the one before.
    pub last_turn: Option<Tokens>,
    /// The tokens of every turn of the chat that said its usage, added up.
    pub turns_total: Tokens,
}

/// Tokens a turn, or the chat's turns, used, as the agent says them: each is 0 when its CLI
/// doesn't say it, as an ACP agent that reports no cache writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Tokens {
    /// Input tokens not read from the cache.
    #[ts(type = "number")]
    pub input: u64,
    /// Input tokens read from the cache.
    #[ts(type = "number")]
    pub cache_read: u64,
    /// Input tokens written to the cache.
    #[ts(type = "number")]
    pub cache_write: u64,
    #[ts(type = "number")]
    pub output: u64,
}

impl Tokens {
    /// Each count of `self` and `more` added, stopping at `u64::MAX`.
    pub fn plus(self, more: Tokens) -> Tokens {
        Tokens {
            input: self.input.saturating_add(more.input),
            cache_read: self.cache_read.saturating_add(more.cache_read),
            cache_write: self.cache_write.saturating_add(more.cache_write),
            output: self.output.saturating_add(more.output),
        }
    }
}

impl From<&eevee::events::TokenCounts> for Tokens {
    fn from(counts: &eevee::events::TokenCounts) -> Tokens {
        Tokens {
            input: counts.input_tokens,
            cache_read: counts.cache_read_tokens,
            cache_write: counts.cache_write_tokens,
            output: counts.output_tokens,
        }
    }
}

/// Where the chat's turn is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Status {
    /// No turn runs or waits; the user may send a message.
    Idle,
    /// The user's message waits for the host to start its turn.
    Waiting,
    /// The agent's turn runs.
    Running,
    /// The agent's turn waits for the user to answer an approval or a question.
    NeedsYou,
    /// The user stopped or steered the running turn, which ends once the agent has stopped.
    Stopping,
}

impl Status {
    /// Whether a turn of the agent's is live: it runs, waits on the user, or is stopping, so its
    /// agent may still write to the chat.
    pub fn is_live(self) -> bool {
        matches!(self, Status::Running | Status::NeedsYou | Status::Stopping)
    }
}

/// A message waiting in the chat's queue. It keeps its id when it becomes the user's item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct QueueItem {
    pub id: String,
    pub text: String,
}

/// One thing said in the chat. Each has an id, unique in its chat, which stays the same as the
/// item changes, such as an answer the agent is still writing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Item {
    /// The user's message, and when it was sent, in milliseconds since the Unix epoch.
    User {
        id: String,
        text: String,
        #[ts(type = "number")]
        at: u64,
    },
    /// A message of the agent's: its text so far, and whether the agent is still writing it.
    Assistant {
        id: String,
        text: String,
        streaming: bool,
    },
    /// A tool call of the agent's, such as a command it runs or a file it reads: its kind of
    /// tool, what it does and more about it when the agent says, both for people, where it is,
    /// and when the chat first saw it, in milliseconds since the Unix epoch. It is written
    /// again, under the same id, as its status changes. A call its turn ended before its CLI
    /// said it finished keeps the last status the CLI reported, such as running.
    Step {
        id: String,
        tool: ToolKind,
        title: String,
        detail: Option<String>,
        status: StepStatus,
        #[ts(type = "number")]
        started_at: u64,
    },
    /// The agent asks the user to approve a call, such as a command: what it asks, more about
    /// it when the agent says, the options to answer with, and the option the user chose, once
    /// answered. The id is 128 random bits as hex.
    Approval {
        id: String,
        title: String,
        detail: Option<String>,
        options: Vec<ApprovalOption>,
        status: Asked,
        answer: Option<String>,
    },
    /// The agent asks the user `questions`, and the user's answers, one per question in order,
    /// once answered. The id is 128 random bits as hex.
    Question {
        id: String,
        questions: Vec<Question>,
        status: Asked,
        answers: Vec<String>,
    },
    /// A card the agent put in the chat with the built-in `propose` tool
    /// ([`crate::tools::serve`]), pointing the user at one of the page's own buttons: what it
    /// proposes, why, and the button's `target`, which the product's page reads. It runs
    /// nothing: the button does, as the user presses it, and confirms it if it asks to.
    Proposal {
        id: String,
        title: String,
        body: String,
        target: String,
    },
    /// A word from the chat itself rather than the agent, such as why a turn ended.
    Note { id: String, text: String },
    /// The end of a turn: how it ended, and why it failed, when it did.
    Ended {
        id: String,
        reason: EndReason,
        error: Option<String>,
    },
}

/// A page of the product's chats, newest activity first ([`crate::actions::list`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct ChatList {
    pub chats: Vec<ChatSummary>,
    /// The cursor to pass as `before` for the next page; `null` on the last page.
    pub next: Option<String>,
}

/// One chat in a [`ChatList`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct ChatSummary {
    #[ts(type = "string")]
    pub id: ChatId,
    /// The first line of the user's first message that isn't blank, cut to
    /// [`crate::store::TITLE_MAX`] characters with `…` after a cut; before a message is sent,
    /// the chat's context; else `null`.
    pub title: Option<String>,
    /// When the chat was made, in milliseconds since the Unix epoch.
    #[ts(type = "number")]
    pub started_at: u64,
    /// When the chat last got an item, else when it was made, in milliseconds since the Unix
    /// epoch.
    #[ts(type = "number")]
    pub last_at: u64,
    /// The AI its settings name (`ai`), such as `claude`; `null` when they name none.
    pub ai: Option<String>,
    /// The model its settings name (`model`); `null` for the CLI's or the product's default.
    pub model: Option<String>,
    pub status: Status,
    /// How many messages the user has sent in it; queued ones count once sent.
    pub messages: u32,
}

/// Where an approval or a question is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// The agent waits for the user's answer.
    Waiting,
    /// The agent got the user's answer.
    Answered,
    /// The agent took it as denied, with no answer of the user's: the user stopped the turn,
    /// the turn ended first, or the agent took no answer.
    Cancelled,
}

impl Item {
    pub fn id(&self) -> &str {
        match self {
            Item::User { id, .. }
            | Item::Assistant { id, .. }
            | Item::Step { id, .. }
            | Item::Approval { id, .. }
            | Item::Question { id, .. }
            | Item::Proposal { id, .. }
            | Item::Note { id, .. }
            | Item::Ended { id, .. } => id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::Pending;
    use crate::choice::Choice;
    use crate::choices::{Ai, Choices, ModelFamily, ModelOption};
    use eevee::events::{ApprovalKind, QuestionOption};

    const HEADER: &str = "// Generated from crates/eevee-chat/src/format.rs, choices.rs, choice.rs, and approvals.rs by\n// ts-rs; don't edit. Regenerate with `EEVEE_WRITE_CHAT_TYPES=1 cargo test -p eevee-chat --lib`.\n";

    #[test]
    fn the_chat_format_types_are_current() {
        let config = ts_rs::Config::default();
        let mut fresh = HEADER.to_string();
        for declaration in [
            Chat::decl(&config),
            ChatWindow::decl(&config),
            ChatList::decl(&config),
            ChatSummary::decl(&config),
            Status::decl(&config),
            QueueItem::decl(&config),
            ContextTokens::decl(&config),
            Tokens::decl(&config),
            Item::decl(&config),
            Asked::decl(&config),
            ToolKind::decl(&config),
            StepStatus::decl(&config),
            ApprovalOption::decl(&config),
            ApprovalKind::decl(&config),
            Question::decl(&config),
            QuestionOption::decl(&config),
            EndReason::decl(&config),
            Ai::decl(&config),
            Choices::decl(&config),
            ModelFamily::decl(&config),
            ModelOption::decl(&config),
            Choice::decl(&config),
            Pending::decl(&config),
        ] {
            fresh.push_str("\nexport ");
            fresh.push_str(&declaration);
            fresh.push('\n');
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("bindings/chat-format.ts");
        if std::env::var_os("EEVEE_WRITE_CHAT_TYPES").is_some() {
            std::fs::write(&path, &fresh).unwrap();
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            current == fresh,
            "bindings/chat-format.ts is stale; run `EEVEE_WRITE_CHAT_TYPES=1 cargo test -p eevee-chat --lib`"
        );
    }

    #[test]
    fn an_item_reads_as_its_kind_and_fields() {
        let item = Item::Ended {
            id: "e1".into(),
            reason: EndReason::Failed,
            error: Some("no".into()),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "ended", "id": "e1", "reason": "failed", "error": "no"})
        );
        assert_eq!(serde_json::from_value::<Item>(json).unwrap(), item);
    }
}
