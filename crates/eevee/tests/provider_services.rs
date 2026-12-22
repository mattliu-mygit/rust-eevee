//! A run's services on a provider (`RunSpec::services`): shell commands that start what the
//! agent needs for the whole run, after the before commands. Each command returns once its
//! service runs in the background; what it leaves running is kept until the run ends, and the
//! start check runs after them. Their output comes back only through the redaction, when one
//! fails; they count against the setup's timeout and are refused on this machine.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`
//! ([`provider`]), as in `tests/provider_run.rs`. The fake stops a service by its command's
//! process group, so these services leave their processes in it.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::time::Duration;

use eevee::error::{Kind, Stage};
use eevee::spec::{Level, Login, Placement};
use eevee_sandbox::spawn::Spawn;
use provider::*;

/// A Claude stand-in that reads its prompt, runs `then`, and replays a short answer.
fn claude_then(then: &str) -> String {
    format!(
        "cat >/dev/null\n{then}\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    )
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status_locked()
        .unwrap()
        .success()
}

#[test]
fn services_start_after_the_before_commands_and_run_until_the_run_ends() {
    let world = World::new("services");
    let order = world.path().join("order");
    let pid = world.path().join("pid");
    let env = world.path().join("service-env");
    world.stand_in(
        "claude",
        &claude_then(&format!(
            "echo cli >>'{0}'\nkill -0 \"$(cat '{1}')\" && echo service-alive >>'{0}'",
            order.display(),
            pid.display()
        )),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.before = vec![format!("echo before >>'{}'", order.display())];
    spec.services = vec![
        format!(
            "sleep 300 </dev/null >/dev/null 2>&1 & echo $! >'{}'; env >'{}'; \
             echo said-$((6 * 7)); echo service >>'{}'",
            pid.display(),
            env.display(),
            order.display()
        ),
        format!("echo second-service >>'{}'", order.display()),
    ];
    let (result, _) = run(&spec, "Go.");
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");
    let order = std::fs::read_to_string(&order).unwrap();
    assert_eq!(
        order.lines().collect::<Vec<_>>(),
        [
            "before",
            "service",
            "second-service",
            "cli",
            "service-alive"
        ]
    );
    // Each service's command is cancelled before the environment's delete goes out.
    let methods: Vec<String> = (world.requests().iter())
        .filter_map(|request| request["method"].as_str().map(str::to_string))
        .collect();
    let delete = methods.iter().position(|method| method == "delete");
    let cancels: Vec<usize> = (methods.iter().enumerate())
        .filter(|(_, method)| *method == "cancel")
        .map(|(at, _)| at)
        .collect();
    assert!(
        !cancels.is_empty() && cancels.iter().all(|at| Some(*at) < delete),
        "{methods:?}"
    );
    // Stopped with the environment.
    let pid = std::fs::read_to_string(&pid).unwrap();
    assert!(
        !alive(&pid),
        "the service's process {} still runs",
        pid.trim()
    );
    assert!(world.environments().is_empty());
    // Without the login's variable, and what it printed never came back.
    let env = std::fs::read_to_string(&env).unwrap();
    assert!(!env.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{env}");
    assert!(!world.messages().contains("said-42"));
    world.assert_no_secret();
}

#[test]
fn a_service_that_fails_to_start_fails_the_run_quoting_its_output() {
    let world = World::new("service-fails");
    let ran = world.path().join("ran");
    world.stand_in("claude", &format!("echo ran >>'{}'", ran.display()));
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.services = vec!["true".into(), "echo broke-$((1 + 1)) >&2; exit 3".into()];
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert_eq!(error.stage, Some(Stage::Setup), "{error}");
    assert!(error.message.contains("service 2 of 2 exited 3"), "{error}");
    assert!(error.message.contains("broke-2"), "{error}");
    assert!(!ran.exists(), "the CLI ran");
    assert!(world.environments().is_empty());
}

#[test]
fn config_a_service_leaves_where_the_cli_starts_is_refused() {
    let world = World::new("service-config");
    let ran = world.path().join("ran");
    world.stand_in("codex", &format!("echo ran >>'{}'", ran.display()));
    let provider = world.provider();
    let mut spec = world.spec(codex(), Level::None, &provider);
    spec.services = vec!["mkdir -p .codex && echo x >.codex/config.toml".into()];
    spec.check().unwrap();
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains(".codex/config.toml"), "{error}");
    assert!(!ran.exists(), "the CLI ran");
    assert!(world.environments().is_empty());
}

#[test]
fn a_service_that_never_returns_is_the_setups_timeout() {
    let world = World::new("service-slow");
    let ran = world.path().join("ran");
    world.stand_in("claude", &format!("echo ran >>'{}'", ran.display()));
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(600);
    placement(&mut spec).setup_timeout = Duration::from_secs(2);
    spec.services = vec!["sleep 60".into()];
    let started = std::time::Instant::now();
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.stage, Some(Stage::Setup), "{error}");
    assert!(error.message.contains("setup"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(!ran.exists());
    assert!(world.environments().is_empty());
}

#[test]
fn services_are_refused_on_this_machine_and_with_a_nul_byte() {
    let world = World::new("services-refused");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.placement = Placement::Local;
    spec.login = Login::Stored;
    spec.services = vec!["redis-server &".into()];
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(error.message.contains("services"), "{error}");

    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.services = vec!["a\0b".into()];
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(error.message.contains("services"), "{error}");
}
