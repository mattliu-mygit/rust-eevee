//! The store contract (`eevee_chat::store::contract`, feature `contract`) for [`FileStore`].

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

use eevee_chat::store::contract::suite;
use eevee_chat::store::{FileStore, Store};
use eevee_chat::{ChatId, Kind};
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
