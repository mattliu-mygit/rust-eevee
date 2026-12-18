//! Sessions on a provider: a Devin session (`Session::start` with a provider placement) runs its agent in an environment of its own, its messages going in on the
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
use eevee::session::{Answer, Session, Turn};
use eevee::spec::{Agent, CursorOptions, Level, Login, Mount, Placement, RunSpec, Settings};
use eevee_sandbox::error::ErrorKind;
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

/// A turn of `session` on `prompt`, answering an approval with `allow`, and its events.
fn run_turn(session: &Session, prompt: &str) -> Vec<Event> {
    let turn = session.turn(prompt).unwrap();
    let mut all = Vec::new();
    loop {
        let event = turn
            .events()
            .recv_timeout(WAIT)
            .expect("the turn's next event");
        if let Event::ApprovalRequested { request_id, .. } = &event {
            turn.respond(request_id, Answer::Option("allow".into()))
                .unwrap();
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
    let mut local = provider_spec(&world, &provider);
    local.placement = Placement::Local;
    local.login = Login::Stored;
    local.profile.settings = Settings::User;
    local.allow_full_locally = true;
    local.additions.env.insert(
        "PATH".into(),
        format!("{}:/usr/bin:/bin", world.bin().display()),
    );
    let session = Session::start(&local).unwrap();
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
fn only_devins_sessions_run_on_a_provider() {
    let world = world("session-live-refused");
    let provider = world.provider();
    let cursor = Agent::Cursor {
        model: None,
        options: CursorOptions::default(),
    };
    for agent in [claude(), codex(), cursor] {
        let mut spec = provider_spec(&world, &provider);
        spec.agent = agent;
        spec.profile.keep_session = true;
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    assert!(world.sent("create").is_empty());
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
        switched[1].starts_with(&format!("{flags} devin ")) && switched[1].ends_with(" acp"),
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
