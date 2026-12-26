//! The model lists (`eevee_chat::choices`) against a stand-in `devin`, which prints the list a
//! test writes, and eevee's stand-in Codex app-server: a list is read once and kept while fresh,
//! a stale one comes back at once and is read again in the background, another CLI version or a
//! refresh reads it again; and a chat's choice (`actions::choose`) is checked against the kept
//! list and keeps the chat's AI. Each test that runs a CLI runs in a child test process whose
//! `PATH` holds only the stand-ins and `/usr/bin:/bin`, so no real CLI runs.

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use eevee_chat::choice::Choice;
use eevee_chat::choices::{self, Ai, Choices};
use eevee_chat::store::{FileStore, Store};
use eevee_chat::{Kind, actions};
use eevee_os::spawn::Spawn;
use serde_json::{Value, json};
use support::{Folder, stand_in};

/// Set in the child test process to the world's folder.
const ROOT_VAR: &str = "EEVEE_CHAT_CHOICES_ROOT";

/// Runs `body` with the world's folder in a child test process whose `PATH` is the stand-ins'
/// `bin/` and `/usr/bin:/bin`, and whose `HOME` is an empty folder; in the child, runs it.
fn in_world(name: &str, body: impl FnOnce(&Path)) {
    if let Ok(root) = std::env::var(ROOT_VAR) {
        body(Path::new(&root));
        return;
    }
    let folder = Folder::new(name);
    let root = folder.path();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|bin| bin.join("python3"))
        .find(|python| python.is_file())
        .expect("python3 on PATH");
    // eevee's stand-ins, `devin` then replaced by one that prints the list a test writes.
    support::stand_ins()
        .install(&folder.bin(), &python)
        .unwrap();
    stand_in(
        &folder.bin(),
        "devin",
        &format!(
            "[ \"$*\" = 'models list --format json' ] || exit 2\n\
             echo listed >> '{root}/calls'\n\
             cat '{root}/models.json'",
            root = root.display()
        ),
    );
    std::fs::create_dir_all(root.join("home")).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads", "1"])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", folder.bin().display()))
        .env("HOME", root.join("home"))
        .env("TMPDIR", std::env::temp_dir())
        .env(ROOT_VAR, root)
        .output_locked()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains(" 1 passed"),
        "{name}: {stdout}{}",
        String::from_utf8_lossy(&child.stderr)
    );
}

/// Makes the stand-in `devin` list one family, `family`, with the variants `ids`, the first
/// with a window of 1 000 000 tokens and the rest with none.
fn lists(root: &Path, family: &str, ids: &[&str]) {
    let variants: Vec<Value> = (ids.iter().enumerate())
        .map(|(at, id)| {
            let mut variant = json!({"model_uid": id, "label": id.to_uppercase(), "is_new": false});
            if at == 0 {
                variant["max_context_tokens"] = json!(1_000_000);
            }
            variant
        })
        .collect();
    let listed = json!({"families": [{"family_label": family.to_uppercase(), "slug": family,
                                      "aliases": [], "variants": variants}]});
    std::fs::write(root.join("models.json"), listed.to_string()).unwrap();
}

/// How many times the stand-in `devin` listed its models.
fn listings(root: &Path) -> usize {
    std::fs::read_to_string(root.join("calls"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// The models of `list`, in order.
fn models(list: &Choices) -> Vec<&str> {
    (list.families.iter())
        .flat_map(|family| &family.options)
        .map(|option| option.model.as_str())
        .collect()
}

/// Changes the kept list of `ai` in `dir` with `change`.
fn edit_kept(dir: &Path, ai: &str, change: impl FnOnce(&mut Value)) {
    let path = dir.join(format!("{ai}.json"));
    let mut kept: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    change(&mut kept);
    std::fs::write(&path, kept.to_string()).unwrap();
}

#[test]
fn devins_list_is_kept_while_fresh_and_read_again_once_stale_or_on_another_version() {
    in_world(
        "devins_list_is_kept_while_fresh_and_read_again_once_stale_or_on_another_version",
        |root| {
            let dir = root.join("choices");
            lists(root, "m-1", &["m-1-low", "m-1-high-fast"]);
            let list = choices::choices(Ai::Devin, &dir).unwrap();
            assert_eq!(models(&list), ["m-1-low", "m-1-high-fast"]);
            let json = serde_json::to_value(&list).unwrap();
            assert_eq!(
                json["families"],
                json!([{"id": "m-1", "label": "M-1", "options": [
                    {"model": "m-1-low", "effort": "low", "fast": false, "label": "M-1-LOW",
                     "window": 1_000_000},
                    {"model": "m-1-high-fast", "effort": "high", "fast": true,
                     "label": "M-1-HIGH-FAST", "window": null}]}])
            );
            assert_eq!(
                (json["ai"].clone(), json["stale"].clone()),
                (json!("devin"), json!(false))
            );
            assert_eq!(listings(root), 1);

            // Fresh, it is kept, whatever Devin lists now.
            lists(root, "m-2", &["m-2-medium"]);
            let kept = choices::choices(Ai::Devin, &dir).unwrap();
            assert_eq!((kept.clone(), listings(root)), (list.clone(), 1));

            // Stale, the kept list comes back at once, and the new one replaces it soon after.
            edit_kept(&dir, "devin", |kept| kept["fetchedMs"] = json!(1_000));
            let stale = choices::choices(Ai::Devin, &dir).unwrap();
            assert_eq!(
                (models(&stale), stale.stale),
                (vec!["m-1-low", "m-1-high-fast"], true)
            );
            assert_eq!(stale.fetched_at, "1970-01-01T00:00:01Z");
            let since = Instant::now();
            let fresh = loop {
                let cached = choices::cached(Ai::Devin, &dir).unwrap();
                if !cached.stale {
                    break cached;
                }
                assert!(since.elapsed() < Duration::from_secs(30), "{cached:?}");
                std::thread::sleep(Duration::from_millis(20));
            };
            assert_eq!(models(&fresh), ["m-2-medium"]);
            assert_eq!(listings(root), 2);

            // A list kept for another version of Devin is read again before it returns.
            lists(root, "m-3", &["m-3-max"]);
            edit_kept(&dir, "devin", |kept| kept["version"] = json!("3000.11.1"));
            let list = choices::choices(Ai::Devin, &dir).unwrap();
            assert_eq!(
                (models(&list), list.stale, listings(root)),
                (vec!["m-3-max"], false, 3)
            );

            // A refresh reads it now; a forgotten one is read again.
            lists(root, "m-4", &["m-4-low"]);
            let list = actions::choices(&dir, Ai::Devin, true).unwrap();
            assert_eq!((models(&list), listings(root)), (vec!["m-4-low"], 4));
            choices::forget(Ai::Devin, &dir).unwrap();
            assert_eq!(choices::cached(Ai::Devin, &dir), None);
            actions::choices(&dir, Ai::Devin, false).unwrap();
            assert_eq!(listings(root), 5);
        },
    );
}

#[test]
fn a_list_devin_prints_that_doesnt_read_keeps_nothing() {
    in_world(
        "a_list_devin_prints_that_doesnt_read_keeps_nothing",
        |root| {
            let dir = root.join("choices");
            std::fs::write(root.join("models.json"), r#"{"families": [{"slug": "m"}]}"#).unwrap();
            let refused = choices::choices(Ai::Devin, &dir).unwrap_err();
            assert!(
                refused.message.contains("no list eevee can read"),
                "{refused}"
            );
            assert_eq!(choices::cached(Ai::Devin, &dir), None);
        },
    );
}

#[test]
fn codexs_list_is_its_app_servers_models_it_doesnt_hide_at_each_effort() {
    in_world(
        "codexs_list_is_its_app_servers_models_it_doesnt_hide_at_each_effort",
        |root| {
            let dir = root.join("choices");
            let list = choices::choices(Ai::Codex, &dir).unwrap();
            let first = &list.families[0];
            assert_eq!(
                (first.id.as_str(), first.label.as_str()),
                ("invented-model", "Invented Model")
            );
            let options: Vec<(&str, Option<&str>, &str)> = (first.options.iter())
                .map(|o| (o.model.as_str(), o.effort.as_deref(), o.label.as_str()))
                .collect();
            assert_eq!(
                options,
                [
                    ("invented-model", Some("low"), "Invented Model Low"),
                    ("invented-model", Some("medium"), "Invented Model Medium"),
                    ("invented-model", Some("high"), "Invented Model High"),
                    ("invented-model", Some("xhigh"), "Invented Model XHigh"),
                ]
            );
            // The hidden model isn't offered.
            assert!(!models(&list).contains(&"invented-hidden"), "{list:?}");
            // The app-server's folder went with it, and the list is kept.
            assert!(!dir.join(".codex-models").exists());
            assert_eq!(
                choices::cached(Ai::Codex, &dir).unwrap().families,
                list.families
            );
        },
    );
}

/// Keeps `ai`'s list in `dir` as the models `ids`, each at the efforts `efforts`.
fn keep(dir: &Path, ai: &str, ids: &[&str], efforts: &[Option<&str>]) {
    let options: Vec<Value> = (ids.iter())
        .flat_map(|id| {
            (efforts.iter()).map(
                move |effort| json!({"model": id, "effort": effort, "fast": false, "label": id}),
            )
        })
        .collect();
    let kept = json!({"version": "1", "fetchedMs": 1_000,
                      "families": [{"id": "f", "label": "F", "options": options}]});
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{ai}.json")), kept.to_string()).unwrap();
}

fn choice(ai: Ai, model: Option<&str>, effort: Option<&str>) -> Choice {
    Choice {
        ai,
        model: model.map(str::to_string),
        effort: effort.map(str::to_string),
        context_budget: None,
    }
}

#[test]
fn a_choice_changes_the_chats_model_and_effort_as_the_list_offers_and_keeps_its_ai() {
    let folder = Folder::new("chat-choose");
    let store = FileStore::new(folder.path()).unwrap();
    let dir: PathBuf = folder.path().join("choices");
    let settings = |store: &FileStore, chat| store.read(chat).unwrap().head.settings;
    keep(&dir, "codex", &["m-1", "m-2"], &[Some("low"), Some("high")]);
    let codex = json!({"ai": "codex", "model": "m-1", "mine": true});
    let chat = actions::new_chat(&store, codex, None).unwrap();

    actions::choose(
        &store,
        &chat,
        choice(Ai::Codex, Some("m-2"), Some("high")),
        &dir,
    )
    .unwrap();
    assert_eq!(
        settings(&store, &chat),
        json!({"ai": "codex", "model": "m-2", "effort": "high", "mine": true})
    );
    // A context budget goes in the settings too, and a choice without one removes it.
    let budget = Choice {
        context_budget: Some(300_000),
        ..choice(Ai::Codex, Some("m-2"), Some("high"))
    };
    actions::choose(&store, &chat, budget, &dir).unwrap();
    assert_eq!(
        settings(&store, &chat),
        json!({"ai": "codex", "model": "m-2", "effort": "high", "context_budget": 300_000,
               "mine": true})
    );
    // A choice without an effort leaves it to the CLI.
    actions::choose(&store, &chat, choice(Ai::Codex, Some("m-1"), None), &dir).unwrap();
    assert_eq!(
        settings(&store, &chat),
        json!({"ai": "codex", "model": "m-1", "mine": true})
    );

    for (refused, why) in [
        (
            choice(Ai::Codex, Some("m-3"), None),
            "nothing chosen: codex has no model m-3",
        ),
        (
            choice(Ai::Codex, Some("m-1"), Some("max")),
            "nothing chosen: codex's m-1 takes no effort max",
        ),
        (
            choice(Ai::Claude, Some("opus"), None),
            "this chat runs codex; start a new chat to run claude",
        ),
        (
            Choice {
                context_budget: Some(250_000),
                ..choice(Ai::Codex, Some("m-1"), None)
            },
            "codex's context_budget is 200000, 300000, 400000, or 500000 tokens, not 250000",
        ),
    ] {
        let error = actions::choose(&store, &chat, refused, &dir).unwrap_err();
        assert_eq!((error.kind, error.message.as_str()), (Kind::Refused, why));
    }
    assert_eq!(
        settings(&store, &chat),
        json!({"ai": "codex", "model": "m-1", "mine": true})
    );

    // With no list kept, a Devin model is taken as named, but never an effort.
    let devin = actions::new_chat(&store, json!({"ai": "devin"}), None).unwrap();
    let model = "m-1-high-fast";
    actions::choose(&store, &devin, choice(Ai::Devin, Some(model), None), &dir).unwrap();
    assert_eq!(
        settings(&store, &devin),
        json!({"ai": "devin", "model": model})
    );
    let error = actions::choose(
        &store,
        &devin,
        choice(Ai::Devin, Some(model), Some("high")),
        &dir,
    )
    .unwrap_err();
    assert!(error.message.contains("devin takes no effort"), "{error}");
}

#[test]
fn a_choice_records_the_ai_of_a_chat_whose_settings_name_none_and_never_changes_one() {
    let folder = Folder::new("chat-choose-no-ai");
    let store = FileStore::new(folder.path()).unwrap();
    let dir: PathBuf = folder.path().join("choices");
    let settings = |store: &FileStore, chat| store.read(chat).unwrap().head.settings;
    keep(&dir, "codex", &["m-1", "m-2"], &[Some("low"), Some("high")]);
    // A chat made before choices, whose AI the product recorded elsewhere.
    let made = json!({"model": "x", "mine": true});

    // Every refusal still holds, and records nothing.
    let chat = actions::new_chat(&store, made.clone(), None).unwrap();
    for (refused, why) in [
        (
            choice(Ai::Codex, Some("m-3"), None),
            "nothing chosen: codex has no model m-3",
        ),
        (
            choice(Ai::Codex, Some("m-1"), Some("max")),
            "nothing chosen: codex's m-1 takes no effort max",
        ),
        (
            Choice {
                context_budget: Some(250_000),
                ..choice(Ai::Codex, Some("m-1"), None)
            },
            "codex's context_budget is 200000, 300000, 400000, or 500000 tokens, not 250000",
        ),
    ] {
        let error = actions::choose(&store, &chat, refused, &dir).unwrap_err();
        assert_eq!((error.kind, error.message.as_str()), (Kind::Refused, why));
    }
    let error = actions::choose(
        &store,
        &chat,
        choice(Ai::Devin, Some("m-1-high-fast"), Some("high")),
        &dir,
    )
    .unwrap_err();
    assert!(error.message.contains("devin takes no effort"), "{error}");
    assert_eq!(settings(&store, &chat), made);

    // A choice the chat takes records its AI with the rest.
    let budget = Choice {
        context_budget: Some(300_000),
        ..choice(Ai::Codex, Some("m-2"), Some("high"))
    };
    actions::choose(&store, &chat, budget, &dir).unwrap();
    assert_eq!(
        settings(&store, &chat),
        json!({"ai": "codex", "model": "m-2", "effort": "high", "context_budget": 300_000,
               "mine": true})
    );
    // From then on the chat keeps that AI.
    let error =
        actions::choose(&store, &chat, choice(Ai::Claude, Some("opus"), None), &dir).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (
            Kind::Refused,
            "this chat runs codex; start a new chat to run claude"
        )
    );

    // An `ai` that isn't an AI's name is never replaced, nor are settings that aren't an object.
    for made in [json!({"ai": 5}), json!(null), json!(["codex"])] {
        let chat = actions::new_chat(&store, made.clone(), None).unwrap();
        let error =
            actions::choose(&store, &chat, choice(Ai::Codex, Some("m-1"), None), &dir).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{made}");
        assert_eq!(store.read(&chat).unwrap().head.settings, made);
    }
}
