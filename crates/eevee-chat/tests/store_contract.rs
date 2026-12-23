//! The store contract (`eevee_chat::store::contract`, feature `contract`) for [`FileStore`].

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

use eevee_chat::store::contract::suite;
use eevee_chat::store::{Change, FileStore, Store};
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

    // A store made before the index of active chats gets one, from every chat's head.
    let index = folder.path().join("chats/.active");
    std::fs::remove_dir_all(&index).unwrap();
    let store = FileStore::new(folder.path()).unwrap();
    assert!(index.is_dir());
    assert_eq!(listed(&store), only);

    // An idle chat's file left by a crash is dropped once seen.
    std::fs::File::create(index.join(idle.as_str())).unwrap();
    assert_eq!(listed(&store), only);
    assert!(!index.join(idle.as_str()).exists());

    // The idle chat's head isn't read: one that can't be read doesn't fail the list.
    std::fs::write(store.folder(&idle).join("chat.json"), "not a chat").unwrap();
    assert_eq!(listed(&store), only);
    assert_eq!(store.read(&idle).unwrap_err().kind, Kind::Failed);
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
