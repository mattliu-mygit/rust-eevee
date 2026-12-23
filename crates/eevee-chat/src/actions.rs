//! What a product's actions call: each is one store operation, made in the action's own process,
//! which the host notices at its next poll. [`Change`] says what each one does to the chat.
//!
//! An answer to the agent's approval or question is what lets it run a call, so the user confirms
//! it first, and the host checks it was confirmed. The product's answer action shows the user
//! [`answer_text`] for the answer, as Prompting Time's confirm actions do (`--print`), and once
//! the user confirms that text (`--expect`), records the answer with the text's fingerprint
//! through [`answer_apply`]. The host, which holds the request it was asked in memory, makes the
//! text again from its own copy and sends the answer only when the fingerprints match; otherwise
//! the request still waits and a note says the answer answered nothing. So an answer the user
//! didn't confirm, one to a request changed in the store since, or with other guidance than the
//! user saw, answers nothing. The text also names what the chat is for, its context
//! ([`new_chat`]), which [`answer_text`] and the host both read from the store, so an answer
//! confirmed over another context, or none, answers nothing too.

use eevee::events::ApprovalKind;
use sha2::{Digest, Sha256};

use std::path::Path;

use crate::choice::Choice;
use crate::choices::{self, Ai, Choices};
use crate::format::{Asked, Chat, FORMAT, Item, Status};
use crate::store::{Change, Given, Reply, Steer, Store};
use crate::{ChatId, Error, Result};

/// Makes an idle chat holding the product's `settings`, which [`crate::Product::open`] turns
/// into its session's spec, and `context`, a line saying what the chat is for, such as "Example
/// request: book a table for two", which the text the user confirms an answer with names
/// ([`answer_text`]); returns its id. Refused for a context that is only white space, longer
/// than [`crate::store::CONTEXT_MAX`] characters, or more than one line ([`Head::new`]).
///
/// [`Head::new`]: crate::store::Head::new
pub fn new_chat(
    store: &dyn Store,
    settings: serde_json::Value,
    context: Option<&str>,
) -> Result<ChatId> {
    store.create(settings, context.map(str::to_string))
}

/// `ai`'s models and efforts, as the page offers them ([`choices`]), kept in the folder
/// `lists`: the kept list, or, with `refresh`, one read from the CLI now, as the page asks once
/// a list it got is stale.
pub fn choices(lists: &Path, ai: Ai, refresh: bool) -> Result<Choices> {
    match refresh {
        true => choices::refresh(ai, lists),
        false => choices::choices(ai, lists),
    }
}

/// Chooses the chat's model and effort ([`Change::Choose`]), which its next message runs with.
/// Refused when the chat runs another AI, for an effort on Devin, and, when `lists` keeps the
/// AI's list ([`choices::cached`]), for a model or effort it doesn't offer
/// ([`Choice::unoffered`]).
pub fn choose(store: &dyn Store, chat: &ChatId, choice: Choice, lists: &Path) -> Result<()> {
    if let Some(why) = choices::cached(choice.ai, lists).and_then(|list| choice.unoffered(&list)) {
        return Err(Error::refused(format!("nothing chosen: {why}")));
    }
    store.update(chat, Change::Choose(choice))
}

/// Sends the user's `text` to the chat: an idle chat waits for a host to run it; otherwise it
/// joins the back of the queue ([`Change::Send`]). Refused for empty text.
pub fn send(store: &dyn Store, chat: &ChatId, text: &str) -> Result<()> {
    store.update(
        chat,
        Change::Send {
            text: text.to_string(),
        },
    )
}

/// Runs `message` next, stopping the running turn for it ([`Change::Steer`]).
pub fn steer(store: &dyn Store, chat: &ChatId, message: Steer) -> Result<()> {
    store.update(chat, Change::Steer(message))
}

/// Stops the chat's turn and holds its queue ([`Change::Stop`]).
pub fn stop(store: &dyn Store, chat: &ChatId) -> Result<()> {
    store.update(chat, Change::Stop)
}

/// Changes the text of the queued message `id`; refused once it has been sent or removed.
pub fn queue_edit(store: &dyn Store, chat: &ChatId, id: &str, text: &str) -> Result<()> {
    store.update(
        chat,
        Change::QueueEdit {
            id: id.to_string(),
            text: text.to_string(),
        },
    )
}

/// Drops the queued message `id`; refused once it has been sent or removed.
pub fn queue_remove(store: &dyn Store, chat: &ChatId, id: &str) -> Result<()> {
    store.update(chat, Change::QueueRemove { id: id.to_string() })
}

/// Lets a held queue go ([`Change::QueueResume`]).
pub fn queue_resume(store: &dyn Store, chat: &ChatId) -> Result<()> {
    store.update(chat, Change::QueueResume)
}

/// The text the user confirms to answer the approval or question `request` (its item's id)
/// with `reply`: the chat's context, when it has one, what the agent asks, and the answer,
/// guidance included. Refused when the chat's
/// turn doesn't wait on `request`, or `reply` doesn't fit it: an option it doesn't offer,
/// guidance that is empty or goes with an option that doesn't reject the call once, or answers
/// to a question that are empty or more than its questions.
pub fn answer_text(
    store: &dyn Store,
    chat: &ChatId,
    request: &str,
    reply: &Reply,
) -> Result<String> {
    let stored = store.read(chat)?;
    let waits = stored.head.status == Status::NeedsYou
        && stored
            .head
            .waiting
            .iter()
            .any(|waiting| waiting.id == request);
    let item = (stored.items.iter())
        .find(|item| item.id() == request)
        .filter(|_| waits)
        .ok_or_else(|| Error::refused(format!("nothing answered: no request {request} waits")))?;
    shown(chat, stored.head.context.as_deref(), item, reply)
}

/// Records the user's answer to `request` with `fingerprint`, the [`fingerprint`] of the
/// [`answer_text`] the user confirmed, for the host to send ([`Change::Answer`]). Refused when
/// the chat's turn doesn't wait on `request`.
pub fn answer_apply(
    store: &dyn Store,
    chat: &ChatId,
    request: &str,
    reply: Reply,
    fingerprint: &str,
) -> Result<()> {
    let given = Given {
        reply,
        fingerprint: fingerprint.to_string(),
    };
    store.update(
        chat,
        Change::Answer {
            request: request.to_string(),
            given,
        },
    )
}

/// The SHA-256 of `text` as 64 lowercase hex digits, the fingerprint Prompting Time's confirm
/// actions make of the text the user confirmed.
pub fn fingerprint(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

/// The text confirming `reply` to the approval or question `item` of `chat`, whose context is
/// `context`, as JSON, which the host makes again from the item it holds and the context the
/// store holds to check an answer. Its keys come in a fixed order, `chat` and `context` first.
pub(crate) fn shown(
    chat: &ChatId,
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
    text.insert("chat".into(), chat.as_str().into());
    if let Some(context) = context {
        text.insert("context".into(), context.into());
    }
    text.extend(asked);
    Ok(serde_json::to_string_pretty(&text).expect("JSON encodes") + "\n")
}

/// The chat in format 1, as the product's page renders it; `NotFound` for an unknown chat.
pub fn read(store: &dyn Store, chat: &ChatId) -> Result<Chat> {
    let stored = store.read(chat)?;
    let mut items = stored.items;
    // A host that crashed mid-turn left its agent's last message streaming; nothing streams
    // once no turn runs. A tool step keeps the last status its CLI reported, as the host
    // writes it when a turn ends.
    if !matches!(
        stored.head.status,
        Status::Running | Status::NeedsYou | Status::Stopping
    ) {
        for item in &mut items {
            if let Item::Assistant { streaming, .. } = item {
                *streaming = false;
            }
        }
    }
    // An approval or a question the turn no longer waits on, yet unanswered, was cancelled:
    // its turn ended first, as when its host stopped or crashed.
    for item in &mut items {
        let id = item.id().to_string();
        if let Item::Approval { status, .. } | Item::Question { status, .. } = item
            && *status == Asked::Waiting
            && !stored.head.waiting.iter().any(|waiting| waiting.id == id)
        {
            *status = Asked::Cancelled;
        }
    }
    Ok(Chat {
        format: FORMAT,
        id: chat.clone(),
        status: stored.head.status,
        items,
        queue: stored.head.queue,
        queue_held: stored.head.queue_held,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FileStore, Step};
    use crate::{HostId, random_hex};
    use eevee::events::{StepStatus, ToolKind};

    #[test]
    fn a_turn_a_crash_left_reads_with_nothing_streaming_and_its_steps_as_last_reported() {
        let folder =
            std::env::temp_dir().join(format!("eevee-chat-read-{}", random_hex(8).unwrap()));
        let store = FileStore::new(&folder).unwrap();
        let chat = new_chat(&store, serde_json::json!({}), None).unwrap();
        send(&store, &chat, "Go").unwrap();
        let host = HostId::new().unwrap();
        assert!(store.claim(&chat, &host).unwrap());
        let step = |step| Change::Host {
            host: host.clone(),
            step,
        };
        store.update(&chat, step(Step::Start)).unwrap();
        let running = [
            Item::Assistant {
                id: "a".into(),
                text: "Work".into(),
                streaming: true,
            },
            Item::Step {
                id: "s".into(),
                tool: ToolKind::Execute,
                title: "Run make".into(),
                detail: None,
                status: StepStatus::Running,
                started_at: 1,
            },
        ];
        for item in running.clone() {
            store.update(&chat, step(Step::Item(item))).unwrap();
        }
        assert_eq!(read(&store, &chat).unwrap().items[1..], running);

        // The host died; the next one takes the chat back.
        store.update(&chat, Change::Recover).unwrap();
        let items = read(&store, &chat).unwrap().items;
        assert!(matches!(
            items[1],
            Item::Assistant {
                streaming: false,
                ..
            }
        ));
        assert_eq!(items[2], running[1]);
        let _ = std::fs::remove_dir_all(folder);
    }
}
