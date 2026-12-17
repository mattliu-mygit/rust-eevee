//! The golden record (`fixtures/cli-golden.json`) of what each CLI receives at level `none`: the
//! argv, environment, working folder, stdin, schema file, and home that the stand-in
//! `fixtures/fake-cli` recorded when the command lines eevee's `none` level is ported from ran
//! with a parent environment holding secrets and proxies. eevee must give the same stand-in the
//! same, entry for entry, after mapping the differences eevee makes on purpose:
//!
//! - Claude streams (`--output-format stream-json --verbose`) where the record has `json`.
//! - Codex prints its events (`--json`) and writes its last message to the run's answer file
//!   (`-o`), which the record's calls don't.
//! - Paths: the record's workdir (`<TMP>/home/.codex-judge/sandbox`) and eevee's (`<TMP>/work`)
//!   are `<WORKDIR>`; the record's schema file in the workdir and eevee's in the run's folder are
//!   `<SCHEMA>`; eevee's answer file is `<ANSWER>`. Codex's isolated layout differs: the record
//!   gives it `HOME=<TMP>/home/.codex-judge/sandbox/home` (empty) and
//!   `CODEX_HOME=<TMP>/home/.codex-judge` (holding a link to the login); eevee gives it one
//!   temporary home with the login linked at `.codex/auth.json` and `CODEX_HOME` its `.codex`.
//!   Both are `<RUN_HOME>` and `<CODEX_HOME>`, and the record's home tree gains eevee's `.codex`.
//!   The user's home in the record also holds the record's `.codex-judge` state, which eevee
//!   doesn't keep.
//! - JSON schemas, on the command line or in a file, compare as JSON in their own key order:
//!   the record escapes non-ASCII and spaces its separators, eevee doesn't.
//!
//! Each scenario runs in a child test process whose whole environment is the record's parent
//! environment, so nothing of this process's reaches the comparison. Devin's and Cursor's
//! scenarios are skipped until their `run_once` lands (`agent` returns `None`).

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use eevee::once::run_once;
use eevee::spec::{
    Additions, Agent, ClaudeOptions, CodexOptions, Level, Login, Placement, Profile, RunSpec,
    Settings,
};
use serde_json::Value;
use support::{Folder, assert_same_command_line};

const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-cli");

/// The child test's variables: the scenario's index and its temporary folder.
const SCENARIO_VAR: &str = "EEVEE_GOLDEN_SCENARIO";
const TMP_VAR: &str = "EEVEE_GOLDEN_TMP";

fn golden() -> Value {
    serde_json::from_str(include_str!("fixtures/cli-golden.json")).unwrap()
}

/// The agent a scenario's provider runs as at level `none`, or `None` for a CLI whose
/// `run_once` hasn't landed yet.
fn agent(provider: &str, model: &str) -> Option<Agent> {
    let model = Some(model.to_string());
    match provider {
        "claude" => Some(Agent::Claude {
            model,
            options: ClaudeOptions::default(),
        }),
        "codex" => Some(Agent::Codex {
            model,
            options: CodexOptions {
                skip_git_repo_check: true,
                ..CodexOptions::default()
            },
        }),
        // Devin's and Cursor's `run_once` add their arms here.
        "devin" | "cursor" => None,
        other => panic!("unknown provider {other}"),
    }
}

/// The parent environment the record was made with: platform essentials, an empty one, secrets,
/// a proxy, and Claude's config folder.
fn source_env(tmp: &str, home: &str, bin: &str) -> Vec<(String, String)> {
    [
        ("PATH", format!("{bin}:/usr/bin:/bin")),
        ("HOME", home.into()),
        ("USER", "judge".into()),
        ("LANG", "en_US.UTF-8".into()),
        ("TMPDIR", tmp.into()),
        ("SHELL", "/bin/zsh".into()),
        ("LC_ALL", String::new()),
        ("OPENAI_API_KEY", "sk-secret".into()),
        ("ANTHROPIC_API_KEY", "secret".into()),
        ("GITHUB_TOKEN", "gh-secret".into()),
        ("HTTPS_PROXY", "http://proxy:8080".into()),
        ("CLAUDE_CONFIG_DIR", format!("{home}/claude-config")),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// Copies `source` to `path` as an executable, through `install`, so this process never holds
/// `path` open for writing while another test thread forks (which makes running it fail with
/// "Text file busy" on Linux).
fn install_executable(source: &Path, path: &Path) {
    let installed = Command::new("install")
        .args(["-m", "755"])
        .arg(source)
        .arg(path)
        .status()
        .unwrap();
    assert!(installed.success());
}

fn setup(tmp: &Path, answers: &[Value]) {
    let (home, bin) = (tmp.join("home"), tmp.join("bin"));
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::write(home.join(".codex/auth.json"), r#"{"token": "codex"}"#).unwrap();
    std::fs::create_dir_all(home.join(".local/share/devin")).unwrap();
    std::fs::write(
        home.join(".local/share/devin/credentials.toml"),
        "token = 'devin'\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp.join("work")).unwrap();
    std::fs::create_dir_all(bin.join("answers")).unwrap();
    for name in ["claude", "codex", "devin", "agent"] {
        install_executable(Path::new(FAKE), &bin.join(name));
    }
    for (index, found) in answers.iter().enumerate() {
        let k = index + 1;
        let answer = |suffix: &str, text: String| {
            std::fs::write(bin.join(format!("answers/{k}.{suffix}")), text).unwrap();
        };
        answer("out", found["out"].as_str().unwrap().into());
        answer("err", found["err"].as_str().unwrap().into());
        answer("code", found["code"].to_string());
    }
}

/// Runs one scenario at level `none` with `settings: none`, in the environment the parent test
/// gave this process. Run only by [`none_profile_matches_the_golden_command_line`].
#[test]
#[ignore = "runs in the clean environment none_profile_matches_the_golden_command_line gives it"]
fn golden_scenario() {
    let (Ok(index), Ok(tmp)) = (std::env::var(SCENARIO_VAR), std::env::var(TMP_VAR)) else {
        return;
    };
    let golden = golden();
    let scenario = &golden["scenarios"][index.parse::<usize>().unwrap()];
    let text = |key: &str| scenario[key].as_str().unwrap().to_string();
    let tmp = PathBuf::from(tmp);
    let spec = RunSpec {
        agent: agent(&text("provider"), &text("model")).unwrap(),
        profile: Profile {
            level: Level::None,
            settings: Settings::None,
            folders: Vec::new(),
            network: false,
            web: false,
            effort: None,
            keep_session: false,
        },
        workdir: tmp.join("work"),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: Some(text("system_prompt")),
        answer_schema: scenario["schema"]
            .as_bool()
            .unwrap()
            .then(|| golden["schema"].clone()),
        resume: None,
        timeout: Duration::from_secs(30),
        transcript_dir: tmp.join("transcripts"),
    };
    // Only what the CLI received matters here, not how the stand-in's answer reads; the result
    // goes to stderr for a failure's message.
    let result = run_once(&spec, &text("prompt"), &AtomicBool::new(false), None);
    eprintln!("run_once: {result:?}");
}

/// One call the stand-in recorded, by part, with `<TMP>` for the scenario's folder.
fn dumps(bin: &Path, tmp: &Path) -> Vec<BTreeMap<String, String>> {
    let root = bin.join("dump");
    let mut numbers: Vec<u32> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().parse().unwrap())
        .collect();
    numbers.sort();
    let tmp = tmp.display().to_string();
    numbers
        .into_iter()
        .map(|n| {
            let folder = root.join(n.to_string());
            [
                "name", "argv", "env", "cwd", "stdin", "prompt", "schema", "config", "home",
                "links",
            ]
            .into_iter()
            .filter_map(|part| {
                let text = std::fs::read_to_string(folder.join(part)).ok()?;
                Some((part.to_string(), text.replace(&tmp, "<TMP>")))
            })
            .collect()
        })
        .collect()
}

/// `text` with each `(from, to)` replaced, in order.
fn mapped(text: &str, maps: &[(String, String)]) -> String {
    maps.iter()
        .fold(text.to_string(), |text, (from, to)| text.replace(from, to))
}

/// A JSON text in its own key order, compact, with non-ASCII as is.
fn json_text(text: &str) -> String {
    serde_json::to_string(&serde_json::from_str::<Value>(text).unwrap()).unwrap()
}

/// The environment's lines, without the ones the stand-in's shell sets itself.
fn env_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| {
            !["_=", "SHLVL=", "PWD=", "OLDPWD="]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

fn lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    lines.sort();
    lines
}

/// The record's argv as eevee runs it (see the module docs).
fn expected_argv(provider: &str, argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    match provider {
        "claude" => {
            let format = argv.iter().position(|a| a == "--output-format").unwrap();
            assert_eq!(argv[format + 1], "json");
            argv[format + 1] = "stream-json".into();
            argv.push("--verbose".into());
        }
        "codex" => {
            argv.insert(1, "--json".into());
            let cd = argv.iter().position(|a| a == "-C").unwrap();
            argv.splice(cd..cd, ["-o".to_string(), "<ANSWER>".to_string()]);
        }
        _ => unreachable!(),
    }
    argv
}

/// `argv` with its `--json-schema` value as [`json_text`].
fn schema_as_json(mut argv: Vec<String>) -> Vec<String> {
    if let Some(at) = argv.iter().position(|a| a == "--json-schema") {
        argv[at + 1] = json_text(&argv[at + 1]);
    }
    argv
}

#[test]
fn none_profile_matches_the_golden_command_line() {
    let golden = golden();
    let mut compared = Vec::new();
    for (index, scenario) in golden["scenarios"].as_array().unwrap().iter().enumerate() {
        let name = scenario["name"].as_str().unwrap();
        let provider = scenario["provider"].as_str().unwrap();
        if agent(provider, "").is_none() {
            continue;
        }
        let folder = Folder::new("golden");
        let tmp = folder.path().canonicalize().unwrap();
        setup(&tmp, scenario["answers"].as_array().unwrap());
        let (home, bin) = (tmp.join("home"), tmp.join("bin"));
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "golden_scenario", "--ignored", "--nocapture"])
            .env_clear()
            .envs(source_env(
                &tmp.display().to_string(),
                &home.display().to_string(),
                &bin.display().to_string(),
            ))
            .env(SCENARIO_VAR, index.to_string())
            .env(TMP_VAR, &tmp)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{name}: {}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );

        let said = String::from_utf8_lossy(&child.stderr);
        // The run's own folder, where eevee keeps Codex's schema and answer files.
        let runs: Vec<PathBuf> = std::fs::read_dir(tmp.join("transcripts"))
            .unwrap_or_else(|e| panic!("{name}: no run folder ({e}): {said}"))
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(runs.len(), 1, "{name}: {runs:?}");
        let run = runs[0]
            .display()
            .to_string()
            .replace(&tmp.display().to_string(), "<TMP>");

        let calls = dumps(&bin, &tmp);
        let want = scenario["calls"].as_array().unwrap();
        // One run_once is one call; the record's retries are its caller's.
        assert!(
            !calls.is_empty() && calls.len() <= want.len(),
            "{name}: {} calls",
            calls.len()
        );
        for (number, (got, want)) in calls.iter().zip(want).enumerate() {
            let want_argv = want["argv"].as_array().unwrap();
            let want: BTreeMap<String, String> = want
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| {
                    let text = match value {
                        Value::String(text) => text.clone(),
                        // The argv compares by argument; the env's values hold no newline.
                        Value::Array(items) if key == "argv" => items
                            .iter()
                            .map(|item| item.as_str().unwrap().to_string() + "\0")
                            .collect(),
                        Value::Array(items) => items
                            .iter()
                            .map(|item| item.as_str().unwrap().to_string() + "\n")
                            .collect(),
                        other => panic!("{name}: {key} is {other}"),
                    };
                    (key.clone(), text)
                })
                .collect();
            let at = format!("{name}: call {number}");

            // The record's layout and eevee's, mapped to the same placeholders.
            let judge = "<TMP>/home/.codex-judge";
            let mut theirs: Vec<(String, String)> = [
                (
                    format!("{judge}/sandbox/.judge-output-schema-X.json"),
                    "<SCHEMA>",
                ),
                (format!("{judge}/sandbox/home"), "<RUN_HOME>"),
                (format!("{judge}/sandbox"), "<WORKDIR>"),
                (judge.to_string(), "<CODEX_HOME>"),
            ]
            .into_iter()
            .map(|(from, to)| (from, to.to_string()))
            .collect();
            let mut ours: Vec<(String, String)> = vec![
                (format!("{run}/answer-schema.json"), "<SCHEMA>".into()),
                (format!("{run}/answer.txt"), "<ANSWER>".into()),
            ];
            let run_home = env_lines(&got["env"])
                .into_iter()
                .find_map(|l| l.strip_prefix("HOME=").map(str::to_string))
                .unwrap();
            if run_home.starts_with("<TMP>/eevee-home-") {
                ours.push((format!("{run_home}/.codex"), "<CODEX_HOME>".into()));
                ours.push((run_home.clone(), "<RUN_HOME>".into()));
            }
            ours.push(("<TMP>/work".into(), "<WORKDIR>".into()));
            theirs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));

            assert_eq!(got["name"], want["name"], "{at}: name");
            // The stand-in writes each argument NUL-terminated; the record lists them.
            let got_argv: Vec<String> = got["argv"]
                .split_terminator('\0')
                .map(|arg| mapped(arg, &ours))
                .collect();
            let want_argv: Vec<String> = want_argv
                .iter()
                .map(|arg| mapped(arg.as_str().unwrap(), &theirs))
                .collect();
            let want_argv = expected_argv(provider, &want_argv);
            println!("{at}");
            assert_same_command_line(&schema_as_json(got_argv), &schema_as_json(want_argv));
            assert_eq!(
                env_lines(&mapped(&got["env"], &ours)),
                env_lines(&mapped(&want["env"], &theirs)),
                "{at}: env"
            );
            assert_eq!(
                mapped(&got["cwd"], &ours),
                mapped(&want["cwd"], &theirs),
                "{at}: cwd"
            );
            assert_eq!(got["stdin"], want["stdin"], "{at}: stdin");
            assert_eq!(
                got.get("schema").map(|s| json_text(s)),
                want.get("schema").map(|s| json_text(s)),
                "{at}: schema file"
            );
            let (mut want_home, mut want_links) = (lines(&want["home"]), lines(&want["links"]));
            // The record's own state in the user's home.
            want_home.retain(|entry| !entry.contains(".codex-judge"));
            if provider == "codex" {
                // Codex's login, which the record kept beside its empty home.
                want_home.extend(["./.codex".to_string(), "./.codex/auth.json".to_string()]);
                want_links.push("./.codex/auth.json -> <TMP>/home/.codex/auth.json".into());
                want_home.sort();
            }
            assert_eq!(lines(&got["home"]), want_home, "{at}: home");
            assert_eq!(lines(&got["links"]), want_links, "{at}: links");
            let parts =
                |call: &BTreeMap<String, String>| -> Vec<String> { call.keys().cloned().collect() };
            assert_eq!(parts(got), parts(&want), "{at}: parts recorded");
        }

        // An isolated home is gone once its run ends.
        let left: Vec<String> = std::fs::read_dir(&tmp)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("eevee-home-"))
            .collect();
        assert!(left.is_empty(), "{name}: {left:?} left");
        compared.push(name.to_string());
    }
    // Every Claude and Codex scenario ran.
    assert_eq!(compared.len(), 8, "{compared:?}");
}
