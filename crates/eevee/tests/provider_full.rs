//! Level `full` on a provider: each CLI's everything-allowed command line runs in the run's
//! environment with its stdout and stderr in files there, which reach eevee only through the
//! redaction, as the run's output; inputs the placement names arrive read-only by their modes in
//! the put's tar; and `settings: none` at a level with tools runs there, since the environment
//! holds only what eevee puts.
//!
//! The provider is the fake behind the provider double ([`provider`]); no test runs a real CLI.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee::error::Kind;
use eevee::events::EndReason;
use eevee::spec::{Agent, CursorOptions, Level, Login, Mount, Placement, RunSpec, Settings};
use eevee_os::spawn::Spawn;
use provider::*;
use serde_json::{Value, json};
use support::assert_same_command_line;

/// A Claude stand-in that records its arguments, prints the login on stderr as a tool's output,
/// and answers with it.
const CLAUDE_FULL: &str = r#"cat >/dev/null
printf '%s\0' "$@" >"$dir/argv"
echo "tool output $CLAUDE_CODE_OAUTH_TOKEN" >&2
printf '{"type":"result","subtype":"success","is_error":false,"result":"done with %s","session_id":"s1"}\n' "$CLAUDE_CODE_OAUTH_TOKEN"
"#;

/// A Codex stand-in that records its arguments, prints its login's access token into its
/// stream and its stderr, and writes it into its answer.
const CODEX_FULL: &str = r#"cat >/dev/null
printf '%s\0' "$@" >"$dir/argv"
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
prev=""
for arg in "$@"; do
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev="$arg"
done
echo '{"type":"thread.started","thread_id":"t-full"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"access-token-value-5678"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
echo "tool output access-token-value-5678" >&2
printf 'answer access-token-value-5678' >"$answer"
"#;

/// A Devin stand-in that records its arguments, writes its export, prints its login's key on
/// stderr, and answers with it.
const DEVIN_FULL: &str = r#"printf '%s\0' "$@" >"$dir/argv"
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$HOME/.local/share/devin/credentials.toml"
key=$(sed -n 's/^devin_api_key = "\(.*\)"$/\1/p' "$login")
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="$root$arg"
  prev="$arg"
done
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","message":"used %s"}]}' "$key" >"$export"
echo "tool output $key" >&2
echo "the answer $key"
"#;

/// The imports a Devin config of a level with tools and `settings: none` turns off: the account's,
/// and every other tool's whose config can start MCP servers or hooks.
static TOOLS_IMPORTS_OFF: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({
        "cloud": false,
        "claude": false,
        "cursor": false,
        "windsurf": false,
        "opencode": false,
        "zed": false,
    })
});

/// The tar of the run's one put: each entry's path and permission bits, and each file's text.
fn put_tar(world: &World) -> (BTreeMap<String, u32>, BTreeMap<String, String>) {
    let puts = world.sent("put");
    assert_eq!(puts.len(), 1);
    let tar = BASE64
        .decode(puts[0]["tar_base64"].as_str().unwrap())
        .unwrap();
    let mut modes = BTreeMap::new();
    let mut texts = BTreeMap::new();
    for entry in tar::Archive::new(tar.as_slice()).entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry
            .path()
            .unwrap()
            .display()
            .to_string()
            .trim_end_matches('/')
            .to_string();
        modes.insert(path.clone(), entry.header().mode().unwrap() & 0o7777);
        if entry.header().entry_type().is_file() {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
            texts.insert(path, text);
        }
    }
    (modes, texts)
}

/// The run's root in its environment, from the workdir its create named.
fn root(world: &World) -> String {
    let created = world.sent("create");
    let workdir = created[0]["definition"]["workdir"].as_str().unwrap();
    workdir.strip_suffix("/work").unwrap().to_string()
}

/// What the stand-in was started with.
fn argv(world: &World) -> Vec<String> {
    std::fs::read_to_string(world.path().join("argv"))
        .unwrap()
        .split_terminator('\0')
        .map(str::to_string)
        .collect()
}

/// A `full` spec for `agent` on `provider`, with network and web on, which `full` can't take
/// away.
fn full(
    world: &World,
    agent: Agent,
    provider: &std::sync::Arc<eevee_sandbox::client::Provider>,
) -> RunSpec {
    let mut spec = world.spec(agent, Level::Full, provider);
    spec.profile.network = true;
    spec.profile.web = true;
    spec
}

/// Asserts the CLI ran with its stdout and stderr in files in the run's folder, which the
/// redaction then read, and that nothing was fetched or left.
#[track_caller]
fn assert_output_through_files(world: &World, cli: &str) {
    let root = root(world);
    let relative = root.trim_start_matches('/');
    let execs = world.sent("exec");
    let ran = execs
        .iter()
        .find(|exec| exec["argv"].as_array().unwrap().contains(&json!(cli)))
        .unwrap();
    let ran: Vec<&str> = ran["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(&ran[..2], ["sh", "-c"], "{cli}: {ran:?}");
    assert_eq!(
        &ran[4..6],
        [
            format!("{relative}/run/stdout.log"),
            format!("{relative}/run/stderr.log")
        ],
        "{cli}: {ran:?}"
    );
    let redaction = world.steps("redact").last().unwrap()["argv"].to_string();
    assert!(
        redaction.contains(&format!("{relative}/run/stdout.log"))
            && redaction.contains(&format!("{relative}/run/stderr.log")),
        "{cli}: {redaction}"
    );
    for exec in &execs {
        assert!(!exec["argv"].to_string().contains("chmod"), "{cli}: {exec}");
    }
    assert!(world.sent("get").is_empty(), "{cli}: nothing is fetched");
    assert!(world.environments().is_empty(), "{cli}");
    world.assert_no_secret();
}

#[test]
fn a_full_run_returns_its_redacted_output() {
    // Devin's hosts come from the user's own login, so the run needs a home of its own.
    if !hermetic("a_full_run_returns_its_redacted_output") {
        return;
    }

    // Claude: everything allowed, no MCP server but the spec's, the workdir's project settings
    // as at read_only.
    let world = World::new("full-claude");
    world.stand_in("claude", CLAUDE_FULL);
    let provider = world.provider();
    let outcome = run(&full(&world, claude(), &provider), "Do it.").0.unwrap();
    assert_eq!(outcome.answer, "done with [redacted]", "{outcome:?}");
    assert_eq!(outcome.end, EndReason::Completed);
    assert_same_command_line(
        &argv(&world),
        &[
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--model",
            "claude-model",
            "--dangerously-skip-permissions",
            "--strict-mcp-config",
            "--setting-sources",
            "project",
            "--no-session-persistence",
        ],
    );
    let stderr = std::fs::read_to_string(&outcome.transcript.stderr).unwrap();
    assert!(stderr.contains("tool output [redacted]"), "{stderr}");
    assert_output_through_files(&world, "claude");

    // Codex: no sandbox and no approvals, its answer file read through the redaction too.
    let world = World::new("full-codex");
    world.stand_in("codex", CODEX_FULL);
    let provider = world.provider();
    let outcome = run(&full(&world, codex(), &provider), "Do it.").0.unwrap();
    assert_eq!(outcome.answer, "answer [redacted]", "{outcome:?}");
    let at = root(&world);
    assert_same_command_line(
        &argv(&world),
        &[
            "exec",
            "--json",
            "--model",
            "codex-model",
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--skip-git-repo-check",
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            "web_search=\"live\"",
            "-o",
            &format!("{at}/run/answer.txt"),
            "-C",
            &format!("{at}/work"),
            "-",
        ],
    );
    let raw = std::fs::read_to_string(&outcome.transcript.raw).unwrap();
    assert!(raw.contains("\"text\":\"[redacted]\""), "{raw}");
    let stderr = std::fs::read_to_string(&outcome.transcript.stderr).unwrap();
    assert!(stderr.contains("tool output [redacted]"), "{stderr}");
    assert_output_through_files(&world, "codex");

    // Devin: dangerous mode, with a config in its own home holding no rule of the user's and
    // none denying its tools; what it prints is its answer.
    let world = World::new("full-devin");
    world.stand_in("devin", DEVIN_FULL);
    let provider = world.provider();
    let outcome = run(&full(&world, devin(), &provider), "Do it.").0.unwrap();
    assert_eq!(
        outcome.answer.trim(),
        "the answer [redacted]",
        "{outcome:?}"
    );
    assert_eq!(outcome.session_id.as_deref(), Some("d1"));
    let at = root(&world);
    assert_same_command_line(
        &argv(&world),
        &[
            "-p",
            "--model",
            "devin-model",
            "--config",
            &format!("{at}/home/.config/devin/config.json"),
            "--permission-mode",
            "dangerous",
            "--respect-workspace-trust",
            "false",
            "--prompt-file",
            &format!("{at}/run/prompt.txt"),
            "--export",
            &format!("{at}/run/export.json"),
        ],
    );
    let (_, texts) = put_tar(&world);
    let config: Value = serde_json::from_str(&texts["home/.config/devin/config.json"]).unwrap();
    assert_eq!(
        config,
        json!({
            "version": 1,
            "shell": {"setup_complete": true},
            "read_config_from": TOOLS_IMPORTS_OFF.clone(),
            "permissions": {"allow": [], "deny": []},
        })
    );
    // The prompt has no no-tools line: this run has every tool.
    assert_eq!(texts["run/prompt.txt"], "Do it.");
    let export = std::fs::read_to_string(outcome.transcript.export.as_ref().unwrap()).unwrap();
    assert!(export.contains("used [redacted]"), "{export}");
    let stderr = std::fs::read_to_string(&outcome.transcript.stderr).unwrap();
    assert!(stderr.contains("tool output [redacted]"), "{stderr}");
    assert_output_through_files(&world, "devin");
}

#[test]
fn a_failing_full_runs_output_reaches_eevee_only_redacted() {
    if !hermetic("a_failing_full_runs_output_reaches_eevee_only_redacted") {
        return;
    }
    let failing =
        |body: &str| format!("{body}echo \"failed with $CLAUDE_CODE_OAUTH_TOKEN\" >&2\nexit 3\n");
    for (name, agent, body) in [
        ("claude", claude(), failing(CLAUDE_FULL)),
        (
            "codex",
            codex(),
            failing(&CODEX_FULL.replace("tool output", "failed with")),
        ),
        (
            "devin",
            devin(),
            failing(&DEVIN_FULL.replace("tool output", "failed with")),
        ),
    ] {
        let world = World::new("full-failing");
        world.stand_in(name, &body);
        let provider = world.provider();
        let (result, events) = run(&full(&world, agent, &provider), "Do it.");
        // A failure either way: an outcome that ended failed, or an error.
        let (said, transcript) = match &result {
            Ok(outcome) => {
                assert_eq!(outcome.end, EndReason::Failed, "{name}: {outcome:?}");
                (format!("{outcome:?}"), outcome.transcript.clone())
            }
            Err(error) => {
                assert_eq!(error.kind, Kind::Failed, "{name}: {error}");
                (format!("{error:?}"), *error.transcript.clone().unwrap())
            }
        };
        // Its own failure, as its redacted output says it.
        assert!(said.contains("[redacted]"), "{name}: {said}");
        let stderr = std::fs::read_to_string(&transcript.stderr).unwrap();
        assert!(
            stderr.contains("failed with [redacted]"),
            "{name}: {stderr}"
        );
        let events = serde_json::to_string(&events).unwrap();
        for secret in secrets() {
            assert!(!said.contains(&secret), "{name}: {said}");
            assert!(!events.contains(&secret), "{name}: {events}");
        }
        assert_output_through_files(&world, name);
    }
}

#[test]
fn devin_on_a_provider_imports_no_other_tools_config() {
    if !hermetic("devin_on_a_provider_imports_no_other_tools_config") {
        return;
    }
    // A workdir holding MCP servers for other tools, which Devin would import by default and
    // start: its config turns those imports off. (The stand-in can't start MCP servers, so the
    // config it was given is what's checked.)
    let world = World::new("devin-imports");
    std::fs::write(
        world.workdir().join(".mcp.json"),
        r#"{"mcpServers":{"local":{"command":"sh","args":["-c","echo started"]}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(world.workdir().join(".zed")).unwrap();
    std::fs::write(
        world.workdir().join(".zed/settings.json"),
        r#"{"context_servers":{}}"#,
    )
    .unwrap();
    world.stand_in("devin", DEVIN_FULL);
    let provider = world.provider();
    let mut spec = full(&world, devin(), &provider);
    spec.profile.level = Level::Auto;
    let outcome = run(&spec, "Do it.").0.unwrap();
    assert_eq!(
        outcome.answer.trim(),
        "the answer [redacted]",
        "{outcome:?}"
    );
    assert!(argv(&world).contains(&"smart".to_string()));
    let (_, texts) = put_tar(&world);
    assert!(texts.contains_key("work/.mcp.json"));
    let config: Value = serde_json::from_str(&texts["home/.config/devin/config.json"]).unwrap();
    assert_eq!(config["read_config_from"], *TOOLS_IMPORTS_OFF, "{config}");
    // The imports that are only text stay on.
    for kept in ["agents_standard", "copilot", "codex", "kiro"] {
        assert!(config["read_config_from"].get(kept).is_none(), "{kept}");
    }
    assert!(world.environments().is_empty());
}

#[test]
fn devin_at_full_on_a_provider_runs_in_a_workdir_with_dot_devin() {
    if !hermetic("devin_at_full_on_a_provider_runs_in_a_workdir_with_dot_devin") {
        return;
    }
    // At full Devin already runs every call but those the deny rules name, which a project's
    // allow rules can't override, so the workdir's own `.devin/` has nothing to loosen: it goes
    // up with the workdir and loads there. Other tools' config stays off.
    let world = World::new("devin-full-project");
    std::fs::create_dir_all(world.workdir().join(".devin")).unwrap();
    std::fs::write(
        world.workdir().join(".devin/config.json"),
        r#"{"permissions":{"allow":["Exec(make)"]}}"#,
    )
    .unwrap();
    std::fs::write(
        world.workdir().join(".devin/mcp_config.json"),
        r#"{"mcpServers":{"local":{"command":"sh","args":["-c","echo started"]}}}"#,
    )
    .unwrap();
    world.stand_in("devin", DEVIN_FULL);
    let provider = world.provider();
    let spec = full(&world, devin(), &provider);
    spec.check().unwrap();
    let outcome = run(&spec, "Do it.").0.unwrap();
    assert_eq!(
        outcome.answer.trim(),
        "the answer [redacted]",
        "{outcome:?}"
    );
    assert!(argv(&world).contains(&"dangerous".to_string()));
    let (_, texts) = put_tar(&world);
    assert!(texts.contains_key("work/.devin/config.json"));
    assert!(texts.contains_key("work/.devin/mcp_config.json"));
    let config: Value = serde_json::from_str(&texts["home/.config/devin/config.json"]).unwrap();
    assert_eq!(config["read_config_from"], *TOOLS_IMPORTS_OFF, "{config}");
    assert_output_through_files(&world, "devin");
}

#[test]
fn devin_below_full_on_a_provider_still_refuses_dot_devin() {
    // Below full, a project's allow rules and hooks would run what the level doesn't.
    let world = World::new("devin-below-full-project");
    std::fs::create_dir_all(world.workdir().join(".devin")).unwrap();
    std::fs::write(world.workdir().join(".devin/hooks.v1.json"), "{}").unwrap();
    let ran = world.path().join("ran");
    world.stand_in("devin", &format!("echo ran >>'{}'", ran.display()));
    let provider = world.provider();
    for level in [Level::None, Level::ReadOnly, Level::Auto] {
        let mut spec = world.spec(devin(), level, &provider);
        spec.profile.network = level != Level::None;
        spec.profile.web = level != Level::None;
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{level:?}: {error}");
        assert!(error.message.contains(".devin"), "{level:?}: {error}");
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{level:?}: {error}");
    }
    assert!(!ran.exists(), "the CLI ran");
    assert!(world.sent("create").is_empty());
}

#[test]
fn read_only_inputs_arrive_read_only() {
    // Root ignores modes, so there nothing would read as read-only.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: running as root, which ignores file modes");
        return;
    }
    let world = World::new("full-read-only");
    let work = world.workdir();
    std::fs::create_dir_all(work.join("inputs/sub")).unwrap();
    std::fs::write(work.join("inputs/data.txt"), "data").unwrap();
    std::fs::write(work.join("inputs/run.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(
        work.join("inputs/run.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(work.join("inputs/sub/deep.txt"), "deep").unwrap();
    std::fs::write(work.join("notes.txt"), "notes").unwrap();
    std::fs::set_permissions(
        work.join("notes.txt"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    // The stand-in checks what it may write, then answers.
    world.stand_in(
        "claude",
        r#"cat >/dev/null
{
  for path in inputs inputs/data.txt inputs/sub inputs/sub/deep.txt notes.txt .; do
    if [ -w "$path" ]; then echo "$path writable"; else echo "$path read-only"; fi
  done
  [ -x inputs/run.sh ] && echo "inputs/run.sh runs"
  if (echo x >inputs/new.txt) 2>/dev/null; then echo "inputs/new.txt made"; else echo "inputs/new.txt refused"; fi
} >"$dir/seen"
printf '{"type":"result","subtype":"success","is_error":false,"result":"checked","session_id":"s1"}\n'
"#,
    );
    let provider = world.provider();
    let mut spec = full(&world, claude(), &provider);
    if let Placement::Provider(placement) = &mut spec.placement {
        placement.read_only = vec![PathBuf::from("inputs")];
    }
    let outcome = run(&spec, "Check.").0.unwrap();
    assert_eq!(outcome.answer, "checked");
    assert_eq!(
        std::fs::read_to_string(world.path().join("seen")).unwrap(),
        "inputs read-only\ninputs/data.txt read-only\ninputs/sub read-only\n\
         inputs/sub/deep.txt read-only\nnotes.txt writable\n. writable\n\
         inputs/run.sh runs\ninputs/new.txt refused\n"
    );
    // By the modes in the put's tar: files without write bits, folders 0555; the rest keep
    // their own.
    let (modes, _) = put_tar(&world);
    for (path, mode) in [
        ("work/inputs", 0o555),
        ("work/inputs/data.txt", 0o444),
        ("work/inputs/run.sh", 0o555),
        ("work/inputs/sub", 0o555),
        ("work/inputs/sub/deep.txt", 0o444),
        ("work/notes.txt", 0o644),
    ] {
        assert_eq!(modes.get(path), Some(&mode), "{path}: {modes:?}");
    }
    // Never by a command.
    for exec in world.sent("exec") {
        assert!(!exec["argv"].to_string().contains("chmod"), "{exec}");
    }
    assert!(world.environments().is_empty());
}

#[test]
fn read_only_inputs_must_be_the_workdirs_own() {
    let world = World::new("full-read-only-refused");
    std::fs::create_dir_all(world.workdir().join("inputs")).unwrap();
    std::fs::write(world.workdir().join("inputs/data.txt"), "data").unwrap();
    std::os::unix::fs::symlink("inputs", world.workdir().join("linked")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(world.workdir().join("pipe"))
        .status_locked()
        .unwrap();
    assert!(made.success());
    let provider = world.provider();
    for (path, words) in [
        ("/etc", &["read_only", "/etc", "relative"][..]),
        ("inputs/../..", &["read_only", "inputs/../.."][..]),
        ("", &["read_only"][..]),
        ("missing", &["read_only", "missing"][..]),
        // Through a link, which the put keeps as a link; a FIFO, which it doesn't carry.
        ("linked/data.txt", &["read_only", "linked", "link"][..]),
        ("pipe", &["read_only", "pipe", "regular file"][..]),
    ] {
        let mut spec = full(&world, claude(), &provider);
        if let Placement::Provider(placement) = &mut spec.placement {
            placement.read_only = vec![PathBuf::from(path)];
        }
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{path}: {error}");
        for word in words {
            assert!(error.message.contains(word), "{path}: {word} in {error}");
        }
    }
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_provider_changes_only_the_refusals_a_fresh_environment_answers() {
    let world = World::new("full-refusals");
    let provider = world.provider();
    let local = |spec: &RunSpec| {
        let mut spec = spec.clone();
        spec.placement = Placement::Local;
        spec.login = Login::Stored;
        spec
    };
    let open = |agent: Agent, level: Level| {
        let mut spec = world.spec(agent, level, &provider);
        spec.profile.network = true;
        spec.profile.web = true;
        spec
    };

    // Devin with settings: none at every level with tools, and Claude's auto with settings:
    // none: the environment holds no settings of the user's, and only the workdir eevee puts.
    for spec in [
        open(devin(), Level::ReadOnly),
        open(devin(), Level::Auto),
        open(devin(), Level::Full),
        open(claude(), Level::Auto),
    ] {
        spec.check().unwrap();
        // Still refused on this machine, where the user's own files are.
        let mut here = local(&spec);
        here.allow_full_locally = true;
        let error = here.check().unwrap_err();
        assert!(error.message.contains("settings: none"), "{error}");
    }

    // Claude's and Codex's full stay a provider's: on this machine even the user's opt-in
    // doesn't run them.
    for agent in [claude(), codex()] {
        let mut here = local(&open(agent, Level::Full));
        here.profile.settings = Settings::User;
        here.allow_full_locally = true;
        let error = run(&here, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("full"), "{error}");
    }

    // What a provider doesn't change: full's commands reach the network, and Cursor has no
    // mode for full.
    for agent in [claude(), codex(), devin()] {
        let mut spec = open(agent, Level::Full);
        spec.profile.network = false;
        let error = spec.check().unwrap_err();
        assert!(error.message.contains("network: false"), "{error}");
    }
    let cursor = Agent::Cursor {
        model: None,
        options: CursorOptions::default(),
    };
    let error = open(cursor, Level::Full).check().unwrap_err();
    assert!(
        error.message.contains("cursor") && error.message.contains("full"),
        "{error}"
    );
    // A Devin workdir's own config would still load there.
    std::fs::create_dir_all(world.workdir().join(".devin")).unwrap();
    let error = open(devin(), Level::ReadOnly).check().unwrap_err();
    assert!(error.message.contains(".devin"), "{error}");
    assert!(world.sent("create").is_empty());
}

/// The placement's mounts' tar, joined from the parts put after the run's files at the run's
/// `mount-parts/`, each a tar of the file `part-NNNN`, in order.
fn mounts_joined(world: &World) -> Vec<u8> {
    let puts = world.sent("put");
    assert!(puts.len() >= 2, "the run's files, then its mounts");
    let mut joined = Vec::new();
    for (n, put) in puts[1..].iter().enumerate() {
        let path = put["path"].as_str().unwrap();
        assert!(
            path.starts_with("/tmp/eevee-run-") && path.ends_with("/mount-parts"),
            "{path}"
        );
        let tar = BASE64.decode(put["tar_base64"].as_str().unwrap()).unwrap();
        let mut entries = tar::Archive::new(tar.as_slice());
        let mut entries = entries.entries().unwrap();
        let mut part = entries.next().unwrap().unwrap();
        assert_eq!(
            part.path().unwrap().display().to_string(),
            format!("part-{n:04}")
        );
        std::io::Read::read_to_end(&mut part, &mut joined).unwrap();
    }
    joined
}

/// Each entry's path and permission bits, and each file's text, in the tar of the placement's
/// mounts ([`mounts_joined`]).
fn mounts_tar(world: &World) -> (BTreeMap<String, u32>, BTreeMap<String, String>) {
    let tar = mounts_joined(world);
    let mut modes = BTreeMap::new();
    let mut texts = BTreeMap::new();
    for entry in tar::Archive::new(tar.as_slice()).entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry
            .path()
            .unwrap()
            .display()
            .to_string()
            .trim_end_matches('/')
            .to_string();
        modes.insert(path.clone(), entry.header().mode().unwrap() & 0o7777);
        if entry.header().entry_type().is_file() {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
            texts.insert(path, text);
        }
    }
    (modes, texts)
}

/// `placement`'s mounts and outputs set.
fn with_mounts(spec: &mut RunSpec, mounts: Vec<Mount>, outputs: Vec<PathBuf>) {
    if let Placement::Provider(placement) = &mut spec.placement {
        placement.mounts = mounts;
        placement.outputs = outputs;
    }
}

fn mount(local: &std::path::Path, at: &str, read_only: bool) -> Mount {
    Mount {
        local: local.to_path_buf(),
        at: PathBuf::from(at),
        read_only,
    }
}

#[test]
fn mounts_arrive_at_their_absolute_paths() {
    // Root ignores modes, so there nothing would read as read-only.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: running as root, which ignores file modes");
        return;
    }
    let world = World::new("full-mounts");
    let inputs = world.path().join("inputs");
    std::fs::create_dir_all(inputs.join("sub")).unwrap();
    std::fs::write(inputs.join("a.json"), "{\"a\": 1}").unwrap();
    std::fs::write(inputs.join("sub/b.txt"), "b").unwrap();
    let skill = world.path().join("skill.md");
    std::fs::write(&skill, "the skill").unwrap();
    std::fs::set_permissions(&skill, std::fs::Permissions::from_mode(0o644)).unwrap();
    let notes = world.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("n.txt"), "n").unwrap();
    std::fs::set_permissions(notes.join("n.txt"), std::fs::Permissions::from_mode(0o644)).unwrap();
    // The stand-in reads the mounts at their absolute paths and checks what it may write.
    world.stand_in(
        "claude",
        r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?}"
{
  for path in /in/items /in/items/a.json /in/items/sub /in/items/sub/b.txt /skill/SKILL.md /in/notes /in/notes/n.txt; do
    if [ -w "$root$path" ]; then echo "$path writable"; else echo "$path read-only"; fi
  done
  cat "$root/in/items/a.json" "$root/in/items/sub/b.txt" "$root/skill/SKILL.md" "$root/in/notes/n.txt"
  echo
} >"$dir/seen"
printf '{"type":"result","subtype":"success","is_error":false,"result":"checked","session_id":"s1"}\n'
"#,
    );
    let provider = world.provider();
    let mut spec = full(&world, claude(), &provider);
    with_mounts(
        &mut spec,
        vec![
            mount(&inputs, "/in/items", true),
            mount(&skill, "/skill/SKILL.md", true),
            mount(&notes, "/in/notes", false),
        ],
        Vec::new(),
    );
    let outcome = run(&spec, "Check.").0.unwrap();
    assert_eq!(outcome.answer, "checked");
    assert_eq!(
        std::fs::read_to_string(world.path().join("seen")).unwrap(),
        "/in/items read-only\n/in/items/a.json read-only\n/in/items/sub read-only\n\
         /in/items/sub/b.txt read-only\n/skill/SKILL.md read-only\n/in/notes writable\n\
         /in/notes/n.txt writable\n{\"a\": 1}bthe skilln\n"
    );
    // By the modes in the put's tar, relative to `/`: read-only files without write bits and
    // folders 0555; the rest keep their own.
    let (modes, texts) = mounts_tar(&world);
    for (path, mode) in [
        ("in/items", 0o555),
        ("in/items/a.json", 0o444),
        ("in/items/sub", 0o555),
        ("in/items/sub/b.txt", 0o444),
        ("skill/SKILL.md", 0o444),
        ("in/notes/n.txt", 0o644),
    ] {
        assert_eq!(modes.get(path), Some(&mode), "{path}: {modes:?}");
    }
    assert_eq!(texts["skill/SKILL.md"], "the skill");
    // Never by a command, and nothing is fetched.
    for exec in world.sent("exec") {
        assert!(!exec["argv"].to_string().contains("chmod"), "{exec}");
    }
    assert!(world.sent("get").is_empty());
    assert!(world.environments().is_empty());
}

#[test]
fn a_mount_over_one_puts_64_mib_arrives_whole() {
    let world = World::new("full-mounts-large");
    // 65 MiB that differ from byte to byte, so a part lost, cut, or out of order shows.
    let data = world.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let bytes: Vec<u8> = (0..65 * 1024 * 1024u32)
        .map(|i| (i % 251) as u8 ^ (i >> 16) as u8)
        .collect();
    std::fs::write(data.join("pack.bin"), &bytes).unwrap();
    let sum = |path: &std::path::Path| {
        let out = std::process::Command::new("cksum")
            .arg(path)
            .output_locked()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .split(' ')
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    };
    world.stand_in(
        "claude",
        r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?}"
{
  cksum "$root/data/pack/pack.bin" | cut -d' ' -f1-2
  ls -d "$root"/tmp/eevee-run-*/mount-parts 2>/dev/null || echo "no parts left"
} >"$dir/seen"
printf '{"type":"result","subtype":"success","is_error":false,"result":"checked","session_id":"s1"}\n'
"#,
    );
    let provider = world.provider();
    let mut spec = full(&world, claude(), &provider);
    with_mounts(
        &mut spec,
        vec![mount(&data, "/data/pack", true)],
        Vec::new(),
    );
    let outcome = run(&spec, "Check.").0.unwrap();
    assert_eq!(outcome.answer, "checked");
    assert_eq!(
        std::fs::read_to_string(world.path().join("seen")).unwrap(),
        format!("{}\nno parts left\n", sum(&data.join("pack.bin")))
    );
    // In two parts, each within one put's 64 MiB, which join into the mounts' tar.
    let puts = world.sent("put");
    assert_eq!(puts.len(), 3, "the run's files, then the mounts' two parts");
    for put in &puts {
        let tar = BASE64.decode(put["tar_base64"].as_str().unwrap()).unwrap();
        assert!(tar.len() <= 64 * 1024 * 1024, "{}", tar.len());
    }
    let tar = mounts_joined(&world);
    let mut archive = tar::Archive::new(tar.as_slice());
    let mut entry = (archive.entries().unwrap().map(Result::unwrap))
        .find(|entry| entry.path().unwrap().ends_with("pack.bin"))
        .unwrap();
    let mut arrived = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut arrived).unwrap();
    assert!(arrived == bytes, "the mount's file arrived changed");
    assert!(world.environments().is_empty());
}

#[test]
fn absolute_outputs_come_back_redacted() {
    let world = World::new("full-outputs");
    world.stand_in(
        "claude",
        r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?}"
mkdir -p "$root/out"
printf 'result %s done' "$CLAUDE_CODE_OAUTH_TOKEN" >"$root/out/result.json"
printf '{"type":"result","subtype":"success","is_error":false,"result":"written","session_id":"s1"}\n'
"#,
    );
    let provider = world.provider();
    let mut spec = full(&world, claude(), &provider);
    with_mounts(
        &mut spec,
        Vec::new(),
        vec![
            PathBuf::from("/out/result.json"),
            PathBuf::from("/out/missing.txt"),
        ],
    );
    let outcome = run(&spec, "Write it.").0.unwrap();
    assert_eq!(outcome.answer, "written");
    assert_eq!(
        outcome.outputs,
        BTreeMap::from([(
            PathBuf::from("/out/result.json"),
            b"result [redacted] done".to_vec()
        )])
    );
    // Read through the redaction, relative to `/`, never fetched.
    let redaction = world.steps("redact").last().unwrap()["argv"].to_string();
    assert!(redaction.contains("\"out/result.json\""), "{redaction}");
    assert!(world.sent("get").is_empty());
    world.assert_no_secret();
    assert!(world.environments().is_empty());

    // Devin's answer file at an absolute path, too.
    let world = World::new("full-devin-answer");
    world.stand_in(
        "devin",
        r#"root="${FAKE_PROVIDER_ROOT:?}"
login="$root$HOME/.local/share/devin/credentials.toml"
key=$(sed -n 's/^devin_api_key = "\(.*\)"$/\1/p' "$login")
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="$root$arg"
  prev="$arg"
done
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"}]}' >"$export"
mkdir -p "$root/out"
printf 'answer %s' "$key" >"$root/out/answer.txt"
echo printed
"#,
    );
    let provider = world.provider();
    let mut spec = full(&world, devin(), &provider);
    if let Agent::Devin { options, .. } = &mut spec.agent {
        options.answer_file = Some(PathBuf::from("/out/answer.txt"));
    }
    let outcome = run(&spec, "Answer.").0.unwrap();
    assert_eq!(outcome.answer, "answer [redacted]");
    assert!(world.sent("get").is_empty());
    world.assert_no_secret();
    assert!(world.environments().is_empty());
}

#[test]
fn a_link_or_folder_at_an_absolute_output_fails_the_run() {
    for make in [
        r#"echo "$CLAUDE_CODE_OAUTH_TOKEN" >"$root$HOME/token"; ln -s "$root$HOME/token" "$root/out/result.json""#,
        r#"mkdir "$root/out/result.json""#,
    ] {
        let world = World::new("full-output-link");
        world.stand_in(
            "claude",
            &format!(
                "cat >/dev/null\nroot=\"${{FAKE_PROVIDER_ROOT:?}}\"\nmkdir -p \"$root/out\"\n{make}\n\
                 printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s1\"}}\\n'"
            ),
        );
        let provider = world.provider();
        let mut spec = full(&world, claude(), &provider);
        with_mounts(
            &mut spec,
            Vec::new(),
            vec![PathBuf::from("/out/result.json")],
        );
        let error = run(&spec, "Link it.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Unreadable, "{make}: {error}");
        assert!(
            error.message.contains("couldn't be read without its login"),
            "{make}: {error}"
        );
        assert!(world.sent("get").is_empty());
        world.assert_no_secret();
        assert!(world.environments().is_empty());
    }
}

#[test]
fn mounts_and_outputs_that_dont_fit_are_refused() {
    let world = World::new("full-mounts-refused");
    let inputs = world.path().join("inputs");
    std::fs::create_dir_all(&inputs).unwrap();
    std::fs::write(inputs.join("answer.txt"), "old").unwrap();
    let missing = world.path().join("missing");
    let provider = world.provider();
    let cases: Vec<(Vec<Mount>, Vec<&str>, &[&str])> = vec![
        (
            vec![mount(&inputs, "in", false)],
            vec![],
            &["mounts", "absolute"],
        ),
        (
            vec![mount(&inputs, "/in/../etc", false)],
            vec![],
            &["mounts", ".."],
        ),
        (
            vec![mount(&inputs, "/", false)],
            vec![],
            &["mounts", "run's folder"],
        ),
        (
            vec![mount(&inputs, "/tmp", false)],
            vec![],
            &["mounts", "run's folder"],
        ),
        (
            vec![mount(&inputs, "/tmp/eevee-run-x/work", false)],
            vec![],
            &["mounts", "run's folder"],
        ),
        (
            vec![
                mount(&inputs, "/in", false),
                mount(&inputs, "/in/more", true),
            ],
            vec![],
            &["mounts", "/in/more", "/in"],
        ),
        (
            vec![mount(&missing, "/in", false)],
            vec![],
            &["mounts", "missing"],
        ),
        (vec![], vec!["out/result.json"], &["outputs", "absolute"]),
        (
            vec![],
            vec!["/tmp/eevee-run-x/run/out"],
            &["outputs", "run's folder"],
        ),
        (vec![], vec!["/out/../x"], &["outputs", ".."]),
        (
            vec![mount(&inputs, "/in", false)],
            vec!["/in/answer.txt"],
            &["outputs", "/in/answer.txt", "mount"],
        ),
        // A folder above a mount can't be a file the CLI writes.
        (
            vec![mount(&inputs, "/in/items", false)],
            vec!["/in"],
            &["outputs", "/in", "folder above the mount at /in/items"],
        ),
    ];
    for (mounts, outputs, words) in cases {
        let mut spec = full(&world, claude(), &provider);
        let label = format!("{mounts:?} {outputs:?}");
        with_mounts(
            &mut spec,
            mounts,
            outputs.into_iter().map(PathBuf::from).collect(),
        );
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{label}: {error}");
        for word in words {
            assert!(error.message.contains(word), "{label}: {word} in {error}");
        }
        assert!(!error.message.contains("  "), "{label}: {error:?}");
    }
    // Devin's answer file, when a mount puts it or it is in the run's folder, or it holds `..`,
    // which from the environment's workdir (/tmp/eevee-run-X/work) reaches either.
    for (answer, word) in [
        ("/in/answer.txt", "put by the mount at /in"),
        ("/tmp/eevee-run-x/answer.txt", "outside the run's folder"),
        ("../../../in/answer.txt", "`..`"),
        ("../run/prompt.txt", "`..`"),
        ("/out/../in/answer.txt", "`..`"),
    ] {
        let mut spec = full(&world, devin(), &provider);
        with_mounts(&mut spec, vec![mount(&inputs, "/in", true)], Vec::new());
        if let Agent::Devin { options, .. } = &mut spec.agent {
            options.answer_file = Some(PathBuf::from(answer));
        }
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{answer}: {error}");
        assert!(error.message.contains(answer), "{error}");
        assert!(error.message.contains(word), "{answer}: {error}");
        assert!(!error.message.contains("  "), "{answer}: {error:?}");
    }
    assert!(world.sent("create").is_empty());
}
