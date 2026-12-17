//! `events-v1`: what a running agent reports, the same for every CLI and for both print mode and
//! sessions. Products' pages render these events; `schema/events-v1.json` documents the JSON, and
//! [`page_types`] renders the TypeScript types in `page-types/events.ts`.
//!
//! On the wire an event is a JSON object whose `type` names the variant in snake_case, such as
//! `{"type": "turn_started", "turn_id": "turn-1"}`. Every field is always present: an empty
//! optional field is `null`, never missing.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// One thing a running agent reported.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    TurnStarted {
        turn_id: String,
    },
    /// A chunk of a message the agent is still writing; the chunks of one `message_id` joined
    /// in order are its text so far.
    MessageDelta {
        message_id: String,
        text: String,
    },
    /// A finished message: its whole text, which replaces the deltas before it.
    Message {
        message_id: String,
        text: String,
    },
    Thinking {
        text: String,
    },
    /// A tool call. The same `step_id` repeats as its status changes; the latest event wins.
    ToolStep {
        step_id: String,
        kind: ToolKind,
        title: String,
        status: StepStatus,
        detail: Option<String>,
        files_changed: Vec<FileChange>,
    },
    /// The agent waits until the user picks one of `options`.
    ApprovalRequested {
        request_id: String,
        title: String,
        detail: Option<String>,
        options: Vec<ApprovalOption>,
    },
    /// The agent waits until the user answers `questions`.
    QuestionAsked {
        request_id: String,
        questions: Vec<Question>,
    },
    /// Progress text for people, such as "Compacting".
    Status {
        text: String,
    },
    /// Tokens used so far in the turn, and their cost when the CLI reports it.
    Usage {
        /// Input tokens, not counting those read from the cache (`cache_read_tokens`), on every
        /// CLI.
        #[ts(type = "number")]
        input_tokens: u64,
        #[ts(type = "number")]
        output_tokens: u64,
        #[ts(type = "number")]
        cache_read_tokens: u64,
        #[ts(type = "number")]
        cache_write_tokens: u64,
        cost_usd: Option<f64>,
    },
    /// The CLI compacted its context, with the summary it kept when it reports one.
    Compacted {
        summary: Option<String>,
    },
    SubAgent {
        agent_id: String,
        title: String,
        status: StepStatus,
    },
    /// The turn's last event.
    TurnEnded {
        reason: EndReason,
        error: Option<String>,
    },
    /// Something the adapter doesn't recognize, kept as the CLI said it rather than dropped.
    /// `source` names the CLI or protocol it came from.
    Raw {
        source: String,
        #[ts(type = "unknown")]
        value: serde_json::Value,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Search,
    Execute,
    Fetch,
    Think,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ApprovalOption {
    pub option_id: String,
    pub label: String,
    pub kind: ApprovalKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// A question for the user: pick from `options` (several when `multiple`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Question {
    pub question: String,
    pub options: Vec<String>,
    pub multiple: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Completed,
    Interrupted,
    Failed,
}

const PAGE_TYPES_HEADER: &str = "// Generated from crates/eevee/src/events.rs by ts-rs; don't edit. Regenerate with\n// `EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events`.\n";

/// `page-types/events.ts`: the TypeScript types of `events-v1`, as ts-rs renders them now.
pub fn page_types() -> String {
    let config = ts_rs::Config::default();
    let declarations = [
        Event::decl(&config),
        ToolKind::decl(&config),
        StepStatus::decl(&config),
        FileChange::decl(&config),
        FileChangeKind::decl(&config),
        ApprovalOption::decl(&config),
        ApprovalKind::decl(&config),
        Question::decl(&config),
        EndReason::decl(&config),
    ];
    let mut out = PAGE_TYPES_HEADER.to_string();
    for declaration in declarations {
        out.push_str("\nexport ");
        out.push_str(&declaration);
        out.push('\n');
    }
    out
}
