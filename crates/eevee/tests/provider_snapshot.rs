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
    // The provider holds the create back 2 s and a before command takes 2 s; then the CLI takes
    // 1.5 s of its 3 s timeout, which setup didn't eat into, even the before command alone.
    let world = World::new("setup-budget");
    world.stand_in("claude", &claude_then("sleep 1.5"));
    let provider = world.provider_with(json!([{"method": "create", "delay": 2}]), json!({}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(3);
    placement(&mut spec).setup_timeout = Duration::from_secs(10);
    spec.before = vec!["sleep 2".into()];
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
    assert_eq!(timeouts, [3]);
    let created = world.sent("create");
    assert_eq!(created[0]["definition"]["lifetime_seconds"], 10 + 3 + 300);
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

/// Makes a setup environment whose `install` fills the snapshot's folder, snapshots it, and
/// deletes it: the snapshot's id.
fn snapshot_of(provider: &eevee_sandbox::client::Provider, install: &str) -> String {
    let setup = provider
        .create(&CreateRequest {
            definition: EnvironmentDefinition {
                image: IMAGE.into(),
                install: Some(install.into()),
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
            idempotency_key: format!("setup-{}", install.len()),
            from_snapshot: None,
        })
        .unwrap();
    let SnapshotId(snapshot) = provider.snapshot(&setup).unwrap();
    provider.delete(&setup).unwrap();
    snapshot
}

/// A Codex stand-in that notes where it started, relative to the environment's root, and
/// answers in its `-o` file.
const CODEX_NOTING: &str = r#"cat >/dev/null
root=$(cd "${FAKE_PROVIDER_ROOT:?}" && pwd -P)
pwd -P | sed "s|^$root||" >"$dir/seen-cwd"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$FAKE_PROVIDER_ROOT$arg"
  prev="$arg"
done
echo '{"type":"thread.started","thread_id":"t-1"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"done"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
printf 'done' >"$answer"
"#;

/// The argv eevee sent for the CLI's command, from the CLI's name on.
fn cli_argv(world: &World, cli: &str) -> Vec<String> {
    let execs = world.sent("exec");
    let argv: Vec<String> = execs
        .iter()
        .map(|exec| exec["argv"].as_array().unwrap().clone())
        .find(|argv| argv.contains(&json!(cli)))
        .unwrap_or_else(|| panic!("no exec of {cli}"))
        .iter()
        .map(|arg| arg.as_str().unwrap().to_string())
        .collect();
    let at = argv.iter().position(|arg| arg == cli).unwrap();
    argv[at..].to_vec()
}

#[test]
fn a_run_starts_in_the_snapshot_and_may_use_its_folders_and_mounts() {
    // Claude and Codex at level auto, started in the snapshot's checkout, with a folder of the
    // snapshot and a mounted folder as the profile's folders, mapped as on this machine.
    for agent in [claude(), codex()] {
        let name = match agent {
            eevee::spec::Agent::Claude { .. } => "claude",
            _ => "codex",
        };
        let world = World::new(&format!("start-in-{name}"));
        world.stand_in(
            "claude",
            &claude_then(
                "root=$(cd \"$FAKE_PROVIDER_ROOT\" && pwd -P)\n\
                 pwd -P | sed \"s|^$root||\" >\"$dir/seen-cwd\"",
            ),
        );
        world.stand_in("codex", CODEX_NOTING);
        let provider = world.provider();
        let snapshot = snapshot_of(&provider, "mkdir -p repo/sub out && echo hi >repo/file");
        let findings = world.path().join("findings");
        std::fs::create_dir_all(&findings).unwrap();
        let mut spec = world.spec(agent, Level::Auto, &provider);
        spec.profile.network = true;
        let placement = placement(&mut spec);
        placement.from_snapshot = Some(snapshot.clone());
        placement.start_in = Some("/workspace/repo".into());
        placement.mounts = vec![eevee::spec::Mount {
            local: findings,
            at: "/mnt/findings".into(),
            read_only: false,
        }];
        spec.profile.folders = vec!["/workspace/out".into(), "/mnt/findings".into()];
        let root = "$(cd \"$FAKE_PROVIDER_ROOT\" && pwd -P)";
        spec.before = vec![format!(
            "pwd -P | sed \"s|^{root}||\" >'{}'",
            world.path().join("before-cwd").display()
        )];
        let (result, _) = run(&spec, "Go.");
        result.unwrap_or_else(|e| panic!("{name}: {e}"));
        let seen = |file: &str| {
            std::fs::read_to_string(world.path().join(file))
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(seen("seen-cwd"), "/workspace/repo", "{name}");
        assert_eq!(seen("before-cwd"), "/workspace/repo", "{name}");
        let argv = cli_argv(&world, name);
        let joined = argv.join(" ");
        match name {
            "claude" => assert!(
                joined.contains(" --add-dir /workspace/out /mnt/findings "),
                "{joined}"
            ),
            _ => {
                assert!(
                    joined.contains(" --add-dir /workspace/out --add-dir /mnt/findings "),
                    "{joined}"
                );
                assert!(joined.contains(" -C /workspace/repo -"), "{joined}");
            }
        }
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
        provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
    }
}

#[test]
fn a_start_folder_or_folders_the_run_cant_keep_are_refused() {
    let world = World::new("start-in-refusals");
    let provider = world.provider();
    let base = |agent, level| {
        let mut spec = world.spec(agent, level, &provider);
        spec.profile.network = true;
        spec.profile.web = true;
        placement(&mut spec).from_snapshot = Some("snap-1".into());
        spec
    };
    let refusal = |spec: &eevee::spec::RunSpec| {
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        error.message
    };
    for (start, why) in [
        ("workspace/repo", "absolute"),
        ("/workspace/../etc", ".."),
        ("/tmp/repo", "/workspace"),
        ("/workspaces", "/workspace"),
    ] {
        let mut spec = base(claude(), Level::Auto);
        placement(&mut spec).start_in = Some(start.into());
        let message = refusal(&spec);
        assert!(message.contains(why), "{start}: {message}");
    }
    // A start folder needs the snapshot it is in.
    let mut spec = base(claude(), Level::Auto);
    placement(&mut spec).from_snapshot = None;
    placement(&mut spec).start_in = Some("/workspace/repo".into());
    assert!(refusal(&spec).contains("from_snapshot"));
    // Devin's none and read_only, and Cursor's none, need an empty folder to start in.
    for level in [Level::None, Level::ReadOnly] {
        let mut spec = base(devin(), level);
        placement(&mut spec).start_in = Some("/workspace/repo".into());
        let message = refusal(&spec);
        assert!(message.contains("empty"), "{level:?}: {message}");
    }
    // Folders only in the snapshot or on a mount, as plain absolute paths.
    for (folder, why) in [
        ("/etc", "snapshot"),
        ("out", "absolute"),
        ("/workspace/../etc", ".."),
        ("/tmp/eevee-run-1/work", "snapshot"),
    ] {
        let mut spec = base(claude(), Level::Auto);
        spec.profile.folders = vec![folder.into()];
        let message = refusal(&spec);
        assert!(message.contains(why), "{folder}: {message}");
    }
    let mut spec = base(claude(), Level::Auto);
    placement(&mut spec).from_snapshot = None;
    spec.profile.folders = vec!["/workspace/out".into()];
    assert!(refusal(&spec).contains("snapshot"));
    // Devin has no flag for folders, here as on this machine.
    let mut spec = base(devin(), Level::Auto);
    spec.profile.folders = vec!["/workspace/out".into()];
    assert!(refusal(&spec).contains("no flag"));
}

#[test]
fn the_snapshots_own_config_where_the_cli_starts_is_refused() {
    let devin_answer = || {
        let mut agent = devin();
        if let eevee::spec::Agent::Devin { options, .. } = &mut agent {
            options.answer_file = Some("answer.json".into());
        }
        agent
    };
    for (name, agent, install, start, why) in [
        (
            "claude-settings",
            claude(),
            "mkdir -p repo/.claude && echo {} >repo/.claude/settings.json",
            "/workspace/repo",
            ".claude/settings.json",
        ),
        (
            "codex-above",
            codex(),
            "mkdir -p repo .codex && echo x >.codex/config.toml",
            "/workspace/repo",
            ".codex/config.toml",
        ),
        (
            "devin-folder",
            devin(),
            "mkdir -p repo/sub/.devin",
            "/workspace/repo/sub",
            ".devin",
        ),
        (
            "claude-linked-config",
            claude(),
            "mkdir -p repo elsewhere && ln -s ../elsewhere repo/.claude",
            "/workspace/repo",
            ".claude/settings.json",
        ),
        (
            "linked-folder",
            claude(),
            "mkdir -p real && ln -s real repo",
            "/workspace/repo",
            "link",
        ),
        (
            "missing",
            claude(),
            "mkdir -p other",
            "/workspace/repo",
            "isn't a folder",
        ),
        (
            "devin-answer",
            devin_answer(),
            "mkdir -p repo && echo stale >repo/answer.json",
            "/workspace/repo",
            "answer.json",
        ),
    ] {
        let world = World::new(&format!("start-in-{name}"));
        let ran = world.path().join("ran");
        for cli in ["claude", "codex", "devin"] {
            world.stand_in(cli, &format!("echo ran >>'{}'", ran.display()));
        }
        let provider = world.provider();
        let snapshot = snapshot_of(&provider, install);
        let mut spec = world.spec(agent, Level::Auto, &provider);
        spec.profile.network = true;
        spec.profile.web = true;
        placement(&mut spec).from_snapshot = Some(snapshot);
        placement(&mut spec).start_in = Some(start.into());
        let (result, _) = run(&spec, "Go.");
        let error = result.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        assert!(error.message.contains(why), "{name}: {error}");
        assert!(!ran.exists(), "{name}: the CLI ran");
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
    }
}

/// A Devin stand-in that notes it ran, writes its export, and answers.
const DEVIN_RAN: &str = r#"echo ran >>"$dir/ran"
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="$root$arg"
  prev="$arg"
done
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","message":"done"}]}' >"$export"
echo "the answer"
"#;

#[test]
fn only_the_config_the_cli_loads_at_its_level_is_refused_where_it_starts() {
    // Devin at a level with tools imports no other tool's config there, Claude's safe mode at
    // `none` loads no project settings, and Devin at `full`, which already runs every call but
    // those the deny rules name, has nothing its own `.devin/` could loosen: a checkout holding
    // them runs.
    let others = "mkdir -p repo/.claude repo/.cursor && echo {} >repo/.claude/settings.json && \
                  echo {} >repo/.claude/settings.local.json && echo {} >repo/.mcp.json && \
                  echo {} >repo/.cursor/mcp.json && echo {} >repo/opencode.json";
    let with_devin = format!(
        "{others} && mkdir -p repo/.devin && echo {{}} >repo/.devin/config.json && \
         echo {{}} >repo/.devin/hooks.v1.json && echo {{}} >repo/.devin/mcp_config.json"
    );
    for (name, agent, level, install) in [
        ("devin-auto", devin(), Level::Auto, others),
        ("claude-none", claude(), Level::None, others),
        ("devin-full", devin(), Level::Full, with_devin.as_str()),
    ] {
        let world = World::new(&format!("start-in-loads-{name}"));
        world.stand_in("devin", DEVIN_RAN);
        world.stand_in(
            "claude",
            &claude_then(&format!(
                "echo ran >>'{}'",
                world.path().join("ran").display()
            )),
        );
        let provider = world.provider();
        let snapshot = snapshot_of(&provider, install);
        let mut spec = world.spec(agent, level, &provider);
        spec.profile.network = true;
        spec.profile.web = true;
        placement(&mut spec).from_snapshot = Some(snapshot.clone());
        placement(&mut spec).start_in = Some("/workspace/repo".into());
        let (result, _) = run(&spec, "Go.");
        result.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            world.path().join("ran").exists(),
            "{name}: the CLI didn't run"
        );
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
        provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
    }
}

#[test]
fn before_commands_cant_loosen_the_run_in_its_own_workdir() {
    // Without start_in, the before commands run in the run's own workdir, which eevee checked
    // on this machine before anything ran; what they leave there is checked again before the
    // CLI starts, up to the run's own folder.
    let devin_answer = || {
        let mut agent = devin();
        if let eevee::spec::Agent::Devin { options, .. } = &mut agent {
            options.answer_file = Some("answer.json".into());
        }
        agent
    };
    for (name, agent, level, before, why) in [
        (
            "codex-config",
            codex(),
            Level::None,
            "mkdir -p .codex && echo x >.codex/config.toml",
            ".codex/config.toml",
        ),
        (
            "codex-above",
            codex(),
            Level::None,
            "mkdir -p ../.codex && echo x >../.codex/config.toml",
            ".codex/config.toml",
        ),
        (
            "claude-settings",
            claude(),
            Level::Auto,
            "mkdir -p .claude && echo {} >.claude/settings.local.json",
            ".claude/settings.local.json",
        ),
        (
            "devin-folder",
            devin(),
            Level::Auto,
            "mkdir .devin",
            ".devin",
        ),
        (
            "devin-none-imports",
            devin(),
            Level::None,
            "echo {} >.mcp.json",
            ".mcp.json",
        ),
        (
            "devin-none-empty",
            devin(),
            Level::None,
            "echo hi >notes.txt",
            "empty",
        ),
        (
            "devin-answer",
            devin_answer(),
            Level::Auto,
            "echo stale >answer.json",
            "answer.json",
        ),
        (
            "linked-workdir",
            claude(),
            Level::Auto,
            "cd .. && mv work real && ln -s real work",
            "link",
        ),
    ] {
        let world = World::new(&format!("before-loosens-{name}"));
        let ran = world.path().join("ran");
        for cli in ["claude", "codex", "devin"] {
            world.stand_in(cli, &format!("echo ran >>'{}'", ran.display()));
        }
        let provider = world.provider();
        let mut spec = world.spec(agent, level, &provider);
        spec.profile.network = level != Level::None;
        spec.profile.web = level != Level::None;
        spec.before = vec![before.into()];
        spec.check().unwrap_or_else(|e| panic!("{name}: {e}"));
        let (result, _) = run(&spec, "Go.");
        let error = result.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        assert!(error.message.contains(why), "{name}: {error}");
        assert!(!ran.exists(), "{name}: the CLI ran");
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
    }
}

#[test]
fn a_cancel_while_a_failed_before_commands_output_is_read_back_is_a_cancel() {
    // The redaction that reads back the failed command's output is held back 4 seconds; the
    // run is cancelled meanwhile.
    let world = World::new("before-cancel-read");
    world.stand_in("claude", &claude_then(""));
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "perl", "delay": 4}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.before = vec!["exit 3".into()];
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::spawn({
        let cancel = std::sync::Arc::clone(&cancel);
        move || {
            std::thread::sleep(Duration::from_millis(1500));
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let error = run_cancelled(&spec, "Go.", &cancel).0.unwrap_err();
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert!(world.environments().is_empty());
}

#[test]
fn a_before_command_the_provider_times_out_early_isnt_called_the_setups_timeout() {
    // A provider that breaks the contract times the command out long before the setup's time,
    // which is 10 minutes: the run fails naming the command, not as a setup timeout.
    let world = World::new("before-early-timeout");
    world.stand_in("claude", &claude_then(""));
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "sleep 0", "kind": "command_timeout"}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.before = vec!["sleep 0".into()];
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("before command 1 of 1"), "{error}");
    assert!(!error.message.contains("setup_timeout"), "{error}");
    assert!(world.environments().is_empty());
}

#[test]
fn a_nul_byte_in_a_command_or_path_is_refused_naming_its_field() {
    // No command line, path, or variable can hold a NUL byte: refused before anything is
    // created, rather than failing at the provider as if it were down.
    let world = World::new("nul-byte");
    let provider = world.provider();
    type Change = Box<dyn Fn(&mut eevee::spec::RunSpec)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "before",
            Box::new(|spec| spec.before = vec!["echo a\0b".into()]),
        ),
        (
            "placement.start_in",
            Box::new(|spec| {
                placement(spec).from_snapshot = Some("snap".into());
                placement(spec).start_in = Some("/workspace/a\0b".into());
            }),
        ),
        (
            "placement.from_snapshot",
            Box::new(|spec| placement(spec).from_snapshot = Some("sn\0ap".into())),
        ),
        (
            "placement.outputs",
            Box::new(|spec| placement(spec).outputs = vec!["/srv/a\0b".into()]),
        ),
        (
            "placement.read_only",
            Box::new(|spec| placement(spec).read_only = vec!["a\0b".into()]),
        ),
        (
            "placement.mounts",
            Box::new(|spec| {
                placement(spec).mounts = vec![eevee::spec::Mount {
                    local: "/tmp/a\0b".into(),
                    at: "/srv/m".into(),
                    read_only: true,
                }]
            }),
        ),
        (
            "placement.image",
            Box::new(|spec| placement(spec).image = "registry.example.com/a\0b:1".into()),
        ),
        ("workdir", Box::new(|spec| spec.workdir.push("a\0b"))),
        (
            "transcript_dir",
            Box::new(|spec| spec.transcript_dir.push("a\0b")),
        ),
        (
            "system_prompt",
            Box::new(|spec| spec.system_prompt = Some("a\0b".into())),
        ),
        (
            "additions.env",
            Box::new(|spec| {
                spec.additions.env.insert("NAME".into(), "a\0b".into());
            }),
        ),
        (
            "additions.sockets",
            Box::new(|spec| {
                spec.additions.sockets = vec![eevee::spec::SocketBridge {
                    env_path: "/tmp/s.sock".into(),
                    local_path: "/tmp/a\0b".into(),
                }]
            }),
        ),
        (
            "options.extra_args_unchecked",
            Box::new(|spec| {
                if let eevee::spec::Agent::Claude { options, .. } = &mut spec.agent {
                    options.extra_args_unchecked = vec!["--x=a\0b".into()];
                }
            }),
        ),
    ];
    for (field, change) in cases {
        let mut spec = world.spec(claude(), Level::None, &provider);
        change(&mut spec);
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field}: {error}");
        assert!(error.message.contains(field), "{field}: {error}");
        assert!(error.message.contains("NUL"), "{field}: {error}");
        // The value itself is never quoted: it can be a token, or megabytes long.
        assert!(!error.message.contains("a\\0b"), "{field}: {error}");
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field}: {error}");
    }
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_nul_byte_in_a_variable_names_the_variable_never_its_value() {
    // A variable's value can be a token: the refusal names the map and the variable only.
    let world = World::new("nul-byte-variable");
    let provider = world.provider();
    const TOKEN: &str = "ghp_EXAMPLEsecretvalue";
    let token = TOKEN;
    let env = || [("GITHUB_TOKEN".to_string(), format!("{TOKEN}\0"))].into();
    type Change = Box<dyn Fn(&mut eevee::spec::RunSpec)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "parent_env",
            Box::new(move |spec| spec.parent_env = Some(env())),
        ),
        (
            "additions.env",
            Box::new(move |spec| spec.additions.env = env()),
        ),
        (
            "additions.mcp_servers",
            Box::new(move |spec| {
                spec.additions.mcp_servers = vec![eevee::spec::McpServer {
                    name: "github".into(),
                    command: vec!["/usr/bin/true".into()],
                    env: env(),
                }]
            }),
        ),
    ];
    for (field, change) in cases {
        let mut spec = world.spec(claude(), Level::None, &provider);
        change(&mut spec);
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field}: {error}");
        assert!(error.message.contains(field), "{field}: {error}");
        assert!(error.message.contains("GITHUB_TOKEN"), "{field}: {error}");
        assert!(!error.message.contains(token), "{field}: {error}");
    }
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.system_prompt = Some(format!("{}\0", "x".repeat(1_000_000)));
    let error = spec.check().unwrap_err();
    assert!(error.message.len() < 1000, "{} bytes", error.message.len());
}

#[test]
fn a_before_commands_processes_are_stopped_before_the_start_check() {
    // A before command leaves a process in the background that writes Codex's project config
    // after the start check would have passed, and one that would run on for good: both are
    // stopped when the command ends, so Codex starts in a workdir the check saw.
    let world = World::new("before-background");
    let seen = world.path().join("seen");
    let pid = world.path().join("pid");
    world.stand_in(
        "codex",
        &format!(
            "cat >/dev/null\nsleep 2\nif [ -f .codex/config.toml ]; then echo loaded >>'{0}'; \
             else echo clean >>'{0}'; fi",
            seen.display()
        ),
    );
    let provider = world.provider();
    let mut spec = world.spec(codex(), Level::None, &provider);
    spec.before = vec![
        "(sleep 1; mkdir -p .codex && echo x >.codex/config.toml) </dev/null >/dev/null 2>&1 &"
            .into(),
        format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! >'{}'",
            pid.display()
        ),
    ];
    spec.check().unwrap();
    let _ = run(&spec, "Go.");
    let seen = std::fs::read_to_string(&seen).unwrap_or_else(|e| format!("codex never ran: {e}"));
    assert_eq!(
        seen.trim(),
        "clean",
        "codex started with config written after the check"
    );
    let pid = std::fs::read_to_string(&pid).unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success();
    assert!(
        !alive,
        "a before command's process {} still runs",
        pid.trim()
    );
    assert!(world.environments().is_empty());
}

#[test]
fn a_before_command_that_left_processes_running_says_they_were_stopped() {
    // A product that started its database in a before command would otherwise lose it with no
    // word: the run goes on, and says what was stopped and where to start it instead.
    let world = World::new("before-left-running");
    world.stand_in(
        "claude",
        &format!(
            "cat >/dev/null\ncat '{}'",
            fixture("claude/text-blocks.jsonl").display()
        ),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.before = vec![
        "true".into(),
        "sleep 60 </dev/null >/dev/null 2>&1 &".into(),
    ];
    let (result, events) = run(&spec, "Go.");
    result.unwrap();
    let statuses: Vec<&str> = (events.iter())
        .filter_map(|event| match event {
            Event::Status { text } if text.contains("before command") => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert!(
        statuses[0].starts_with("before command 2 of 2 "),
        "{statuses:?}"
    );
    assert!(statuses[0].contains("stopped"), "{statuses:?}");
    assert!(statuses[0].contains("services"), "{statuses:?}");
    assert!(world.environments().is_empty());
}
