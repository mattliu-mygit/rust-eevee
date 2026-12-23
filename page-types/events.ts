// Generated from crates/eevee/src/events.rs by ts-rs; don't edit. Regenerate with
// `EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events`.

export type Event = { "type": "turn_started", turn_id: string, 
/**
 * The CLI's session id, once it has named one.
 */
session_id: string | null, 
/**
 * The CLI running the turn, when the adapter knows it.
 */
agent: AgentInfo | null, } | { "type": "message_delta", message_id: string, text: string, } | { "type": "message", message_id: string, text: string, } | { "type": "thinking", text: string, 
/**
 * The model message the thinking belongs to, when the CLI says so.
 */
message_id: string | null, } | { "type": "message_info", message_id: string, model: string | null, usage: TokenCounts | null, } | { "type": "user_message", text: string, } | { "type": "tool_step", step_id: string, kind: ToolKind, title: string, status: StepStatus, detail: string | null, files_changed: Array<FileChange>, call: ToolCall | null, } | { "type": "approval_requested", request_id: string, title: string, detail: string | null, options: Array<ApprovalOption>, 
/**
 * Set when the agent asks to approve a plan (Cursor's `cursor/create_plan`) rather than
 * a tool call: the plan's text, empty when it sent none. `null` otherwise.
 */
plan: string | null, 
/**
 * What the agent asks to do, as the CLI names it: Claude's tool (`Bash`); Codex's
 * request (`command execution`, `input to a running command`, `network access`, `file
 * change`, `permission request`, `MCP tool call`); an ACP agent's permission rule
 * (Devin's `cognition.ai/permissionRule`), else its tool call's title. `null` when it
 * names none.
 */
operation: string | null, 
/**
 * What the request covers, as the source names it: the file Claude's call names, the
 * file an ACP agent's call touches, Codex's reason (its words, not a path), or the MCP
 * server whose tool Codex asks to call.
 */
scope: string | null, 
/**
 * The request's particulars, as the source keeps them, `kind` naming their shape:
 * `{"kind": "commandExecution", "command", "cwd"}`, `{"kind": "networkAccess", "host",
 * "protocol", "command", "cwd"}`, `{"kind": "fileChange", "changes": [{"path",
 * "change": {"kind": "add" | "delete" | "update", "move_path"}}], "grant_root",
 * "reason"}`, `{"kind": "permissionProfile", "cwd", "profile"}`, or `{"kind":
 * "mcpToolCall", "server", "tool", "arguments"}`; `null` when it has none of these.
 */
details: unknown, } | { "type": "question_asked", request_id: string, questions: Array<Question>, } | { "type": "status", text: string, } | { "type": "usage", cost_usd: number | null, 
/**
 * Input tokens, not counting those read from the cache (`cache_read_tokens`), on every CLI.
 */
input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, } | { "type": "context_size", used_tokens: number, window_tokens: number | null, } | { "type": "compacted", summary: string | null, 
/**
 * The CLI's id of the session or thread that compacted.
 */
native_id: string | null, 
/**
 * The compaction's id, as the source keys it: Claude's compact boundary's `uuid`;
 * Codex's `[turn id, item id]` as JSON, such as `["turn-1","item-2"]`.
 */
boundary_id: string | null, } | { "type": "sub_agent", agent_id: string, title: string, status: StepStatus, call: ToolCall | null, 
/**
 * The CLI's id of the item that reported it: Claude's tool call, Codex's
 * `collabAgentToolCall` or `subAgentActivity` item; `null` for a thread Codex started.
 */
native_item_id: string | null, 
/**
 * Its status as the CLI names it, when it names one: Codex's `pendingInit`, `running`,
 * `interrupted`, `completed`, `errored`, `shutdown`, or `notFound`.
 */
native_status: string | null, } | { "type": "sub_agent_event", agent_id: string, event: Event, } | { "type": "turn_ended", reason: EndReason, error: string | null, } | { "type": "raw", source: string, value: unknown, };

export type AgentInfo = { name: string, version: string | null, };

export type TokenCounts = { 
/**
 * Input tokens, not counting those read from the cache (`cache_read_tokens`), on every CLI.
 */
input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, };

export type ToolCall = { 
/**
 * The model message that made the call, when the CLI says so.
 */
message_id: string | null, 
/**
 * The tool's name, as the CLI names it.
 */
name: string, 
/**
 * The call's arguments, as the CLI gave them.
 */
input: unknown, 
/**
 * The result's text, once there is one.
 */
output: string | null, 
/**
 * What the CLI says about the result besides its text, such as an exit code.
 */
outcome: unknown, };

export type ToolKind = "read" | "edit" | "search" | "execute" | "fetch" | "think" | "other";

export type StepStatus = "pending" | "running" | "completed" | "failed";

export type FileChange = { path: string, kind: FileChangeKind, };

export type FileChangeKind = "added" | "modified" | "deleted" | "renamed";

export type ApprovalOption = { option_id: string, label: string, kind: ApprovalKind, };

export type ApprovalKind = "allow_once" | "allow_always" | "reject_once" | "reject_always";

export type Question = { 
/**
 * The question's id: Codex's question id or Claude's question text (which Claude keys its
 * answers by), which [`crate::session::Answer::Answers`] names it by; or Cursor's question
 * id, else its place in the list from 0, which Cursor's text answers don't need.
 */
id: string, question: string, options: Array<QuestionOption>, multiple: boolean, };

export type QuestionOption = { option_id: string, label: string, };

export type EndReason = "completed" | "interrupted" | "failed";
