//! The store contract (`eevee_chat::store::contract`, feature `contract`) for [`FileStore`].

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

use eevee_chat::store::contract::suite;
use eevee_chat::store::{Change, FileStore, Fingerprint, Store};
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
