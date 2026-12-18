//! A provider run from a snapshot, and the shell commands a run on a provider runs before its
//! CLI (`RunSpec::before`): a run from a snapshot finds the files a setup environment left in the
//! snapshot's folder; before commands run in order, in the run's workdir, with the run's
//! environment minus the login variable, and their output comes back only through the
//! redaction, when one fails; they count against the run's timeout and honour its cancel, and a
//! provider that lost one's answer is retried, as before the CLI starts.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`
//! ([`provider`]), as in `tests/provider_run.rs`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::Event;
use eevee::spec::{Level, Login, Placement, SNAPSHOT_FOLDER};
use eevee_sandbox::types::{CreateRequest, EnvironmentDefinition, Network, Resources, SnapshotId};
use provider::*;
use serde_json::json;

/// A Claude stand-in that reads its prompt, runs `then`, and replays a short answer.
fn claude_then(then: &str) -> String {
    format!(
        "cat >/dev/null\n{then}\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    )
}

#[test]
fn a_run_from_a_snapshot_sees_the_setup_files() {
    let world = World::new("snapshot");
    world.stand_in(
        "claude",
        &claude_then(
            "root=$(cd \"$FAKE_PROVIDER_ROOT\" && pwd -P)\n\
             cat \"$FAKE_PROVIDER_ROOT/workspace/deps/marker\" >\"$dir/seen-marker\"\n\
             echo \"$(pwd -P)\" | sed \"s|^$root||\" >\"$dir/seen-cwd\"",
        ),
    );
    let provider = world.provider();

    // The product's setup: an environment of its own whose setup command fills the snapshot's
    // folder, snapshotted and deleted.
    let setup = provider
        .create(&CreateRequest {
            definition: EnvironmentDefinition {
                image: IMAGE.into(),
                install: Some("mkdir -p deps && echo built >deps/marker".into()),
                workdir: SNAPSHOT_FOLDER.into(),
                resources: Resources {
                    cpu: "1".into(),
                    memory: "1Gi".into(),
                },
                lifetime_seconds: 600,
                network: Network::Off,
                secrets: Vec::new(),
                services: None,
            },
            labels: BTreeMap::from([("team".to_string(), "agents".to_string())]),
            idempotency_key: "setup-1".into(),
            from_snapshot: None,
        })
        .unwrap();
    let SnapshotId(snapshot) = provider.snapshot(&setup).unwrap();
    provider.delete(&setup).unwrap();

    let mut spec = world.spec(claude(), Level::None, &provider);
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot.clone());
    let (result, _) = run(&spec, "Go.");
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");

    // The setup's file is at its path; the CLI still starts in the run's own workdir, which
    // holds only the local workdir's contents.
    assert_eq!(
        std::fs::read_to_string(world.path().join("seen-marker")).unwrap(),
        "built\n"
    );
    let cwd = std::fs::read_to_string(world.path().join("seen-cwd")).unwrap();
    assert!(
        cwd.starts_with("/tmp/eevee-run-") && cwd.trim_end().ends_with("/work"),
        "{cwd}"
    );
    let created = world.sent("create");
    let run = created.last().unwrap();
    assert_eq!(run["from_snapshot"], json!(snapshot));
    assert_eq!(run["definition"]["workdir"], SNAPSHOT_FOLDER);
    assert!(world.environments().is_empty());
    world.assert_no_secret();
    provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
}

#[test]
fn before_commands_run_first_and_a_failing_one_fails_the_run() {
    // Two before commands, then the CLI: in that order, each in the run's workdir with the
    // run's environment, minus the login variable.
    let world = World::new("before");
    let order = world.path().join("order");
    world.stand_in(
        "claude",
        &claude_then(&format!("echo cli >>'{}'", order.display())),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.env = BTreeMap::from([("MY_TOOL_MODE".to_string(), "quiet".to_string())]);
    let root = "$(cd \"$FAKE_PROVIDER_ROOT\" && pwd -P)";
    spec.before = vec![
        format!(
            "echo \"before 1 $(pwd -P | sed \"s|^{root}||\")\" >>'{}'; env >'{}'",
            order.display(),
            world.path().join("before-env").display()
        ),
        format!("echo 'before 2' >>'{}'", order.display()),
    ];
    let (result, _) = run(&spec, "Go.");
    result.unwrap();
    let ran = std::fs::read_to_string(&order).unwrap();
    let lines: Vec<&str> = ran.lines().collect();
    assert_eq!(lines.len(), 3, "{ran}");
    assert!(
        lines[0].starts_with("before 1 /tmp/eevee-run-") && lines[0].ends_with("/work"),
        "{ran}"
    );
    assert_eq!(lines[1..], ["before 2", "cli"]);
    let env = std::fs::read_to_string(world.path().join("before-env")).unwrap();
    assert!(
        env.lines().any(|line| line == "MY_TOOL_MODE=quiet"),
        "{env}"
    );
    assert!(
        env.lines()
            .any(|line| line.starts_with("HOME=/tmp/eevee-run-") && line.ends_with("/home")),
        "{env}"
    );
    assert!(!env.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{env}");
    assert!(!env.contains(CLAUDE_SECRET), "{env}");
    world.assert_no_secret();
    assert!(world.environments().is_empty());

    // The second of three fails: the run fails with the end of their output, redacted (the
    // command printed Devin's login file), and neither the third nor the CLI runs.
    let world = World::new("before-fails");
    let order = world.path().join("order");
    world.stand_in("devin", &format!("echo cli >>'{}'", order.display()));
    let provider = world.provider();
    let mut spec = world.spec(devin(), Level::None, &provider);
    spec.before = vec![
        "echo starting".into(),
        "head -c 10000 /dev/zero | tr '\\0' x; echo; \
         cat \"$FAKE_PROVIDER_ROOT$HOME/.local/share/devin/credentials.toml\"; \
         echo the-end; exit 3"
            .into(),
        format!("echo never >>'{}'", order.display()),
    ];
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    let message = error.message.as_str();
    assert!(
        message.contains("before command 2 of 3 exited 3"),
        "{message}"
    );
    assert!(message.contains("the-end"), "{message}");
    assert!(message.contains("[redacted]"), "{message}");
    assert!(!message.contains(DEVIN_TOKEN), "{message}");
    // The last 4 KiB: the start of the first command's output is gone.
    assert!(!message.contains("starting"), "{message}");
    assert!(message.len() < 4096 + 400, "{} bytes", message.len());
    assert!(!order.exists());
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_failing_before_command_is_named_when_its_output_cant_be_read_back() {
    // The command fails and leaves a folder where its output file was, which the redaction
    // refuses; then the provider loses the redaction's answer. Either way the run fails as the
    // before command did, saying why its output is missing, and isn't retried: the CLI never
    // started, but the command already failed.
    for (name, command, faults, why) in [
        (
            "folder",
            "rm ../run/before.log && mkdir ../run/before.log; exit 3",
            json!([]),
            "the redaction exited",
        ),
        (
            "lost",
            "echo failing; exit 3",
            json!([{"method": "exec", "argv": "perl", "kind": "no_response"}]),
            "no_response",
        ),
    ] {
        let world = World::new(&format!("before-unread-{name}"));
        let order = world.path().join("order");
        world.stand_in(
            "claude",
            &claude_then(&format!("echo cli >>'{}'", order.display())),
        );
        let provider = world.provider_with(faults, json!({}));
        let mut spec = world.spec(claude(), Level::None, &provider);
        spec.before = vec![command.into()];
        let (result, events) = run(&spec, "Go.");
        let error = result.unwrap_err();
        assert_eq!(error.kind, Kind::Failed, "{name}: {error}");
        let message = error.message.as_str();
        assert!(
            message.contains("before command 1 of 1 exited 3"),
            "{name}: {message}"
        );
        assert!(message.contains(why), "{name}: {message}");
        assert!(!order.exists(), "{name}");
        assert_eq!(world.sent("create").len(), 1, "{name}");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Status { text } if text.starts_with("retrying"))),
            "{name}: {events:?}"
        );
        world.assert_no_secret();
        assert!(world.environments().is_empty(), "{name}");
    }
}

#[test]
fn a_slow_setup_takes_its_own_budget_not_the_clis() {
    // The provider holds the create back 2 s and a before command takes 1 s; then the CLI takes
    // 1.5 s of its 2 s timeout, which setup didn't eat into.
    let world = World::new("setup-budget");
    world.stand_in("claude", &claude_then("sleep 1.5"));
    let provider = world.provider_with(json!([{"method": "create", "delay": 2}]), json!({}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(2);
    placement(&mut spec).setup_timeout = Duration::from_secs(10);
    spec.before = vec!["sleep 1".into()];
    let (result, _) = run(&spec, "Go.");
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");
    // The CLI's command had the whole timeout, and the environment lives both budgets plus 5
    // minutes.
    let timeouts: Vec<u64> = world
        .sent("exec")
        .iter()
        .filter(|exec| exec["argv"].as_array().unwrap().contains(&json!("claude")))
        .map(|exec| exec["timeout_seconds"].as_u64().unwrap())
        .collect();
    assert_eq!(timeouts, [2]);
    let created = world.sent("create");
    assert_eq!(created[0]["definition"]["lifetime_seconds"], 10 + 2 + 300);
    assert!(world.environments().is_empty());
}

#[test]
fn a_setup_past_its_budget_is_a_timeout_naming_it() {
    let world = World::new("setup-timeout");
    let ran = world.path().join("ran");
    world.stand_in(
        "claude",
        &claude_then(&format!("echo cli >>'{}'", ran.display())),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(600);
    placement(&mut spec).setup_timeout = Duration::from_secs(2);
    spec.before = vec!["sleep 60".into()];
    let started = Instant::now();
    let (result, events) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(error.message.contains("setup"), "{error}");
    assert!(error.message.contains("2s"), "{error}");
    assert!(error.transcript.is_some());
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(!ran.exists());
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { .. })),
        "{events:?}"
    );
    assert!(world.environments().is_empty());

    // An environment that would outlive the provider's longest lifetime counts both budgets.
    let provider = world.provider_with(json!([]), json!({"max_lifetime_seconds": 1000}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(400);
    placement(&mut spec).setup_timeout = Duration::from_secs(400);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("setup_timeout"), "{error}");
    placement(&mut spec).setup_timeout = Duration::ZERO;
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("setup_timeout"), "{error}");
}

#[test]
fn a_before_command_counts_against_the_setup_timeout_and_honours_the_cancel() {
    for cancelled in [false, true] {
        let world = World::new("before-slow");
        world.stand_in("claude", &claude_then(""));
        let provider = world.provider();
        let mut spec = world.spec(claude(), Level::None, &provider);
        spec.before = vec!["sleep 60".into()];
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let expected = match cancelled {
            false => {
                placement(&mut spec).setup_timeout = Duration::from_secs(3);
                Kind::Timeout
            }
            true => {
                let cancel = std::sync::Arc::clone(&cancel);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                Kind::Cancelled
            }
        };
        let started = Instant::now();
        let (result, _) = run_cancelled(&spec, "Go.", &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, expected, "{error}");
        assert!(started.elapsed() < Duration::from_secs(15), "{expected:?}");
        assert!(world.environments().is_empty(), "{expected:?}");
    }
}

#[test]
fn a_before_commands_lost_answer_is_retried_before_the_cli_starts() {
    let world = World::new("before-retried");
    let runs = world.path().join("runs");
    world.stand_in(
        "claude",
        &claude_then(&format!("echo ran >>'{}'", runs.display())),
    );
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "echo setting-up", "kind": "no_response",
                "after_forwarding": true}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.before = vec!["echo setting-up".into()];
    let (result, events) = run(&spec, "Go.");
    result.unwrap();
    assert_eq!(world.sent("create").len(), 2);
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "ran\n");
    match &events[0] {
        Event::Status { text } => assert!(
            text.starts_with("retrying: no_response: claude couldn't run before command 1"),
            "{text}"
        ),
        other => panic!("{other:?}"),
    }
    assert!(world.environments().is_empty());
}

#[test]
fn before_commands_and_snapshots_are_refused_where_they_cant_run() {
    // On this machine, before commands are refused rather than run.
    let world = World::new("before-local");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.placement = Placement::Local;
    spec.login = Login::Stored;
    spec.before = vec!["echo hi".into()];
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(error.message.contains("before"), "{error}");

    // A provider without snapshots refuses a run from one before anything is created.
    let provider = world.provider_with(json!([]), json!({"snapshots": false}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some("snap-1".into());
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("snapshot"), "{error}");
    assert!(world.sent("create").is_empty());
}
