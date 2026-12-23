//! `events-v1`: what a running agent reports, the same for every CLI and for both print mode and
//! sessions. Products' pages render these events; `schema/events-v1.json` documents the JSON, and
//! [`page_types`] renders the TypeScript types in `page-types/events.ts`.
//!
//! On the wire an event is a JSON object whose `type` names the variant in snake_case, such as
//! `{"type": "turn_started", "turn_id": "turn-1"}`. Every field is always present: an empty
//! optional field is `null`, never missing.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// One thing a running agent reported. `events-v1` may gain events, so a `match` on it needs a
/// `_` arm.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Event {
    TurnStarted {
        turn_id: String,
        /// The CLI's session id, once it has named one.
        session_id: Option<String>,
        /// The CLI running the turn, when the adapter knows it.
        agent: Option<AgentInfo>,
    },
    /// A chunk of a message the agent is still writing; the chunks of one `message_id` joined
    /// in order, after the text of its last `message` if one came, are its text so far.
    MessageDelta { message_id: String, text: String },
    /// A message's whole text, which replaces the deltas before it: the finished message, or
    /// empty when the CLI starts the message over, as Devin does after a dropped connection,
    /// its deltas then coming again from the start under the same `message_id`.
    Message { message_id: String, text: String },
    Thinking {
        text: String,
        /// The model message the thinking belongs to, when the CLI says so.
        message_id: Option<String>,
    },
    /// What the CLI reports about one model message besides its content: the model that wrote
    /// it and the tokens it used. The same `message_id` may repeat; the latest event wins.
    MessageInfo {
        message_id: String,
        model: Option<String>,
        usage: Option<TokenCounts>,
    },
    /// A message the agent was given during the run, such as a subagent's task. The run's own
    /// prompt isn't repeated this way.
    UserMessage { text: String },
    /// A tool call. The same `step_id` repeats as its status changes; the latest event wins.
    /// `title` and `detail` are for people; `call` is the call as the CLI made it.
    ToolStep {
        step_id: String,
        kind: ToolKind,
        title: String,
        status: StepStatus,
        detail: Option<String>,
        files_changed: Vec<FileChange>,
        call: Option<ToolCall>,
    },
    /// The agent waits until the user picks one of `options`.
    ApprovalRequested {
        request_id: String,
        title: String,
        detail: Option<String>,
        options: Vec<ApprovalOption>,
        /// Set when the agent asks to approve a plan (Cursor's `cursor/create_plan`) rather than
        /// a tool call: the plan's text, empty when it sent none. `null` otherwise.
        plan: Option<String>,
        /// What the agent asks to do, as the CLI names it: Claude's tool (`Bash`); Codex's
        /// request (`command execution`, `input to a running command`, `network access`, `file
        /// change`, `permission request`, `MCP tool call`); an ACP agent's permission rule
        /// (Devin's `cognition.ai/permissionRule`), else its tool call's title. `null` when it
        /// names none.
        operation: Option<String>,
        /// What the request covers, as the source names it: the file Claude's call names, the
        /// file an ACP agent's call touches, Codex's reason (its words, not a path), or the MCP
        /// server whose tool Codex asks to call.
        scope: Option<String>,
        /// The request's particulars, as the source keeps them, `kind` naming their shape:
        /// `{"kind": "commandExecution", "command", "cwd"}`, `{"kind": "networkAccess", "host",
        /// "protocol", "command", "cwd"}`, `{"kind": "fileChange", "changes": [{"path",
        /// "change": {"kind": "add" | "delete" | "update", "move_path"}}], "grant_root",
        /// "reason"}`, `{"kind": "permissionProfile", "cwd", "profile"}`, or `{"kind":
        /// "mcpToolCall", "server", "tool", "arguments"}`; `null` when it has none of these.
        #[ts(type = "unknown")]
        details: serde_json::Value,
    },
    /// The agent waits until the user answers `questions`.
    QuestionAsked {
        request_id: String,
        questions: Vec<Question>,
    },
    /// Progress text for people, such as "Compacting".
    Status { text: String },
    /// Tokens used so far in the turn, and their cost when the CLI reports it.
    Usage {
        #[serde(flatten)]
        tokens: TokenCounts,
        cost_usd: Option<f64>,
    },
    /// How many tokens the conversation's context holds now, and the model's context window
    /// when the CLI says it; the latest event wins. A session reports it as each CLI does:
    /// Claude Code at each turn's end, from the last model call of the turn's own conversation
    /// (its input, cache reads, and cache writes) and the result's `modelUsage` window; Codex
    /// after each model call (`thread/tokenUsage/updated`: the last call's `totalTokens` and
    /// `modelContextWindow`); an ACP agent at each `usage_update` (`used` and `size`), else at
    /// the turn's end from the prompt's `usage` (its input with cache reads, which counts every
    /// model call of the turn, so it can be more than the context holds), with no window. A
    /// [`Event::Compacted`] after it means the context shrank, to a size the next one says.
    ContextSize {
        #[ts(type = "number")]
        used_tokens: u64,
        #[ts(type = "number | null")]
        window_tokens: Option<u64>,
    },
    /// The CLI compacted its context, with the summary it kept when it reports one.
    Compacted {
        summary: Option<String>,
        /// The CLI's id of the session or thread that compacted.
        native_id: Option<String>,
        /// The compaction's id, as the source keys it: Claude's compact boundary's `uuid`;
        /// Codex's `[turn id, item id]` as JSON, such as `["turn-1","item-2"]`.
        boundary_id: Option<String>,
    },
    /// A subagent, launched by a tool call; `call` is that call as the CLI made it. The same
    /// `agent_id` repeats as its status changes; the latest event wins.
    SubAgent {
        agent_id: String,
        title: String,
        status: StepStatus,
        call: Option<ToolCall>,
        /// The CLI's id of the item that reported it: Claude's tool call, Codex's
        /// `collabAgentToolCall` or `subAgentActivity` item; `null` for a thread Codex started.
        native_item_id: Option<String>,
        /// Its status as the CLI names it, when it names one: Codex's `pendingInit`, `running`,
        /// `interrupted`, `completed`, `errored`, `shutdown`, or `notFound`.
        native_status: Option<String>,
    },
    /// An event from inside the subagent `agent_id`.
    SubAgentEvent {
        agent_id: String,
        #[ts(as = "Event")]
        event: Box<Event>,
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

/// The CLI running a turn: its name in transcripts, and the version it reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AgentInfo {
    pub name: String,
    pub version: Option<String>,
}

/// Tokens a model message, a turn, or a run used: [`Event::MessageInfo`]'s, [`Event::Usage`]'s
/// (its fields beside the event's own on the wire), and [`crate::once::Usage`]'s.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TokenCounts {
    /// Input tokens, not counting those read from the cache (`cache_read_tokens`), on every CLI.
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub cache_read_tokens: u64,
    #[ts(type = "number")]
    pub cache_write_tokens: u64,
}

/// A tool call as the CLI made it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
pub struct ToolCall {
    /// The model message that made the call, when the CLI says so.
    pub message_id: Option<String>,
    /// The tool's name, as the CLI names it.
    pub name: String,
    /// The call's arguments, as the CLI gave them.
    #[ts(type = "unknown")]
    pub input: serde_json::Value,
    /// The result's text, once there is one.
    pub output: Option<String>,
    /// What the CLI says about the result besides its text, such as an exit code.
    #[ts(type = "unknown")]
    pub outcome: Option<serde_json::Value>,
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
    /// The question's id: Codex's question id or Claude's question text (which Claude keys its
    /// answers by), which [`crate::session::Answer::Answers`] names it by; or Cursor's question
    /// id, else its place in the list from 0, which Cursor's text answers don't need.
    pub id: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multiple: bool,
}

/// One of a question's options: the id the CLI gave it (its label when the CLI gives none) and
/// its label. An answer may name either.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct QuestionOption {
    pub option_id: String,
    pub label: String,
}

/// Options a CLI names only by their labels, each label its id.
pub(crate) fn labelled(labels: Vec<String>) -> Vec<QuestionOption> {
    labels
        .into_iter()
        .map(|label| QuestionOption {
            option_id: label.clone(),
            label,
        })
        .collect()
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
        AgentInfo::decl(&config),
        TokenCounts::decl(&config),
        ToolCall::decl(&config),
        ToolKind::decl(&config),
        StepStatus::decl(&config),
        FileChange::decl(&config),
        FileChangeKind::decl(&config),
        ApprovalOption::decl(&config),
        ApprovalKind::decl(&config),
        Question::decl(&config),
        QuestionOption::decl(&config),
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
