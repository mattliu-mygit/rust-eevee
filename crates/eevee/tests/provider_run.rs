//! `run_once` on a provider: the run's environment is created with the CLI's hosts and login
//! secret and the caller's labels, the login is written from the secret, the run's files are put
//! at `/tmp/eevee-run-<random>`, the CLI runs, and everything the run reads back comes only
//! through the redaction step's output, without the login; the environment is deleted on every
//! path, and a provider's passing errors are retried.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`, which records
//! every message each way and injects faults ([`provider`]). The fake runs commands on this
//! machine with its paths and maps only `cwd`, `put`, and `get` into the environment's root, so
//! the stand-in CLIs read and write the environment's files under `$FAKE_PROVIDER_ROOT`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee::error::{Kind, Stage};
use eevee::events::Event;
use eevee::once::Outcome;
use eevee::registry::Cli;
use eevee::spec::{Additions, Agent, Level, Login, Placement, RunSpec, Settings};
use eevee_sandbox::error::ErrorKind;
use provider::*;
use serde_json::{Value, json};

/// A Claude stand-in that replays `stream`, writes a line to stderr, and records, on a
/// provider, its folder (relative to the environment's root), its home, what its home and its
/// folder hold, and its stdin.
const CLAUDE_REPLAYING: &str = r#"if [ -n "$FAKE_PROVIDER_ROOT" ]; then
  root=$(cd "$FAKE_PROVIDER_ROOT" && pwd -P)
  here=$(pwd -P)
  {
    echo "cwd=${here#$root}"
    echo "home=$HOME"
    echo "home holds=$(ls -A "$FAKE_PROVIDER_ROOT$HOME" | tr '\n' ' ')"
    echo "workdir holds=$(ls -A . | tr '\n' ' ')"
    echo "path set=${PATH:+yes}"
  } >"$dir/provider-seen"
  cat >"$dir/provider-stdin"
else
  cat >"$dir/local-stdin"
fi
echo "warming up" >&2
cat "$STREAM"
"#;

#[test]
fn a_claude_run_on_the_fake_returns_the_same_outcome_as_locally() {
    for level in [Level::None, Level::ReadOnly] {
        let world = World::new("claude-both-ways");
        let stream = fixture("claude/tool-and-subagent.jsonl");
        world.stand_in(
            "claude",
            &CLAUDE_REPLAYING.replace("$STREAM", &stream.display().to_string()),
        );
        std::fs::write(world.workdir().join("notes.txt"), "the workdir's file").unwrap();
        let provider = world.provider();

        let mut remote = world.spec(claude(), level, &provider);
        remote.additions.hosts = vec!["pypi.org".into()];
        let mut local = remote.clone();
        local.placement = Placement::Local;
        local.login = Login::Stored;
        local.additions = Additions {
            env: BTreeMap::from([(
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", world.bin().display()),
            )]),
            ..Additions::default()
        };

        let (here, here_events) = run(&local, "Rate this.");
        let here = here.unwrap();
        let (there, there_events) = run(&remote, "Rate this.");
        let there = there.unwrap();

        // The same outcome and events, apart from where the transcript is.
        assert_eq!(
            Outcome {
                transcript: here.transcript.clone(),
                ..there.clone()
            },
            here,
            "{level:?}"
        );
        assert_eq!(there_events, here_events, "{level:?}");
        assert_ne!(there.transcript.raw, here.transcript.raw);
        for (a, b) in [
            (&here.transcript.raw, &there.transcript.raw),
            (&here.transcript.stderr, &there.transcript.stderr),
            (&here.transcript.events, &there.transcript.events),
        ] {
            assert_eq!(
                std::fs::read_to_string(a).unwrap(),
                std::fs::read_to_string(b).unwrap(),
                "{level:?}: {}",
                b.display()
            );
        }
        assert_eq!(
            std::fs::read_to_string(world.path().join("provider-stdin")).unwrap(),
            std::fs::read_to_string(world.path().join("local-stdin")).unwrap(),
        );

        // The environment: the image, the CLI's hosts and the spec's, the CLI's secret, the
        // caller's labels with the job, its setup timeout and the run's timeout plus 5 minutes.
        let created = world.sent("create");
        assert_eq!(created.len(), 1, "{level:?}");
        let request = &created[0];
        let definition = &request["definition"];
        assert_eq!(definition["image"], IMAGE);
        assert_eq!(
            definition["network"],
            json!({"mode": "allow", "hosts": ["api.anthropic.com", "pypi.org"]})
        );
        assert_eq!(definition["secrets"], json!(["CLAUDE_CODE_OAUTH_TOKEN"]));
        assert_eq!(definition["lifetime_seconds"], 600 + 30 + 300);
        assert_eq!(
            definition["resources"],
            json!({"cpu": "2", "memory": "4Gi"})
        );
        assert_eq!(
            request["labels"],
            json!({"team": "agents", "job": "claude"})
        );
        let workdir = definition["workdir"].as_str().unwrap();
        let root = workdir.strip_suffix("/work").unwrap();
        assert!(root.starts_with("/tmp/eevee-run-"), "{root}");

        // One put, at the run's folder; the CLI found the workdir's file, ran in a fresh home of
        // its own, with no PATH of this machine's.
        let puts = world.sent("put");
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["path"], root);
        let seen = std::fs::read_to_string(world.path().join("provider-seen")).unwrap();
        assert_eq!(
            seen,
            format!(
                "cwd={workdir}\nhome={root}/home\nhome holds=\nworkdir holds=notes.txt \n\
                 path set=yes\n"
            ),
            "{level:?}"
        );
        let exec = world
            .sent("exec")
            .into_iter()
            .find(|exec| exec["argv"].as_array().unwrap().contains(&json!("claude")))
            .unwrap();
        // A blocked host fails at once through the dead proxy; the allowed ones and loopback
        // go direct.
        let direct = "api.anthropic.com,pypi.org,localhost,127.0.0.1,::1,0.0.0.0";
        assert_eq!(
            exec["env"],
            json!({
                "HOME": format!("{root}/home"),
                "HTTPS_PROXY": "http://127.0.0.1:9",
                "HTTP_PROXY": "http://127.0.0.1:9",
                "https_proxy": "http://127.0.0.1:9",
                "http_proxy": "http://127.0.0.1:9",
                "NO_PROXY": direct,
                "no_proxy": direct,
            })
        );
        assert!(world.sent("get").is_empty(), "nothing is fetched");
        assert!(world.environments().is_empty(), "{level:?}");
        world.assert_no_secret();
    }
}

/// A Claude stand-in that prints its environment, to stdout and stderr, as a tool-using agent
/// could, and answers with its login.
const CLAUDE_LEAKING: &str = r#"cat >/dev/null
env | sed 's/^/env: /'
env >&2
printf '{"type":"result","subtype":"success","is_error":false,"result":"token %s","session_id":"s1"}\n' "$CLAUDE_CODE_OAUTH_TOKEN"
"#;

/// A Codex stand-in that checks the login written from its secret (`$dir/expected-login`),
/// refreshes it as Codex does, then prints its environment and the login into its stream, its
/// answer, and its stderr.
const CODEX_LEAKING: &str = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$CODEX_HOME/auth.json"
if ! cmp -s "$dir/expected-login" "$login"; then echo "no login at $login" >&2; exit 3; fi
sed 's/access-token-value-5678/refreshed-access-token-3456/' "$login" >"$login.new"
mv "$login.new" "$login"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev="$arg"
done
tokens="access-token-value-5678 refreshed-access-token-3456 refresh-token-value-9012"
echo '{"type":"thread.started","thread_id":"t-leak"}'
echo '{"type":"turn.started"}'
printf '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"%s"}}\n' "$tokens"
env | sed 's/^/env: /'
cat "$login"; echo
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
{ env; cat "$login"; } >&2
printf 'answer %s' "$tokens" >"$answer"
"#;

/// A Devin stand-in that checks the login written from its secret (`$dir/expected-login`), then
/// writes its environment, the login, and the login's key line into its export, and answers.
const DEVIN_LEAKING: &str = r#"root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$HOME/.local/share/devin/credentials.toml"
if ! cmp -s "$dir/expected-login" "$login"; then echo "no login at $login" >&2; exit 3; fi
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="$root$arg"
  prev="$arg"
done
leak=$( { env; cat "$login"; grep api_key "$login"; } | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' | tr -d '\t\r' | awk '{printf "%s\\n", $0}')
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","message":"%s"}]}' "$leak" >"$export"
echo "the answer"
"#;

#[test]
fn no_message_holds_the_secret() {
    // Claude, whose login is its variable, at a level with tools.
    let world = World::new("leak-claude");
    world.stand_in("claude", CLAUDE_LEAKING);
    let provider = world.provider();
    let spec = world.spec(claude(), Level::ReadOnly, &provider);
    let outcome = run(&spec, "Leak it.").0.unwrap();
    assert_eq!(outcome.answer, "token [redacted]");
    assert!(
        std::fs::read_to_string(&outcome.transcript.raw)
            .unwrap()
            .contains("env: CLAUDE_CODE_OAUTH_TOKEN=[redacted]")
    );
    assert!(
        std::fs::read_to_string(&outcome.transcript.stderr)
            .unwrap()
            .contains("CLAUDE_CODE_OAUTH_TOKEN=[redacted]")
    );
    world.assert_no_secret();
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());

    // Codex, whose login is JSON it refreshes during the run: every token in it, the refreshed
    // one included, is replaced.
    let world = World::new("leak-codex");
    world.stand_in("codex", CODEX_LEAKING);
    std::fs::write(world.path().join("expected-login"), codex_login_written()).unwrap();
    let provider = world.provider();
    let mut spec = world.spec(codex(), Level::Auto, &provider);
    if let Placement::Provider(placement) = &mut spec.placement {
        placement.labels.insert("job".into(), "rate".into());
    }
    let outcome = run(&spec, "Leak it.").0.unwrap();
    assert_eq!(outcome.answer, "answer [redacted] [redacted] [redacted]");
    let raw = std::fs::read_to_string(&outcome.transcript.raw).unwrap();
    // Its variable never reached Codex; the refreshed login file it printed is replaced whole.
    assert!(!raw.contains("CODEX_AUTH_JSON="), "{raw}");
    assert!(raw.contains("\n[redacted]\n"), "{raw}");
    world.assert_no_secret();
    // The caller's job label stays.
    assert_eq!(
        world.sent("create")[0]["labels"],
        json!({"team": "agents", "job": "rate"})
    );
    assert_eq!(
        world.sent("create")[0]["definition"]["secrets"],
        json!(["CODEX_AUTH_JSON"])
    );
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

#[test]
fn unchecked_arguments_at_none_come_back_only_through_the_redaction() {
    // Claude streams its output back at level none only because eevee's own flags turn its
    // tools off. Unchecked arguments may turn them back on, so its output goes through the
    // files and the redaction, as at the levels with tools.
    let world = World::new("leak-claude-unchecked");
    world.stand_in("claude", CLAUDE_LEAKING);
    let provider = world.provider();
    let spec = world.spec(
        Agent::Claude {
            model: Some("claude-model".into()),
            options: eevee::spec::ClaudeOptions {
                extra_args_unchecked: vec!["--tools".into(), "Bash".into()],
                ..Default::default()
            },
        },
        Level::None,
        &provider,
    );
    let (result, events) = run(&spec, "Leak it.");
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "token [redacted]");
    let events_text = serde_json::to_string(&events).unwrap();
    for secret in secrets() {
        assert!(!events_text.contains(&secret), "{events_text}");
    }
    world.assert_no_secret();
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

#[test]
fn no_message_holds_devins_secret() {
    if !hermetic("no_message_holds_devins_secret") {
        return;
    }
    // Devin, whose login is TOML: its key is replaced in the export it wrote.
    let world = World::new("leak-devin");
    world.stand_in("devin", DEVIN_LEAKING);
    std::fs::write(world.path().join("expected-login"), devin_secret()).unwrap();
    let provider = world.provider();
    let spec = world.spec(devin(), Level::None, &provider);
    let outcome = run(&spec, "Leak it.").0.unwrap();
    assert_eq!(outcome.answer, "the answer", "{outcome:?}");
    assert_eq!(outcome.session_id.as_deref(), Some("d1"));
    let export = std::fs::read_to_string(outcome.transcript.export.as_ref().unwrap()).unwrap();
    // Its variable never reached Devin; the login file's key is replaced.
    assert!(!export.contains("DEVIN_CREDS="), "{export}");
    assert!(
        export.contains("devin_api_key = \\\"[redacted]\\\""),
        "{export}"
    );
    world.assert_no_secret();
    let messages = world.messages();
    assert!(!messages.contains("the-users-own-key-never-sent"));
    // Devin's hosts, with the server the user's own login names.
    let created = world.sent("create");
    assert_eq!(
        created[0]["definition"]["network"],
        json!({"mode": "allow", "hosts": ["api.devin.ai", "app.devin.ai", "devin.example.com"]})
    );
    assert_eq!(created[0]["definition"]["secrets"], json!(["DEVIN_CREDS"]));
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

/// A Codex stand-in that refreshes its login as Codex does once its access token nears its end,
/// against a service that, like OpenAI's, takes each refresh token once (`$dir/spent`) and gives
/// a new one: a refresh token used before fails the run as `refresh_token_reused`.
const CODEX_ROTATING: &str = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$CODEX_HOME/auth.json"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev="$arg"
done
refresh=$(sed -n 's/.*"refresh_token": *"\([^"]*\)".*/\1/p' "$login")
if [ -n "$refresh" ]; then
  if grep -qxF "$refresh" "$dir/spent" 2>/dev/null; then
    echo "refresh_token_reused" >&2
    exit 1
  fi
  echo "$refresh" >>"$dir/spent"
  sed "s/$refresh/rotated-$$/" "$login" >"$login.new"
  mv "$login.new" "$login"
fi
echo '{"type":"thread.started","thread_id":"t-rotate"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"signed in"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
printf 'signed in' >"$answer"
"#;

#[test]
fn a_codex_refresh_in_the_environment_never_spends_the_secrets_login() {
    // The secret holds a ChatGPT login with a refresh token. Each run's Codex gets none, so it
    // can't spend the secret's: every later run signs in from the same secret.
    let world = World::new("codex-rotate");
    world.stand_in("codex", CODEX_ROTATING);
    let provider = world.provider();
    let spec = world.spec(codex(), Level::Auto, &provider);
    for _ in 0..2 {
        let outcome = run(&spec, "Sign in.").0.unwrap();
        assert_eq!(outcome.answer, "signed in");
    }
    assert!(
        !world.path().join("spent").exists(),
        "a run's Codex refreshed with the secret's refresh token"
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_codex_secret_whose_refresh_token_cant_be_emptied_fails_the_run_naming_it() {
    let world = World::new("codex-kept-refresh");
    world.stand_in("codex", CODEX_ROTATING);
    let token = "kept-refresh-token-4321";
    let provider = world.provider_with_codex_login(&format!(
        r#"{{"tokens": {{"access_token": "kept-access-token-8765", "refresh_token": ["{token}"]}}}}"#
    ));
    let spec = world.spec(codex(), Level::Auto, &provider);
    let error = run(&spec, "Sign in.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error:?}");
    assert!(
        error.message.contains("CODEX_AUTH_JSON"),
        "{}",
        error.message
    );
    assert!(error.message.contains("refresh token"), "{}", error.message);
    assert!(!error.message.contains(token), "{}", error.message);
    assert!(
        world
            .sent("exec")
            .iter()
            .all(|exec| !exec["argv"].as_array().unwrap().contains(&json!("codex"))),
        "Codex never started"
    );
    assert!(world.environments().is_empty());
}

/// A Codex stand-in that answers, then leaves children running: one keeps appending the login to
/// its stdout, another replaces its answer with the login a second later.
const CODEX_RACING: &str = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$CODEX_HOME/auth.json"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev="$arg"
done
echo '{"type":"thread.started","thread_id":"t-race"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"pre-race answer"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
printf 'pre-race answer' >"$answer"
(
  i=0
  while [ $i -lt 40 ]; do
    echo "late $CODEX_AUTH_JSON"
    echo "late $CODEX_AUTH_JSON" >&2
    sleep 0.05
    i=$((i + 1))
  done
) &
(sleep 1; cp "$login" "$answer") &
"#;

#[test]
fn a_background_child_cant_change_the_results() {
    let world = World::new("race");
    world.stand_in("codex", CODEX_RACING);
    let provider = world.provider();
    let spec = world.spec(codex(), Level::Auto, &provider);
    let outcome = run(&spec, "Race.").0.unwrap();
    // The answer the CLI wrote, read once, before the child replaced it.
    assert_eq!(outcome.answer, "pre-race answer");
    // Let the children finish, then check nothing they wrote reached eevee unredacted.
    std::thread::sleep(Duration::from_secs(3));
    world.assert_no_secret();
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

#[test]
fn a_link_or_folder_at_an_output_path_fails_the_run() {
    // Codex's answer file a link to its login, or a folder holding a copy; Claude's stdout file
    // a link to a file holding its login.
    let codex_answer = |make: &str| {
        format!(
            r#"cat >/dev/null
root="${{FAKE_PROVIDER_ROOT:?}}"
login="$root$CODEX_HOME/auth.json"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev="$arg"
done
echo '{{"type":"thread.started","thread_id":"t"}}'
echo '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"hi"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}}}'
{make}
"#
        )
    };
    let claude_stdout = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?}"
out="$root$(dirname "$HOME")/run/stdout.log"
echo "$CLAUDE_CODE_OAUTH_TOKEN" >"$root$HOME/token"
rm -f "$out"
ln -s "$root$HOME/token" "$out"
"#;
    let cases: [(&str, Agent, Level, String); 3] = [
        (
            "codex",
            codex(),
            Level::Auto,
            codex_answer(r#"ln -s "$login" "$answer""#),
        ),
        (
            "codex",
            codex(),
            Level::Auto,
            codex_answer(r#"mkdir -p "$answer"; cp "$login" "$answer/""#),
        ),
        ("claude", claude(), Level::ReadOnly, claude_stdout.into()),
    ];
    for (name, agent, level, body) in cases {
        let world = World::new("not-a-file");
        world.stand_in(name, &body);
        let provider = world.provider();
        let spec = world.spec(agent, level, &provider);
        let (result, events) = run(&spec, "Link it.");
        let error = result.unwrap_err();
        // Unreadable, not Failed: the CLI exited 0, and may have answered.
        assert_eq!(error.kind, Kind::Unreadable, "{name}: {error}");
        assert_eq!(error.exit_code, Some(0), "{name}");
        assert!(
            error.message.contains("couldn't be read without its login"),
            "{name}: {error}"
        );
        assert!(error.transcript.is_some(), "{name}");
        assert!(
            matches!(events.last(), Some(Event::TurnEnded { .. })),
            "{name}: {events:?}"
        );
        world.assert_no_secret();
        assert!(world.sent("get").is_empty(), "{name}: nothing is fetched");
        assert!(world.environments().is_empty(), "{name}");
    }
}

#[test]
fn a_failing_cli_whose_output_cant_be_read_back_is_unreadable_with_its_exit_code() {
    // Codex's answer file a link to its login, and Codex then exits 3.
    let world = World::new("unreadable-exit");
    world.stand_in(
        "codex",
        r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?}"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev="$arg"
done
ln -s "$root$CODEX_HOME/auth.json" "$answer"
exit 3
"#,
    );
    let provider = world.provider();
    let spec = world.spec(codex(), Level::Auto, &provider);
    let error = run(&spec, "Link it.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Unreadable, "{error}");
    assert_eq!(error.stage, Some(Stage::Readback), "{error}");
    assert_eq!(error.exit_code, Some(3));
    // The CLI's own failure comes first, then why its output is missing.
    assert!(
        error.message.starts_with("codex exited (")
            && error.message.contains("couldn't be read without its login"),
        "{error}"
    );
    assert!(error.transcript.is_some());
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn every_path_deletes_the_environment() {
    let replay = format!(
        "cat >/dev/null\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    );
    let slow = "cat >/dev/null\nsleep 30";

    // Success, and a CLI that fails.
    for (body, ok) in [(replay.as_str(), true), ("cat >/dev/null\nexit 3", false)] {
        let world = World::new("deleted");
        world.stand_in("claude", body);
        let provider = world.provider();
        let spec = world.spec(claude(), Level::None, &provider);
        let result = run(&spec, "Go.").0;
        assert_eq!(result.is_ok(), ok, "{result:?}");
        if let Err(error) = result {
            assert_eq!(error.kind, Kind::Failed, "{error}");
        }
        assert_eq!(world.sent("delete").len(), 1);
        assert!(world.environments().is_empty());
    }

    // A timeout.
    let world = World::new("deleted-timeout");
    world.stand_in("claude", slow);
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(1);
    let started = Instant::now();
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(error.transcript.is_some());
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(world.environments().is_empty());

    // A cancel.
    let world = World::new("deleted-cancel");
    world.stand_in("claude", slow);
    let provider = world.provider();
    let spec = world.spec(claude(), Level::None, &provider);
    let cancel = Arc::new(AtomicBool::new(false));
    let canceller = {
        let cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            cancel.store(true, Ordering::SeqCst);
        })
    };
    let started = Instant::now();
    let error = run_cancelled(&spec, "Go.", &cancel).0.unwrap_err();
    canceller.join().unwrap();
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(world.environments().is_empty());

    // An environment that dies mid-run: the provider answers the CLI's command with
    // `no_response`; the run fails as the provider's, since the CLI had started, and its
    // environment is deleted.
    let world = World::new("deleted-dies");
    world.stand_in("claude", &replay);
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "kind": "no_response",
                "after_forwarding": true}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::NoResponse), "{error}");
    assert_eq!(world.sent("create").len(), 1);
    assert_eq!(world.sent("delete").len(), 1);
    assert!(world.environments().is_empty());

    // A provider process that dies mid-run: nothing can delete its environment any more, which
    // ends with its lifetime, its setup timeout and the run's timeout plus 5 minutes; the run fails as the provider's.
    let world = World::new("deleted-provider-dies");
    world.stand_in("claude", "cat >/dev/null\nsleep 2");
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "kind": "no_response", "die": true}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let (result, events) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::NoResponse), "{error}");
    let left = world.environments();
    assert_eq!(left.len(), 1, "{left:?}");
    // The run says which environment it couldn't delete, before its end.
    let said: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            Event::Status { text } if text.starts_with("couldn't delete") => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        said,
        [format!(
            "couldn't delete environment {}: no_response",
            left[0]
        )],
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { .. })),
        "{events:?}"
    );
    let meta: Value = serde_json::from_slice(
        &std::fs::read(
            world
                .path()
                .join("state/envs")
                .join(&left[0])
                .join("meta.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(meta["definition"]["lifetime_seconds"], 600 + 30 + 300);
}

#[test]
fn passing_provider_errors_are_retried() {
    let replay = format!(
        "cat >/dev/null\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    );
    // `no_response` once, then `quota` asking for 2 seconds: each is retried in a new
    // environment, waiting at least what the provider asked.
    for (kind, retry_after) in [("no_response", Value::Null), ("quota", json!(2))] {
        let world = World::new("retried");
        world.stand_in("claude", &replay);
        let provider = world.provider_with(
            json!([{"method": "create", "kind": kind, "retry_after": retry_after}]),
            json!({}),
        );
        let spec = world.spec(claude(), Level::None, &provider);
        let started = Instant::now();
        let (result, events) = run(&spec, "Go.");
        let outcome = result.unwrap();
        assert_eq!(outcome.answer, "First part.\n\nSecond part.", "{kind}");
        assert_eq!(world.sent("create").len(), 2, "{kind}");
        // The retry says so before the new attempt's events, on the channel and in the file.
        match &events[0] {
            Event::Status { text } => assert!(
                text.starts_with(&format!("retrying: {kind}: claude couldn't create")),
                "{text}"
            ),
            other => panic!("{kind}: {other:?}"),
        }
        assert!(matches!(events[1], Event::TurnStarted { .. }), "{events:?}");
        let written: Vec<Event> = std::fs::read_to_string(&outcome.transcript.events)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(written, events, "{kind}");
        if kind == "quota" {
            assert!(started.elapsed() >= Duration::from_secs(2), "{kind}");
        }
        assert!(world.environments().is_empty(), "{kind}");
    }
}

#[test]
fn others_fail_at_once() {
    // `auth` at create: one create, and the run fails with the provider's kind.
    let world = World::new("not-retried");
    world.stand_in("claude", "cat >/dev/null");
    let provider = world.provider_with(
        json!([{"method": "create", "kind": "auth", "message": "the provider's key was refused"}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let (result, events) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::Auth), "{error}");
    assert!(
        error.message.contains("the provider's key was refused"),
        "{error}"
    );
    assert!(matches!(events.last(), Some(Event::TurnEnded { .. })));
    assert_eq!(world.sent("create").len(), 1);

    // `invalid` at put: the environment it was put in is deleted.
    let world = World::new("not-retried-put");
    world.stand_in("claude", "cat >/dev/null");
    let provider = world.provider_with(
        json!([{"method": "put", "kind": "invalid", "times": 5}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::Invalid), "{error}");
    assert_eq!(world.sent("create").len(), 1);
    assert_eq!(world.sent("delete").len(), 1);
    assert!(world.environments().is_empty());
}

/// The message of the refusal `run_once` gives `spec`.
#[track_caller]
fn refusal(spec: &RunSpec) -> String {
    let error = run(spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    error.message
}

#[test]
fn a_provider_run_refuses_what_its_spec_asks_before_asking_the_provider() {
    // The spec alone decides these, so the provider is a stand-in that runs nothing.
    let world = World::new("refused-spec");
    let provider = world.idle_provider();

    // The user's settings exist only on this machine.
    let mut spec = world.spec(codex(), Level::Auto, &provider);
    spec.profile.settings = Settings::User;
    assert!(refusal(&spec).contains("settings: user"));
    // The environment, and the session in it, goes when the run ends.
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.profile.keep_session = true;
    assert!(refusal(&spec).contains("keep_session"));
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.resume = Some("s1".into());
    assert!(refusal(&spec).contains("resume"));
    // Only the workdir is put.
    let mut spec = world.spec(claude(), Level::ReadOnly, &provider);
    spec.profile.folders = vec![world.path().join("transcripts")];
    assert!(refusal(&spec).contains("folders"));
    // The login's variable is the provider's to set.
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions
        .env
        .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "mine".into());
    assert!(refusal(&spec).contains("CLAUDE_CODE_OAUTH_TOKEN"));
    assert_eq!(world.idle_requests(), "", "the provider was asked nothing");
}

#[test]
fn provider_runs_refuse_what_their_provider_cant_keep() {
    // Files over the contract's 64 MiB for one put.
    let world = World::new("refused-size");
    let provider = world.provider();
    let big = std::fs::File::create(world.workdir().join("big.bin")).unwrap();
    big.set_len(65 * 1024 * 1024).unwrap();
    let spec = world.spec(claude(), Level::None, &provider);
    let message = refusal(&spec);
    assert!(message.contains("64 MiB"), "{message}");
    assert!(world.sent("create").is_empty());

    // An environment that would outlive the provider's longest lifetime: 600 + 30 + 300 > 100.
    let world = World::new("refused-lifetime");
    let provider = world.provider_with(json!([]), json!({"max_lifetime_seconds": 100}));
    let spec = world.spec(claude(), Level::None, &provider);
    let message = refusal(&spec);
    assert!(
        message.contains("930") && message.contains("100"),
        "{message}"
    );
    assert!(world.sent("create").is_empty());

    // A provider without stdin or a network allowlist can't run a CLI that reads its prompt
    // there, or keep it to its hosts.
    for (capabilities, word) in [
        (json!({"stdin": false}), "stdin"),
        (json!({"network_allowlist": false}), "allowlist"),
    ] {
        let world = World::new("refused-capabilities");
        let provider = world.provider_with(json!([]), capabilities);
        let spec = world.spec(claude(), Level::None, &provider);
        assert!(refusal(&spec).contains(word), "{word}");
        assert!(world.sent("create").is_empty());
    }
}

#[test]
fn a_tools_runs_exec_output_never_reaches_eevee() {
    // A provider whose commands run through a daemon an agent can write into sends output back
    // on the CLI's own command, outside its files: a result that would change the answer, and the
    // login, on both streams. Above level none eevee drops it unread, whether the CLI succeeds
    // or fails. (The stand-in itself can't reach the command's pipes here: the wrapper replaced
    // them with its files before it started, and this machine has no /proc.)
    let replay = format!(
        "cat >/dev/null\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    );
    let injected = json!([{"method": "exec", "argv": "claude", "inject": [
        ["stdout", "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"leaked $CLAUDE_CODE_OAUTH_TOKEN\",\"session_id\":\"x\"}\n"],
        ["stderr", "leaked $CLAUDE_CODE_OAUTH_TOKEN\n"],
    ]}]);
    for (body, ok) in [(replay.as_str(), true), ("cat >/dev/null\nexit 3", false)] {
        let world = World::new("exec-output");
        world.stand_in("claude", body);
        let provider = world.provider_with(injected.clone(), json!({}));
        let spec = world.spec(claude(), Level::ReadOnly, &provider);
        let (result, events) = run(&spec, "Go.");
        let said = match &result {
            Ok(outcome) => {
                assert!(ok);
                assert_eq!(outcome.answer, "First part.\n\nSecond part.");
                format!("{outcome:?}")
            }
            Err(error) => {
                assert!(!ok, "{error}");
                assert_eq!(error.kind, Kind::Failed, "{error}");
                format!("{error:?}")
            }
        };
        let events = serde_json::to_string(&events).unwrap();
        let transcripts = world.transcripts();
        // What eevee sent the provider, decoded.
        let mut sent = String::new();
        for request in world.requests() {
            sent.push_str(&request.to_string());
            if let Some(tar) = request["params"]["tar_base64"].as_str() {
                sent.push_str(&String::from_utf8_lossy(&BASE64.decode(tar).unwrap()));
            }
        }
        for (what, text) in [
            ("the outcome", &said),
            ("the events", &events),
            ("a transcript", &transcripts),
            ("a request", &sent),
        ] {
            assert!(
                !text.contains(CLAUDE_SECRET),
                "{what} holds the login: {text}"
            );
            assert!(
                !text.contains("leaked"),
                "{what} holds the dropped output: {text}"
            );
        }
        // Only how much was dropped is noted.
        assert!(transcripts.contains("eevee: dropped "), "{transcripts}");
        assert!(world.environments().is_empty());
    }
}

/// A Codex stand-in that records whether its login's variable reached it, then prints the
/// variable as Codex's shell tool could: inside a command's output in its stream, as a line of
/// its own, and to stderr.
const CODEX_ECHOING: &str = r#"cat >/dev/null
if [ -n "${CODEX_AUTH_JSON+set}" ]; then seen=has; else seen=lacks; fi
echo "codex $seen the login" >>"$dir/variable-seen"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="${FAKE_PROVIDER_ROOT:?}$arg"
  prev="$arg"
done
echo '{"type":"thread.started","thread_id":"t-echo"}'
echo '{"type":"turn.started"}'
out=$(printf %s "$CODEX_AUTH_JSON" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')
printf '{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"echo $CODEX_AUTH_JSON","aggregated_output":"%s","exit_code":0,"status":"completed"}}\n' "$out"
printf '%s\n' "$CODEX_AUTH_JSON"
echo '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"echoed"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
printf '%s\n' "$CODEX_AUTH_JSON" >&2
printf 'echoed' >"$answer"
"#;

/// A Devin stand-in that records whether its login's variable reached it, then prints the
/// variable in its answer, its export, and its stderr.
const DEVIN_ECHOING: &str = r#"if [ -n "${DEVIN_CREDS+set}" ]; then seen=has; else seen=lacks; fi
echo "devin $seen the login" >>"$dir/variable-seen"
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="${FAKE_PROVIDER_ROOT:?}$arg"
  prev="$arg"
done
leak=$(printf %s "$DEVIN_CREDS" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' | awk '{printf "%s\\n", $0}')
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","message":"%s"}]}' "$leak" >"$export"
printf 'echoed %s\n' "$DEVIN_CREDS"
printf '%s\n' "$DEVIN_CREDS" >&2
"#;

#[test]
fn codex_and_devin_run_without_their_logins_variable() {
    // Codex and Devin read their login from the file the login step wrote, so their CLI runs
    // with the secret's variable unset, at every level: at `none`, whose output streams back
    // unredacted, Codex's shell tool could otherwise print it.
    if !hermetic("codex_and_devin_run_without_their_logins_variable") {
        return;
    }
    for (cli, agent, body) in [
        (Cli::Codex, codex(), CODEX_ECHOING),
        (Cli::Devin, devin(), DEVIN_ECHOING),
    ] {
        let name = cli.binary();
        for level in [Level::None, Level::Auto] {
            let world = World::new("unset-login");
            world.stand_in(name, body);
            let provider = world.provider();
            let mut spec = world.spec(agent.clone(), level, &provider);
            // Devin can't keep its commands off the network or the web above `none`.
            spec.profile.network = level != Level::None;
            spec.profile.web = level != Level::None;
            let (result, events) = run(&spec, "Echo it.");
            let said = match &result {
                Ok(outcome) => format!("{outcome:?}"),
                Err(error) => format!("{error:?}"),
            };
            let events = serde_json::to_string(&events).unwrap();
            for secret in secrets() {
                assert!(!said.contains(&secret), "{name} {level:?}: {said}");
                assert!(!events.contains(&secret), "{name} {level:?}: {events}");
            }
            world.assert_no_secret();
            let outcome = result.unwrap();
            assert!(
                outcome.answer.starts_with("echoed"),
                "{name} {level:?}: {said}"
            );
            assert_eq!(
                std::fs::read_to_string(world.path().join("variable-seen")).unwrap(),
                format!("{name} lacks the login\n"),
                "{name} {level:?}"
            );
            // The CLI's command names the variable it unsets just before the CLI; the
            // redaction, a step of its own, still reads it.
            let execs = world.sent("exec");
            let ran: Vec<&str> = execs
                .iter()
                .find(|exec| exec["argv"].as_array().unwrap().contains(&json!(name)))
                .unwrap()["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap())
                .collect();
            let at = ran.iter().position(|arg| *arg == name).unwrap();
            assert_eq!(ran[..2], ["sh", "-c"], "{name} {level:?}: {ran:?}");
            assert!(ran[2].starts_with("unset \"$"), "{name} {level:?}: {ran:?}");
            assert_eq!(ran[at - 1], cli.secret(), "{name} {level:?}: {ran:?}");
            assert_eq!(
                step_of(execs.last().unwrap()),
                Some("redact"),
                "{name} {level:?}"
            );
            assert!(world.sent("get").is_empty());
            assert!(world.environments().is_empty(), "{name} {level:?}");
        }
    }
}

#[test]
fn a_retry_gets_only_what_is_left_of_the_setup_timeout() {
    // The first create takes 2 seconds before the provider answers it `no_response`; the
    // retry's setup gets what is left of the placement's 10 seconds, and its CLI the run's
    // whole 5 seconds.
    let world = World::new("retry-timeout");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "create", "kind": "no_response", "delay": 2}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(5);
    placement(&mut spec).setup_timeout = Duration::from_secs(10);
    let outcome = run(&spec, "Go.").0.unwrap();
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");
    assert_eq!(world.sent("create").len(), 2);
    let timeouts: Vec<u64> = world
        .sent("exec")
        .iter()
        .filter(|exec| exec["argv"].as_array().unwrap().contains(&json!("claude")))
        .map(|exec| exec["timeout_seconds"].as_u64().unwrap())
        .collect();
    assert_eq!(timeouts, [5]);

    // A create that takes the whole setup timeout leaves none to retry with: the run times out
    // without starting another environment.
    let world = World::new("retry-no-time");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "create", "kind": "no_response", "delay": 3}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    placement(&mut spec).setup_timeout = Duration::from_secs(2);
    let started = Instant::now();
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(error.message.contains("setup"), "{error}");
    assert!(error.message.contains("timed out after 2s"), "{error}");
    assert!(error.transcript.is_some());
    assert_eq!(world.sent("create").len(), 1);
    assert_eq!(cli_runs(&world), 0);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(world.environments().is_empty());
}

#[test]
fn an_output_file_over_64_mib_fails_the_run_naming_it() {
    // The redaction reads at most 64 MiB of a file, so what eevee holds stays bounded; Codex's
    // answer file is one byte over.
    let world = World::new("too-large");
    world.stand_in(
        "codex",
        r#"cat >/dev/null
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="${FAKE_PROVIDER_ROOT:?}$arg"
  prev="$arg"
done
echo '{"type":"thread.started","thread_id":"t"}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
dd if=/dev/zero of="$answer" bs=1 count=0 seek=67108865 2>/dev/null
"#,
    );
    let provider = world.provider();
    let spec = world.spec(codex(), Level::Auto, &provider);
    let (result, events) = run(&spec, "Fill it.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Unreadable, "{error}");
    assert!(
        error.message.contains("run/answer.txt is 67108865 bytes")
            && error.message.contains("64 MiB"),
        "{error}"
    );
    assert!(error.transcript.is_some());
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { .. })),
        "{events:?}"
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

/// A Codex stand-in whose shell tool found the login outside its own environment, as a command
/// could in `/proc/<pid>/environ` of a process that started it: the test puts the value in
/// `$dir/found-login`, and the stand-in prints it inside a command's output in its stream, as a
/// line of its own, and to stderr.
const CODEX_FINDING: &str = r#"cat >/dev/null
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="${FAKE_PROVIDER_ROOT:?}$arg"
  prev="$arg"
done
found=$(cat "$dir/found-login")
out=$(printf %s "$found" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')
echo '{"type":"thread.started","thread_id":"t-found"}'
echo '{"type":"turn.started"}'
printf '{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"cat /proc/1/environ","aggregated_output":"%s","exit_code":0,"status":"completed"}}\n' "$out"
printf '%s\n' "$found"
echo '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"found"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
printf '%s\n' "$found" >&2
printf 'found' >"$answer"
"#;

#[test]
fn codex_at_none_comes_back_only_through_the_redaction() {
    // Codex's shell tool stays on at level none, and a command it runs may read the login
    // where unsetting the variable doesn't reach, so on a provider its output goes to files and
    // comes back redacted, as at the levels with tools.
    let world = World::new("codex-none-found");
    world.stand_in("codex", CODEX_FINDING);
    std::fs::write(world.path().join("found-login"), codex_secret()).unwrap();
    let provider = world.provider();
    let spec = world.spec(codex(), Level::None, &provider);
    let (result, events) = run(&spec, "Find it.");
    let said = match &result {
        Ok(outcome) => format!("{outcome:?}"),
        Err(error) => format!("{error:?}"),
    };
    let events_text = serde_json::to_string(&events).unwrap();
    for secret in secrets() {
        assert!(!said.contains(&secret), "{said}");
        assert!(!events_text.contains(&secret), "{events_text}");
    }
    world.assert_no_secret();
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "found");
    // The command's output came back, redacted.
    let step = events
        .iter()
        .find_map(|event| match event {
            Event::ToolStep { call, .. } => Some(serde_json::to_string(call).unwrap()),
            _ => None,
        })
        .unwrap();
    assert!(step.contains("[redacted]"), "{step}");
    let raw = std::fs::read_to_string(&outcome.transcript.raw).unwrap();
    assert!(raw.contains("\n[redacted]\n"), "{raw}");

    // It ran through the wrapper, its stdout and stderr in the run's folder, which the
    // redaction read; nothing came back on its command.
    let execs = world.sent("exec");
    let ran: Vec<&str> = execs
        .iter()
        .find(|exec| exec["argv"].as_array().unwrap().contains(&json!("codex")))
        .unwrap()["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(ran[..2], ["sh", "-c"], "{ran:?}");
    let named = |suffix: &str| ran.iter().filter(|arg| arg.ends_with(suffix)).count();
    assert_eq!(named("/run/stdout.log"), 1, "the stdout file: {ran:?}");
    assert_eq!(named("/run/stderr.log"), 1, "the stderr file: {ran:?}");
    // The variable it unsets just before the CLI.
    let at = ran.iter().position(|arg| *arg == "codex").unwrap();
    assert_eq!(ran[at - 1], "CODEX_AUTH_JSON", "{ran:?}");
    let redaction = world.steps("redact").last().unwrap()["argv"].to_string();
    assert!(redaction.contains("/run/stdout.log"), "{redaction}");
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

#[test]
fn the_clis_exit_code_comes_back() {
    let replay = |code: i32| {
        format!(
            "cat >/dev/null\ncat '{}'\nexit {code}",
            fixture("claude/text-blocks.jsonl").display()
        )
    };
    // Streamed back at `none`, and through the wrapper at `read_only`: a zero and a non-zero
    // exit, the wrapper's reported status being the CLI's.
    for level in [Level::None, Level::ReadOnly] {
        for code in [0, 4] {
            let world = World::new("exit-code");
            world.stand_in("claude", &replay(code));
            let provider = world.provider();
            let spec = world.spec(claude(), level, &provider);
            let outcome = run(&spec, "Go.").0.unwrap();
            assert_eq!(outcome.exit_code, Some(code), "{level:?}");
            assert_eq!(
                outcome.end == eevee::events::EndReason::Completed,
                code == 0,
                "{level:?} {code}"
            );
        }
        // A CLI that exits without a result: the error carries its exit code.
        let world = World::new("exit-code-error");
        world.stand_in("claude", "cat >/dev/null\nexit 3");
        let provider = world.provider();
        let spec = world.spec(claude(), level, &provider);
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Failed, "{level:?}: {error}");
        assert_eq!(error.exit_code, Some(3), "{level:?}");
        assert_eq!(error.signal, None, "{level:?}");

        // A CLI a signal ended: the provider reports 128 + N, which is the signal, and no exit
        // code.
        let world = World::new("exit-code-killed");
        world.stand_in("claude", "cat >/dev/null\nkill -9 $$");
        let provider = world.provider();
        let spec = world.spec(claude(), level, &provider);
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Failed, "{level:?}: {error}");
        assert_eq!(error.exit_code, None, "{level:?}");
        assert_eq!(error.signal, Some(9), "{level:?}");
        let world = World::new("exit-code-terminated");
        world.stand_in(
            "claude",
            &format!(
                "cat >/dev/null\ncat '{}'\nkill -TERM $$",
                fixture("claude/text-blocks.jsonl").display()
            ),
        );
        let provider = world.provider();
        let spec = world.spec(claude(), level, &provider);
        let outcome = run(&spec, "Go.").0.unwrap();
        assert_eq!(outcome.exit_code, None, "{level:?}");
        assert_eq!(outcome.signal, Some(15), "{level:?}");
        assert_eq!(outcome.end, eevee::events::EndReason::Failed, "{level:?}");
    }

    // A timeout has none.
    let world = World::new("exit-code-timeout");
    world.stand_in("claude", "cat >/dev/null\nsleep 30");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(1);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.exit_code, None);

    // Nor has a provider's error before the CLI exited.
    let world = World::new("exit-code-provider");
    world.stand_in("claude", &replay(0));
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "kind": "auth"}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::Auth), "{error}");
    assert_eq!(error.exit_code, None);
}

#[test]
fn a_products_own_proxy_replaces_the_dead_one() {
    // A product that sets any proxy variable in additions.env chose its own: eevee sets none of
    // the dead proxy's, so they don't mix.
    let world = World::new("own-proxy");
    let stream = fixture("claude/text-blocks.jsonl");
    world.stand_in(
        "claude",
        &format!("cat >/dev/null\ncat '{}'", stream.display()),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.env = BTreeMap::from([(
        "https_proxy".to_string(),
        "http://proxy.example.com:3128".to_string(),
    )]);
    run(&spec, "Go.").0.unwrap();
    let exec = world
        .sent("exec")
        .into_iter()
        .find(|exec| exec["argv"].as_array().unwrap().contains(&json!("claude")))
        .unwrap();
    let env = exec["env"].as_object().unwrap();
    assert_eq!(env["https_proxy"], "http://proxy.example.com:3128");
    for key in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "http_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        assert!(!env.contains_key(key), "{key} in {env:?}");
    }
}

#[test]
fn devins_hosts_come_from_the_parent_envs_home() {
    if !hermetic("devins_hosts_come_from_the_parent_envs_home") {
        return;
    }
    // This process's home names devin.example.com; the parent environment's names another.
    let world = World::new("parent-env-hosts");
    let home = world.path().join("parent-home");
    let login = home.join(".local/share/devin");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(
        login.join("credentials.toml"),
        "devin_api_key = \"the-parents-own-key-never-sent\"\n\
         api_server_url = \"https://devin.parent.example.org/api\"\n",
    )
    .unwrap();
    world.stand_in("devin", DEVIN_LEAKING);
    std::fs::write(world.path().join("expected-login"), devin_secret()).unwrap();
    let provider = world.provider();
    let mut spec = world.spec(devin(), Level::None, &provider);
    spec.parent_env = Some(BTreeMap::from([(
        "HOME".to_string(),
        home.display().to_string(),
    )]));
    let outcome = run(&spec, "Go.").0.unwrap();
    assert_eq!(outcome.answer, "the answer", "{outcome:?}");
    let created = world.sent("create");
    assert_eq!(
        created[0]["definition"]["network"],
        json!({"mode": "allow", "hosts": ["api.devin.ai", "app.devin.ai", "devin.parent.example.org"]})
    );
    let messages = world.messages();
    assert!(!messages.contains("the-parents-own-key-never-sent"));
    assert!(!messages.contains("the-users-own-key-never-sent"));
    assert!(world.environments().is_empty());
}

#[test]
fn a_provider_run_doesnt_check_the_clis_version() {
    // The CLI in a provider's image is the product's to pin: eevee doesn't ask its version there,
    // so even one older than the minimum runs, and its events carry only what its stream says.
    let world = World::new("provider-version");
    let stream = fixture("claude/text-blocks.jsonl");
    support::bare_stand_in(
        &world.bin(),
        "claude",
        &format!(
            "dir='{}'\n\
             if [ \"$1\" = --version ]; then\n\
               touch \"$dir/version-asked\"; echo '1.0.0 (Claude Code)'; exit 0\n\
             fi\n\
             {}",
            world.path().display(),
            CLAUDE_REPLAYING.replace("$STREAM", &stream.display().to_string())
        ),
    );
    let provider = world.provider();
    let spec = world.spec(claude(), Level::None, &provider);
    let (result, events) = run(&spec, "Go.");
    result.unwrap();
    assert!(!world.path().join("version-asked").exists());
    let version = events.iter().find_map(|event| match event {
        Event::TurnStarted { agent, .. } => Some(agent.clone().and_then(|a| a.version)),
        _ => None,
    });
    assert_eq!(version, Some(None), "{events:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Status { text } if text.contains("newer"))),
        "{events:?}"
    );
}

#[test]
fn a_timeout_too_far_off_to_say_is_refused_on_a_provider() {
    // The environment would live past any provider's longest lifetime.
    let world = World::new("provider-no-deadline");
    world.stand_in("claude", "cat >/dev/null");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::MAX;
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("lifetime"), "{error}");
    assert!(world.sent("create").is_empty());

    // A provider whose environments may live that long runs it with no deadline: its command
    // may run as long as the environment lives.
    let world = World::new("provider-no-deadline-allowed");
    world.stand_in(
        "claude",
        &format!(
            "cat >/dev/null\ncat '{}'",
            fixture("claude/text-blocks.jsonl").display()
        ),
    );
    let provider = world.provider_with(json!([]), json!({"max_lifetime_seconds": u64::MAX}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::MAX;
    let outcome = run(&spec, "Go.").0.unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    let exec = world
        .sent("exec")
        .into_iter()
        .find(|exec| exec["argv"].to_string().contains("claude"))
        .unwrap();
    assert_eq!(exec["timeout_seconds"], json!(u64::MAX));
    assert!(world.environments().is_empty());
}

/// This process's peak resident memory, in MiB.
fn peak_memory_mib() -> i64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    // Bytes on macOS, KiB on Linux.
    let unit = if cfg!(target_os = "macos") {
        1024 * 1024
    } else {
        1024
    };
    usage.ru_maxrss as i64 / unit
}

#[test]
fn a_huge_workdir_or_mount_is_refused_before_it_is_read() {
    // In a process of its own, so no other test's memory counts.
    if !hermetic("a_huge_workdir_or_mount_is_refused_before_it_is_read") {
        return;
    }
    for mounted in [false, true] {
        let world = World::new("huge-workdir");
        world.stand_in("claude", "cat >/dev/null");
        let provider = world.provider();
        // 2 GiB that take no disk.
        let big = world.path().join("big");
        std::fs::create_dir_all(&big).unwrap();
        let file = std::fs::File::create(big.join("big.bin")).unwrap();
        file.set_len(2 * 1024 * 1024 * 1024).unwrap();
        let mut spec = world.spec(claude(), Level::None, &provider);
        match mounted {
            false => std::fs::rename(big.join("big.bin"), world.workdir().join("big.bin")).unwrap(),
            true => {
                if let Placement::Provider(placement) = &mut spec.placement {
                    placement.mounts = vec![eevee::spec::Mount {
                        local: big.clone(),
                        at: "/data".into(),
                        read_only: false,
                    }];
                }
            }
        }
        let before = peak_memory_mib();
        let started = Instant::now();
        let error = run(&spec, "Go.").0.unwrap_err();
        let held = peak_memory_mib() - before;
        assert_eq!(error.kind, Kind::Refused, "{error}");
        // The run's files take one put; the mounts, in parts, up to 256 MiB.
        let limit = if mounted { "256 MiB" } else { "64 MiB" };
        assert!(error.message.contains(limit), "{error}");
        assert!(world.sent("create").is_empty());
        assert!(held < 128, "mounted {mounted}: the refusal held {held} MiB");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "mounted {mounted}: {:?}",
            started.elapsed()
        );
    }
}

/// A Claude stand-in that notes each run in `$dir/runs`, then replays a recorded stream.
fn counting_replay() -> String {
    format!(
        "cat >/dev/null\necho ran >>\"$dir/runs\"\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    )
}

/// How many times the stand-in from [`counting_replay`] ran.
fn cli_runs(world: &World) -> usize {
    std::fs::read_to_string(world.path().join("runs"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// The texts of the run's `retrying:` statuses.
fn retries(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Status { text } if text.starts_with("retrying") => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_provider_error_once_the_cli_started_fails_the_run_without_a_retry() {
    // On the CLI's own command, and on the redaction after it: the CLI acted once, and no other
    // environment runs it again.
    for (name, level, command) in [
        ("cli", Level::None, json!({"argv": "claude"})),
        ("redaction", Level::ReadOnly, json!({"step": "redact"})),
    ] {
        let world = World::new(&format!("no-retry-{name}"));
        world.stand_in("claude", &counting_replay());
        let mut fault = json!({"method": "exec", "kind": "no_response", "after_forwarding": true});
        fault
            .as_object_mut()
            .unwrap()
            .extend(command.as_object().unwrap().clone());
        let provider = world.provider_with(json!([fault]), json!({}));
        let spec = world.spec(claude(), level, &provider);
        let (result, events) = run(&spec, "Go.");
        let error = result.unwrap_err();
        assert_eq!(
            error.kind,
            Kind::Sandbox(ErrorKind::NoResponse),
            "{name}: {error}"
        );
        assert!(
            error.message.contains("injected by the provider double"),
            "{name}: {error}"
        );
        assert_eq!(cli_runs(&world), 1, "{name}");
        assert_eq!(retries(&events), Vec::<&str>::new(), "{name}");
        assert_eq!(world.sent("create").len(), 1, "{name}");
        assert_eq!(world.sent("delete").len(), 1, "{name}");
        assert!(world.sent("get").is_empty(), "{name}");
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
    }

    // Before the CLI starts, the same error is retried in a new environment.
    let world = World::new("retry-before-cli");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "create", "kind": "no_response"}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let (result, events) = run(&spec, "Go.");
    result.unwrap();
    assert_eq!(cli_runs(&world), 1);
    assert_eq!(retries(&events).len(), 1, "{events:?}");
    assert_eq!(world.sent("create").len(), 2);
}

/// Runs `spec` on `prompt` on a thread of its own, with `cancel` set after `cancel_at`, and
/// returns its result and how long it took, or panics after 60 seconds, leaving it running.
fn run_bounded(
    spec: RunSpec,
    prompt: String,
    cancel_at: Option<Duration>,
) -> (Result<Outcome, eevee::error::Error>, Duration) {
    let cancel = Arc::new(AtomicBool::new(false));
    if let Some(after) = cancel_at {
        let cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(after);
            cancel.store(true, Ordering::SeqCst);
        });
    }
    let (send, done) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        let _ = send.send(run_cancelled(&spec, &prompt, &cancel).0);
    });
    let result = done
        .recv_timeout(Duration::from_secs(60))
        .expect("the run should end within 60 seconds");
    (result, started.elapsed())
}

/// A run whose provider stops reading its prompt, ended by its timeout or its cancel.
fn stalled_prompt(cancelled: bool) {
    // The provider passes the CLI's command on, then reads nothing more: the 1 MiB prompt can't
    // all be written.
    let world = World::new("stalled-prompt");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "stall": true}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    let (expected, cancel_at, close) = match cancelled {
        false => {
            spec.timeout = Duration::from_secs(3);
            (Kind::Timeout, None, Duration::from_secs(3))
        }
        true => (
            Kind::Cancelled,
            Some(Duration::from_secs(1)),
            Duration::from_secs(1),
        ),
    };
    let (result, took) = run_bounded(spec, "x".repeat(1024 * 1024), cancel_at);
    let error = result.unwrap_err();
    assert_eq!(error.kind, expected, "{error}");
    // The delete, which can't go out before the prompt, waits `delete_wait`, then goes on
    // after the run.
    assert!(
        took < close + Duration::from_secs(9),
        "{expected:?} after {took:?}"
    );
}

#[test]
fn a_provider_that_stops_reading_a_large_prompt_ends_by_the_timeout() {
    stalled_prompt(false);
}

#[test]
fn a_provider_that_stops_reading_a_large_prompt_ends_by_the_cancel() {
    stalled_prompt(true);
}

/// A run whose provider holds `method` back, ended by a cancel or its setup timeout.
fn slow_step(method: &str, cancelled: bool) {
    let name = format!("{method} {}", if cancelled { "cancel" } else { "timeout" });
    let world = World::new("slow-step");
    world.stand_in("claude", &counting_replay());
    // The provider holds the request back 8 seconds, then does it.
    let provider = world.provider_with(json!([{"method": method, "delay": 8}]), json!({}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    let (expected, cancel_at, close) = match cancelled {
        true => (
            Kind::Cancelled,
            Some(Duration::from_secs(1)),
            Duration::from_secs(1),
        ),
        false => {
            placement(&mut spec).setup_timeout = Duration::from_secs(2);
            (Kind::Timeout, None, Duration::from_secs(2))
        }
    };
    let (result, took) = run_bounded(spec, "Go.".into(), cancel_at);
    let error = result.unwrap_err();
    assert_eq!(error.kind, expected, "{name}: {error}");
    assert!(
        took < close + Duration::from_secs(3),
        "{name}: {expected:?} after {took:?}"
    );
    assert_eq!(cli_runs(&world), 0, "{name}");
    // A create given up on deletes its environment once its id comes.
    let since = Instant::now();
    while !(world.environments().is_empty() && world.sent("delete").len() == 1) {
        assert!(
            since.elapsed() < Duration::from_secs(15),
            "{name}: {:?} left, {} deletes",
            world.environments(),
            world.sent("delete").len()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_slow_create_holds_off_no_cancel() {
    slow_step("create", true);
}

#[test]
fn a_slow_create_holds_off_no_setup_timeout() {
    slow_step("create", false);
}

#[test]
fn a_slow_put_holds_off_no_cancel() {
    slow_step("put", true);
}

#[test]
fn a_slow_put_holds_off_no_setup_timeout() {
    slow_step("put", false);
}

#[test]
fn output_after_an_unanswered_cancel_never_reaches_the_run() {
    // The provider drops the cancel, so the CLI goes on, until its environment is deleted,
    // which the provider holds back 6 seconds; it prints again only once the run has stopped
    // waiting for the cancel's answer and sent the delete, while the run waits for the delete.
    let world = World::new("late-output");
    world.stand_in(
        "claude",
        "cat >/dev/null\necho '{\"type\":\"early-line\"}'\n\
         while [ ! -e \"$dir/late\" ]; do sleep 0.1; done\n\
         while :; do echo '{\"type\":\"late-line\"}'; sleep 0.05; done",
    );
    let provider = world.provider_with(
        json!([{"method": "cancel", "drop": true}, {"method": "delete", "delay": 6}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let late = world.path().join("late");
    let cancel = Arc::new(AtomicBool::new(false));
    let canceller = {
        let cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            cancel.store(true, Ordering::SeqCst);
        })
    };
    let ended = AtomicBool::new(false);
    let (result, events, late_in_time) = std::thread::scope(|scope| {
        // The run stops waiting for the cancel's answer `run_cancel_grace` after it, then sends
        // the delete and waits `delete_wait` for it: from the delete on, what the CLI prints is
        // late.
        scope.spawn(|| {
            while world.sent("delete").is_empty() && !ended.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::fs::write(&late, "").unwrap();
        });
        let (result, events) = run_cancelled(&spec, "Go.", &cancel);
        let late_in_time = late.exists();
        ended.store(true, Ordering::SeqCst);
        (result, events, late_in_time)
    });
    canceller.join().unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert!(late_in_time, "the run ended before its delete went out");
    assert!(
        format!("{events:?}").contains("early-line"),
        "the CLI's output streamed: {events:?}"
    );
    assert!(
        !format!("{events:?}").contains("late-line"),
        "late output reached the events"
    );
    assert!(
        !world.transcripts().contains("late-line"),
        "late output reached the transcript"
    );
}

/// A run whose provider holds back or loses Codex's login step (`fault`).
fn login_step_fault(name: &str, fault: Value) {
    // Codex's login step is an exec before the CLI. The provider holds it back (`delay`) or
    // never answers it (`drop`); the run's setup timeout is 2 seconds.
    let world = World::new("slow-login");
    world.stand_in("codex", &counting_replay());
    let provider = world.provider_with(json!([fault]), json!({}));
    let mut spec = world.spec(codex(), Level::None, &provider);
    placement(&mut spec).setup_timeout = Duration::from_secs(2);
    let (result, took) = run_bounded(spec, "Go.".into(), None);
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{name}: {error}");
    assert!(took < Duration::from_secs(7), "{name}: after {took:?}");
    assert_eq!(cli_runs(&world), 0, "{name}");
}

#[test]
fn a_slow_login_step_ends_by_the_setup_timeout() {
    login_step_fault(
        "slow",
        json!({"method": "exec", "step": "login", "delay": 8}),
    );
}

#[test]
fn a_lost_login_step_ends_by_the_setup_timeout() {
    login_step_fault(
        "lost",
        json!({"method": "exec", "step": "login", "drop": true}),
    );
}

#[test]
fn a_lost_redaction_ends_by_its_own_minute() {
    // The provider never answers the redaction: the run fails after the step's minute
    // (`step_timeout`, shortened here), not the minute plus the provider's grace and the
    // cancel's.
    let world = World::new("lost-redaction");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "exec", "step": "redact", "drop": true}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::ReadOnly, &provider);
    let started = Instant::now();
    let error = run(&spec, "Go.").0.unwrap_err();
    let took = started.elapsed();
    assert_eq!(error.kind, Kind::Unreadable, "{error}");
    let step = support::test_timing().step_timeout;
    assert!(
        error
            .message
            .contains(&format!("{} seconds", step.as_secs())),
        "{error}"
    );
    assert!(took < step + Duration::from_secs(10), "after {took:?}");
    assert_eq!(cli_runs(&world), 1);
}

/// A `read_only` run whose CLI ends with its prompt still going out, its body `body`.
fn prompt_going_out_at_read_back(name: &str, body: &str, expected: Kind) {
    // At `read_only` the CLI's output comes back through the redaction. The provider passes
    // the CLI's command on, then reads nothing more, so the 1 MiB prompt is still going out
    // when the CLI ends: the redaction would wait behind it.
    let world = World::new("stalled-prompt-read-back");
    world.stand_in("claude", body);
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "stall": true}]),
        json!({}),
    );
    let mut spec = world.spec(claude(), Level::ReadOnly, &provider);
    spec.timeout = Duration::from_secs(3);
    let (result, took) = run_bounded(spec, "x".repeat(1024 * 1024), Some(Duration::from_secs(6)));
    let error = result.unwrap_err();
    assert_eq!(error.kind, expected, "{name}: {error}");
    // The CLI's end, plus the delete's wait (`delete_wait`), with slack.
    assert!(took < Duration::from_secs(12), "{name}: after {took:?}");
    assert_eq!(world.steps("redact").len(), 0, "{name}");
}

#[test]
fn a_prompt_still_going_out_when_the_cli_times_out_ends_the_run_without_the_redaction() {
    // The fake times the CLI out at 3 s; a cancel comes at 6 s.
    prompt_going_out_at_read_back("timeout", &counting_replay(), Kind::Timeout);
}

#[test]
fn a_prompt_still_going_out_when_the_cli_exits_ends_the_run_without_the_redaction() {
    // The CLI exits without reading its prompt.
    prompt_going_out_at_read_back("exit", "echo ran >>\"$dir/runs\"", Kind::Unreadable);
}

#[test]
fn a_provider_that_died_isnt_retried() {
    // The provider process dies just after Codex's login step, during the put: every later
    // call fails before anything is sent, so a retry can't succeed. It dies as the put comes,
    // not a time after the login went out, which a slow machine's login could outlast.
    let world = World::new("died-login");
    world.stand_in("codex", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "put", "die": true, "forward": false}]),
        json!({}),
    );
    let spec = world.spec(codex(), Level::None, &provider);
    let started = Instant::now();
    let (result, events) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::NoResponse), "{error}");
    // The step the provider died during, not a retry's.
    assert!(error.message.contains("put the run's files"), "{error}");
    assert!(error.message.contains("provider exited"), "{error}");
    assert_eq!(retries(&events), Vec::<&str>::new());
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

/// A provider in `sh` that answers initialize (0) and then each of `answers`, one request
/// each, then closes its stdin, staying alive with its stdout open, as one whose stdin reader
/// died would.
fn provider_that_stops_taking_messages(answers: &[&str]) -> Arc<eevee_sandbox::client::Provider> {
    let mut script = String::from(
        r#"read -r line
echo '{"jsonrpc":"2.0","id":0,"result":{"contract_versions":[1],"capabilities":{"snapshots":false,"network_allowlist":true,"services":false,"stdin":true,"max_lifetime_seconds":3600,"max_cpu":null,"max_memory":null}}}'
"#,
    );
    for (id, result) in answers.iter().enumerate() {
        script.push_str(&format!(
            "read -r line\necho '{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{result}}}'\n",
            id + 1
        ));
    }
    script.push_str("exec 0<&-\nsleep 20\n");
    let command = ["sh", "-c", &script, "sh-provider"].map(String::from);
    Arc::new(eevee_sandbox::client::Provider::spawn(&command, &json!({}), &[]).unwrap())
}

/// A run whose provider stops taking messages after `answers`, before `step`'s exec.
fn unsent_command(name: &str, agent: Agent, answers: &[&str], step: &str) {
    // Claude's command, after create (1) and put (2), and Codex's login step, after create
    // (1): none of the exec reaches the provider, 0 s into a 600 s run.
    let world = World::new("unsent-exec");
    world.stand_in("claude", "cat >/dev/null");
    world.stand_in("codex", "cat >/dev/null");
    let provider = provider_that_stops_taking_messages(answers);
    let mut spec = world.spec(agent, Level::None, &provider);
    spec.timeout = Duration::from_secs(600);
    let started = Instant::now();
    let (result, events) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(
        error.kind,
        Kind::Sandbox(ErrorKind::NoResponse),
        "{name}: {error}"
    );
    assert!(error.message.contains(step), "{name}: {error}");
    assert!(
        error.message.contains("closed its stdin"),
        "{name}: {error}"
    );
    assert!(!error.message.contains("ran past"), "{name}: {error}");
    // Its connection is gone, so nothing retries.
    assert_eq!(retries(&events), Vec::<&str>::new(), "{name}");
    assert!(started.elapsed() < Duration::from_secs(10), "{name}");
}

#[test]
fn a_cli_command_that_never_went_out_is_the_providers_error_not_a_timeout() {
    unsent_command("cli", claude(), &[r#"{"id":"env-1"}"#, "{}"], "the CLI");
}

#[test]
fn a_login_step_that_never_went_out_is_the_providers_error_not_a_timeout() {
    unsent_command("login", codex(), &[r#"{"id":"env-1"}"#], "the login step");
}

/// A run its cancel or its timeout ends while the provider holds its delete back.
fn slow_delete(cancelled: bool) {
    let name = if cancelled { "cancel" } else { "timeout" };
    let world = World::new("slow-delete");
    world.stand_in("claude", &counting_replay());
    // The provider holds the delete back 12 seconds, then does it: longer than the run
    // may take below, had it waited for the delete.
    let provider = world.provider_with(json!([{"method": "delete", "delay": 12}]), json!({}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    let cancel_at = match cancelled {
        true => Some(Duration::from_secs(4)),
        false => {
            spec.timeout = Duration::from_secs(4);
            None
        }
    };
    let (result, took) = run_bounded(spec, "Go.".into(), cancel_at);
    assert_eq!(cli_runs(&world), 1, "{name}");
    assert!(result.is_ok(), "{name}: the CLI had finished: {result:?}");
    // The run waits at most `delete_wait` past its cancel or timeout for the delete, which
    // goes on after it.
    let delete_wait = support::test_timing().delete_wait;
    assert!(
        took < Duration::from_secs(4 + 3) + delete_wait,
        "{name}: took {took:?}"
    );
    let since = Instant::now();
    while !world.environments().is_empty() {
        assert!(
            since.elapsed() < Duration::from_secs(30),
            "{name}: the delete didn't go on: {:?}",
            world.environments()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_cancel_during_a_slow_delete_ends_the_run_soon() {
    slow_delete(true);
}

#[test]
fn a_timeout_during_a_slow_delete_ends_the_run_soon() {
    slow_delete(false);
}

#[test]
fn a_delete_answered_with_a_passing_error_is_retried() {
    for (kind, retry_after) in [("quota", json!(1)), ("no_response", Value::Null)] {
        let world = World::new("delete-retried");
        world.stand_in("claude", &counting_replay());
        let provider = world.provider_with(
            json!([{"method": "delete", "kind": kind, "retry_after": retry_after}]),
            json!({}),
        );
        let spec = world.spec(claude(), Level::None, &provider);
        let (result, events) = run(&spec, "Go.");
        assert!(result.is_ok(), "{kind}: {result:?}");
        assert_eq!(world.sent("delete").len(), 2, "{kind}");
        assert!(world.environments().is_empty(), "{kind}");
        assert!(
            !format!("{events:?}").contains("couldn't delete"),
            "{kind}: {events:?}"
        );
    }
}

#[test]
fn a_delete_the_provider_asks_to_retry_much_later_doesnt_hold_the_run() {
    // The provider answers every delete with `quota`, asking for a minute's wait: the run, whose
    // CLI has finished, waits at most DELETE_WAIT (5 s) past the first answer, and the retries go
    // on after it.
    let world = World::new("delete-quota-later");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(
        json!([{"method": "delete", "kind": "quota", "retry_after": 60, "times": 3}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let (result, took) = run_bounded(spec, "Go.".into(), None);
    assert_eq!(cli_runs(&world), 1);
    assert!(result.is_ok(), "{result:?}");
    assert!(
        took < Duration::from_secs(20),
        "the finished run was held {took:?}"
    );
    assert_eq!(world.sent("delete").len(), 1);
}

#[test]
fn a_setup_that_times_out_at_once_leaves_no_environment() {
    // The put the run gave up on at once may still be unpacking when the delete comes: the
    // fake provider must not bring the environment's folder back after it.
    for round in 0..4 {
        let world = World::new("tiny-setup");
        world.stand_in("claude", &counting_replay());
        let provider = world.provider();
        let mut spec = world.spec(claude(), Level::None, &provider);
        placement(&mut spec).setup_timeout = Duration::from_nanos(1);
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Timeout, "{round}: {error}");
        let since = Instant::now();
        while !world.environments().is_empty() && since.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            world.environments().is_empty(),
            "{round}: {:?}",
            world.environments()
        );
    }
}

#[test]
fn a_setups_timeout_and_the_clis_are_told_apart_by_their_stage() {
    // The provider holds the create back 8 seconds, past the setup's 2.
    let world = World::new("stage-setup");
    world.stand_in("claude", &counting_replay());
    let provider = world.provider_with(json!([{"method": "create", "delay": 8}]), json!({}));
    let mut spec = world.spec(claude(), Level::None, &provider);
    placement(&mut spec).setup_timeout = Duration::from_secs(2);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.stage, Some(Stage::Setup), "{error}");
    assert_eq!(cli_runs(&world), 0);

    // The CLI runs past the run's 1 second.
    let world = World::new("stage-cli");
    world.stand_in("claude", "cat >/dev/null\nsleep 30");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(1);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.stage, Some(Stage::Cli), "{error}");

    // On this machine too.
    let world = World::new("stage-local");
    world.stand_in("claude", "cat >/dev/null\nsleep 30");
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.placement = Placement::Local;
    spec.login = Login::Stored;
    spec.timeout = Duration::from_secs(2);
    spec.parent_env = Some(BTreeMap::from([
        (
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", world.bin().display()),
        ),
        ("HOME".to_string(), world.path().display().to_string()),
    ]));
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.stage, Some(Stage::Cli), "{error}");

    // A refusal of the spec has none.
    spec.before = vec!["true".into()];
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(error.stage, None, "{error}");
}
