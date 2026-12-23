// Generated from crates/eevee-chat/src/format.rs by ts-rs; don't edit. Regenerate with
// `EEVEE_WRITE_CHAT_TYPES=1 cargo test -p eevee-chat --lib`.

export type Chat = { 
/**
 * The format's number, [`FORMAT`]: 1.
 */
format: number, id: string, status: Status, items: Array<Item>, 
/**
 * The messages the user sent while a turn waited or ran, front first: the front one is
 * the next turn's once the turn ends, unless the queue is held.
 */
queue: Array<QueueItem>, 
/**
 * Whether the queue waits for the user: after a stop, or a turn that ended any way but
 * completed or steered, until the user resumes it or steers.
 */
queue_held: boolean, };

export type Status = "idle" | "waiting" | "running" | "needs_you" | "stopping";

export type QueueItem = { id: string, text: string, };

export type Item = { "kind": "user", id: string, text: string, at: number, } | { "kind": "assistant", id: string, text: string, streaming: boolean, } | { "kind": "step", id: string, tool: ToolKind, title: string, detail: string | null, status: StepStatus, started_at: number, } | { "kind": "approval", id: string, title: string, detail: string | null, options: Array<ApprovalOption>, status: Asked, answer: string | null, } | { "kind": "question", id: string, questions: Array<Question>, status: Asked, answers: Array<string>, } | { "kind": "proposal", id: string, title: string, body: string, target: string, } | { "kind": "note", id: string, text: string, } | { "kind": "ended", id: string, reason: EndReason, error: string | null, };

export type Asked = "waiting" | "answered" | "cancelled";

export type ToolKind = "read" | "edit" | "search" | "execute" | "fetch" | "think" | "other";

export type StepStatus = "pending" | "running" | "completed" | "failed";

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
