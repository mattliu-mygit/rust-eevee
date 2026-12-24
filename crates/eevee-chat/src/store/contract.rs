//! What every [`Store`] must do, as one suite a store's own tests run on an empty store, built
//! with the feature `contract`: eevee-chat's tests run it for [`crate::store::FileStore`], and a
//! product that keeps chats in its own tables runs it for its store. It panics, as a test does,
//! at the first rule the store breaks.

use eevee::events::EndReason;
use serde_json::json;

use crate::format::{Asked, ContextTokens, Item, Status, Tokens};
use crate::store::{
    CONTEXT_MAX, Change, Fingerprint, Given, Reply, Steer, Step, Store, WINDOW_MAX, Window,
};
use crate::{ChatId, HostId, Kind};

/// Checks `store`, which holds no chats, keeps the contract.
pub fn suite(store: &dyn Store) {
    let start = store.changes().unwrap();
    let mut last = start;
    // Each write moves the change counter.
    let mut moved = |what: &str| {
        let now = store.changes().unwrap();
        assert_ne!(now, last, "{what} didn't move the change counter");
        last = now;
    };

    // The host lock is one file, in a folder that is there, where the host can make it.
    let lock = store.host_lock();
    assert_eq!(store.host_lock(), lock, "the host lock moved");
    let folder = lock.parent().expect("the host lock is a file in a folder");
    assert!(folder.is_dir(), "{} isn't a folder", folder.display());

    // A new chat is idle, unclaimed, with no session and no items, and keeps its settings and
    // context.
    let settings = json!({"agent": "claude", "nested": {"list": [1, 2]}});
    let context = "Example request: book a table for two";
    let chat = store
        .create(settings.clone(), Some(context.into()))
        .unwrap();
    moved("create");
    let stored = store.read(&chat).unwrap();
    assert_eq!(stored.head.settings, settings);
    assert_eq!(stored.head.context.as_deref(), Some(context));
    assert_eq!(stored.head.status, Status::Idle);
    assert_eq!(stored.head.claim, None);
    assert_eq!(stored.head.session_id, None);
    assert_eq!(stored.head.workdir, None);
    assert!(stored.items.is_empty());
    assert!(store.active().unwrap().is_empty());
    // The head alone is the head `read` returns.
    assert_eq!(store.head(&chat).unwrap(), stored.head);

    // A context is one line of 1 to CONTEXT_MAX characters, characters rather than bytes; any
    // other is refused, writing nothing.
    let longest = "é".repeat(CONTEXT_MAX);
    let made = store.create(json!({}), Some(longest.clone())).unwrap();
    moved("create");
    assert_eq!(store.read(&made).unwrap().head.context, Some(longest));
    let too_long = "x".repeat(CONTEXT_MAX + 1);
    let before = store.changes().unwrap();
    for bad in ["", "  ", &too_long, "two\nlines", "two\rlines", "a\ttab"] {
        let error = store.create(json!({}), Some(bad.into())).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{bad:?}: {error}");
    }
    assert_eq!(store.changes().unwrap(), before, "a refused create wrote");
    assert!(store.active().unwrap().is_empty());

    // An unknown chat is NotFound, for reads and writes.
    let unknown = ChatId::new().unwrap();
    assert_eq!(store.read(&unknown).unwrap_err().kind, Kind::NotFound);
    assert_eq!(store.head(&unknown).unwrap_err().kind, Kind::NotFound);
    assert_eq!(
        store.update(&unknown, send("Hello?")).unwrap_err().kind,
        Kind::NotFound
    );

    // Sending adds the user's item, and the chat waits; it refuses empty text, and a change to
    // a queued message it doesn't hold, writing nothing.
    assert_eq!(
        store.update(&chat, send("  ")).unwrap_err().kind,
        Kind::Refused
    );
    store.update(&chat, send("Hello?")).unwrap();
    moved("send");
    let stored = store.read(&chat).unwrap();
    assert_eq!(stored.head.status, Status::Waiting);
    let [Item::User { text, .. }] = stored.items.as_slice() else {
        panic!("{:?}", stored.items);
    };
    assert_eq!(text, "Hello?");
    let refused = store.changes().unwrap();
    let edit = Change::QueueEdit {
        id: "q-none".into(),
        text: "Again".into(),
    };
    assert_eq!(store.update(&chat, edit).unwrap_err().kind, Kind::Refused);
    assert_eq!(store.read(&chat).unwrap(), stored);
    assert_eq!(store.changes().unwrap(), refused, "a refused change wrote");
    assert_eq!(active(store), [(chat.clone(), Status::Waiting, None)]);

    // The list holds every chat with its head, whose summary has the user's message as the
    // title, and the other chat's none yet.
    let mut listed = store.list().unwrap();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (chat.clone(), store.head(&chat).unwrap()),
        (made.clone(), store.head(&made).unwrap()),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(listed, expected);
    let summary = |chat: &ChatId| store.head(chat).unwrap().summary;
    let (sent, idle) = (summary(&chat), summary(&made));
    assert_eq!((sent.title.as_deref(), sent.messages), (Some("Hello?"), 1));
    assert_eq!((idle.title, idle.messages), (None, 0));
    assert!(sent.started_at <= sent.last_at);
    assert_eq!(idle.started_at, idle.last_at);

    // Of two hosts claiming the chat, one wins; a host that doesn't hold it writes nothing.
    let (one, two) = (HostId::new().unwrap(), HostId::new().unwrap());
    assert!(store.claim(&chat, &one).unwrap());
    moved("claim");
    assert!(!store.claim(&chat, &two).unwrap());
    assert!(!store.claim(&chat, &one).unwrap());
    assert_eq!(store.read(&chat).unwrap().head.claim, Some(one.clone()));
    assert_eq!(
        store.update(&chat, by(&two, Step::Start)).unwrap_err().kind,
        Kind::Refused
    );

    // The holder starts the turn, which only a waiting chat may, and records its session.
    store.update(&chat, by(&one, Step::Start)).unwrap();
    moved("start");
    assert_eq!(store.read(&chat).unwrap().head.status, Status::Running);
    assert_eq!(
        active(store),
        [(chat.clone(), Status::Running, Some(one.clone()))]
    );
    assert_eq!(
        store.update(&chat, by(&one, Step::Start)).unwrap_err().kind,
        Kind::Refused
    );
    store
        .update(&chat, by(&one, Step::Session("session-1".into())))
        .unwrap();
    moved("session");
    assert_eq!(
        store.read(&chat).unwrap().head.session_id.as_deref(),
        Some("session-1")
    );
    let workdir = std::path::PathBuf::from("/home/user/work");
    store
        .update(&chat, by(&one, Step::Workdir(workdir.clone())))
        .unwrap();
    moved("workdir");
    assert_eq!(store.read(&chat).unwrap().head.workdir, Some(workdir));
    assert_eq!(store.read(&chat).unwrap().head.context_tokens, None);
    let tokens = ContextTokens {
        used: 53_000,
        window: Some(1_000_000),
        compacts_at: Some(500_000),
        last_turn: Some(Tokens {
            input: 120,
            cache_read: 40_000,
            cache_write: 900,
            output: 300,
        }),
        turns_total: Tokens {
            input: 5_000,
            cache_read: 90_000,
            cache_write: 2_000,
            output: 1_200,
        },
    };
    store
        .update(&chat, by(&one, Step::Context(tokens)))
        .unwrap();
    moved("context");
    assert_eq!(store.head(&chat).unwrap().context_tokens, Some(tokens));

    // An item written again with its id replaces it where it stood.
    let answer = |text: &str, streaming| Item::Assistant {
        id: "answer".into(),
        text: text.into(),
        streaming,
    };
    let other = Item::Assistant {
        id: "other".into(),
        text: "Other.".into(),
        streaming: false,
    };
    for item in [answer("Hel", true), other.clone(), answer("Hello.", false)] {
        store.update(&chat, by(&one, Step::Item(item))).unwrap();
        moved("an item");
    }
    let items = store.read(&chat).unwrap().items;
    assert_eq!(items[1..], [answer("Hello.", false), other]);

    // Ending the turn adds its ended item, and the chat is idle, still claimed, ready for the
    // next message.
    store
        .update(
            &chat,
            by(
                &one,
                Step::End {
                    reason: EndReason::Failed,
                    error: Some("it broke".into()),
                },
            ),
        )
        .unwrap();
    moved("end");
    let stored = store.read(&chat).unwrap();
    assert_eq!(store.head(&chat).unwrap(), stored.head);
    assert_eq!(stored.head.status, Status::Idle);
    assert_eq!(stored.head.claim, Some(one.clone()));
    let Some(Item::Ended { reason, error, .. }) = stored.items.last() else {
        panic!("{:?}", stored.items);
    };
    assert_eq!(
        (*reason, error.as_deref()),
        (EndReason::Failed, Some("it broke"))
    );
    let ids: std::collections::BTreeSet<&str> = stored.items.iter().map(Item::id).collect();
    assert_eq!(
        ids.len(),
        stored.items.len(),
        "item ids repeat: {:?}",
        stored.items
    );

    // An idle chat a host holds is still active; releasing gives the claim up, and another
    // host may then claim it.
    assert_eq!(
        active(store),
        [(chat.clone(), Status::Idle, Some(one.clone()))]
    );
    store.update(&chat, by(&one, Step::Release)).unwrap();
    moved("release");
    assert_eq!(store.read(&chat).unwrap().head.claim, None);
    assert!(active(store).is_empty());
    assert!(store.claim(&chat, &two).unwrap());

    // Each chat keeps its own head and items.
    let second = store.create(json!(null), None).unwrap();
    assert_ne!(second, chat);
    assert_eq!(store.read(&second).unwrap().head.context, None);
    store.update(&second, send("Second")).unwrap();
    assert!(store.read(&second).unwrap().items.len() == 1);
    let mut expected = vec![
        (chat.clone(), Status::Idle, Some(two.clone())),
        (second.clone(), Status::Waiting, None),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(active(store), expected);
    assert_eq!(store.read(&chat).unwrap().head.claim, Some(two));

    queue_rules(store);
    steer_rules(store);
    stop_rules(store);
    recovery_rules(store);
    request_rules(store);
    window_rules(store);
}

/// The active chats' ids, statuses, and claims.
fn active(store: &dyn Store) -> Vec<(ChatId, Status, Option<HostId>)> {
    (store.active().unwrap().into_iter())
        .map(|(chat, head)| (chat, head.status, head.claim))
        .collect()
}

fn send(text: &str) -> Change {
    Change::Send { text: text.into() }
}

fn by(host: &HostId, step: Step) -> Change {
    Change::Host {
        host: host.clone(),
        step,
    }
}

fn end(reason: EndReason, error: Option<&str>) -> Step {
    Step::End {
        reason,
        error: error.map(str::to_string),
    }
}

/// A new chat whose turn for "First" runs, held by a new host.
fn running(store: &dyn Store) -> (ChatId, HostId) {
    let chat = store.create(json!({}), None).unwrap();
    let host = HostId::new().unwrap();
    store.update(&chat, send("First")).unwrap();
    assert!(store.claim(&chat, &host).unwrap());
    store.update(&chat, by(&host, Step::Start)).unwrap();
    (chat, host)
}

/// The chat's queued texts, front first, and whether the queue is held.
fn queue(store: &dyn Store, chat: &ChatId) -> (Vec<String>, bool) {
    let head = store.head(chat).unwrap();
    let texts = head.queue.into_iter().map(|m| m.text).collect();
    (texts, head.queue_held)
}

/// The queued message with `text`'s id.
fn queued(store: &dyn Store, chat: &ChatId, text: &str) -> String {
    let head = store.head(chat).unwrap();
    let found = head.queue.into_iter().find(|m| m.text == text);
    found.unwrap_or_else(|| panic!("{text} isn't queued")).id
}

/// The chat's items as `(kind, text)`: the user's and the notes' text, the end's reason.
fn said(store: &dyn Store, chat: &ChatId) -> Vec<(&'static str, String)> {
    (store.read(chat).unwrap().items.into_iter())
        .map(|item| match item {
            Item::User { text, .. } => ("user", text),
            Item::Note { text, .. } => ("note", text),
            Item::Ended { reason, .. } => ("ended", format!("{reason:?}")),
            other => ("other", format!("{other:?}")),
        })
        .collect()
}

fn status(store: &dyn Store, chat: &ChatId) -> Status {
    store.head(chat).unwrap().status
}

fn strings(texts: &[&str]) -> Vec<String> {
    texts.iter().map(|text| text.to_string()).collect()
}

/// Messages sent while a turn runs wait in order; a queued one may be edited, removed, or
/// steered to the front, and one already sent may not. A turn that completes runs the front
/// one next; one that fails holds the queue.
fn queue_rules(store: &dyn Store) {
    let (chat, host) = running(store);
    for text in ["One", "Two", "Three", "Four"] {
        store.update(&chat, send(text)).unwrap();
    }
    assert_eq!(status(store, &chat), Status::Running);
    assert_eq!(
        queue(store, &chat),
        (strings(&["One", "Two", "Three", "Four"]), false)
    );
    let ids: std::collections::BTreeSet<String> = (store.read(&chat).unwrap().head.queue)
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(ids.len(), 4, "queued ids repeat");

    let (two, three) = (queued(store, &chat, "Two"), queued(store, &chat, "Three"));
    let edit = |id: &str, text: &str| Change::QueueEdit {
        id: id.into(),
        text: text.into(),
    };
    store.update(&chat, edit(&two, "Two, edited")).unwrap();
    assert_eq!(
        store.update(&chat, edit(&two, " ")).unwrap_err().kind,
        Kind::Refused
    );
    store
        .update(&chat, Change::QueueRemove { id: three.clone() })
        .unwrap();
    assert_eq!(
        store
            .update(&chat, Change::QueueRemove { id: three })
            .unwrap_err()
            .kind,
        Kind::Refused
    );
    assert_eq!(
        queue(store, &chat),
        (strings(&["One", "Two, edited", "Four"]), false)
    );

    // A completed turn runs the front message, under its queued id.
    let one = queued(store, &chat, "One");
    store
        .update(&chat, by(&host, end(EndReason::Completed, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    let Some(Item::User { id, text, .. }) = store.read(&chat).unwrap().items.pop() else {
        panic!("no user item last");
    };
    assert_eq!((id.as_str(), text.as_str()), (one.as_str(), "One"));
    assert_eq!(
        queue(store, &chat),
        (strings(&["Two, edited", "Four"]), false)
    );
    // Sent, it can't be edited, removed, or steered.
    for change in [
        edit(&one, "Changed"),
        Change::QueueRemove { id: one.clone() },
        Change::Steer(Steer::Queued(one.clone())),
    ] {
        assert_eq!(store.update(&chat, change).unwrap_err().kind, Kind::Refused);
    }

    // Steering a queued message on a waiting chat puts it first, after the waiting one.
    let four = queued(store, &chat, "Four");
    store
        .update(&chat, Change::Steer(Steer::Queued(four)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    assert_eq!(
        queue(store, &chat),
        (strings(&["Four", "Two, edited"]), false)
    );

    // A failed turn holds the queue; resuming runs its front.
    store.update(&chat, by(&host, Step::Start)).unwrap();
    store
        .update(&chat, by(&host, end(EndReason::Failed, Some("it broke"))))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert_eq!(
        queue(store, &chat),
        (strings(&["Four", "Two, edited"]), true)
    );
    store.update(&chat, Change::QueueResume).unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    assert_eq!(queue(store, &chat), (strings(&["Two, edited"]), false));

    // Steering a running turn stops it; the steered text runs once it has, then the queue.
    store.update(&chat, by(&host, Step::Start)).unwrap();
    assert_eq!(
        store
            .update(&chat, Change::Steer(Steer::Text("  ".into())))
            .unwrap_err()
            .kind,
        Kind::Refused
    );
    store
        .update(&chat, Change::Steer(Steer::Text("Now".into())))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Stopping);
    assert_eq!(
        queue(store, &chat),
        (strings(&["Now", "Two, edited"]), false)
    );
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    assert_eq!(queue(store, &chat), (strings(&["Two, edited"]), false));

    // A turn interrupted without a stop or a steer, as by its host stopping, holds the queue.
    store.update(&chat, by(&host, Step::Start)).unwrap();
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(queue(store, &chat), (strings(&["Two, edited"]), true));
    // Steering a queued message on an idle chat runs it now and lets the queue go.
    let two = queued(store, &chat, "Two, edited");
    store
        .update(&chat, Change::Steer(Steer::Queued(two)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    assert_eq!(queue(store, &chat), (Vec::new(), false));
    // With nothing queued, a completed turn leaves the chat idle.
    store.update(&chat, by(&host, Step::Start)).unwrap();
    store
        .update(&chat, by(&host, end(EndReason::Completed, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert_eq!(
        said(store, &chat),
        [
            ("user", "First".into()),
            ("ended", "Completed".into()),
            ("user", "One".into()),
            ("ended", "Failed".into()),
            ("user", "Four".into()),
            ("ended", "Interrupted".into()),
            ("user", "Now".into()),
            ("ended", "Interrupted".into()),
            ("user", "Two, edited".into()),
            ("ended", "Completed".into()),
        ]
    );
}

/// A turn stopping for a steer may take the steered message into the running turn instead, as
/// Codex does, but only while the store still steers it; a stop then stops it, holding the
/// queue.
fn steer_rules(store: &dyn Store) {
    let (chat, host) = running(store);
    store.update(&chat, send("Later")).unwrap();
    // Only a turn stopping for a steer takes a message, and only the steered one.
    let later = queued(store, &chat, "Later");
    let steered = |id: &str| by(&host, Step::Steered(id.into()));
    assert_eq!(
        store.update(&chat, steered(&later)).unwrap_err().kind,
        Kind::Refused
    );
    store
        .update(&chat, Change::Steer(Steer::Text("Now".into())))
        .unwrap();
    let head = store.read(&chat).unwrap().head;
    assert_eq!((head.status, head.steering), (Status::Stopping, true));
    assert_eq!(
        store.update(&chat, steered(&later)).unwrap_err().kind,
        Kind::Refused
    );
    // Taken, it leaves the queue as the user's item, and the turn runs on.
    let now = queued(store, &chat, "Now");
    store.update(&chat, steered(&now)).unwrap();
    let head = store.read(&chat).unwrap().head;
    assert_eq!((head.status, head.steering), (Status::Running, false));
    assert_eq!(queue(store, &chat), (strings(&["Later"]), false));
    assert_eq!(said(store, &chat).last().unwrap(), &("user", "Now".into()));
    assert_eq!(
        store.update(&chat, steered(&now)).unwrap_err().kind,
        Kind::Refused
    );

    // A stop after a steer stops the turn instead: the steered message waits first in the held
    // queue, and no longer goes into the turn.
    store
        .update(&chat, Change::Steer(Steer::Text("Sooner".into())))
        .unwrap();
    store.update(&chat, Change::Stop).unwrap();
    let head = store.read(&chat).unwrap().head;
    assert_eq!((head.status, head.steering), (Status::Stopping, false));
    let sooner = queued(store, &chat, "Sooner");
    assert_eq!(
        store.update(&chat, steered(&sooner)).unwrap_err().kind,
        Kind::Refused
    );
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert_eq!(queue(store, &chat), (strings(&["Sooner", "Later"]), true));

    // A turn that waits on the user still waits once it takes the message.
    store.update(&chat, Change::QueueResume).unwrap();
    store.update(&chat, by(&host, Step::Start)).unwrap();
    let approval = Item::Approval {
        id: "s1".into(),
        title: "Run make".into(),
        detail: None,
        options: Vec::new(),
        status: Asked::Waiting,
        answer: None,
    };
    store.update(&chat, by(&host, Step::Ask(approval))).unwrap();
    store
        .update(&chat, Change::Steer(Steer::Text("Also this".into())))
        .unwrap();
    let also = queued(store, &chat, "Also this");
    store.update(&chat, steered(&also)).unwrap();
    assert_eq!(status(store, &chat), Status::NeedsYou);
    // The turn's end forgets a steer the agent didn't take.
    store
        .update(&chat, Change::Steer(Steer::Text("Last".into())))
        .unwrap();
    store
        .update(&chat, by(&host, end(EndReason::Completed, None)))
        .unwrap();
    let head = store.read(&chat).unwrap().head;
    assert_eq!((head.status, head.steering), (Status::Waiting, false));
}

/// A stop holds the queue until the user resumes it or steers; a stopped waiting message is
/// dropped with a note, and a chat no host holds is then no longer active.
fn stop_rules(store: &dyn Store) {
    let unclaimed = store.create(json!({}), None).unwrap();
    store.update(&unclaimed, send("Never mind")).unwrap();
    assert!(active(store).iter().any(|(chat, ..)| *chat == unclaimed));
    store.update(&unclaimed, Change::Stop).unwrap();
    assert!(!active(store).iter().any(|(chat, ..)| *chat == unclaimed));

    let (chat, host) = running(store);
    store.update(&chat, send("Later")).unwrap();
    store.update(&chat, Change::Stop).unwrap();
    assert_eq!(status(store, &chat), Status::Stopping);
    // A second stop, and a message sent while stopping, change nothing but the queue.
    store.update(&chat, Change::Stop).unwrap();
    store.update(&chat, send("Even later")).unwrap();
    assert_eq!(
        queue(store, &chat),
        (strings(&["Later", "Even later"]), true)
    );
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert_eq!(
        queue(store, &chat),
        (strings(&["Later", "Even later"]), true)
    );
    // Stopping an idle chat changes nothing.
    store.update(&chat, Change::Stop).unwrap();
    assert_eq!(
        queue(store, &chat),
        (strings(&["Later", "Even later"]), true)
    );

    // Resuming runs the front message; stopping it before it starts drops it with a note,
    // holding the rest.
    store.update(&chat, Change::QueueResume).unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    store.update(&chat, Change::Stop).unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert_eq!(queue(store, &chat), (strings(&["Even later"]), true));
    // The host that was about to start it can't.
    assert_eq!(
        store
            .update(&chat, by(&host, Step::Start))
            .unwrap_err()
            .kind,
        Kind::Refused
    );
    // Removing the last queued message lets the empty queue go.
    let last = queued(store, &chat, "Even later");
    store
        .update(&chat, Change::QueueRemove { id: last })
        .unwrap();
    assert_eq!(queue(store, &chat), (Vec::new(), false));

    // A stop with nothing queued holds nothing once the turn ends; a message sent to the idle
    // chat runs at once.
    store.update(&chat, send("Again")).unwrap();
    store.update(&chat, by(&host, Step::Start)).unwrap();
    store.update(&chat, Change::Stop).unwrap();
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(queue(store, &chat), (Vec::new(), false));
    assert_eq!(
        said(store, &chat),
        [
            ("user", "First".into()),
            ("ended", "Interrupted".into()),
            ("user", "Later".into()),
            ("note", "Stopped before the agent read this message.".into()),
            ("user", "Again".into()),
            ("ended", "Interrupted".into()),
        ]
    );
}

/// A host that starts takes every claim back: a turn left running or stopping ends with a
/// note, its queue held; a waiting message waits for the new host; an idle chat is released.
fn recovery_rules(store: &dyn Store) {
    let (left_running, _) = running(store);
    store.update(&left_running, send("Queued")).unwrap();
    let (left_stopping, _) = running(store);
    store.update(&left_stopping, Change::Stop).unwrap();
    let left_waiting = store.create(json!({}), None).unwrap();
    store.update(&left_waiting, send("Waiting")).unwrap();
    assert!(store.claim(&left_waiting, &HostId::new().unwrap()).unwrap());

    for chat in [&left_running, &left_stopping, &left_waiting] {
        store.update(chat, Change::Recover).unwrap();
        assert_eq!(store.read(chat).unwrap().head.claim, None);
    }
    let stopped = |text: &str| {
        [
            ("user", text.to_string()),
            (
                "note",
                "The plugin stopped during this turn, so it stopped.".to_string(),
            ),
            ("ended", "Interrupted".to_string()),
        ]
    };
    assert_eq!(status(store, &left_running), Status::Idle);
    assert_eq!(said(store, &left_running), stopped("First"));
    assert_eq!(queue(store, &left_running), (strings(&["Queued"]), true));
    assert_eq!(status(store, &left_stopping), Status::Idle);
    assert_eq!(said(store, &left_stopping), stopped("First"));
    assert_eq!(queue(store, &left_stopping), (Vec::new(), false));
    assert_eq!(status(store, &left_waiting), Status::Waiting);
    assert_eq!(
        said(store, &left_waiting),
        [("user", "Waiting".to_string())]
    );
    // The chats it left idle and unclaimed are no longer active; the waiting one is, unclaimed.
    let listed = active(store);
    let found = |chat: &ChatId| listed.iter().find(|(id, ..)| id == chat).cloned();
    assert_eq!(found(&left_running), None);
    assert_eq!(found(&left_stopping), None);
    assert_eq!(
        found(&left_waiting),
        Some((left_waiting.clone(), Status::Waiting, None))
    );
    // Recovering a chat no host holds changes nothing.
    store.update(&left_waiting, Change::Recover).unwrap();
    assert_eq!(
        said(store, &left_waiting),
        [("user", "Waiting".to_string())]
    );
}

/// An approval or a question the turn asks waits on the user; an answer is recorded only while
/// its request waits, and the host drops one it won't send unless the user replaced it; settling
/// the last request runs the turn again. A stop, a steer, the turn's end, and a new host leave
/// nothing waiting.
fn request_rules(store: &dyn Store) {
    let (chat, host) = running(store);
    let item = |id: &str, status, answer: Option<&str>| Item::Approval {
        id: id.into(),
        title: "Run make".into(),
        detail: None,
        options: Vec::new(),
        status,
        answer: answer.map(str::to_string),
    };
    let approval = |id: &str| item(id, Asked::Waiting, None);
    let given = |text: &str| Given {
        reply: Reply::Option {
            option: "allow".into(),
            guidance: None,
        },
        fingerprint: Fingerprint::of(text),
    };
    let answer = |request: &str, fingerprint: &str| Change::Answer {
        request: request.into(),
        given: given(fingerprint),
    };
    let ask = |id: &str| by(&host, Step::Ask(approval(id)));
    let refused = |change: Change| {
        assert_eq!(store.update(&chat, change).unwrap_err().kind, Kind::Refused);
    };
    let waiting = || {
        (store.head(&chat).unwrap().waiting.into_iter())
            .map(|waiting| (waiting.id, waiting.answer.map(|given| given.fingerprint)))
            .collect::<Vec<_>>()
    };
    let one = |text: Option<&str>| (String::from("a1"), text.map(Fingerprint::of));

    // A running turn waits on nothing, so it takes no answer.
    refused(answer("a1", "f"));
    // A turn waits only on approvals and questions, and settles only them.
    let note = Item::Note {
        id: "n1".into(),
        text: "Not a request.".into(),
    };
    refused(by(&host, Step::Ask(note.clone())));
    refused(by(&host, Step::Settle(note)));
    assert_eq!(status(store, &chat), Status::Running);
    store.update(&chat, ask("a1")).unwrap();
    store.update(&chat, ask("a2")).unwrap();
    assert_eq!(status(store, &chat), Status::NeedsYou);
    let items = store.read(&chat).unwrap().items;
    assert_eq!(items[1..], [approval("a1"), approval("a2")]);

    // An answer goes only to a request the turn waits on, and replaces one the host hasn't
    // taken.
    refused(answer("a3", "f"));
    store.update(&chat, answer("a1", "first")).unwrap();
    store.update(&chat, answer("a1", "second")).unwrap();
    assert_eq!(waiting(), [one(Some("second")), ("a2".into(), None)]);
    // The host drops an answer only while it is the one the host read, and adds its note.
    for read in ["first", "second"] {
        let discard = Step::Discard {
            request: "a1".into(),
            given: given(read),
            why: "Not sent.".into(),
        };
        store.update(&chat, by(&host, discard)).unwrap();
    }
    assert_eq!(waiting(), [one(None), ("a2".into(), None)]);
    let notes = said(store, &chat)
        .into_iter()
        .filter(|(kind, _)| *kind == "note");
    assert_eq!(notes.count(), 2);

    // Settling one request leaves the turn waiting on the other; settling the last runs it.
    let answered = item("a1", Asked::Answered, Some("allow"));
    store
        .update(&chat, by(&host, Step::Settle(answered.clone())))
        .unwrap();
    assert_eq!(status(store, &chat), Status::NeedsYou);
    assert_eq!(store.read(&chat).unwrap().items[1], answered);
    refused(answer("a1", "f"));
    store
        .update(
            &chat,
            by(&host, Step::Settle(item("a2", Asked::Cancelled, None))),
        )
        .unwrap();
    assert_eq!(status(store, &chat), Status::Running);
    assert!(waiting().is_empty());

    // A stop while a request waits takes no more answers, and the turn's end leaves nothing
    // waiting.
    store.update(&chat, ask("a3")).unwrap();
    store.update(&chat, Change::Stop).unwrap();
    assert_eq!(status(store, &chat), Status::Stopping);
    refused(answer("a3", "f"));
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert!(waiting().is_empty());

    // A steer while a request waits stops the turn for the steered message.
    store.update(&chat, send("Again")).unwrap();
    store.update(&chat, by(&host, Step::Start)).unwrap();
    store.update(&chat, ask("a4")).unwrap();
    store
        .update(&chat, Change::Steer(Steer::Text("Now".into())))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Stopping);
    store
        .update(&chat, by(&host, end(EndReason::Interrupted, None)))
        .unwrap();
    assert_eq!(status(store, &chat), Status::Waiting);
    assert!(waiting().is_empty());

    // A new host ends a turn left waiting on the user, as one left running.
    store.update(&chat, by(&host, Step::Start)).unwrap();
    store.update(&chat, ask("a5")).unwrap();
    store.update(&chat, Change::Recover).unwrap();
    assert_eq!(status(store, &chat), Status::Idle);
    assert!(waiting().is_empty());
    let tail: Vec<_> = said(store, &chat).into_iter().rev().take(2).collect();
    assert_eq!(
        tail,
        [
            ("ended", "Interrupted".into()),
            (
                "note",
                "The plugin stopped during this turn, so it stopped.".into()
            ),
        ]
    );
}

/// A window holds the items a whole read holds at its seqs, each at its latest, an item keeping
/// its seq as it changes: the newest `limit`, those before a seq, or those after one, the limit
/// held to [`WINDOW_MAX`].
fn window_rules(store: &dyn Store) {
    let (chat, host) = running(store);
    let assistant = |id: &str, text: &str| Item::Assistant {
        id: id.into(),
        text: text.into(),
        streaming: false,
    };
    for n in 0..5 {
        let item = assistant(&format!("a{n}"), &format!("Part {n}"));
        store.update(&chat, by(&host, Step::Item(item))).unwrap();
    }
    // An item that changes keeps its place.
    let changed = assistant("a1", "Part 1, rewritten");
    store.update(&chat, by(&host, Step::Item(changed))).unwrap();
    let all = store.read(&chat).unwrap();
    assert_eq!(all.items.len(), 6, "{:?}", all.items);
    assert_eq!(all.items[2], assistant("a1", "Part 1, rewritten"));

    let window = |before, after, limit| {
        let read = store
            .read_window(
                &chat,
                &Window {
                    before,
                    after,
                    limit,
                },
            )
            .unwrap();
        assert_eq!(read.head, all.head, "a window's head is the chat's");
        assert_eq!(read.total, 6);
        let start = read.first_seq as usize;
        assert_eq!(
            read.items,
            all.items[start..start + read.items.len()],
            "a window's items are the whole read's at their seqs"
        );
        (read.first_seq, read.items.len())
    };
    assert_eq!(window(None, None, 2), (4, 2), "the newest 2");
    assert_eq!(window(None, None, 100), (0, 6), "the whole chat");
    assert_eq!(window(Some(4), None, 2), (2, 2), "the 2 before seq 4");
    assert_eq!(
        window(Some(1), None, 2),
        (0, 1),
        "only seq 0 is before seq 1"
    );
    assert_eq!(window(Some(0), None, 2), (0, 0), "nothing is before seq 0");
    assert_eq!(
        window(Some(99), None, 2),
        (4, 2),
        "a seq past the end is the end"
    );
    assert_eq!(window(None, Some(2), 100), (3, 3), "everything after seq 2");
    assert_eq!(window(None, Some(0), 2), (1, 2), "the oldest 2 after seq 0");
    assert_eq!(
        window(None, Some(5), 2),
        (6, 0),
        "nothing is after the last item"
    );
    assert_eq!(
        window(None, Some(99), 2),
        (6, 0),
        "nothing is after a seq past the end"
    );

    // A limit past the most reads as the most.
    let (chat, host) = running(store);
    for n in 0..WINDOW_MAX + 1 {
        let item = Item::Note {
            id: format!("n{n}"),
            text: "x".into(),
        };
        store.update(&chat, by(&host, Step::Item(item))).unwrap();
    }
    let most = store
        .read_window(&chat, &Window::newest(WINDOW_MAX + 10))
        .unwrap();
    assert_eq!((most.first_seq, most.items.len()), (2, WINDOW_MAX));

    // An unknown chat is NotFound.
    let unknown = ChatId::new().unwrap();
    let error = store.read_window(&unknown, &Window::newest(1)).unwrap_err();
    assert_eq!(error.kind, Kind::NotFound);
}
