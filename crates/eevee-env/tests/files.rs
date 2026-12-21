//! Environment files a product shipped before this crate, scrubbed: each fixture keeps a real
//! file's keys, their order, and the length of every list, with neutral values. They are read
//! with the format that product reads them with: its own names for the work environments' keys,
//! and a store that may not archive its checkout (`head`) or its `.git`, or its own state.

use std::path::PathBuf;

use eevee_env::file::default_resources;
use eevee_env::{EnvironmentFile, Format, SecretSource, Setup};
use eevee_sandbox::types::{Network, Resources};

fn format() -> Format {
    Format {
        work_network: "review_network",
        work_resources: "review_resources",
        archive_allowed: |p| {
            p != "head"
                && p != "head/.git"
                && !p.starts_with("head/.git/")
                && !p.starts_with(".whooper")
        },
    }
}

fn read(name: &str) -> EnvironmentFile {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/environments")
        .join(name);
    EnvironmentFile::read(&path, &format()).unwrap()
}

#[test]
fn every_shipped_file_reads_unchanged() {
    for name in [
        "two-ecosystems.json",
        "one-ecosystem.json",
        "service-with-start.json",
        "monorepo-with-minted-secret.json",
    ] {
        let file = read(name);
        assert!(file.image.starts_with("registry.example.com/"), "{name}");
        assert!(matches!(file.setup, Some(Setup::Script(_))), "{name}");
        assert!(
            matches!(file.setup_network, Network::Allow { .. }),
            "{name}"
        );
        assert_eq!(file.work_hosts, Vec::<String>::new(), "{name}");
        assert_eq!(file.resources, default_resources(), "{name}");
        assert_eq!(
            file.work_resources,
            Resources {
                cpu: "16".into(),
                memory: "32Gi".into()
            },
            "{name}"
        );
        let store = file.store.as_ref().unwrap();
        assert_eq!((store.keep, store.prune), (2, true), "{name}");
    }
}

#[test]
fn the_shipped_files_keep_their_stores_secrets_and_starts() {
    let file = read("two-ecosystems.json");
    let store = file.store.unwrap();
    assert_eq!(store.lockfiles, ["Cargo.lock", "web/package-lock.json"]);
    assert_eq!(store.archive, [".cargo", ".npm", "head/web/node_modules"]);
    assert!(store.setup.is_none() && store.invalidate.is_empty());
    assert!(file.setup_secrets.is_empty() && file.start.is_none());

    let file = read("service-with-start.json");
    assert_eq!(
        file.start.as_deref(),
        Some("[ -x /workspace/.db/start ] && /workspace/.db/start || true")
    );
    assert_eq!(file.store.unwrap().invalidate, ["db/migrations/**"]);

    let file = read("monorepo-with-minted-secret.json");
    let Network::Allow { hosts } = &file.setup_network else {
        panic!("{:?}", file.setup_network)
    };
    assert_eq!(hosts.len(), 13);
    assert_eq!(file.provider_secrets(), Vec::<&str>::new());
    let secret = &file.local_secrets()[0];
    assert_eq!(secret.name, "REGISTRY_TOKEN");
    let SecretSource::Command { argv, json_field } = &secret.source else {
        panic!("{:?}", secret.source)
    };
    assert_eq!(
        (argv.len(), argv[0].as_str(), json_field),
        (3, "/bin/sh", &None)
    );
    assert!(
        secret
            .fix
            .as_deref()
            .unwrap()
            .starts_with("sign in with example-cli login")
    );
    let store = file.store.as_ref().unwrap();
    assert!(matches!(store.setup, Some(Setup::Script(_))));
    assert_eq!(file.store_setup(), store.setup.as_ref());
    assert_eq!(store.lockfiles.len(), 5);
    assert_eq!(
        store.invalidate,
        ["services/api/migrations/**", "apps/web/patches/**"]
    );
    assert_eq!(store.archive.len(), 4);
}

#[test]
fn the_products_format_still_refuses_what_it_refused() {
    let format = format();
    for (text, why) in [
        (
            r#"{"image": "i", "review_network": {"mode": "open"}}"#,
            "review_network can't be open",
        ),
        (
            r#"{"image": "i", "work_network": {"mode": "off"}}"#,
            "holds work_network",
        ),
        (
            r#"{"image": "i", "store": {"lockfiles": ["a"], "archive": ["head"]}}"#,
            "store must be",
        ),
        (
            r#"{"image": "i", "store": {"lockfiles": ["a"], "archive": ["head/.git/objects"]}}"#,
            "store must be",
        ),
        (
            r#"{"image": "i", "store": {"lockfiles": ["a"], "archive": [".whooper-setup-env"]}}"#,
            "store must be",
        ),
    ] {
        let e = EnvironmentFile::parse(text, &format).unwrap_err();
        assert!(e.message.contains(why), "{text}: {e}");
    }
    let file = EnvironmentFile::parse(
        r#"{"image": "i", "review_resources": {"cpu": "4", "memory": "8Gi"}}"#,
        &format,
    )
    .unwrap();
    assert_eq!(file.work_resources.cpu, "4");
}
