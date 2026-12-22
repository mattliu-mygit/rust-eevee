//! A provider placement's other secrets (`ProviderPlacement::secrets`), such as `GH_TOKEN` for an
//! agent that pushes its branch: the create request names them with the CLI's login, every
//! command there gets them (the CLI, the before and after commands), what comes back has their
//! values replaced as the login's, a name the provider can't resolve fails the run with nothing
//! left, and a name that would take a variable the run sets is refused before anything is
//! created.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`
//! ([`provider`]), holding `GH_TOKEN` as [`GH_SECRET`], as in `tests/provider_run.rs`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::path::PathBuf;

use eevee::error::Kind;
use eevee::spec::{Level, RunSpec};
use eevee_sandbox::error::ErrorKind;
use provider::*;
use serde_json::json;

/// Where the commands there write what they saw, as an output.
const SEEN: &str = "/outputs/seen.txt";

/// A Claude stand-in that notes the other secret and the login it sees in [`SEEN`], prints them
/// on stderr, and answers with the other secret.
const CLAUDE_SEEING: &str = r#"cat >/dev/null
echo "cli $GH_TOKEN ${CLAUDE_CODE_OAUTH_TOKEN:+login}" >>"$FAKE_PROVIDER_ROOT/outputs/seen.txt"
echo "gh: $GH_TOKEN" >&2
printf '{"type":"result","subtype":"success","is_error":false,"result":"token %s","session_id":"s1"}\n' "$GH_TOKEN"
"#;

/// A command noting, as `who`, the other secret and whether the login's variable is set.
fn noting(who: &str) -> String {
    format!(
        "mkdir -p \"$FAKE_PROVIDER_ROOT/outputs\" && \
         echo \"{who} $GH_TOKEN ${{CLAUDE_CODE_OAUTH_TOKEN:-no-login}}\" \
         >>\"$FAKE_PROVIDER_ROOT/outputs/seen.txt\""
    )
}

fn with_gh(world: &World, provider: &std::sync::Arc<eevee_sandbox::client::Provider>) -> RunSpec {
    let mut spec = world.spec(claude(), Level::ReadOnly, provider);
    placement(&mut spec).secrets = vec!["GH_TOKEN".into()];
    spec
}

#[test]
fn other_secrets_reach_every_command_and_come_back_replaced() {
    let world = World::new("secrets-run");
    world.stand_in("claude", CLAUDE_SEEING);
    let provider = world.provider();
    let mut spec = with_gh(&world, &provider);
    spec.before = vec![noting("before")];
    spec.after = vec![noting("after")];
    placement(&mut spec).outputs = vec![PathBuf::from(SEEN)];
    let outcome = run(&spec, "Go.").0.unwrap();

    // The create request names them after the login, by name only.
    assert_eq!(
        world.sent("create")[0]["definition"]["secrets"],
        json!(["CLAUDE_CODE_OAUTH_TOKEN", "GH_TOKEN"])
    );
    // The CLI, the before command, and the after command each had it, and only the CLI the
    // login; all of it came back replaced.
    assert_eq!(outcome.answer, "token [redacted]");
    let seen = String::from_utf8(outcome.outputs[&PathBuf::from(SEEN)].clone()).unwrap();
    assert_eq!(
        seen,
        "before [redacted] no-login\ncli [redacted] login\nafter [redacted] no-login\n"
    );
    let stderr = std::fs::read_to_string(&outcome.transcript.stderr).unwrap();
    assert!(stderr.contains("gh: [redacted]"), "{stderr}");
    world.assert_no_secret();
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

#[test]
fn a_secret_the_provider_cant_resolve_fails_the_run_leaving_nothing() {
    let world = World::new("secrets-unknown");
    let ran = world.path().join("ran");
    world.stand_in("claude", &format!("touch '{}'", ran.display()));
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::ReadOnly, &provider);
    placement(&mut spec).secrets = vec!["NOT_HELD".into()];
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::Invalid), "{error}");
    assert!(error.message.contains("NOT_HELD"), "{error}");
    // Not retried, nothing ran, and nothing is left.
    assert_eq!(world.sent("create").len(), 1);
    assert!(world.sent("exec").is_empty());
    assert!(!ran.exists());
    assert!(world.environments().is_empty());
}

#[test]
fn secrets_that_would_take_a_variable_are_refused_before_anything_is_created() {
    let world = World::new("secrets-refused");
    world.stand_in("claude", "cat >/dev/null");
    let provider = world.provider();
    let refusal = |secrets: &[&str], spec: &mut RunSpec| {
        placement(spec).secrets = secrets.iter().map(|s| s.to_string()).collect();
        let error = run(spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{secrets:?}: {error}");
        error.message
    };
    for (secrets, said) in [
        (&["GH-TOKEN"][..], "\"GH-TOKEN\" isn't a variable name"),
        (&["1TOKEN"][..], "\"1TOKEN\" isn't a variable name"),
        (&[""][..], "\"\" isn't a variable name"),
        (&["CLAUDE_CODE_OAUTH_TOKEN"][..], "claude's login secret"),
        (&["GH_TOKEN", "GH_TOKEN"][..], "GH_TOKEN twice"),
        (&["HOME"][..], "HOME, a variable eevee sets"),
        (&["HTTPS_PROXY"][..], "HTTPS_PROXY, a variable eevee sets"),
    ] {
        let mut spec = world.spec(claude(), Level::ReadOnly, &provider);
        let message = refusal(secrets, &mut spec);
        assert!(message.contains(said), "{secrets:?}: {message}");
    }
    // One additions.env sets is the provider's to set.
    let mut spec = world.spec(claude(), Level::ReadOnly, &provider);
    spec.additions.env.insert("GH_TOKEN".into(), "mine".into());
    let message = refusal(&["GH_TOKEN"], &mut spec);
    assert!(message.contains("additions.env sets GH_TOKEN"), "{message}");
    assert!(world.sent("create").is_empty(), "nothing was created");

    // The product's own environment's request takes them, with the same refusals.
    let mut spec = with_gh(&world, &provider);
    placement(&mut spec).from_snapshot = Some("snap-1".into());
    let request =
        eevee::once::environment_request(&spec, std::time::Duration::from_secs(600)).unwrap();
    assert_eq!(
        request.definition.secrets,
        ["CLAUDE_CODE_OAUTH_TOKEN", "GH_TOKEN"]
    );
    placement(&mut spec).secrets = vec!["GH_TOKEN".into(), "GH_TOKEN".into()];
    let error =
        eevee::once::environment_request(&spec, std::time::Duration::from_secs(600)).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}
