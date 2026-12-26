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
//! confirmed over another context, or none, answers nothing too. [`crate::approvals`] holds the
//! text and the check, which a job that isn't a chat shares.

use std::path::Path;

use crate::approvals::{Asker, shown};
use crate::choice::Choice;
use crate::choices::{self, Ai, Choices};
use crate::format::{Asked, Chat, ChatList, ChatSummary, ChatWindow, FORMAT, Item, Status};
use crate::store::{Change, Fingerprint, Given, Head, Reply, Steer, Store, Window};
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

/// `ai`'s models and efforts, as the page offers them ([`crate::choices`]), kept in the folder
/// `lists`: the kept list, or, with `refresh`, one read from the CLI now, as the page asks once
/// a list it got is stale.
pub fn choices(lists: &Path, ai: Ai, refresh: bool) -> Result<Choices> {
    match refresh {
        true => choices::refresh(ai, lists),
        false => choices::choices(ai, lists),
    }
}

/// Chooses the chat's model, effort, and context budget ([`Change::Choose`]), which its next
/// message runs with. A chat whose settings name no `ai`, as one made before choices, whose
/// AI the product recorded elsewhere, records the choice's `ai` with them, so the product
/// chooses for the AI the chat runs; an `ai` the settings name is never changed. Refused when
/// the chat runs another AI, for settings that aren't an object, for an effort on Devin, for a
/// budget the AI doesn't take ([`crate::choice::check_budget`]), and, when `lists` keeps the
/// AI's list ([`choices::cached`]), for a model or effort it doesn't offer
/// ([`Choice::unoffered`]).
pub fn choose(store: &dyn Store, chat: &ChatId, choice: Choice, lists: &Path) -> Result<()> {
    if let Some(why) = choices::cached(choice.ai, lists).and_then(|list| choice.unoffered(&list)) {
        return Err(Error::refused(format!("nothing chosen: {why}")));
    }
    store.update(chat, Change::Choose(choice))
}

/// Sets the product's own setting `key` in the chat's settings to `value`, or removes it for
/// `null` ([`Change::Set`]): the host opens the chat's session again, resuming it, at its next
/// turn, as after [`choose`], so the product's [`crate::Product::open`] plans it from the new
/// settings from the next message on, and a turn running keeps its session. Refused for the
/// keys a choice holds ([`crate::choice::CHOICE_KEYS`]), which go through [`choose`], and for
/// a chat whose settings aren't an object; `NotFound` for an unknown chat.
pub fn set_setting(
    store: &dyn Store,
    chat: &ChatId,
    key: &str,
    value: serde_json::Value,
) -> Result<()> {
    store.update(
        chat,
        Change::Set {
            key: key.to_string(),
            value,
        },
    )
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
    shown(
        Asker::Chat(chat),
        stored.head.context.as_deref(),
        item,
        reply,
    )
}

/// Records the user's answer to `request` with `fingerprint`, the [`fingerprint`] of the
/// [`answer_text`] the user confirmed, for the host to send ([`Change::Answer`]). Refused when
/// `fingerprint` isn't one ([`Fingerprint`]: 64 lowercase hex digits), or the chat's turn doesn't
/// wait on `request`.
pub fn answer_apply(
    store: &dyn Store,
    chat: &ChatId,
    request: &str,
    reply: Reply,
    fingerprint: &str,
) -> Result<()> {
    let fingerprint = (fingerprint.parse())
        .map_err(|e: Error| Error::refused(format!("nothing answered: {}", e.message)))?;
    let given = Given { reply, fingerprint };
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
    Fingerprint::of(text).into()
}

/// The chat in format 1, as the product's page renders it; `NotFound` for an unknown chat. It
/// holds every item; [`read_window`] holds only some, for a long chat.
pub fn read(store: &dyn Store, chat: &ChatId) -> Result<Chat> {
    let stored = store.read(chat)?;
    Ok(chat_of(chat, stored.head, stored.items))
}

/// A window of the chat ([`ChatWindow`]): the chat as [`read`] returns it, its head whole, as a
/// page draws the chat's state from it, but its items only those of `window` ([`Window`]),
/// oldest first, with the seq of the first and whether items come before or after them.
/// Refused for a limit of 0, or for both `before` and `after`; `NotFound` for an unknown chat.
///
/// A page reads the newest window first, `--limit` alone, and an older one as the user asks,
/// passing the oldest item's seq it holds, [`ChatWindow::first_seq`], as `before`. An item keeps
/// its seq as it changes, such as a message the agent is still writing, a step whose status
/// moves, or an approval the user answered, so on each change a page reads again the newest
/// window and each older one it holds by the `before` it read it with, as Prompting Time's own
/// timeline does, and takes the items it gets for those it had with the same seqs. A window
/// read `after` the last seq the page holds brings only the items added since, not the changes
/// to items it holds.
///
/// [`crate::store::FileStore`] reads the chat's whole items file for a window, but decodes only
/// the window's items ([`crate::store::FileStore`]'s docs).
pub fn read_window(store: &dyn Store, chat: &ChatId, window: Window) -> Result<ChatWindow> {
    if window.limit == 0 {
        return Err(Error::refused(
            "a window of a chat holds at least 1 item".into(),
        ));
    }
    if window.before.is_some() && window.after.is_some() {
        return Err(Error::refused(
            "a window of a chat is read before a seq or after one, not both".into(),
        ));
    }
    let stored = store.read_window(chat, &window)?;
    let end = stored.first_seq + stored.items.len() as u64;
    Ok(ChatWindow {
        chat: chat_of(chat, stored.head, stored.items),
        first_seq: stored.first_seq,
        has_older: stored.first_seq > 0,
        has_newer: end < stored.total,
        total: stored.total,
    })
}

/// The chat in format 1 from its head and `items`, all its items or a window of them, as they
/// read once no turn writes them.
fn chat_of(chat: &ChatId, head: Head, mut items: Vec<Item>) -> Chat {
    // A host that crashed mid-turn left its agent's last message streaming; nothing streams
    // once no turn runs. A tool step keeps the last status its CLI reported, as the host
    // writes it when a turn ends.
    if !head.status.is_live() {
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
            && !head.waiting.iter().any(|waiting| waiting.id == id)
        {
            *status = Asked::Cancelled;
        }
    }
    Chat {
        format: FORMAT,
        id: chat.clone(),
        status: head.status,
        items,
        queue: head.queue,
        queue_held: head.queue_held,
        context: head.context_tokens,
    }
}

/// The most chats one page of [`list`] holds.
pub const LIST_MAX: usize = 200;

/// A page of the product's chats, newest activity first ([`ChatList`]): at most `limit` of them
/// (1 to [`LIST_MAX`]; a larger limit reads as [`LIST_MAX`]), those after the cursor `before`,
/// a page's [`ChatList::next`], and with `query`, only those whose title holds it, ignoring case.
/// Refused for a limit of 0 or a cursor that isn't one. It reads every chat's head
/// ([`Store::list`]) and no items, so it costs one small read per chat the store keeps, whatever
/// the page's size. A chat active between two pages can move to the first page, so a cursor
/// shows each chat at most once but may miss one that moved.
pub fn list(
    store: &dyn Store,
    limit: usize,
    before: Option<&str>,
    query: Option<&str>,
) -> Result<ChatList> {
    if limit == 0 {
        return Err(Error::refused("a list of chats holds at least 1".into()));
    }
    let before = before.map(Cursor::parse).transpose()?;
    let query = query.map(str::to_lowercase);
    let mut chats: Vec<ChatSummary> = (store.list()?.into_iter())
        .map(|(id, head)| summary(id, head))
        .filter(|chat| match &query {
            Some(query) => {
                (chat.title.as_deref()).is_some_and(|title| title.to_lowercase().contains(query))
            }
            None => true,
        })
        .filter(|chat| before.as_ref().is_none_or(|cursor| cursor.after(chat)))
        .collect();
    chats.sort_by(|one, two| Cursor::of(two).cmp(&Cursor::of(one)));
    let next = (chats.len() > limit.min(LIST_MAX))
        .then(|| Cursor::of(&chats[limit.min(LIST_MAX) - 1]).to_string());
    chats.truncate(limit.min(LIST_MAX));
    Ok(ChatList { chats, next })
}

/// The chat as a list shows it.
fn summary(id: ChatId, head: Head) -> ChatSummary {
    let summary = head.summary;
    let setting = |key: &str| {
        (head.settings.get(key))
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };
    ChatSummary {
        title: summary.title.or(head.context),
        started_at: summary.started_at,
        last_at: summary.last_at,
        ai: setting("ai"),
        model: setting("model"),
        status: head.status,
        messages: summary.messages,
        id,
    }
}

/// Where a chat stands in a list, which orders by it from the greatest down: its last activity,
/// then its id. As text, `<last_at>-<id>`.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Cursor {
    last_at: u64,
    id: ChatId,
}

impl Cursor {
    fn of(chat: &ChatSummary) -> Cursor {
        Cursor {
            last_at: chat.last_at,
            id: chat.id.clone(),
        }
    }

    fn parse(text: &str) -> Result<Cursor> {
        let parsed = text.split_once('-').and_then(|(last_at, id)| {
            Some(Cursor {
                last_at: last_at.parse().ok()?,
                id: id.parse().ok()?,
            })
        });
        parsed.ok_or_else(|| Error::refused(format!("{text:?} isn't a cursor of a list of chats")))
    }

    /// Whether `chat` comes after this cursor in a list.
    fn after(&self, chat: &ChatSummary) -> bool {
        Cursor::of(chat) < *self
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.last_at, self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FileStore, Step, Stored, Summary, TITLE_MAX};
    use crate::{HostId, Temp};
    use eevee::events::{StepStatus, ToolKind};
    use serde_json::json;

    /// A store that only lists the heads it holds.
    struct Heads(Vec<(ChatId, Head)>);

    impl Store for Heads {
        fn create(&self, _: serde_json::Value, _: Option<String>) -> Result<ChatId> {
            unreachable!()
        }
        fn read(&self, _: &ChatId) -> Result<Stored> {
            unreachable!()
        }
        fn head(&self, _: &ChatId) -> Result<Head> {
            unreachable!()
        }
        fn update(&self, _: &ChatId, _: Change) -> Result<()> {
            unreachable!()
        }
        fn active(&self) -> Result<Vec<(ChatId, Head)>> {
            unreachable!()
        }
        fn list(&self) -> Result<Vec<(ChatId, Head)>> {
            Ok(self.0.clone())
        }
        fn claim(&self, _: &ChatId, _: &HostId) -> Result<bool> {
            unreachable!()
        }
        fn changes(&self) -> Result<u64> {
            unreachable!()
        }
        fn host_lock(&self) -> std::path::PathBuf {
            unreachable!()
        }
    }

    /// A chat titled `title`, last active at `last_at`, with the id `n` repeated.
    fn chat(n: char, title: &str, last_at: u64) -> (ChatId, Head) {
        let mut head = Head::new(json!({"ai": "codex", "model": "m"}), None).unwrap();
        head.summary = Summary {
            started_at: 1,
            last_at,
            title: Some(title.into()),
            messages: 1,
        };
        (n.to_string().repeat(32).parse().unwrap(), head)
    }

    fn titles(list: &ChatList) -> Vec<&str> {
        (list.chats.iter())
            .map(|chat| chat.title.as_deref().unwrap())
            .collect()
    }

    #[test]
    fn a_list_shows_the_newest_activity_first_a_page_at_a_time() {
        let store = Heads(vec![
            chat('1', "Old", 10),
            chat('2', "Newest", 30),
            chat('3', "Tied low id", 20),
            chat('4', "Tied high id", 20),
        ]);
        let all = list(&store, 10, None, None).unwrap();
        assert_eq!(
            titles(&all),
            ["Newest", "Tied high id", "Tied low id", "Old"]
        );
        assert_eq!(all.next, None);
        let first = &all.chats[0];
        assert_eq!(
            (first.ai.as_deref(), first.model.as_deref()),
            (Some("codex"), Some("m"))
        );
        assert_eq!((first.started_at, first.last_at), (1, 30));

        // Pages of 2 meet the whole list, each chat once; the cursor splits the tie.
        let one = list(&store, 2, None, None).unwrap();
        assert_eq!(titles(&one), ["Newest", "Tied high id"]);
        let two = list(&store, 2, one.next.as_deref(), None).unwrap();
        assert_eq!(titles(&two), ["Tied low id", "Old"]);
        assert_eq!(two.next, None);

        // A query matches the title, ignoring case, and pages the same way.
        let tied = list(&store, 1, None, Some("TIED")).unwrap();
        assert_eq!(titles(&tied), ["Tied high id"]);
        let rest = list(&store, 1, tied.next.as_deref(), Some("tied")).unwrap();
        assert_eq!(titles(&rest), ["Tied low id"]);
        assert_eq!(rest.next, None);
        assert!(
            list(&store, 5, None, Some("nothing"))
                .unwrap()
                .chats
                .is_empty()
        );

        for bad in [
            "",
            "30",
            "x-11111111111111111111111111111111",
            "30-../chats",
        ] {
            let error = list(&store, 2, Some(bad), None).unwrap_err();
            assert_eq!(error.kind, crate::Kind::Refused, "{bad}");
        }
        assert_eq!(
            list(&store, 0, None, None).unwrap_err().kind,
            crate::Kind::Refused
        );
    }

    #[test]
    fn a_chat_is_titled_by_the_first_line_of_its_first_message_else_its_context() {
        let temp = Temp::new("list");
        let store = FileStore::new(&temp.0).unwrap();
        let chat = new_chat(&store, json!({}), Some("Example request")).unwrap();
        let summary = |store: &FileStore| list(store, 1, None, None).unwrap().chats.remove(0);
        let fresh = summary(&store);
        assert_eq!(fresh.title.as_deref(), Some("Example request"));
        assert_eq!(
            (fresh.messages, fresh.ai, fresh.status),
            (0, None, Status::Idle)
        );

        let long = "x".repeat(TITLE_MAX + 5);
        send(&store, &chat, &format!("\n  {long}  \nmore")).unwrap();
        // A second message, queued and then sent, counts but doesn't retitle.
        send(&store, &chat, "Then this").unwrap();
        let host = HostId::new().unwrap();
        assert!(store.claim(&chat, &host).unwrap());
        for step in [
            Step::Start,
            Step::End {
                reason: eevee::events::EndReason::Completed,
                error: None,
            },
        ] {
            store
                .update(
                    &chat,
                    Change::Host {
                        host: host.clone(),
                        step,
                    },
                )
                .unwrap();
        }
        let sent = summary(&store);
        let cut = format!("{}…", "x".repeat(TITLE_MAX));
        assert_eq!(sent.title.as_deref(), Some(cut.as_str()));
        assert_eq!(sent.messages, 2);
        assert!(sent.last_at >= fresh.last_at && sent.started_at == fresh.started_at);
    }

    #[test]
    fn a_head_without_a_summary_is_refused_and_left_out_of_the_list() {
        let temp = Temp::new("list-unsummarized");
        let store = FileStore::new(&temp.0).unwrap();
        let chat = new_chat(&store, json!({}), Some("Example request")).unwrap();
        let other = new_chat(&store, json!({}), None).unwrap();
        // A head as eevee-chat wrote it before heads kept a summary, which the cut-over that
        // took a product to this eevee gave one.
        let path = store.folder(&chat).join("chat.json");
        let mut old: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("summary");
        std::fs::write(&path, old.to_string()).unwrap();

        let error = store.head(&chat).unwrap_err();
        assert!(
            error.to_string().contains("missing field `summary`"),
            "{error}"
        );
        let listed = list(&store, 10, None, None).unwrap().chats;
        assert_eq!(listed.iter().map(|c| &c.id).collect::<Vec<_>>(), [&other]);
    }

    #[test]
    fn a_product_sets_its_own_settings_but_not_a_choices_nor_an_unknown_chats() {
        let temp = Temp::new("set");
        let store = FileStore::new(&temp.0).unwrap();
        let chat = new_chat(
            &store,
            json!({"ai": "codex", "model": "m", "level": "ask"}),
            None,
        )
        .unwrap();
        set_setting(&store, &chat, "level", json!("auto")).unwrap();
        set_setting(&store, &chat, "extra", json!({"n": 1})).unwrap();
        set_setting(&store, &chat, "extra", serde_json::Value::Null).unwrap();
        assert_eq!(
            store.head(&chat).unwrap().settings,
            json!({"ai": "codex", "model": "m", "level": "auto"})
        );

        for key in ["ai", "model", "effort", "context_budget"] {
            let error = set_setting(&store, &chat, key, json!("x")).unwrap_err();
            assert_eq!(error.kind, crate::Kind::Refused, "{key}");
        }
        let unknown: ChatId = "f".repeat(32).parse().unwrap();
        let error = set_setting(&store, &unknown, "level", json!("auto")).unwrap_err();
        assert_eq!(error.kind, crate::Kind::NotFound);
        assert_eq!(
            store.head(&chat).unwrap().settings,
            json!({"ai": "codex", "model": "m", "level": "auto"})
        );
    }

    #[test]
    fn a_turn_a_crash_left_reads_with_nothing_streaming_and_its_steps_as_last_reported() {
        let temp = Temp::new("read");
        let store = FileStore::new(&temp.0).unwrap();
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
    }

    #[test]
    fn a_window_reads_as_the_chat_with_some_of_its_items_and_where_they_stand() {
        let temp = Temp::new("window");
        let store = FileStore::new(&temp.0).unwrap();
        let chat = new_chat(&store, json!({}), None).unwrap();
        send(&store, &chat, "Go").unwrap();
        let host = HostId::new().unwrap();
        assert!(store.claim(&chat, &host).unwrap());
        let step = |step| Change::Host {
            host: host.clone(),
            step,
        };
        store.update(&chat, step(Step::Start)).unwrap();
        for n in 0..3 {
            let item = Item::Note {
                id: format!("n{n}"),
                text: format!("Note {n}"),
            };
            store.update(&chat, step(Step::Item(item))).unwrap();
        }
        let approval = Item::Approval {
            id: "a".into(),
            title: "Run make".into(),
            detail: None,
            options: Vec::new(),
            status: Asked::Waiting,
            answer: None,
        };
        store.update(&chat, step(Step::Ask(approval))).unwrap();
        send(&store, &chat, "Next").unwrap();
        let ids = |window: &ChatWindow| -> Vec<String> {
            (window.chat.items.iter())
                .map(|item| item.id().to_string())
                .collect()
        };

        // The newest window: the newest items, oldest first, with the head whole.
        let newest = read_window(&store, &chat, Window::newest(2)).unwrap();
        assert_eq!(ids(&newest), ["n2", "a"]);
        assert_eq!(
            (
                newest.first_seq,
                newest.has_older,
                newest.has_newer,
                newest.total
            ),
            (3, true, false, 5)
        );
        assert_eq!(newest.chat.status, Status::NeedsYou);
        assert_eq!(newest.chat.queue.len(), 1);
        let whole = read(&store, &chat).unwrap();
        assert_eq!(newest.chat.queue, whole.queue);

        // The window before it, by its first seq, and the items after a seq.
        let older = Window {
            before: Some(newest.first_seq),
            after: None,
            limit: 2,
        };
        let older = read_window(&store, &chat, older).unwrap();
        assert_eq!(ids(&older), ["n0", "n1"]);
        assert_eq!(
            (older.first_seq, older.has_older, older.has_newer),
            (1, true, true)
        );
        let after = Window {
            before: None,
            after: Some(0),
            limit: 2,
        };
        let after = read_window(&store, &chat, after).unwrap();
        assert_eq!(ids(&after), ["n0", "n1"]);
        assert_eq!((after.has_older, after.has_newer), (true, true));
        let first = Window {
            before: Some(1),
            after: None,
            limit: 10,
        };
        let first = read_window(&store, &chat, first).unwrap();
        assert_eq!(
            (first.first_seq, first.has_older, first.has_newer),
            (0, false, true)
        );

        // A window's items read as a whole read's do: once the turn ends, the approval it
        // waited on reads as cancelled.
        store.update(&chat, Change::Stop).unwrap();
        store
            .update(
                &chat,
                step(Step::End {
                    reason: eevee::events::EndReason::Interrupted,
                    error: None,
                }),
            )
            .unwrap();
        let ended = read_window(&store, &chat, Window::newest(3)).unwrap();
        let whole = read(&store, &chat).unwrap();
        let start = ended.first_seq as usize;
        assert_eq!(ended.chat.items, whole.items[start..]);
        assert!((ended.chat.items.iter()).any(|item| matches!(
            item,
            Item::Approval {
                status: Asked::Cancelled,
                ..
            }
        )));

        // Its JSON is the chat's with where the window stands.
        let json = serde_json::to_value(&ended).unwrap();
        let mut chat_json = serde_json::to_value(&ended.chat).unwrap();
        for (key, value) in [
            ("first_seq", json!(ended.first_seq)),
            ("has_older", json!(true)),
            ("has_newer", json!(false)),
            ("total", json!(ended.total)),
        ] {
            chat_json[key] = value;
        }
        assert_eq!(json, chat_json);
        assert_eq!(serde_json::from_value::<ChatWindow>(json).unwrap(), ended);

        // Refused: no items, or both sides; an unknown chat isn't found.
        for (window, kind) in [
            (Window::newest(0), crate::Kind::Refused),
            (
                Window {
                    before: Some(2),
                    after: Some(1),
                    limit: 2,
                },
                crate::Kind::Refused,
            ),
        ] {
            let error = read_window(&store, &chat, window).unwrap_err();
            assert_eq!(error.kind, kind, "{window:?}");
        }
        let unknown: ChatId = "f".repeat(32).parse().unwrap();
        let error = read_window(&store, &unknown, Window::newest(1)).unwrap_err();
        assert_eq!(error.kind, crate::Kind::NotFound);
    }
}
