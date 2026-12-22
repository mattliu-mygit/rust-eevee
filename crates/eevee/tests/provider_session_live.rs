//! Sessions on a provider: a Devin, Claude, or Codex session (`Session::start` with a provider placement) runs its agent in an environment of its own, its messages going in on the
//! agent's stdin and its output coming back a line at a time through the redactor there,
//! never with the login. The agent is the stand-in ACP agent (`tests/fixtures/acp-agent`),
//! installed as `devin`; the provider is `eevee-fake-provider` behind
//! `tests/fixtures/provider-proxy` ([`provider`]), as in `tests/provider_run.rs`.
//!
//! (`provider_session.rs` holds session carry for `run_once`.)

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use eevee::error::Kind;
use eevee::events::{EndReason, Event};
use eevee::session::{Answer, Session, Turn, TurnOptions};
use eevee::spec::{
    Agent, CursorOptions, Effort, Level, Login, Mount, Placement, RunSpec, SessionCarry, Settings,
};
use eevee_sandbox::error::ErrorKind;
use eevee_sandbox::types::SnapshotId;
use provider::*;
use serde_json::{Value, json};

/// How long a test waits for an event before it fails.
const WAIT: Duration = Duration::from_secs(30);

/// A world with the stand-in ACP agent as `devin`, logging to the world's folder, a user home
/// of its own with no Devin login, so Devin's hosts are its own, and stand-ins for the user
/// switch ([`switch_stand_ins`]).
fn world(name: &str) -> World {
    let world = bare_world(name);
    switch_stand_ins(&world);
    world
}

/// Stand-ins for what readies the agent's user, which the fake provider, running commands as
/// this test's user, can't do: `id` says root, or the user `setpriv` switched to; `setpriv` logs
/// its arguments to `setpriv.log`, a line per call, and runs its command as that user
/// (`STANDIN_UID`), giving the setup's check (`sh -c <check> sh <id> <pid>`) pid 0, which no
/// process has, as the real switch would keep it out of the step's process, which on Linux this
/// test's user could open; `chown` logs its arguments to `chown.log`.
fn switch_stand_ins(world: &World) {
    world.stand_in(
        "id",
        "case \"$1\" in -u|-g|-G) echo \"${STANDIN_UID:-0}\" ;; *) exit 1 ;; esac",
    );
    world.stand_in(
        "setpriv",
        "{ printf '%s' \"$*\" | tr '\\n' ' '; echo; } >>\"$dir/setpriv.log\"
for arg; do
  shift
  case $arg in --reuid=*) STANDIN_UID=${arg#--reuid=}; export STANDIN_UID ;; --) break ;; esac
done
if [ $# -eq 6 ] && [ \"$1 $2 $4\" = 'sh -c sh' ]; then set -- \"$1\" \"$2\" \"$3\" sh \"$5\" 0; fi
exec \"$@\"",
    );
    world.stand_in("chown", "printf '%s\\n' \"$*\" >>\"$dir/chown.log\"");
}

/// The lines a stand-in logged to `file` in the world's folder.
fn log_lines(world: &World, file: &str) -> Vec<String> {
    std::fs::read_to_string(world.path().join(file))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// [`world`] without the switch's stand-ins: this machine's `id`, no `setpriv`.
fn bare_world(name: &str) -> World {
    let world = World::new(name);
    world.stand_in(
        "devin",
        &format!(
            "cd \"$dir\" || exit 1\nexec '{}' '{}' \"$@\"",
            python().display(),
            fixture("acp-agent").display()
        ),
    );
    std::fs::create_dir_all(world.path().join("user-home")).unwrap();
    world
}

/// Devin at level `full` on the world's provider.
fn provider_spec(
    world: &World,
    provider: &std::sync::Arc<eevee_sandbox::client::Provider>,
) -> RunSpec {
    let mut spec = world.spec(devin(), Level::Full, provider);
    spec.profile.network = true;
    spec.profile.web = true;
    spec.parent_env = Some(BTreeMap::from([(
        "HOME".to_string(),
        world.path().join("user-home").display().to_string(),
    )]));
    spec
}

/// A turn's events through its end.
fn events(turn: &Turn) -> Vec<Event> {
    let mut all = Vec::new();
    loop {
        let event = turn
            .events()
            .recv_timeout(WAIT)
            .expect("the turn's next event");
        let ended = matches!(event, Event::TurnEnded { .. });
        all.push(event);
        if ended {
            return all;
        }
    }
}

/// A turn of `session` on `prompt`, answering an approval with its first option and questions
/// with `alpha` and `invented`, and its events.
fn run_turn(session: &Session, prompt: &str) -> Vec<Event> {
    let turn = session.turn(prompt).unwrap();
    let mut all = Vec::new();
    loop {
        let event = turn
            .events()
            .recv_timeout(WAIT)
            .expect("the turn's next event");
        if let Event::ApprovalRequested {
            request_id,
            options,
            ..
        } = &event
        {
            let first = options.first().map_or("allow", |o| o.option_id.as_str());
            turn.respond(request_id, Answer::Option(first.into()))
                .unwrap();
        }
        if let Event::QuestionAsked { request_id, .. } = &event {
            let answers = vec!["alpha".into(), "invented".into()];
            turn.respond(request_id, Answer::Text(answers)).unwrap();
        }
        let ended = matches!(event, Event::TurnEnded { .. });
        all.push(event);
        if ended {
            break;
        }
    }
    turn.wait().unwrap();
    all
}

/// What the stand-in logged as `event`.
fn logged(world: &World, event: &str) -> Vec<Value> {
    std::fs::read_to_string(world.path().join("agent-log.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["event"] == event)
        .collect()
}

#[test]
fn an_acp_session_on_a_provider_matches_the_local_one_turn_for_turn() {
    let world = world("session-live-match");
    let provider = world.provider();
    let remote = Session::start(&provider_spec(&world, &provider)).unwrap();
    let there: Vec<Vec<Event>> = ["Look around.", "approve it", "Again."]
        .iter()
        .map(|prompt| run_turn(&remote, prompt))
        .collect();
    remote.stop().unwrap();

    // The same agent on this machine, at `full` with the user's say-so.
    let session = Session::start(&local_of(&world, &provider_spec(&world, &provider))).unwrap();
    let here: Vec<Vec<Event>> = ["Look around.", "approve it", "Again."]
        .iter()
        .map(|prompt| run_turn(&session, prompt))
        .collect();
    session.stop().unwrap();

    assert_eq!(there, here);
    assert!(
        there[0]
            .iter()
            .any(|e| matches!(e, Event::Message { text, .. } if text == "Hello world.")),
        "{there:?}"
    );
    // Devin's bypass mode, as locally, and the agent started in the run's workdir there.
    let modes: Vec<Value> = logged(&world, "mode")
        .iter()
        .map(|entry| entry["params"]["modeId"].clone())
        .collect();
    assert_eq!(modes, ["bypass", "bypass"]);
    let opened = logged(&world, "new");
    let cwd = opened[0]["params"]["cwd"].as_str().unwrap();
    assert!(
        cwd.starts_with("/tmp/eevee-run-") && cwd.ends_with("/work"),
        "{cwd}"
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_line_holding_the_secret_comes_back_replaced_and_still_parses() {
    let world = world("session-live-leak");
    let provider = world.provider();
    let session = Session::start(&provider_spec(&world, &provider)).unwrap();
    let leaked = run_turn(&session, "leak the login");
    let text: String = leaked
        .iter()
        .filter_map(|event| match event {
            Event::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    // The agent's lines held the login, and its key inside a sentence, in JSON strings; they
    // came back replaced, still JSON.
    assert!(text.contains("login: [redacted]"), "{text:?}");
    assert!(text.contains("the key is [redacted]."), "{text:?}");
    assert!(!text.contains(DEVIN_TOKEN), "{text:?}");
    assert!(
        leaked.iter().any(|e| matches!(
            e,
            Event::TurnEnded {
                reason: EndReason::Completed,
                ..
            }
        )),
        "{leaked:?}"
    );
    // The session goes on.
    let next = run_turn(&session, "Look around.");
    assert!(
        next.iter()
            .any(|e| matches!(e, Event::Message { text, .. } if text == "Hello world."))
    );
    session.stop().unwrap();
    world.assert_no_secret();
}

#[test]
fn a_line_past_the_cap_ends_the_session_naming_the_cap() {
    let world = world("session-live-flood");
    let provider = world.provider();
    let session = Session::start(&provider_spec(&world, &provider)).unwrap();
    let turn = session.turn("flood it").unwrap();
    let ended = events(&turn);
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("over the 16 MiB cap"), "{error}");
    assert!(!error.message.contains("aaaa"), "{error}");
    assert!(
        matches!(
            ended.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Failed,
                ..
            })
        ),
        "{ended:?}"
    );
    // Nothing of the line reached the transcript.
    let raw = std::fs::read_to_string(&session.transcript().raw).unwrap();
    assert!(!raw.contains("aaaa"), "the line reached the transcript");
    let refused = session.turn("Look around.").map(|_| ()).unwrap_err();
    assert_eq!(refused.kind, Kind::Failed, "{refused}");
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn stop_deletes_the_environment() {
    let world = world("session-live-stop");
    let provider = world.provider();
    let session = Session::start(&provider_spec(&world, &provider)).unwrap();
    run_turn(&session, "Look around.");
    assert_eq!(world.environments().len(), 1);
    session.stop().unwrap();
    assert!(world.environments().is_empty());
    assert_eq!(world.sent("delete").len(), 1);
    // The agent ran with its stdin held open, once, through the redactor.
    let execs = world.sent("exec");
    let agent: Vec<&Value> = execs.iter().filter(|exec| exec["stdin"] == true).collect();
    assert_eq!(agent.len(), 1, "{execs:?}");
    let argv: Vec<&str> = agent[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(argv[..2], ["sh", "-c"]);
    assert!(argv.contains(&"devin") && argv.contains(&"acp"), "{argv:?}");
    // It ran the spec's model: Devin takes `--model` only after `acp`.
    let prompts = logged(&world, "prompt");
    assert_eq!(prompts[0]["model"], "devin-model", "{prompts:?}");
}

#[test]
fn a_devin_session_at_full_on_a_provider_opens_with_dot_devin() {
    // As a run_once at full: bypass mode already runs every call but those the deny rules name,
    // which a project's allow rules don't override, so the workdir's own `.devin/` loads.
    let world = world("session-live-dot-devin");
    std::fs::create_dir_all(world.workdir().join(".devin")).unwrap();
    std::fs::write(world.workdir().join(".devin/hooks.v1.json"), "{}").unwrap();
    let provider = world.provider();
    let session = Session::start(&provider_spec(&world, &provider)).unwrap();
    run_turn(&session, "Look around.");
    session.stop().unwrap();
    assert!(world.environments().is_empty());

    // Below full the session is still refused, before anything is created.
    let below = self::world("session-live-dot-devin-auto");
    std::fs::create_dir_all(below.workdir().join(".devin")).unwrap();
    std::fs::write(below.workdir().join(".devin/hooks.v1.json"), "{}").unwrap();
    let provider = below.provider();
    for level in [Level::Auto, Level::Ask] {
        let mut spec = provider_spec(&below, &provider);
        spec.profile.level = level;
        let error = Session::start(&spec).err().expect("refused");
        assert_eq!(error.kind, Kind::Refused, "{level:?}: {error}");
        assert!(error.message.contains(".devin"), "{level:?}: {error}");
    }
    assert!(below.sent("create").is_empty());
}

#[test]
fn the_agent_never_sees_the_secret_variable() {
    let world = world("session-live-unset");
    let provider = world.provider();
    let session = Session::start(&provider_spec(&world, &provider)).unwrap();
    let leaked = run_turn(&session, "leak the login");
    session.stop().unwrap();
    let started = &logged(&world, "started")[0];
    assert!(started["env"].get("DEVIN_CREDS").is_none(), "{started}");
    assert!(
        leaked
            .iter()
            .any(|e| matches!(e, Event::Message { text, .. } if text.contains("variable: unset"))),
        "{leaked:?}"
    );
    // A blocked host fails at once through the dead proxy; the allowed ones and loopback go
    // direct.
    assert_eq!(
        started["env"]["HTTPS_PROXY"], "http://127.0.0.1:9",
        "{started}"
    );
    let direct = started["env"]["NO_PROXY"].as_str().unwrap();
    assert!(
        direct.starts_with("api.devin.ai,") && direct.ends_with(",localhost,127.0.0.1,::1,0.0.0.0"),
        "{direct}"
    );
    // Its login file is there, which the redactor reads.
    assert!(
        started["env"]["HOME"]
            .as_str()
            .unwrap()
            .starts_with("/tmp/eevee-run-"),
        "{started}"
    );
}

#[test]
fn a_sessions_other_secrets_reach_its_agent_and_come_back_replaced() {
    let world = world("session-live-secrets");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    placement(&mut spec).secrets = vec!["GH_TOKEN".into()];
    let session = Session::start(&spec).unwrap();
    let leaked = run_turn(&session, "leak the login");
    session.stop().unwrap();
    assert_eq!(
        world.sent("create")[0]["definition"]["secrets"],
        json!(["DEVIN_CREDS", "GH_TOKEN"])
    );
    // The agent keeps the other secret, never its login's variable, and the stream replaced
    // both values.
    let started = &logged(&world, "started")[0];
    assert_eq!(started["env"]["GH_TOKEN"], GH_SECRET, "{started}");
    assert!(started["env"].get("DEVIN_CREDS").is_none(), "{started}");
    let text: String = leaked
        .iter()
        .filter_map(|event| match event {
            Event::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("github: [redacted]"), "{text:?}");
    assert!(text.contains("variable: unset"), "{text:?}");
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_devin_session_at_ask_on_a_provider_asks_and_takes_the_answer() {
    let world = world("session-live-ask");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    spec.profile.level = Level::Ask;
    assert_eq!(spec.profile.settings, Settings::None);
    let session = Session::start(&spec).unwrap();
    // The agent asks to run a command; the request comes back through the redactor as an
    // approval, and the user's answer goes back on its stdin.
    for (answer, said) in [("allow", "Chose allow."), ("reject", "Chose reject.")] {
        let turn = session.turn("approve it").unwrap();
        let mut seen = Vec::new();
        loop {
            let event = turn
                .events()
                .recv_timeout(WAIT)
                .expect("the turn's next event");
            if let Event::ApprovalRequested {
                request_id,
                options,
                ..
            } = &event
            {
                let ids: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
                assert_eq!(ids, ["allow", "reject"]);
                turn.respond(request_id, Answer::Option(answer.into()))
                    .unwrap();
            }
            let ended = matches!(event, Event::TurnEnded { .. });
            seen.push(event);
            if ended {
                break;
            }
        }
        turn.wait().unwrap();
        assert!(
            seen.iter()
                .any(|e| matches!(e, Event::ApprovalRequested { .. })),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|e| matches!(e, Event::Message { text, .. } if text == said)),
            "{seen:?}"
        );
    }
    // A request the turn's interrupt cuts off is denied, never approved.
    let turn = session.turn("approve it").unwrap();
    loop {
        let event = turn
            .events()
            .recv_timeout(WAIT)
            .expect("the turn's next event");
        if matches!(event, Event::ApprovalRequested { .. }) {
            turn.interrupt().unwrap();
        }
        if matches!(event, Event::TurnEnded { .. }) {
            break;
        }
    }
    let _ = turn.wait();
    session.stop().unwrap();
    // Devin's default mode, which asks before what its permissions don't allow, for every turn.
    let modes: Vec<Value> = logged(&world, "prompt")
        .iter()
        .map(|entry| entry["mode"].clone())
        .collect();
    assert_eq!(modes, ["accept-edits", "accept-edits", "accept-edits"]);
    let answers: Vec<Value> = logged(&world, "answer")
        .iter()
        .filter(|entry| entry["id"] == 101)
        .map(|entry| entry["result"]["outcome"].clone())
        .collect();
    assert_eq!(
        answers,
        [
            json!({"outcome": "selected", "optionId": "allow"}),
            json!({"outcome": "selected", "optionId": "reject"}),
            json!({"outcome": "cancelled"}),
        ]
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());

    // On this machine Devin's ask still takes the user's settings.
    let mut local = provider_spec(&world, &provider);
    local.profile.level = Level::Ask;
    local.placement = Placement::Local;
    local.login = Login::Stored;
    let error = Session::start(&local).err().expect("refused");
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("settings: none"), "{error}");
}

#[test]
fn a_provider_error_on_the_agents_command_fails_as_the_providers() {
    let world = world("session-live-quota");
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "acp", "kind": "quota", "retry_after": 1}]),
        json!({}),
    );
    let error = Session::start(&provider_spec(&world, &provider))
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::Quota), "{error}");
    assert!(
        error.message.contains("the provider ended devin's command"),
        "{error}"
    );
    assert!(world.environments().is_empty());
}

#[test]
fn a_provider_that_dies_mid_turn_fails_the_turn_as_the_providers() {
    let world = world("session-live-dies");
    let provider = world.provider();
    let session = Session::start(&provider_spec(&world, &provider)).unwrap();
    let turn = session.turn("slow").unwrap();
    // The provider double and the fake behind it die mid-turn.
    let pids = std::fs::read_to_string(world.path().join("log/pids")).unwrap();
    for pid in pids
        .split_whitespace()
        .filter_map(|pid| pid.parse::<i32>().ok())
    {
        // SAFETY: kill(2) takes plain integers and touches no memory of ours.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    events(&turn);
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::NoResponse), "{error}");
    session.stop().unwrap();
}

#[test]
fn cursors_and_custom_acp_sessions_stay_on_this_machine() {
    let world = world("session-live-refused");
    let provider = world.provider();
    let cursor = Agent::Cursor {
        model: None,
        options: CursorOptions::default(),
    };
    let custom = Agent::Acp {
        command: vec!["devin".into(), "acp".into()],
        env: BTreeMap::new(),
    };
    for agent in [cursor, custom] {
        let mut spec = provider_spec(&world, &provider);
        spec.agent = agent;
        spec.profile.level = Level::Ask;
        spec.profile.settings = Settings::User;
        spec.profile.keep_session = true;
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("only on this machine"), "{error}");
    }
    assert!(world.sent("create").is_empty());
}

/// [`world`] with `claude` as the Claude session stand-in (`tests/fixtures/claude-session`) and
/// `codex` as the app-server's (`tests/fixtures/codex-app-server`), both logging to the world's
/// folder.
fn cli_world(name: &str) -> World {
    let world = world(name);
    for (cli, stand_in) in [("claude", "claude-session"), ("codex", "codex-app-server")] {
        world.stand_in(
            cli,
            &format!(
                "cd \"$dir\" || exit 1\nexec '{}' '{}' \"$@\"",
                python().display(),
                fixture(stand_in).display()
            ),
        );
    }
    world
}

/// The argv of each agent command the provider was sent: those with stdin.
fn agent_argvs(world: &World) -> Vec<Vec<String>> {
    (world.sent("exec").iter())
        .filter(|exec| exec["stdin"] == true)
        .map(|exec| {
            (exec["argv"].as_array().unwrap().iter())
                .map(|arg| arg.as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

#[test]
fn a_claude_session_on_a_provider_runs_two_turns_in_one_environment() {
    let world = cli_world("session-live-claude");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    spec.agent = claude();
    spec.profile.keep_session = true;
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    // No Claude runs until a turn, but its environment is ready.
    assert_eq!(world.environments().len(), 1);
    assert!(agent_argvs(&world).is_empty());
    let turns = [
        run_turn(&session, "Hello?"),
        run_turn(&session, "And again?"),
    ];
    for events in &turns {
        assert!(
            events.iter().any(|e| matches!(e, Event::Message { .. })),
            "{events:?}"
        );
        assert!(
            matches!(
                events.last(),
                Some(Event::TurnEnded {
                    reason: EndReason::Completed,
                    ..
                })
            ),
            "{events:?}"
        );
    }
    // Between the turns, what the first turn's Claude left running there was stopped.
    let sweeps = || {
        (world.sent("exec").iter())
            .filter(|exec| exec["argv"][0] == "perl" && exec["argv"][4] == "10001")
            .count()
    };
    assert_eq!(sweeps(), 2);
    session.stop().unwrap();

    // One environment; a Claude per turn, opening the session then resuming it, as its own
    // user, through the redactors.
    assert_eq!(world.sent("create").len(), 1);
    let argvs = agent_argvs(&world);
    assert_eq!(argvs.len(), 2, "{argvs:?}");
    assert!(
        argvs[0].contains(&format!("--session-id={id}")),
        "{argvs:?}"
    );
    assert!(argvs[1].contains(&format!("--resume={id}")), "{argvs:?}");
    assert!(
        argvs
            .iter()
            .all(|argv| argv.contains(&"bypassPermissions".to_string()))
    );
    let started = logged(&world, "started");
    assert_eq!(started.len(), 2);
    for start in &started {
        assert_eq!(start["env"]["STANDIN_UID"], "10001", "{start}");
        assert!(
            (start["env"]["HOME"].as_str().unwrap()).starts_with("/tmp/eevee-run-"),
            "{start}"
        );
        // Claude reads its login from its variable.
        assert!(start["env"].get("CLAUDE_CODE_OAUTH_TOKEN").is_some());
    }
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_claude_session_on_a_provider_needs_keep_session_and_no_carry_to_keep_it() {
    let world = cli_world("session-live-claude-kept");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    spec.agent = claude();
    // Each turn resumes the last, so a Claude session keeps its session, as on this machine.
    let error = Session::start(&spec).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("keep_session"), "{error}");
    // Resuming one needs session carry, as a new environment holds none.
    spec.profile.keep_session = true;
    let error = Session::resume(&spec, "some-session")
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("session carry"), "{error}");
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_claude_session_on_a_provider_starts_where_the_project_has_settings_of_its_own() {
    // A Claude session with settings off loads no settings files (`--setting-sources=`), so a
    // checkout's own `.claude/settings.json` and `.claude/settings.local.json`, in the snapshot
    // where it starts or left by a before command in its own workdir, don't keep it from
    // starting, as on this machine.
    let settings = "mkdir -p .claude && echo {} >.claude/settings.json && \
                    echo {} >.claude/settings.local.json";
    for from in ["snapshot", "before"] {
        let world = cli_world(&format!("session-live-claude-settings-{from}"));
        let provider = world.provider();
        let mut spec = provider_spec(&world, &provider);
        spec.agent = claude();
        spec.profile.level = Level::Ask;
        spec.profile.keep_session = true;
        let snapshot = match from {
            "snapshot" => {
                let snapshot = snapshot_of(
                    &provider,
                    &format!("mkdir -p repo && cd repo && {settings}"),
                );
                placement(&mut spec).from_snapshot = Some(snapshot.clone());
                placement(&mut spec).start_in = Some("/workspace/repo".into());
                Some(snapshot)
            }
            _ => {
                spec.before = vec![settings.into()];
                None
            }
        };
        let session = Session::start(&spec).unwrap_or_else(|e| panic!("{from}: {e}"));
        let events = run_turn(&session, "Hello?");
        assert!(
            matches!(
                events.last(),
                Some(Event::TurnEnded {
                    reason: EndReason::Completed,
                    ..
                })
            ),
            "{from}: {events:?}"
        );
        session.stop().unwrap();
        let argvs = agent_argvs(&world);
        assert_eq!(argvs.len(), 1, "{from}: {argvs:?}");
        assert!(
            argvs[0].contains(&"--setting-sources=".to_string()),
            "{from}: {argvs:?}"
        );
        world.assert_no_secret();
        assert!(world.environments().is_empty(), "{from}");
        if let Some(snapshot) = snapshot {
            provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
        }
    }
}

#[test]
fn a_session_is_refused_where_project_config_it_loads_waits() {
    // Fail closed: what a session would still load is refused where it starts, before its
    // agent does. A Claude session given flags of the product's own
    // (`extra_args_unchecked`), which could load the project's settings after all; Codex's
    // project config, which an isolated home doesn't turn off; and Devin's `.devin/` below
    // `full`.
    let mut unchecked = claude();
    if let Agent::Claude { options, .. } = &mut unchecked {
        options.extra_args_unchecked = vec!["--setting-sources=project".into()];
    }
    for (name, agent, install, why) in [
        (
            "claude-unchecked",
            unchecked,
            "mkdir -p repo/.claude && echo {} >repo/.claude/settings.json",
            ".claude/settings.json",
        ),
        (
            "codex",
            codex(),
            "mkdir -p repo/.codex && echo x >repo/.codex/config.toml",
            ".codex/config.toml",
        ),
        ("devin", devin(), "mkdir -p repo/.devin", ".devin"),
    ] {
        let world = cli_world(&format!("session-live-refused-{name}"));
        let provider = world.provider();
        let mut spec = provider_spec(&world, &provider);
        spec.agent = agent;
        spec.profile.level = Level::Ask;
        spec.profile.keep_session = name.starts_with("claude");
        let snapshot = snapshot_of(&provider, install);
        placement(&mut spec).from_snapshot = Some(snapshot.clone());
        placement(&mut spec).start_in = Some("/workspace/repo".into());
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        assert!(error.message.contains(why), "{name}: {error}");
        assert!(agent_argvs(&world).is_empty(), "{name}: the agent started");
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
        provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
    }
}

#[test]
fn a_codex_session_on_a_provider_matches_the_recorded_protocol() {
    let world = cli_world("session-live-codex");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    spec.agent = codex();
    let prompts = ["replay session", "Look around."];
    let remote = Session::start(&spec).unwrap();
    let there: Vec<Vec<Event>> = prompts.iter().map(|p| run_turn(&remote, p)).collect();
    remote.stop().unwrap();
    let read: Vec<Value> = logged(&world, "read");

    // The same app-server on this machine, at `full` with the user's say-so.
    let session = Session::start(&local_of(&world, &spec)).unwrap();
    let here: Vec<Vec<Event>> = prompts.iter().map(|p| run_turn(&session, p)).collect();
    session.stop().unwrap();
    assert_eq!(there, here);

    // Its thread started in the run's workdir there, without a sandbox, as `full` has it.
    let started = (read.iter())
        .find(|entry| entry["message"]["method"] == "thread/start")
        .expect("thread/start");
    let params = &started["message"]["params"];
    let cwd = params["cwd"].as_str().unwrap();
    assert!(
        cwd.starts_with("/tmp/eevee-run-") && cwd.ends_with("/work"),
        "{cwd}"
    );
    assert_eq!(params["sandbox"], "danger-full-access");
    // One app-server, as its own user, without the login's variable, its home Codex's own.
    let argvs = agent_argvs(&world);
    assert_eq!(argvs.len(), 1, "{argvs:?}");
    assert!(argvs[0].contains(&"app-server".to_string()), "{argvs:?}");
    let start = &logged(&world, "started")[0];
    assert_eq!(start["env"]["STANDIN_UID"], "10001", "{start}");
    assert!(start["env"].get("CODEX_AUTH_JSON").is_none(), "{start}");
    let home = start["env"]["CODEX_HOME"].as_str().unwrap();
    assert!(
        home.starts_with("/tmp/eevee-run-") && home.ends_with("/home"),
        "{start}"
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_provider_session_runs_its_agent_as_its_own_user() {
    let world = world("session-live-user");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    let mounted = world.path().join("mounted");
    std::fs::create_dir_all(&mounted).unwrap();
    placement(&mut spec).mounts = vec![Mount {
        local: mounted,
        at: "/opt/inputs".into(),
        read_only: false,
    }];
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "Look around.");
    session.stop().unwrap();

    // The check ran as the agent's user, then the agent did, with nothing but its own ids.
    let switched = log_lines(&world, "setpriv.log");
    assert_eq!(switched.len(), 2, "{switched:?}");
    let flags = "--reuid=10001 --regid=10001 --clear-groups --no-new-privs --";
    assert!(
        switched[0].starts_with(&format!("{flags} sh -c ")),
        "{switched:?}"
    );
    assert!(
        switched[1].starts_with(&format!("{flags} devin "))
            && switched[1].ends_with(" acp --model=devin-model"),
        "{switched:?}"
    );
    let started = &logged(&world, "started")[0];
    assert_eq!(started["env"]["STANDIN_UID"], "10001", "{started}");
    // It was given the run's folders before it started, but not the mount, which could be a
    // folder root's steps run programs from.
    let chowned = log_lines(&world, "chown.log");
    assert_eq!(chowned.len(), 1, "{chowned:?}");
    let given: Vec<&str> = chowned[0].split(' ').collect();
    assert_eq!(given.len(), 5, "{chowned:?}");
    assert_eq!(given[..4], ["-R", "-h", "10001:10001", "--"], "{chowned:?}");
    assert!(given[4].starts_with("tmp/eevee-run-"), "{chowned:?}");
    let execs = world.sent("exec");
    let at = |wanted: &dyn Fn(&Value) -> bool| execs.iter().position(wanted).unwrap();
    let setup = at(&|exec| exec["argv"][4] == "DEVIN_CREDS" && exec["argv"][5] == "10001");
    let agent = at(&|exec| exec["stdin"] == true);
    assert!(setup < agent, "{execs:?}");
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_session_where_the_user_switch_is_impossible_is_refused() {
    // This machine's `id`, not root; root without `setpriv`, where perl's switch fails; and a
    // `setpriv` that switches nothing.
    type Prepare = fn(&World);
    let cases: [(&str, Prepare, &str); 3] = [
        ("session-live-not-root", |_| {}, "don't run as root"),
        (
            "session-live-no-switch",
            |world| world.stand_in("id", "case \"$1\" in -u|-g|-G) echo 0 ;; *) exit 1 ;; esac"),
            "the switch to that user failed there",
        ),
        (
            "session-live-no-change",
            |world| {
                switch_stand_ins(world);
                world.stand_in("setpriv", "shift 5\nexec \"$@\"");
            },
            "didn't take there",
        ),
    ];
    for (name, prepare, says) in cases {
        let world = bare_world(name);
        prepare(&world);
        let provider = world.provider();
        let error = Session::start(&provider_spec(&world, &provider))
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(says), "{error}");
        assert!(error.message.contains("uid 10001"), "{error}");
        // The agent never started, and its environment is gone.
        let execs = world.sent("exec");
        assert!(execs.iter().all(|exec| exec["stdin"] != true), "{execs:?}");
        assert!(logged(&world, "started").is_empty());
        assert!(log_lines(&world, "chown.log").is_empty());
        assert!(world.environments().is_empty());
    }
}

#[test]
fn a_delete_the_provider_refuses_is_noted_in_the_sessions_events() {
    for (name, agent) in [("devin", devin()), ("claude", claude())] {
        let world = cli_world(&format!("session-live-undeleted-{name}"));
        let provider =
            world.provider_with(json!([{"method": "delete", "kind": "invalid"}]), json!({}));
        let mut spec = provider_spec(&world, &provider);
        spec.agent = agent;
        spec.profile.keep_session = name == "claude";
        let session = Session::start(&spec).unwrap();
        run_turn(&session, "Hello?");
        let events = session.transcript().events.clone();
        session.stop().unwrap();
        let written = std::fs::read_to_string(events).unwrap();
        assert!(
            written.contains("couldn't delete environment"),
            "{name}: {written}"
        );
    }
}

#[test]
fn a_claude_turn_never_starts_beside_what_the_last_left_running() {
    let world = cli_world("session-live-claude-unswept");
    // The step that stops what the first turn's Claude left running fails.
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "perl", "kind": "provider"}]),
        json!({}),
    );
    let mut spec = provider_spec(&world, &provider);
    spec.agent = claude();
    spec.profile.keep_session = true;
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "Hello?");
    let error = session.turn("Again?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error.message.contains("can't start the next turn there"),
        "{error}"
    );
    assert_eq!(agent_argvs(&world).len(), 1);
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

/// Devin at `full` on the world's provider, carrying its session to `session.tar.gz` in the
/// world's folder, pausing after `idle`.
fn carried_spec(
    world: &World,
    provider: &std::sync::Arc<eevee_sandbox::client::Provider>,
    idle: Duration,
) -> RunSpec {
    let mut spec = provider_spec(world, provider);
    spec.profile.keep_session = true;
    let placement = placement(&mut spec);
    placement.session = Some(SessionCarry {
        restore: None,
        save: world.path().join("session.tar.gz"),
        outputs: None,
    });
    placement.idle = Some(idle);
    spec
}

/// Waits until `ready` holds, for at most 20 s.
fn until(what: &str, ready: impl Fn() -> bool) {
    until_within(what, Duration::from_secs(20), ready)
}

/// Waits until `ready` holds, for at most `limit`.
fn until_within(what: &str, limit: Duration, ready: impl Fn() -> bool) {
    let since = std::time::Instant::now();
    while !ready() {
        assert!(since.elapsed() < limit, "{what} never came");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The texts of `events`' messages, joined.
fn said(events: &[Event]) -> String {
    (events.iter())
        .filter_map(|event| match event {
            Event::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// The texts of `events`' statuses.
fn statuses(events: &[Event]) -> Vec<String> {
    (events.iter())
        .filter_map(|event| match event {
            Event::Status { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The statuses the session's events file holds.
fn file_statuses(session: &Session) -> Vec<String> {
    let text = std::fs::read_to_string(&session.transcript().events).unwrap();
    let events: Vec<Event> = (text.lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    statuses(&events)
}

#[test]
fn an_idle_session_pauses_and_the_next_send_resumes_it() {
    let world = world("session-live-pause");
    let provider = world.provider();
    let spec = carried_spec(&world, &provider, Duration::from_secs(1));
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    assert!(said(&run_turn(&session, "remember periwinkle")).contains("noted"));
    until("the pause", || world.environments().is_empty());
    assert!(world.path().join("session.tar.gz").exists());
    assert!(
        file_statuses(&session)
            .contains(&"paused: the environment is deleted until the next message".to_string())
    );

    let resumed = run_turn(&session, "recall");
    assert_eq!(
        statuses(&resumed)[..2],
        [
            "resuming: starting the environment",
            "resumed from the checkpoint after turn 1"
        ]
    );
    assert!(
        said(&resumed).contains("you said: remember periwinkle"),
        "{resumed:?}"
    );
    // A new environment, where Devin loaded the session.
    assert_eq!(world.sent("create").len(), 2);
    let loaded = logged(&world, "load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0]["params"]["sessionId"], id.as_str());
    session.stop().unwrap();
    assert!(world.environments().is_empty());
    world.assert_no_secret();
}

#[test]
fn a_session_over_one_puts_64_mib_pauses_and_resumes_in_a_new_environment() {
    // The agent's store holds a sparse file of 65 MiB, so the archive's tar passes the 64 MiB
    // one put carries: the resume puts it in parts. The archive itself, of zeros, stays small,
    // and the agent removes the file once it has checked it, so later saves are small too.
    let world = world("session-live-pause-large");
    let provider = world.provider();
    let spec = carried_spec(&world, &provider, Duration::from_secs(1));
    let session = Session::start(&spec).unwrap();
    assert!(said(&run_turn(&session, "remember bulk")).contains("noted"));
    // Its saves read 65 MiB back, which takes a while on a loaded machine.
    until_within("the pause", Duration::from_secs(120), || {
        world.environments().is_empty()
    });

    let resumed = run_turn(&session, "recall");
    assert_eq!(
        statuses(&resumed)[..2],
        [
            "resuming: starting the environment",
            "resumed from the checkpoint after turn 1"
        ]
    );
    assert!(
        said(&resumed).contains(&format!(
            "you said: remember bulk | bulk: {} bulk-end",
            65 * 1024 * 1024
        )),
        "{resumed:?}"
    );
    // The restored session went in parts, each within one put's 64 MiB, at the run's folder.
    let parts: Vec<Value> = (world.sent("put").into_iter())
        .filter(|put| put["path"] == "/tmp/eevee-run-session/session-parts")
        .collect();
    assert_eq!(parts.len(), 2, "{} puts", parts.len());
    assert_eq!(world.sent("create").len(), 2);
    session.stop().unwrap();
    assert!(world.environments().is_empty());
    world.assert_no_secret();
}

/// A provider whose longest lifetime is just what a carried session with a setup timeout of
/// [`LIFETIME_SETUP`] needs: its setup, a turn's timeout (30 s), and the 5 minutes eevee adds.
/// The session pauses once less than a turn's timeout and its lifetime margin is left, and
/// these tests' margin is 5 minutes and 55 s (`support::test_timing`), so it pauses 5 s in.
fn lifetime_provider(world: &World) -> std::sync::Arc<eevee_sandbox::client::Provider> {
    let margin = support::test_timing().lifetime_margin.as_secs();
    let lifetime = LIFETIME_SETUP.as_secs() + 30 + 300;
    assert_eq!(lifetime - 30 - margin, 5);
    world.provider_with(json!([]), json!({"max_lifetime_seconds": lifetime}))
}

/// The setup timeout of [`lifetime_provider`]'s sessions: long enough for a loaded machine.
const LIFETIME_SETUP: Duration = Duration::from_secs(60);

#[test]
fn a_session_pauses_before_its_lifetime_ends() {
    let world = world("session-live-lifetime");
    // It pauses about 5 s in, idle or not.
    let provider = lifetime_provider(&world);
    let mut spec = carried_spec(&world, &provider, Duration::from_secs(3600));
    placement(&mut spec).setup_timeout = LIFETIME_SETUP;
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "remember lime");
    until("the pause", || world.environments().is_empty());
    let resumed = run_turn(&session, "recall");
    assert!(said(&resumed).contains("remember lime"), "{resumed:?}");
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn a_session_that_paused_before_its_first_turn_says_it_resumed_from_that_checkpoint() {
    let world = world("session-live-lifetime-first");
    let provider = lifetime_provider(&world);
    let mut spec = carried_spec(&world, &provider, Duration::from_secs(3600));
    placement(&mut spec).setup_timeout = LIFETIME_SETUP;
    let session = Session::start(&spec).unwrap();
    until("the pause", || world.environments().is_empty());
    let resumed = run_turn(&session, "hello");
    assert!(
        statuses(&resumed).contains(&"resumed from the checkpoint before its first turn".into()),
        "{resumed:?}"
    );
    session.stop().unwrap();
}

#[test]
fn a_killed_environment_mid_turn_fails_the_turn_and_resumes_from_the_checkpoint() {
    let world = world("session-live-killed");
    let provider = world.provider();
    let spec = carried_spec(&world, &provider, Duration::from_secs(3600));
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "remember fig");
    let archive = world.path().join("session.tar.gz");
    until("the checkpoint", || archive.exists());
    let turn = session.turn("slow").unwrap();
    // The environment goes mid-turn, as one the provider lost.
    for id in world.environments() {
        provider
            .delete(&eevee_sandbox::types::EnvironmentId(id))
            .unwrap();
    }
    let ended = events(&turn);
    let error = turn.wait().unwrap_err();
    assert!(matches!(error.kind, Kind::Sandbox(_)), "{error}");
    assert!(
        matches!(
            ended.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Failed,
                ..
            })
        ),
        "{ended:?}"
    );
    let resumed = run_turn(&session, "recall");
    assert_eq!(
        statuses(&resumed)[..2],
        [
            "resuming: starting the environment",
            "resumed from the checkpoint after turn 1"
        ]
    );
    assert!(
        said(&resumed).contains("you said: remember fig"),
        "{resumed:?}"
    );
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn stop_while_paused_leaves_nothing() {
    let world = world("session-live-stop-paused");
    let provider = world.provider();
    let session = Session::start(&carried_spec(&world, &provider, Duration::from_secs(1))).unwrap();
    run_turn(&session, "remember plum");
    until("the pause", || world.environments().is_empty());
    let creates = world.sent("create").len();
    session.stop().unwrap();
    assert_eq!(world.sent("create").len(), creates);
    assert!(world.environments().is_empty());
}

#[test]
fn approve_or_interrupt_while_paused_is_refused() {
    let world = world("session-live-answer-paused");
    let provider = world.provider();
    let session = Session::start(&carried_spec(&world, &provider, Duration::from_secs(1))).unwrap();
    let turn = session.turn("remember pear").unwrap();
    events(&turn);
    until("the pause", || world.environments().is_empty());
    let sent = world.requests().len();
    let error = turn
        .respond("101", Answer::Option("allow".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("the session is paused"), "{error}");
    // The turn has ended: its interrupt does nothing, and nothing goes to the provider.
    turn.interrupt().unwrap();
    assert_eq!(world.requests().len(), sent);
    session.stop().unwrap();
}

#[test]
fn two_sends_racing_a_pause_resume_once() {
    let world = world("session-live-race");
    let provider = world.provider();
    let session = Session::start(&carried_spec(&world, &provider, Duration::from_secs(1))).unwrap();
    run_turn(&session, "remember cherry");
    until("the pause", || world.environments().is_empty());
    let results: Vec<Result<Vec<Event>, Kind>> = std::thread::scope(|scope| {
        let sends: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| match session.turn("recall") {
                    Ok(turn) => Ok(events(&turn)),
                    Err(error) => Err(error.kind),
                })
            })
            .collect();
        sends.into_iter().map(|send| send.join().unwrap()).collect()
    });
    let started: Vec<&Vec<Event>> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(started.len(), 1, "{results:?}");
    assert!(said(started[0]).contains("remember cherry"));
    assert!(results.contains(&Err(Kind::Refused)), "{results:?}");
    // One resume: the first environment and one more.
    assert_eq!(world.sent("create").len(), 2);
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn resume_after_a_product_restart_uses_the_archive() {
    let world = world("session-live-restart");
    let provider = world.provider();
    let spec = carried_spec(&world, &provider, Duration::from_secs(3600));
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    run_turn(&session, "remember kiwi");
    // Stopping saves the session last.
    session.stop().unwrap();
    let archive = world.path().join("session.tar.gz");
    assert!(archive.exists());

    // A product started again resumes it from its archive.
    let mut again = spec.clone();
    placement(&mut again).session = Some(SessionCarry {
        restore: Some(archive.clone()),
        save: archive,
        outputs: None,
    });
    let session = Session::resume(&again, &id).unwrap();
    let recalled = run_turn(&session, "recall");
    assert!(
        said(&recalled).contains("you said: remember kiwi"),
        "{recalled:?}"
    );
    assert_eq!(
        logged(&world, "load")[0]["params"]["sessionId"],
        id.as_str()
    );
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn a_carried_claude_session_pauses_once_it_has_something_to_resume() {
    carried_claude_session_pauses(None);
}

#[test]
fn a_carried_claude_session_under_a_chosen_id_pauses_once_it_has_something_to_resume() {
    // The id the product chose (`session_id`), which resuming drops.
    carried_claude_session_pauses(Some("0b1d6c56-4f2a-4c3e-9a51-2f7e8d9c0a1b"));
}

fn carried_claude_session_pauses(chosen: Option<&str>) {
    let world = cli_world(&format!("session-live-claude-pause-{}", chosen.is_some()));
    let provider = world.provider();
    let mut spec = carried_spec(&world, &provider, Duration::from_secs(1));
    spec.agent = claude();
    if let Agent::Claude { options, .. } = &mut spec.agent {
        options.session_id = chosen.map(str::to_string);
    }
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    if let Some(chosen) = chosen {
        assert_eq!(id, chosen);
    }
    // No message has reached Claude, so nothing could resume it: it stays.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(world.environments().len(), 1);
    run_turn(&session, "Hello?");
    until("the pause", || world.environments().is_empty());
    let resumed = run_turn(&session, "Again?");
    assert_eq!(
        statuses(&resumed)[..2],
        [
            "resuming: starting the environment",
            "resumed from the checkpoint after turn 1"
        ]
    );
    session.stop().unwrap();
    let argvs = agent_argvs(&world);
    assert_eq!(argvs.len(), 2, "{argvs:?}");
    assert!(
        argvs[0].contains(&format!("--session-id={id}")),
        "{argvs:?}"
    );
    assert!(argvs[1].contains(&format!("--resume={id}")), "{argvs:?}");
    assert_eq!(world.sent("create").len(), 2);
    assert!(world.environments().is_empty());
}

#[test]
fn an_idle_session_whose_save_fails_stays_unpaused() {
    let world = world("session-live-save-fails");
    // The checkpoint after the turn and the save before the pause fail, with an error a save
    // doesn't try again (a lost answer, `no_response`, it would); later ones work.
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "perl", "kind": "provider", "times": 2}]),
        json!({}),
    );
    let session = Session::start(&carried_spec(&world, &provider, Duration::from_secs(1))).unwrap();
    run_turn(&session, "remember quince");
    until("the failed save", || {
        file_statuses(&session)
            .iter()
            .any(|s| s.contains("so it stays unpaused"))
    });
    assert_eq!(world.environments().len(), 1);
    // Idle again, it saves and pauses, and nothing is lost.
    until("the pause", || world.environments().is_empty());
    let resumed = run_turn(&session, "recall");
    assert!(said(&resumed).contains("remember quince"), "{resumed:?}");
    session.stop().unwrap();
}

#[test]
fn a_session_lost_before_it_saved_elsewhere_resumes_from_the_archive_it_started_from() {
    let world = world("session-live-restore-elsewhere");
    let provider = world.provider();
    let spec = carried_spec(&world, &provider, Duration::from_secs(3600));
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    run_turn(&session, "remember kiwi");
    session.stop().unwrap();

    // Started again from one archive, saving to another, and lost before anything was saved
    // there.
    let mut again = spec.clone();
    let elsewhere = world.path().join("session-b.tar.gz");
    placement(&mut again).session = Some(SessionCarry {
        restore: Some(world.path().join("session.tar.gz")),
        save: elsewhere.clone(),
        outputs: None,
    });
    let session = Session::resume(&again, &id).unwrap();
    for env in world.environments() {
        provider
            .delete(&eevee_sandbox::types::EnvironmentId(env))
            .unwrap();
    }
    assert!(!elsewhere.exists());
    let resumed = run_turn(&session, "recall");
    assert!(
        statuses(&resumed).contains(&"resumed from the archive the session started from".into()),
        "{resumed:?}"
    );
    assert!(
        said(&resumed).contains("you said: remember kiwi"),
        "{resumed:?}"
    );
    session.stop().unwrap();
    assert!(elsewhere.exists());
}

#[test]
fn after_the_agent_exits_the_next_send_resumes_from_the_checkpoint() {
    let world = world("session-live-agent-exit");
    let provider = world.provider();
    let session =
        Session::start(&carried_spec(&world, &provider, Duration::from_secs(3600))).unwrap();
    run_turn(&session, "remember fig");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    // The environment is still there, but the agent isn't: the next send resumes, and the
    // dead agent's environment goes.
    let resumed = run_turn(&session, "recall");
    assert_eq!(statuses(&resumed)[0], "resuming: starting the environment");
    assert!(
        said(&resumed).contains("you said: remember fig"),
        "{resumed:?}"
    );
    assert_eq!(world.environments().len(), 1);
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn after_the_agent_exits_with_nothing_saved_the_next_send_saves_first() {
    // The checkpoint after the first turn fails, as its after command does once: the send after
    // the agent exits saves the session, then resumes from it.
    let world = world("session-live-agent-exit-unsaved");
    let provider = world.provider();
    let once = "[ -e \"$FAKE_PROVIDER_ROOT/failed-once\" ] || { touch \"$FAKE_PROVIDER_ROOT/failed-once\"; exit 3; }";
    let session = Session::start(&saving_spec(
        &world,
        &provider,
        Duration::from_secs(3600),
        &[once],
    ))
    .unwrap();
    run_turn(&session, "remember kiwi");
    until("the failed checkpoint", || {
        file_statuses(&session)
            .iter()
            .any(|s| s.contains("couldn't save the session after turn 1"))
    });
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    let resumed = run_turn(&session, "recall");
    assert!(
        said(&resumed).contains("you said: remember kiwi"),
        "{resumed:?}"
    );
    // The new environment's after command fails once too.
    let _ = session.stop();
}

#[test]
fn after_the_agent_exits_with_nothing_saved_ever_the_send_keeps_the_environment() {
    // Every save fails: the environment, the only copy, stays, and the send fails as the
    // agent's exit says.
    let never = self::world("session-live-agent-exit-never-saved");
    let provider = never.provider();
    let session = Session::start(&saving_spec(
        &never,
        &provider,
        Duration::from_secs(3600),
        &["exit 3"],
    ))
    .unwrap();
    run_turn(&session, "remember kiwi");
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    let error = session.turn("recall").map(|_| ()).unwrap_err();
    assert!(error.message.contains("devin exited"), "{error}");
    assert_eq!(never.environments().len(), 1);
    let _ = session.stop();
}

#[test]
fn after_the_agent_exits_an_environment_holding_unsaved_turns_stays_and_the_send_says_so() {
    let world = world("session-live-agent-exit-newer");
    let provider = world.provider();
    // Each save runs this; only the first, the checkpoint after turn 1, succeeds.
    let count = world.path().join("saves");
    let after = format!(
        "echo x >>'{0}'; [ \"$(wc -l <'{0}')\" -le 1 ]",
        count.display()
    );
    let saves = || std::fs::read_to_string(&count).map_or(0, |t| t.lines().count());
    let session = Session::start(&saving_spec(
        &world,
        &provider,
        Duration::from_secs(3600),
        &[after.as_str()],
    ))
    .unwrap();
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    run_turn(&session, "remember mango");
    let failed = |turn: u32| {
        file_statuses(&session)
            .iter()
            .any(|s| s.contains(&format!("couldn't save the session after turn {turn}")))
    };
    until("the failed checkpoint after turn 2", || failed(2));
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    until("the failed checkpoint after turn 3", || failed(3));
    assert_eq!(saves(), 3);
    // The archive holds turn 1 only: resuming would lose turn 2, so the send saves again, and
    // when that fails too, the environment stays; the next send fails at once, saving nothing.
    let error = session.turn("recall").map(|_| ()).unwrap_err();
    assert!(error.message.contains("devin exited"), "{error}");
    assert!(error.message.contains("stop the session"), "{error}");
    assert_eq!(saves(), 4);
    let again = session.turn("recall").map(|_| ()).unwrap_err();
    assert!(again.message.contains("stop the session"), "{again}");
    assert_eq!(saves(), 4);
    assert_eq!(world.environments().len(), 1);
    let _ = session.stop();
}

#[test]
fn a_turn_the_user_interrupted_counts_when_the_agent_exits_between_turns() {
    let world = world("session-live-agent-exit-interrupted");
    let provider = world.provider();
    let (session, _) = counting_saves(&world, &provider, "[ $n -gt 1 ]");
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    // The agent ends the turn as asked, and runs on.
    let turn = session.turn("remember mango slow").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    turn.interrupt().unwrap();
    let _ = events(&turn);
    assert!(matches!(turn.wait(), Ok(EndReason::Interrupted)));
    until("the failed checkpoint after turn 2", || {
        failed_save(&session, 2)
    });
    let pid = logged(&world, "started").last().unwrap()["pid"]
        .as_i64()
        .unwrap() as i32;
    // SAFETY: kill(2) takes plain integers and touches no memory of ours.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::thread::sleep(Duration::from_secs(1));
    let error = session.turn("recall").map(|_| ()).unwrap_err();
    assert!(error.message.contains("stop the session"), "{error}");
    assert_eq!(world.environments().len(), 1);
    let _ = session.stop();
}

#[test]
fn a_turn_that_timed_out_counts_when_the_agent_exits() {
    // A turn that timed out, its agent running on, and whose checkpoint failed: when the agent
    // exits in the next turn, the environment, which alone holds it, stays.
    let world = world("session-live-agent-exit-timed-out");
    let provider = world.provider();
    let count = world.path().join("saves");
    let after = format!(
        "echo x >>'{0}'; [ \"$(wc -l <'{0}')\" -le 1 ]",
        count.display()
    );
    let mut spec = saving_spec(
        &world,
        &provider,
        Duration::from_secs(3600),
        &[after.as_str()],
    );
    // Long enough for each save's after command, which shares it, on a loaded machine.
    spec.timeout = Duration::from_secs(5);
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    let turn = session.turn("remember mango slow").unwrap();
    let _ = events(&turn);
    assert_eq!(turn.wait().unwrap_err().kind, Kind::Timeout);
    until("the failed checkpoint after turn 2", || {
        failed_save(&session, 2)
    });
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    let error = session.turn("recall").map(|_| ()).unwrap_err();
    assert!(error.message.contains("stop the session"), "{error}");
    assert_eq!(world.environments().len(), 1);
    let _ = session.stop();
}

#[test]
fn a_turn_eevee_stopped_its_agent_in_doesnt_count_when_the_agent_exits() {
    // eevee stops the agent `session_cancel_grace` (30 s) after an interrupt it ignores: the
    // send resumes from the turn before.
    let stopped = self::world("session-live-agent-exit-interrupt");
    let provider = stopped.provider();
    let (session, _) = counting_saves(&stopped, &provider, "[ $n -gt 1 ]");
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        stopped.path().join("session.tar.gz").exists()
    });
    let turn = session.turn("slow deaf").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    turn.interrupt().unwrap();
    // Past the interrupt's grace.
    let events = turn.events();
    while !matches!(
        events
            .recv_timeout(Duration::from_secs(60))
            .expect("the turn's end"),
        Event::TurnEnded { .. }
    ) {}
    let _ = turn.wait();
    let resumed = run_turn(&session, "recall");
    assert!(
        said(&resumed).contains("you said: remember kiwi"),
        "{resumed:?}"
    );
    let _ = session.stop();
}

/// A carried session whose saves after the first fail while `fails` says so of the save's
/// number, counted from 1, and how many saves ran.
fn counting_saves(
    world: &World,
    provider: &std::sync::Arc<eevee_sandbox::client::Provider>,
    fails: &str,
) -> (Session, impl Fn() -> usize) {
    let count = world.path().join("saves");
    let after = format!(
        "echo x >>'{0}'; n=$(wc -l <'{0}'); ! {{ {fails}; }}",
        count.display()
    );
    let session = Session::start(&saving_spec(
        world,
        provider,
        Duration::from_secs(3600),
        &[after.as_str()],
    ))
    .unwrap();
    let saves = move || std::fs::read_to_string(&count).map_or(0, |t| t.lines().count());
    (session, saves)
}

fn failed_save(session: &Session, turn: u32) -> bool {
    file_statuses(session)
        .iter()
        .any(|s| s.contains(&format!("couldn't save the session after turn {turn}")))
}

#[test]
fn after_the_agent_exits_a_send_retries_a_save_that_failed_once() {
    let world = world("session-live-agent-exit-retry");
    let provider = world.provider();
    // The checkpoints after turns 2 and 3 fail; every other save works.
    let (session, saves) = counting_saves(&world, &provider, "[ $n -eq 2 ] || [ $n -eq 3 ]");
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    run_turn(&session, "remember mango");
    until("the failed checkpoint after turn 2", || {
        failed_save(&session, 2)
    });
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    until("the failed checkpoint after turn 3", || {
        failed_save(&session, 3)
    });
    let resumed = run_turn(&session, "recall");
    assert!(
        said(&resumed).contains("remember kiwi | remember mango"),
        "{resumed:?}"
    );
    assert_eq!(saves(), 4);
    let _ = session.stop();
}

#[test]
fn after_the_agent_exits_in_a_resumed_environment_the_send_resumes_without_saving() {
    let world = world("session-live-agent-exit-after-loss");
    let provider = world.provider();
    // Only the checkpoint after turn 1 works.
    let (session, saves) = counting_saves(&world, &provider, "[ $n -gt 1 ]");
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    // Turn 2 loses its environment; turn 3 resumes from turn 1, and its agent exits.
    let turn = session.turn("slow").unwrap();
    for id in world.environments() {
        provider
            .delete(&eevee_sandbox::types::EnvironmentId(id))
            .unwrap();
    }
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    let turn = session.turn("crash").unwrap();
    let _ = events(&turn);
    assert!(turn.wait().is_err());
    until("the failed checkpoint after turn 3", || {
        failed_save(&session, 3)
    });
    // The environment holds nothing past turn 1 but the turn its agent exited in.
    let resumed = run_turn(&session, "recall");
    assert!(
        said(&resumed).contains("you said: remember kiwi"),
        "{resumed:?}"
    );
    assert_eq!(saves(), 2);
    let _ = session.stop();
}

/// Kills the world's latest agent, and gives its end a second to be seen.
fn kill_agent(world: &World) {
    let pid = logged(world, "started").last().unwrap()["pid"]
        .as_i64()
        .unwrap() as i32;
    // SAFETY: kill(2) takes plain integers and touches no memory of ours.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::thread::sleep(Duration::from_secs(1));
}

#[test]
fn an_agent_that_exits_before_the_first_turn_is_resumed() {
    // The send saves the session and resumes from it.
    let world = world("session-live-agent-exit-first");
    let provider = world.provider();
    let session = Session::start(&saving_spec(
        &world,
        &provider,
        Duration::from_secs(3600),
        &["true"],
    ))
    .unwrap();
    until("the agent to start", || {
        !logged(&world, "started").is_empty()
    });
    kill_agent(&world);
    let first = run_turn(&session, "remember kiwi");
    assert_eq!(statuses(&first)[0], "resuming: starting the environment");
    let _ = session.stop();
}

#[test]
fn an_agent_that_exits_between_turns_with_an_unsaved_turn_is_kept() {
    // After a turn whose checkpoint failed and whose save fails again: the environment, which
    // alone holds that turn, stays.
    let between = self::world("session-live-agent-exit-idle");
    let provider = between.provider();
    let (session, _) = counting_saves(&between, &provider, "[ $n -gt 1 ]");
    run_turn(&session, "remember kiwi");
    until("the checkpoint", || {
        between.path().join("session.tar.gz").exists()
    });
    run_turn(&session, "remember mango");
    until("the failed checkpoint after turn 2", || {
        failed_save(&session, 2)
    });
    kill_agent(&between);
    let error = session.turn("recall").map(|_| ()).unwrap_err();
    assert!(error.message.contains("stop the session"), "{error}");
    assert_eq!(between.environments().len(), 1);
    let _ = session.stop();
}

#[test]
fn an_environment_lost_between_turns_resumes_at_the_next_turn() {
    let world = world("session-live-lost-between");
    let provider = world.provider();
    let session =
        Session::start(&carried_spec(&world, &provider, Duration::from_secs(3600))).unwrap();
    run_turn(&session, "remember fig");
    until("the checkpoint", || {
        world.path().join("session.tar.gz").exists()
    });
    for id in world.environments() {
        provider
            .delete(&eevee_sandbox::types::EnvironmentId(id))
            .unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    let resumed = run_turn(&session, "recall");
    assert_eq!(statuses(&resumed)[0], "resuming: starting the environment");
    assert!(
        said(&resumed).contains("you said: remember fig"),
        "{resumed:?}"
    );
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

#[test]
fn stop_says_when_its_last_save_failed() {
    let world = world("session-live-stop-unsaved");
    // An error a save doesn't try again.
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "perl", "kind": "provider", "times": 2}]),
        json!({}),
    );
    let session =
        Session::start(&carried_spec(&world, &provider, Duration::from_secs(3600))).unwrap();
    run_turn(&session, "remember date");
    let events = session.transcript().events.clone();
    let error = session.stop().unwrap_err();
    assert!(
        error
            .message
            .contains("couldn't save the session as it stopped"),
        "{error}"
    );
    let written = std::fs::read_to_string(events).unwrap();
    assert!(written.contains("couldn't save the session as it stopped"));
    assert!(world.environments().is_empty());
}

#[test]
fn a_carried_session_whose_archive_has_no_folder_is_refused() {
    let world = world("session-live-no-folder");
    let provider = world.provider();
    let mut spec = carried_spec(&world, &provider, Duration::from_secs(3600));
    placement(&mut spec).session.as_mut().unwrap().save =
        world.path().join("missing/session.tar.gz");
    let error = Session::start(&spec).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_session_on_a_provider_whose_lifetimes_dont_end_opens() {
    let world = world("session-live-unbounded");
    let provider = world.provider_with(json!([]), json!({"max_lifetime_seconds": u64::MAX}));
    let session =
        Session::start(&carried_spec(&world, &provider, Duration::from_secs(3600))).unwrap();
    run_turn(&session, "remember lemon");
    session.stop().unwrap();
    assert!(world.environments().is_empty());
}

/// [`carried_spec`] with after commands `after`, whose outputs `/out/edits.txt` and
/// `/out/gone.txt` come back into the world's `saved` folder.
fn saving_spec(
    world: &World,
    provider: &std::sync::Arc<eevee_sandbox::client::Provider>,
    idle: Duration,
    after: &[&str],
) -> RunSpec {
    let mut spec = carried_spec(world, provider, idle);
    spec.after = after.iter().map(|command| command.to_string()).collect();
    let saved = world.path().join("saved");
    std::fs::create_dir_all(&saved).unwrap();
    let placement = placement(&mut spec);
    placement.outputs = vec!["/out/edits.txt".into(), "/out/gone.txt".into()];
    placement.session.as_mut().unwrap().outputs = Some(saved);
    spec
}

#[test]
fn a_carried_sessions_after_commands_run_as_its_agent_at_each_save_and_bring_back_its_outputs() {
    let world = world("session-live-after");
    let provider = world.provider();
    let saved = world.path().join("saved");
    let spec = saving_spec(
        &world,
        &provider,
        Duration::from_secs(60),
        &["mkdir -p \"$FAKE_PROVIDER_ROOT/out\" && \
           echo \"save as $(id -u) in $(basename \"$(pwd -P)\")\" \
           >>\"$FAKE_PROVIDER_ROOT/out/edits.txt\""],
    );
    // An output the environment lacks goes from the folder.
    std::fs::write(saved.join("gone.txt"), "left from before").unwrap();
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "remember plum");
    // The checkpoint after the turn ran them, as the agent's user, in the folder it started in.
    until("the checkpoint's outputs", || {
        saved.join("edits.txt").is_file()
    });
    let edits = std::fs::read_to_string(saved.join("edits.txt")).unwrap();
    assert_eq!(edits, "save as 10001 in work\n");
    assert!(!saved.join("gone.txt").exists());
    let switched = log_lines(&world, "setpriv.log");
    assert!(
        switched.iter().any(|line| line.starts_with(
            "--reuid=10001 --regid=10001 --clear-groups --no-new-privs -- sh -c exec 3>&1 >>"
        )),
        "{switched:?}"
    );
    // The stop saves once more, after them again.
    session.stop().unwrap();
    let edits = std::fs::read_to_string(saved.join("edits.txt")).unwrap();
    assert_eq!(edits.lines().count(), 2, "{edits}");
    assert!(world.environments().is_empty());
    world.assert_no_secret();
}

#[test]
fn a_session_pauses_with_its_outputs_saved() {
    let world = world("session-live-after-pause");
    let provider = world.provider();
    let saved = world.path().join("saved");
    let mut spec = saving_spec(
        &world,
        &provider,
        Duration::from_secs(1),
        &[
            "mkdir -p \"$FAKE_PROVIDER_ROOT/out\" && echo kept >>\"$FAKE_PROVIDER_ROOT/out/edits.txt\" && \
           echo beside >\"$FAKE_PROVIDER_ROOT/out/edits.txt.new\"",
        ],
    );
    // An output whose name another's partial file could take.
    placement(&mut spec).outputs = vec!["/out/edits.txt.new".into(), "/out/edits.txt".into()];
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "remember fig");
    until("the pause", || world.environments().is_empty());
    // The checkpoint after the turn and the pause ran them, but no second checkpoint before the
    // pause.
    assert_eq!(
        std::fs::read_to_string(saved.join("edits.txt")).unwrap(),
        "kept\nkept\n"
    );
    assert_eq!(
        std::fs::read_to_string(saved.join("edits.txt.new")).unwrap(),
        "beside\n"
    );
    let mut names: Vec<String> = std::fs::read_dir(&saved)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["edits.txt", "edits.txt.new"]);
    let resumed = run_turn(&session, "recall");
    assert!(said(&resumed).contains("remember fig"), "{resumed:?}");
    session.stop().unwrap();
}

#[test]
fn a_failing_after_command_fails_the_save_and_writes_nothing() {
    let world = world("session-live-after-fails");
    let provider = world.provider();
    let saved = world.path().join("saved");
    let spec = saving_spec(
        &world,
        &provider,
        Duration::from_secs(1),
        &["echo broke; exit 3"],
    );
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "remember lime");
    until("the failed save", || {
        file_statuses(&session).iter().any(|s| {
            s.contains("so it stays unpaused") && s.contains("after command 1 of 1 exited 3")
        })
    });
    // Nothing was saved, and the session stays rather than lose its only copy.
    assert!(!world.path().join("session.tar.gz").exists());
    assert_eq!(std::fs::read_dir(&saved).unwrap().count(), 0);
    assert_eq!(world.environments().len(), 1);
    let _ = session.stop();
    assert!(world.environments().is_empty());
}

#[test]
fn after_commands_and_outputs_a_session_cant_bring_back_are_refused() {
    let world = world("session-live-after-refused");
    let provider = world.provider();
    // Without session carry, nothing saves.
    let mut uncarried = provider_spec(&world, &provider);
    uncarried.after = vec!["true".into()];
    // Nor outputs alone, outside the product's own environment.
    let mut uncarried_outputs = provider_spec(&world, &provider);
    placement(&mut uncarried_outputs).outputs = vec!["/out/edits.txt".into()];
    // Outputs with no folder to come back into, one that isn't there, and two of one name.
    let mut no_folder = saving_spec(&world, &provider, Duration::from_secs(60), &[]);
    placement(&mut no_folder).session.as_mut().unwrap().outputs = None;
    let mut missing = saving_spec(&world, &provider, Duration::from_secs(60), &[]);
    placement(&mut missing).session.as_mut().unwrap().outputs = Some(world.path().join("nowhere"));
    let mut twice = saving_spec(&world, &provider, Duration::from_secs(60), &[]);
    placement(&mut twice).outputs = vec!["/out/a/edits.txt".into(), "/out/b/edits.txt".into()];
    // Names that differ only in case are one file in a folder that ignores case, as macOS's do.
    let mut cased = saving_spec(&world, &provider, Duration::from_secs(60), &[]);
    placement(&mut cased).outputs = vec!["/out/a/Notes.md".into(), "/out/b/notes.md".into()];
    for (spec, says) in [
        (uncarried, "need session carry"),
        (uncarried_outputs, "need session carry"),
        (no_folder, "names no folder"),
        (missing, "it isn't a folder"),
        (twice, "two of the session's outputs are named edits.txt"),
        (
            cased,
            "two of the session's outputs are named Notes.md and notes.md",
        ),
    ] {
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(says), "{error}");
    }
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_codex_turn_naming_no_effort_after_one_that_did_is_refused_across_a_pause() {
    // Codex may keep a turn's effort in its thread past a pause, so a carried session keeps
    // refusing a turn that names none, before it resumes for it.
    let world = cli_world("session-live-codex-effort");
    let provider = world.provider();
    let mut spec = carried_spec(&world, &provider, Duration::from_secs(1));
    spec.agent = codex();
    let session = Session::start(&spec).unwrap();
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    let ended = events(&session.turn_with("Hello?", &high).unwrap());
    assert!(
        matches!(
            ended.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Completed,
                ..
            })
        ),
        "{ended:?}"
    );
    until("the pause", || world.environments().is_empty());
    let error = session.turn("Again?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("effort"), "{error}");
    assert!(world.environments().is_empty());
    assert_eq!(world.sent("create").len(), 1);
    session.stop().unwrap();
}

/// `spec` run on this machine instead: the same stand-ins, at `full` with the user's say-so.
fn local_of(world: &World, spec: &RunSpec) -> RunSpec {
    let mut local = spec.clone();
    local.placement = Placement::Local;
    local.login = Login::Stored;
    local.profile.settings = Settings::User;
    local.allow_full_locally = true;
    local.additions.env.insert(
        "PATH".into(),
        format!("{}:/usr/bin:/bin", world.bin().display()),
    );
    local
}

/// Codex running `model`, whose efforts the stand-in's model/list says.
fn codex_of(model: &str) -> Agent {
    match codex() {
        Agent::Codex { options, .. } => Agent::Codex {
            model: Some(model.into()),
            options,
        },
        _ => unreachable!("codex() is Codex"),
    }
}

#[test]
fn a_codex_session_on_a_provider_lists_its_models_and_checks_efforts_as_on_this_machine() {
    let world = cli_world("session-live-codex-models");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    // It lists low, medium, high, and xhigh.
    spec.agent = codex_of("invented-model");
    let remote = Session::start(&spec).unwrap();
    let there = remote.codex_models().unwrap();
    let local = Session::start(&local_of(&world, &spec)).unwrap();
    assert_eq!(there, local.codex_models().unwrap());
    local.stop().unwrap();
    let listed = there
        .iter()
        .find(|model| model.id == "invented-model")
        .unwrap();
    assert_eq!(listed.supported_efforts, ["low", "medium", "high", "xhigh"]);
    assert_eq!(listed.default_effort.as_deref(), Some("medium"));

    // An effort the thread's model doesn't list is refused before the turn, there as here.
    let max = TurnOptions {
        effort: Some(Effort::Max),
        ..TurnOptions::default()
    };
    let error = remote.turn_with("Hello?", &max).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error
            .message
            .contains("the model invented-model takes the efforts"),
        "{error}"
    );
    let starts = || {
        (logged(&world, "read").iter())
            .filter(|entry| entry["message"]["method"] == "turn/start")
            .count()
    };
    assert_eq!(starts(), 0);
    // A listed one goes.
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    let ended = events(&remote.turn_with("Hello?", &high).unwrap());
    assert!(
        matches!(
            ended.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Completed,
                ..
            })
        ),
        "{ended:?}"
    );
    let sent = (logged(&world, "read").into_iter())
        .rfind(|entry| entry["message"]["method"] == "turn/start")
        .unwrap();
    assert_eq!(sent["message"]["params"]["effort"], "high");
    remote.stop().unwrap();
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_codex_model_list_a_provider_session_cant_have_is_reported_and_no_effort_goes() {
    let world = cli_world("session-live-codex-no-models");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    spec.agent = codex();
    spec.additions
        .env
        .insert("STAND_IN_MODELS".into(), "refuse".into());
    let session = Session::start(&spec).unwrap();
    let error = session.codex_models().unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error.message.contains("model/list failed: no models today"),
        "{error}"
    );
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    let error = session.turn_with("Hello?", &high).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error
            .message
            .contains("the effort high can't be checked against model/list"),
        "{error}"
    );
    assert!(
        !(logged(&world, "read").iter()).any(|entry| entry["message"]["method"] == "turn/start")
    );
    // The product decides: a turn naming no effort runs.
    let ended = events(&session.turn("Hello?").unwrap());
    assert!(
        matches!(
            ended.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Completed,
                ..
            })
        ),
        "{ended:?}"
    );
    session.stop().unwrap();
    world.assert_no_secret();
}

#[test]
fn a_paused_codex_session_resumes_for_its_model_list_and_its_next_turn_says_so() {
    let world = cli_world("session-live-codex-models-pause");
    let provider = world.provider();
    let mut spec = carried_spec(&world, &provider, Duration::from_secs(1));
    spec.agent = codex();
    let session = Session::start(&spec).unwrap();
    let before = session.codex_models().unwrap();
    events(&session.turn("Hello?").unwrap());
    until("the pause", || world.environments().is_empty());
    assert_eq!(session.codex_models().unwrap(), before);
    assert_eq!(world.sent("create").len(), 2);
    let resumed = events(&session.turn("Again?").unwrap());
    assert_eq!(
        statuses(&resumed)[..2],
        [
            "resuming: starting the environment",
            "resumed from the checkpoint after turn 1"
        ]
    );
    assert_eq!(world.sent("create").len(), 2);
    session.stop().unwrap();
    assert!(world.environments().is_empty());
    world.assert_no_secret();
}

/// A snapshot holding `repo/file`, and an environment the product made from it with
/// `once::environment_request`'s request, which `spec`'s placement then names; returns both.
fn products_environment(
    world: &World,
    provider: &std::sync::Arc<eevee_sandbox::client::Provider>,
    spec: &mut RunSpec,
) -> (String, String) {
    use eevee_sandbox::types::{
        CreateRequest, EnvironmentDefinition, EnvironmentId, Network, Resources, SnapshotId,
    };
    let setup = provider
        .create(&CreateRequest {
            definition: EnvironmentDefinition {
                image: IMAGE.into(),
                install: Some("mkdir -p repo && echo hi >repo/file".into()),
                workdir: eevee::spec::SNAPSHOT_FOLDER.into(),
                resources: Resources {
                    cpu: "1".into(),
                    memory: "1Gi".into(),
                },
                lifetime_seconds: 600,
                network: Network::Off,
                secrets: Vec::new(),
                services: None,
            },
            labels: BTreeMap::new(),
            idempotency_key: format!("setup-{}", world.path().display()),
            from_snapshot: None,
        })
        .unwrap();
    let SnapshotId(snapshot) = provider.snapshot(&setup).unwrap();
    provider.delete(&setup).unwrap();
    placement(spec).from_snapshot = Some(snapshot.clone());
    let request = eevee::once::environment_request(spec, Duration::from_secs(900)).unwrap();
    let EnvironmentId(id) = provider.create(&request).unwrap();
    placement(spec).environment = Some(id.clone());
    (snapshot, id)
}

/// Deletes the product's environment and snapshot, as the product does once its steps end.
fn delete_products_environment(
    provider: &eevee_sandbox::client::Provider,
    (snapshot, id): (String, String),
) {
    use eevee_sandbox::types::{EnvironmentId, SnapshotId};
    provider.delete(&EnvironmentId(id)).unwrap();
    provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
}

/// The fake's root of environment `id`.
fn env_root(world: &World, id: &str) -> std::path::PathBuf {
    world.path().join("state/envs").join(id).join("root")
}

/// The run folders left in environment `id`.
fn run_folders(world: &World, id: &str) -> Vec<String> {
    std::fs::read_dir(env_root(world, id).join("tmp"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("eevee-run-"))
        .collect()
}

/// How many times every process of the agent's user was stopped there.
fn agent_sweeps(world: &World) -> usize {
    (world.sent("exec").iter())
        .filter(|exec| exec["argv"][0] == "perl" && exec["argv"][4] == "10001")
        .count()
}

#[test]
fn a_session_in_the_products_environment_streams_and_brings_its_outputs_back_at_its_finish() {
    for (agent, secret) in [(devin(), DEVIN_TOKEN), (claude(), CLAUDE_SECRET)] {
        let name = match agent {
            Agent::Devin { .. } => "session-live-product-devin",
            _ => "session-live-product-claude",
        };
        let world = cli_world(name);
        let provider = world.provider();
        let mut spec = provider_spec(&world, &provider);
        spec.profile.keep_session = matches!(agent, Agent::Claude { .. });
        spec.agent = agent;
        let made = products_environment(&world, &provider, &mut spec);
        let id = made.1.clone();
        placement(&mut spec).outputs = vec!["/out/review.txt".into(), "/out/missing.txt".into()];
        // The after command, as the agent's user, copies what the agent left, the login among it.
        spec.after = vec![
            "mkdir -p \"$FAKE_PROVIDER_ROOT/out\" && \
             { echo \"after as $(id -u)\"; cat \"$FAKE_PROVIDER_ROOT/left\"; } \
             >\"$FAKE_PROVIDER_ROOT/out/review.txt\""
                .into(),
        ];
        let (created, deleted) = (world.sent("create").len(), world.sent("delete").len());
        let session = Session::start(&spec).unwrap();
        // The turn's messages stream back as the agent says them, before any finish.
        let events = run_turn(&session, "Look around.");
        assert!(
            events.iter().any(|e| matches!(e, Event::Message { .. })),
            "{events:?}"
        );
        assert_eq!(world.environments(), vec![id.clone()]);
        assert_eq!(run_folders(&world, &id).len(), 1);
        std::fs::write(
            env_root(&world, &id).join("left"),
            format!("token {secret}\n"),
        )
        .unwrap();

        let finished = session.finish().unwrap();
        let review = finished
            .outputs
            .get(std::path::Path::new("/out/review.txt"))
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap());
        assert_eq!(
            review.as_deref(),
            Some("after as 10001\ntoken [redacted]\n"),
            "{finished:?}"
        );
        assert_eq!(finished.outputs.len(), 1, "{finished:?}");
        assert!(finished.bridges_failed.is_empty());
        // Nothing was created or deleted: the environment stays the product's, without the
        // session's folder and the output it made, and with what the agent's user left stopped.
        assert_eq!(world.sent("create").len(), created);
        assert_eq!(world.sent("delete").len(), deleted);
        assert_eq!(world.environments(), vec![id.clone()]);
        assert!(run_folders(&world, &id).is_empty());
        assert!(!env_root(&world, &id).join("out/review.txt").exists());
        assert!(env_root(&world, &id).join("workspace/repo/file").is_file());
        assert!(agent_sweeps(&world) >= 1);
        // Its outputs came back once.
        let error = session.finish().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        world.assert_no_secret();
        delete_products_environment(&provider, made);
    }
}

#[test]
fn a_session_stopped_in_the_products_environment_leaves_it_and_reads_nothing_back() {
    let world = world("session-live-product-stop");
    let provider = world.provider();
    let mut spec = provider_spec(&world, &provider);
    let made = products_environment(&world, &provider, &mut spec);
    let id = made.1.clone();
    placement(&mut spec).outputs = vec!["/out/review.txt".into()];
    spec.after = vec!["echo ran >>\"$FAKE_PROVIDER_ROOT/after-ran\"".into()];
    // An output an earlier step left outside the snapshot's folder refuses the session, rather
    // than come back as its own.
    let root = env_root(&world, &id);
    std::fs::create_dir_all(root.join("out")).unwrap();
    std::fs::write(root.join("out/review.txt"), "stale").unwrap();
    let error = Session::start(&spec).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("/out/review.txt"), "{error}");
    std::fs::remove_file(root.join("out/review.txt")).unwrap();

    let deleted = world.sent("delete").len();
    let session = Session::start(&spec).unwrap();
    run_turn(&session, "Look around.");
    session.stop().unwrap();
    assert_eq!(world.environments(), vec![id.clone()]);
    assert_eq!(world.sent("delete").len(), deleted);
    assert!(run_folders(&world, &id).is_empty());
    assert!(!root.join("after-ran").exists());
    let error = session.finish().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("stopped"), "{error}");
    world.assert_no_secret();
    delete_products_environment(&provider, made);
}
