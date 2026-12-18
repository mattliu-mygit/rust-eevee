//! The shell commands a run on a provider runs after its CLI (`RunSpec::after`): they run in
//! order, once the CLI has exited, in the folder it started in, with its environment minus the
//! login's variable; the files they write come back in the placement's outputs, through the
//! redaction; a failing one fails the run, naming it and quoting the end of their output as the
//! redaction prints it; and they are refused on this machine.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`
//! ([`provider`]), as in `tests/provider_run.rs`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::path::PathBuf;

use eevee::error::{Kind, Stage};
use eevee::spec::{Level, Login, Placement};
use provider::*;

/// A Claude stand-in that reads its prompt, runs `then`, and replays a short answer.
fn claude_then(then: &str) -> String {
    format!(
        "cat >/dev/null\n{then}\ncat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    )
}

#[test]
fn after_commands_run_after_the_cli_and_their_files_come_back() {
    let world = World::new("after");
    let order = world.path().join("order");
    world.stand_in(
        "claude",
        &claude_then(&format!("echo cli >>'{}'", order.display())),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    let root = "$(cd \"$FAKE_PROVIDER_ROOT\" && pwd -P)";
    spec.after = vec![
        format!("echo 'after 1' >>'{}'", order.display()),
        format!(
            "echo \"after 2\" >>'{}' && mkdir -p \"$FAKE_PROVIDER_ROOT/outputs\" && \
             echo \"patch from $(pwd -P | sed \"s|^{root}||\")\" \
             >\"$FAKE_PROVIDER_ROOT/outputs/patch.txt\"",
            order.display()
        ),
    ];
    placement(&mut spec).outputs = vec![PathBuf::from("/outputs/patch.txt")];
    let (result, _) = run(&spec, "Go.");
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");
    let ran = std::fs::read_to_string(&order).unwrap();
    assert_eq!(
        ran.lines().collect::<Vec<_>>(),
        ["cli", "after 1", "after 2"]
    );
    let patch =
        String::from_utf8(outcome.outputs[&PathBuf::from("/outputs/patch.txt")].clone()).unwrap();
    // They run where the CLI started: the run's own workdir.
    assert!(
        patch.starts_with("patch from /tmp/eevee-run-") && patch.trim_end().ends_with("/work"),
        "{patch}"
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn an_after_command_never_sees_the_secret() {
    // Claude reads its login from its variable, which its own command keeps; an after command
    // runs without it.
    let world = World::new("after-env");
    world.stand_in(
        "claude",
        &claude_then(&format!(
            "env >'{}'",
            world.path().join("cli-env").display()
        )),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.after = vec![format!(
        "env >'{}'",
        world.path().join("after-env").display()
    )];
    let (result, _) = run(&spec, "Go.");
    result.unwrap();
    let cli = std::fs::read_to_string(world.path().join("cli-env")).unwrap();
    assert!(cli.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{cli}");
    let env = std::fs::read_to_string(world.path().join("after-env")).unwrap();
    assert!(!env.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{env}");
    assert!(!env.contains(CLAUDE_SECRET), "{env}");
    assert!(
        env.lines()
            .any(|line| line.starts_with("HOME=/tmp/eevee-run-") && line.ends_with("/home")),
        "{env}"
    );
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_failing_after_command_fails_the_run_naming_it() {
    // The second of three fails, having printed Devin's login file: the run fails naming it,
    // with the end of their output redacted, the third never runs, and nothing is retried.
    let world = World::new("after-fails");
    let order = world.path().join("order");
    world.stand_in("devin", &format!("echo cli >>'{}'", order.display()));
    let provider = world.provider();
    let mut spec = world.spec(devin(), Level::None, &provider);
    spec.after = vec![
        "echo starting".into(),
        "cat \"$FAKE_PROVIDER_ROOT$HOME/.local/share/devin/credentials.toml\"; \
         echo the-end; exit 4"
            .into(),
        format!("echo never >>'{}'", order.display()),
    ];
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert_eq!(error.stage, Some(Stage::Readback), "{error}");
    let message = error.message.as_str();
    assert!(
        message.contains("after command 2 of 3 exited 4"),
        "{message}"
    );
    assert!(message.contains("starting"), "{message}");
    assert!(message.contains("the-end"), "{message}");
    assert!(message.contains("[redacted]"), "{message}");
    assert!(!message.contains(DEVIN_TOKEN), "{message}");
    assert_eq!(std::fs::read_to_string(&order).unwrap(), "cli\n");
    assert_eq!(world.sent("create").len(), 1);
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn after_on_a_local_run_is_refused() {
    let world = World::new("after-local");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.placement = Placement::Local;
    spec.login = Login::Stored;
    spec.after = vec!["echo hi".into()];
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert_eq!(
        error.message,
        "after commands run on a provider only; on this machine, run them after the run"
    );
}

#[test]
fn after_commands_past_the_timeout_fail_saying_so() {
    // The CLI answers at once; the after command takes the rest of the run's 2 s and more.
    let world = World::new("after-timeout");
    world.stand_in("claude", &claude_then(""));
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = std::time::Duration::from_secs(2);
    spec.after = vec!["sleep 10".into()];
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.stage, Some(Stage::Readback), "{error}");
    assert_eq!(
        error.message,
        "claude's after commands ran past the run's timeout of 2s, which they share with it"
    );
    assert!(world.environments().is_empty());
}
