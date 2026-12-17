// Generated from crates/eevee/src/events.rs by ts-rs; don't edit. Regenerate with
// `EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events`.

export type Event = { "type": "turn_started", turn_id: string, } | { "type": "message_delta", message_id: string, text: string, } | { "type": "message", message_id: string, text: string, } | { "type": "thinking", text: string, } | { "type": "tool_step", step_id: string, kind: ToolKind, title: string, status: StepStatus, detail: string | null, files_changed: Array<FileChange>, } | { "type": "approval_requested", request_id: string, title: string, detail: string | null, options: Array<ApprovalOption>, } | { "type": "question_asked", request_id: string, questions: Array<Question>, } | { "type": "status", text: string, } | { "type": "usage", 
/**
 * Input tokens, not counting those read from the cache (`cache_read_tokens`), on every
 * CLI.
 */
input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, cost_usd: number | null, } | { "type": "compacted", summary: string | null, } | { "type": "sub_agent", agent_id: string, title: string, status: StepStatus, } | { "type": "turn_ended", reason: EndReason, error: string | null, } | { "type": "raw", source: string, value: unknown, };

export type ToolKind = "read" | "edit" | "search" | "execute" | "fetch" | "think" | "other";

export type StepStatus = "pending" | "running" | "completed" | "failed";

export type FileChange = { path: string, kind: FileChangeKind, };

export type FileChangeKind = "added" | "modified" | "deleted" | "renamed";

export type ApprovalOption = { option_id: string, label: string, kind: ApprovalKind, };

export type ApprovalKind = "allow_once" | "allow_always" | "reject_once" | "reject_always";

export type Question = { question: string, options: Array<string>, multiple: boolean, };

export type EndReason = "completed" | "interrupted" | "failed";
