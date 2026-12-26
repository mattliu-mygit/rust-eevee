//! The store contract (`eevee_chat::store::contract`, feature `contract`) for [`FileStore`].

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

use eevee_chat::choice::Choice;
use eevee_chat::choices::Ai;
use eevee_chat::format::Item;
use eevee_chat::store::contract::suite;
use eevee_chat::store::{Change, FileStore, Fingerprint, Store, Window};
use eevee_chat::{ChatId, Kind};
use serde_json::json;
use support::Folder;

#[test]
fn the_file_store_keeps_the_contract() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new("chat-store");
    let store = FileStore::new(folder.path()).unwrap();
    // Only the user may open the chats, where answers wait for the host.
    let mode = std::fs::metadata(folder.path().join("chats"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    suite(&store);
    // The same chats read back from the files by a new store, as another process sees them.
    let again = FileStore::new(folder.path()).unwrap();
    assert_eq!(again.active().unwrap(), store.active().unwrap());
}

#[test]
fn opening_a_store_changes_nothing_once_its_folder_is_the_users_alone() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let folder = Folder::new("chat-store-open");
    let chats = folder.path().join("chats");
    let changed = || {
        let meta = std::fs::metadata(&chats).unwrap();
        (meta.mode() & 0o7777, meta.ctime(), meta.ctime_nsec())
    };
    FileStore::new(folder.path()).unwrap();
    let opened = changed();
    assert_eq!(opened.0, 0o700);
    // A page that re-reads on every change to the state folder opens the store at every read:
    // opening it again must not change the folder, not even its change time, or each read
    // would ask for another. The pause outlasts a coarse clock's tick.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let store = FileStore::new(folder.path()).unwrap();
    let chat = store.create(json!({}), None).unwrap();
    let after_create = changed();
    std::thread::sleep(std::time::Duration::from_millis(50));
    FileStore::new(folder.path()).unwrap();
    store.read(&chat).unwrap();
    assert_eq!(changed(), after_create);
    assert_eq!(after_create.0, 0o700);

    // A folder anyone else may open, or with a special bit, is the user's alone again.
    for wider in [0o755, 0o777, 0o1700] {
        std::fs::set_permissions(&chats, std::fs::Permissions::from_mode(wider)).unwrap();
        FileStore::new(folder.path()).unwrap();
        assert_eq!(changed().0, 0o700, "{wider:o}");
    }
}

#[test]
fn the_active_chats_are_read_without_reading_the_idle_ones() {
    let folder = Folder::new("chat-store-active");
    let store = FileStore::new(folder.path()).unwrap();
    let idle = store.create(json!({}), None).unwrap();
    let waiting = store.create(json!({}), None).unwrap();
    store
        .update(
            &waiting,
            Change::Send {
                text: "Hello?".into(),
            },
        )
        .unwrap();
    let only = vec![waiting];
    let listed = |store: &FileStore| -> Vec<ChatId> {
        (store.active().unwrap().into_iter())
            .map(|(chat, _)| chat)
            .collect()
    };
    assert_eq!(listed(&store), only);

    // An idle chat's file left by a crash is dropped once seen.
    let index = folder.path().join("chats/.active");
    std::fs::File::create(index.join(idle.as_str())).unwrap();
    assert_eq!(listed(&store), only);
    assert!(!index.join(idle.as_str()).exists());

    // The idle chat's head isn't read: one that can't be read doesn't fail the list.
    std::fs::write(store.folder(&idle).join("chat.json"), "not a chat").unwrap();
    assert_eq!(listed(&store), only);
    assert_eq!(store.read(&idle).unwrap_err().kind, Kind::Failed);
}

#[test]
fn a_head_is_read_without_the_items() {
    let folder = Folder::new("chat-store-head");
    let store = FileStore::new(folder.path()).unwrap();
    let chat = store.create(json!({}), None).unwrap();
    store
        .update(
            &chat,
            Change::Send {
                text: "Hello?".into(),
            },
        )
        .unwrap();
    let head = store.read(&chat).unwrap().head;
    // Items that can't be read fail a read, but not the head's.
    std::fs::write(store.folder(&chat).join("items.jsonl"), "not an item\n").unwrap();
    assert_eq!(store.read(&chat).unwrap_err().kind, Kind::Failed);
    assert_eq!(store.head(&chat).unwrap(), head);
}

#[test]
fn a_window_decodes_only_its_own_items_each_from_its_latest_line() {
    let folder = Folder::new("chat-store-window");
    let store = FileStore::new(folder.path()).unwrap();
    let chat = store.create(json!({}), None).unwrap();
    let items = store.folder(&chat).join("items.jsonl");
    // An oldest item no line of which decodes as an item, an item whose first line doesn't
    // decode but whose latest does, and two more; the ids are those a CLI could give, one with
    // an escape.
    let lines = [
        r#"{"kind":"from_a_later_eevee","id":"old"}"#,
        r#"{"kind":"note","id":"n\"1","text":5}"#,
        r#"{"kind":"note","id":"n2","text":"Two"}"#,
        r#"{"kind":"note","id":"n\"1","text":"One"}"#,
        r#"{"kind":"note","id":"n3","text":"Three"}"#,
    ];
    std::fs::write(&items, lines.join("\n") + "\n").unwrap();
    let note = |id: &str, text: &str| Item::Note {
        id: id.into(),
        text: text.into(),
    };

    let newest = store.read_window(&chat, &Window::newest(3)).unwrap();
    assert_eq!(
        newest.items,
        [note("n\"1", "One"), note("n2", "Two"), note("n3", "Three")]
    );
    assert_eq!((newest.first_seq, newest.total), (1, 4));
    // The whole read, and a window holding the oldest item, decode it, and fail.
    assert_eq!(store.read(&chat).unwrap_err().kind, Kind::Failed);
    let error = store.read_window(&chat, &Window::newest(4)).unwrap_err();
    assert_eq!(error.kind, Kind::Failed);
    assert!(error.to_string().contains("line 1"), "{error}");

    // A line with no id can't be placed, so it fails every window.
    std::fs::write(&items, lines.join("\n") + "\nnot an item\n").unwrap();
    let error = store.read_window(&chat, &Window::newest(1)).unwrap_err();
    assert!(error.to_string().contains("line 6"), "{error}");
}

#[test]
fn a_fingerprint_is_64_lowercase_hex_digits() {
    let good = "0123456789abcdef".repeat(4);
    let fingerprint: Fingerprint = good.parse().unwrap();
    assert_eq!(fingerprint.as_str(), good);
    assert_eq!(
        serde_json::from_value::<Fingerprint>(json!(good)).unwrap(),
        fingerprint
    );
    for bad in [
        String::new(),
        "f".into(),
        good.to_uppercase(),
        good[1..].into(),
        format!("{good}0"),
        format!("{}g", &good[1..]),
    ] {
        assert_eq!(
            bad.parse::<Fingerprint>().unwrap_err().kind,
            Kind::Refused,
            "{bad}"
        );
        // A store that kept one refuses it as it reads it back.
        assert!(
            serde_json::from_value::<Fingerprint>(json!(bad)).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_chat_id_is_32_hex_digits() {
    let id = ChatId::new().unwrap();
    assert_eq!(id.as_str().parse::<ChatId>().unwrap(), id);
    for bad in [
        "",
        "../../etc",
        &id.as_str().to_uppercase(),
        &id.as_str()[1..],
    ] {
        assert_eq!(
            bad.parse::<ChatId>().unwrap_err().kind,
            Kind::Refused,
            "{bad}"
        );
    }
}

#[test]
fn a_choice_records_a_missing_ai_and_keeps_one_there() {
    let folder = Folder::new("chat-store-choose");
    let store = FileStore::new(folder.path()).unwrap();
    let choice = |ai, model: &str| Choice {
        ai,
        model: Some(model.into()),
        effort: None,
        context_budget: None,
    };
    let chat = store.create(json!({"level": "auto"}), None).unwrap();
    store
        .update(&chat, Change::Choose(choice(Ai::Devin, "m-1-high-fast")))
        .unwrap();
    assert_eq!(
        store.head(&chat).unwrap().settings,
        json!({"ai": "devin", "model": "m-1-high-fast", "level": "auto"})
    );
    let error = store
        .update(&chat, Change::Choose(choice(Ai::Claude, "opus")))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert_eq!(
        store.head(&chat).unwrap().settings,
        json!({"ai": "devin", "model": "m-1-high-fast", "level": "auto"})
    );
    // Setting the AI is still refused: it is chosen.
    let error = store
        .update(
            &chat,
            Change::Set {
                key: "ai".into(),
                value: json!("claude"),
            },
        )
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
}
