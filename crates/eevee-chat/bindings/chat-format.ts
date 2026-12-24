// Generated from crates/eevee-chat/src/format.rs, choices.rs, choice.rs, and approvals.rs by
// ts-rs; don't edit. Regenerate with `EEVEE_WRITE_CHAT_TYPES=1 cargo test -p eevee-chat --lib`.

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
queue_held: boolean, 
/**
 * How full the session's context is, as its agent last said, and the tokens its turns used
 * ([`ContextTokens`]); `null` until a turn's agent has said either. A page shows it as how
 * far the chat is from its next compaction.
 */
context: ContextTokens | null, };

export type ChatWindow = { 
/**
 * The seq of the window's first item, `items[0]`; for an empty window, the seq its first
 * item would have had. A page passes it as `before` to read the window before this one.
 */
first_seq: number, 
/**
 * Whether the chat has items before this window's: `first_seq` is above 0.
 */
has_older: boolean, 
/**
 * Whether the chat has items after this window's last: an older window has, and so has
 * one read `after` a seq that stopped at its limit.
 */
has_newer: boolean, 
/**
 * How many items the chat has in all, which is the seq of the next item it gets.
 */
total: number, 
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
queue_held: boolean, 
/**
 * How full the session's context is, as its agent last said, and the tokens its turns used
 * ([`ContextTokens`]); `null` until a turn's agent has said either. A page shows it as how
 * far the chat is from its next compaction.
 */
context: ContextTokens | null, };

export type ChatList = { chats: Array<ChatSummary>, 
/**
 * The cursor to pass as `before` for the next page; `null` on the last page.
 */
next: string | null, };

export type ChatSummary = { id: string, 
/**
 * The first line of the user's first message that isn't blank, cut to
 * [`crate::store::TITLE_MAX`] characters with `…` after a cut; before a message is sent,
 * the chat's context; else `null`.
 */
title: string | null, 
/**
 * When the chat was made, in milliseconds since the Unix epoch.
 */
started_at: number, 
/**
 * When the chat last got an item, else when it was made, in milliseconds since the Unix
 * epoch.
 */
last_at: number, 
/**
 * The AI its settings name (`ai`), such as `claude`; `null` when they name none.
 */
ai: string | null, 
/**
 * The model its settings name (`model`); `null` for the CLI's or the product's default.
 */
model: string | null, status: Status, 
/**
 * How many messages the user has sent in it; queued ones count once sent.
 */
messages: number, };

export type Status = "idle" | "waiting" | "running" | "needs_you" | "stopping";

export type QueueItem = { id: string, text: string, };

export type ContextTokens = { 
/**
 * Tokens the context holds now; 0 right after the agent compacted it, or when it said its
 * turn's usage but not yet the context's size, until it says the size.
 */
used: number, 
/**
 * The model's context window, when the agent has said it.
 */
window: number | null, 
/**
 * The size at which the agent compacts the context: the budget the session opened with
 * (the chat's choice's `context_budget`, the product's, or the default for a model whose
 * window is 1 000 000 tokens or more, [`crate::choice::default_budget`]); `null` when the
 * session set none and the CLI compacts at its own size.
 */
compacts_at: number | null, 
/**
 * The tokens of the last turn whose agent said its usage ([`eevee::events::Event::Usage`]):
 * the latest the turn said, as each says the turn's usage so far; `null` until a turn has
 * said. A turn that said none leaves the one before.
 */
last_turn: Tokens | null, 
/**
 * The tokens of every turn of the chat that said its usage, added up.
 */
turns_total: Tokens, };

export type Tokens = { 
/**
 * Input tokens not read from the cache.
 */
input: number, 
/**
 * Input tokens read from the cache.
 */
cache_read: number, 
/**
 * Input tokens written to the cache.
 */
cache_write: number, output: number, };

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

export type Ai = "claude" | "codex" | "devin";

export type Choices = { ai: Ai, 
/**
 * When the list was read from the CLI, in RFC 3339, UTC, such as `2026-12-24T09:30:00Z`.
 */
fetchedAt: string, 
/**
 * Whether it is older than [`FRESH_FOR`], so a newer list is being read; the page asks
 * again with a refresh to wait for it.
 */
stale: boolean, families: Array<ModelFamily>, };

export type ModelFamily = { 
/**
 * The CLI's own id for it, such as Devin's `claude-opus-5.5`, unique in the list.
 */
id: string, label: string, 
/**
 * What the user may choose in it, in the CLI's order.
 */
options: Array<ModelOption>, };

export type ModelOption = { 
/**
 * The model as the CLI's `--model` takes it, such as `claude-opus-5-5-medium-fast`.
 */
model: string, 
/**
 * Its effort, such as `medium`: the choice's own on Claude and Codex, the id's ending on
 * Devin; `null` when it names none.
 */
effort: string | null, 
/**
 * Whether it runs at the fast speed: a Devin id ending `-fast` or `-priority`.
 */
fast: boolean, label: string, 
/**
 * Its context window in tokens, when the CLI lists it: Devin's `max_context_tokens`.
 * Codex's `model/list` and Claude Code list none, so theirs are `null`.
 */
window: number | null, };

export type Choice = { ai: Ai, 
/**
 * The model as the CLI's `--model` takes it ([`crate::choices::ModelOption::model`]);
 * none is the CLI's default, or the product's.
 */
model?: string, 
/**
 * The effort, such as `high`, on Claude and Codex; none is the CLI's default. Devin takes
 * none: its model's id carries it.
 */
effort?: string, 
/**
 * The context size, in tokens, at which the agent compacts the conversation
 * ([`check_budget`] says what each AI takes); none is the default ([`default_budget`]).
 */
context_budget?: number, };

export type Pending = { 
/**
 * The request, waiting, as a chat shows it ([`Item::Approval`] or [`Item::Question`]).
 */
item: Item, 
/**
 * What the job is, as the text the user confirms names it ([`Job::new`]).
 */
context: string | null, 
/**
 * When the agent asked it, in milliseconds since the Unix epoch.
 */
asked_at: number, };
