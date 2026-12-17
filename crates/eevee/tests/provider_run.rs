//! `run_once` on a provider: the run's environment is created with the CLI's hosts and login
//! secret and the caller's labels, the login is written from the secret, the run's files are put
//! at `/tmp/eevee-run-<random>`, the CLI runs, and everything the run reads back comes only
//! through the redaction step's output, without the login; the environment is deleted on every
//! path, and a provider's passing errors are retried.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`, which records
//! every message each way and injects faults. The fake runs commands on this machine with its
//! paths and maps only `cwd`, `put`, and `get` into the environment's root, so the stand-in CLIs
//! read and write the environment's files under `$FAKE_PROVIDER_ROOT`.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee::error::{Error, Kind};
use eevee::events::Event;
use eevee::once::{Outcome, run_once};
use eevee::spec::{
    Additions, Agent, ClaudeOptions, CodexOptions, DevinOptions, Level, Login, Placement, Profile,
    ProviderPlacement, RunSpec, Settings,
};
use eevee_sandbox::client::Provider;
use eevee_sandbox::error::ErrorKind;
use serde_json::{Value, json};
use support::{Folder, stand_in};

const IMAGE: &str = "registry.example.com/agents:1";

/// Claude's login, as the provider holds it.
const CLAUDE_SECRET: &str = "claude-oauth-secret-value-1234";
/// Codex's tokens in its login, and the access token it refreshes to during the run.
const CODEX_TOKENS: [&str; 4] = [
    "eyJhbGciOi.id-token-part.sig1",
    "access-token-value-5678",
    "refresh-token-value-9012",
    "acct-0000-1111-2222",
];
const CODEX_REFRESHED: &str = "refreshed-access-token-3456";
/// Devin's API key in its login.
const DEVIN_TOKEN: &str = "devin-api-key-secret-7777";

/// Codex's login, the text of its `auth.json`.
fn codex_secret() -> String {
    json!({
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": CODEX_TOKENS[0],
            "access_token": CODEX_TOKENS[1],
            "refresh_token": CODEX_TOKENS[2],
            "account_id": CODEX_TOKENS[3],
        },
        "last_refresh": "2026-12-01T00:00:00Z",
    })
    .to_string()
}

/// Devin's login, the text of its `credentials.toml`.
fn devin_secret() -> String {
    format!("devin_api_key = \"{DEVIN_TOKEN}\"\napi_server_url = \"https://devin.example.com\"\n")
}

/// Every secret value and token the tests' logins hold, none of which may reach eevee.
fn secrets() -> Vec<String> {
    let mut all = vec![CLAUDE_SECRET.to_string(), codex_secret(), devin_secret()];
    all.extend(CODEX_TOKENS.map(String::from));
    all.extend([CODEX_REFRESHED.to_string(), DEVIN_TOKEN.to_string()]);
    all
}

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

/// The `python3` on this process's `PATH`, which runs the provider double.
fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

/// A temporary folder holding the stand-ins' `bin/`, a workdir, the transcripts, the fake's
/// state, and the provider double's logs.
struct World {
    folder: Folder,
}

impl World {
    fn new(name: &str) -> World {
        let folder = Folder::new(name);
        for sub in ["work", "transcripts", "state", "log"] {
            std::fs::create_dir_all(folder.path().join(sub)).unwrap();
        }
        World { folder }
    }

    fn path(&self) -> &Path {
        self.folder.path()
    }

    fn bin(&self) -> PathBuf {
        self.folder.bin()
    }

    fn workdir(&self) -> PathBuf {
        self.path().join("work")
    }

    /// Writes the stand-in `name` running `body`, with `$dir` the test's folder.
    fn stand_in(&self, name: &str, body: &str) {
        stand_in(
            &self.bin(),
            name,
            &format!("dir='{}'\n{body}", self.path().display()),
        );
    }

    /// The fake provider behind the provider double, with `faults` (`PROXY_FAULTS`), holding
    /// every CLI's login as a secret, and `capabilities` overriding the fake's.
    fn provider_with(&self, faults: Value, capabilities: Value) -> Arc<Provider> {
        let command = [
            python().display().to_string(),
            fixture("provider-proxy").display().to_string(),
        ];
        let env: Vec<(String, String)> = [
            (
                "PROXY_TARGET",
                env!("CARGO_BIN_EXE_eevee-fake-provider").to_string(),
            ),
            ("PROXY_LOG", self.path().join("log").display().to_string()),
            ("PROXY_FAULTS", faults.to_string()),
            (
                "FAKE_PROVIDER_STATE",
                self.path().join("state").display().to_string(),
            ),
            ("FAKE_PROVIDER_CAPABILITIES", capabilities.to_string()),
            ("PATH", format!("{}:/usr/bin:/bin", self.bin().display())),
            (
                "FAKE_PROVIDER_SECRET_CLAUDE_CODE_OAUTH_TOKEN",
                CLAUDE_SECRET.to_string(),
            ),
            ("FAKE_PROVIDER_SECRET_CODEX_AUTH_JSON", codex_secret()),
            ("FAKE_PROVIDER_SECRET_DEVIN_CREDS", devin_secret()),
            (
                "FAKE_PROVIDER_SECRET_CURSOR_API_KEY",
                "cursor-api-key-secret-5555".to_string(),
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();
        Arc::new(Provider::spawn(&command, &json!({}), &env).unwrap())
    }

    fn provider(&self) -> Arc<Provider> {
        self.provider_with(json!([]), json!({}))
    }

    /// A spec for `agent` at `level` with `settings: none` on `provider`, labelled `team`.
    fn spec(&self, agent: Agent, level: Level, provider: &Arc<Provider>) -> RunSpec {
        RunSpec {
            agent,
            profile: Profile {
                level,
                settings: Settings::None,
                folders: Vec::new(),
                network: false,
                web: false,
                effort: None,
                keep_session: false,
            },
            workdir: self.workdir(),
            placement: Placement::Provider(ProviderPlacement {
                provider: Arc::clone(provider),
                image: IMAGE.into(),
                labels: BTreeMap::from([("team".to_string(), "agents".to_string())]),
                cpu: "2".into(),
                memory: "4Gi".into(),
            }),
            login: Login::Secret,
            additions: Additions::default(),
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(30),
            transcript_dir: self.path().join("transcripts"),
            allow_full_locally: false,
        }
    }

    /// Every message the client sent, in order.
    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path().join("log/requests.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The params of every request of `method`.
    fn sent(&self, method: &str) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|request| request["method"] == method)
            .map(|request| request["params"].clone())
            .collect()
    }

    /// Every message either way, each followed by its base64 fields decoded.
    fn messages(&self) -> String {
        fn decoded(value: &Value, into: &mut String) {
            match value {
                Value::Object(fields) => {
                    for (key, field) in fields {
                        if key.ends_with("base64")
                            && let Some(text) = field.as_str()
                        {
                            let bytes = BASE64.decode(text).unwrap();
                            into.push_str(&String::from_utf8_lossy(&bytes));
                            into.push('\n');
                        }
                        decoded(field, into);
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| decoded(item, into)),
                _ => {}
            }
        }
        let mut all = String::new();
        for log in ["requests.log", "responses.log"] {
            for line in std::fs::read_to_string(self.path().join("log").join(log))
                .unwrap_or_default()
                .lines()
            {
                all.push_str(line);
                all.push('\n');
                decoded(&serde_json::from_str(line).unwrap(), &mut all);
            }
        }
        all
    }

    /// Every file under the transcripts folder, as text.
    fn transcripts(&self) -> String {
        let mut all = String::new();
        let mut folders = vec![self.path().join("transcripts")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    all.push_str(&String::from_utf8_lossy(&std::fs::read(&path).unwrap()));
                }
            }
        }
        all
    }

    /// The fake's environments that still exist.
    fn environments(&self) -> Vec<String> {
        std::fs::read_dir(self.path().join("state/envs"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// Asserts no message and no transcript file holds any login's secret or token.
    #[track_caller]
    fn assert_no_secret(&self) {
        let (messages, transcripts) = (self.messages(), self.transcripts());
        for secret in secrets() {
            assert!(!messages.contains(&secret), "a message holds {secret:?}");
            assert!(
                !transcripts.contains(&secret),
                "a transcript holds {secret:?}"
            );
        }
    }
}

fn claude() -> Agent {
    Agent::Claude {
        model: Some("claude-model".into()),
        options: ClaudeOptions::default(),
    }
}

fn codex() -> Agent {
    Agent::Codex {
        model: Some("codex-model".into()),
        options: CodexOptions {
            skip_git_repo_check: true,
            ..CodexOptions::default()
        },
    }
}

fn devin() -> Agent {
    Agent::Devin {
        model: Some("devin-model".into()),
        options: DevinOptions::default(),
    }
}

/// Runs `spec` on `prompt`, and returns its result and the events it sent.
fn run(spec: &RunSpec, prompt: &str) -> (Result<Outcome, Error>, Vec<Event>) {
    run_cancelled(spec, prompt, &AtomicBool::new(false))
}

fn run_cancelled(
    spec: &RunSpec,
    prompt: &str,
    cancel: &AtomicBool,
) -> (Result<Outcome, Error>, Vec<Event>) {
    let (sender, receiver) = mpsc::channel();
    let result = run_once(spec, prompt, cancel, Some(&sender));
    drop(sender);
    (result, receiver.iter().collect())
}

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
        // caller's labels with the job, the run's timeout plus 5 minutes.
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
        assert_eq!(definition["lifetime_seconds"], 30 + 300);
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
        assert_eq!(exec["env"], json!({"HOME": format!("{root}/home")}));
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

/// A Codex stand-in that checks the login written from its secret, refreshes it as Codex does,
/// then prints its environment and both logins into its stream, its answer, and its stderr.
const CODEX_LEAKING: &str = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$CODEX_HOME/auth.json"
if ! printf %s "$CODEX_AUTH_JSON" | cmp -s - "$login"; then echo "no login at $login" >&2; exit 3; fi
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

/// A Devin stand-in that checks the login written from its secret, then writes its environment,
/// the login, and the login's key line into its export, and answers.
const DEVIN_LEAKING: &str = r#"root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
login="$root$HOME/.local/share/devin/credentials.toml"
if ! printf %s "$DEVIN_CREDS" | cmp -s - "$login"; then echo "no login at $login" >&2; exit 3; fi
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
    let provider = world.provider();
    let mut spec = world.spec(codex(), Level::Auto, &provider);
    if let Placement::Provider(placement) = &mut spec.placement {
        placement.labels.insert("job".into(), "rate".into());
    }
    let outcome = run(&spec, "Leak it.").0.unwrap();
    assert_eq!(outcome.answer, "answer [redacted] [redacted] [redacted]");
    let raw = std::fs::read_to_string(&outcome.transcript.raw).unwrap();
    assert!(raw.contains("env: CODEX_AUTH_JSON=[redacted]"), "{raw}");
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

/// The variable naming the test a [`hermetic`] child runs.
const CHILD_VAR: &str = "EEVEE_PROVIDER_RUN_TEST";

/// Whether this process runs the test `name`'s body: in a child test process started for it,
/// yes; otherwise it starts that child, with this process's `PATH` and `TMPDIR`, a `HOME` of its
/// own holding a Devin login that names a server of its own, asserts it passed, and says no.
fn hermetic(name: &str) -> bool {
    if std::env::var(CHILD_VAR).as_deref() == Ok(name) {
        return true;
    }
    let home = Folder::new(&format!("provider-run-user-{name}"));
    let login = home.path().join(".local/share/devin");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(
        login.join("credentials.toml"),
        "devin_api_key = \"the-users-own-key-never-sent\"\n\
         api_server_url = \"https://devin.example.com/api\"\n",
    )
    .unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads", "1"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", home.path())
        .env(CHILD_VAR, name)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{name}: {}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    false
}

#[test]
fn no_message_holds_devins_secret() {
    if !hermetic("no_message_holds_devins_secret") {
        return;
    }
    // Devin, whose login is TOML: its key is replaced in the export it wrote.
    let world = World::new("leak-devin");
    world.stand_in("devin", DEVIN_LEAKING);
    let provider = world.provider();
    let spec = world.spec(devin(), Level::None, &provider);
    let outcome = run(&spec, "Leak it.").0.unwrap();
    assert_eq!(outcome.answer, "the answer", "{outcome:?}");
    assert_eq!(outcome.session_id.as_deref(), Some("d1"));
    let export = std::fs::read_to_string(outcome.transcript.export.as_ref().unwrap()).unwrap();
    assert!(export.contains("DEVIN_CREDS=[redacted]"), "{export}");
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
        assert_eq!(error.kind, Kind::Failed, "{name}: {error}");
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
    // `no_response`; the run is retried in a new environment, and both are deleted.
    let world = World::new("deleted-dies");
    world.stand_in("claude", &replay);
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "kind": "no_response",
                "after_forwarding": true}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let outcome = run(&spec, "Go.").0.unwrap();
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");
    assert_eq!(world.sent("create").len(), 2);
    assert_eq!(world.sent("delete").len(), 2);
    assert!(world.environments().is_empty());

    // A provider process that dies mid-run: nothing can delete its environment any more, which
    // ends with its lifetime, the run's timeout plus 5 minutes; the run fails as the provider's.
    let world = World::new("deleted-provider-dies");
    world.stand_in("claude", "cat >/dev/null\nsleep 2");
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "kind": "no_response", "die": true}]),
        json!({}),
    );
    let spec = world.spec(claude(), Level::None, &provider);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Sandbox(ErrorKind::NoResponse), "{error}");
    let left = world.environments();
    assert_eq!(left.len(), 1, "{left:?}");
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
    assert_eq!(meta["definition"]["lifetime_seconds"], 30 + 300);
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

#[test]
fn provider_runs_refuse_what_they_cant_keep() {
    let world = World::new("refused");
    world.stand_in("claude", "cat >/dev/null");
    let provider = world.provider();
    let refusal = |spec: &RunSpec| {
        let error = run(spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        error.message
    };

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
    assert!(world.sent("create").is_empty(), "nothing was created");

    // Files over the contract's 64 MiB for one put.
    let world = World::new("refused-size");
    let provider = world.provider();
    let big = std::fs::File::create(world.workdir().join("big.bin")).unwrap();
    big.set_len(65 * 1024 * 1024).unwrap();
    let spec = world.spec(claude(), Level::None, &provider);
    let message = refusal(&spec);
    assert!(message.contains("64 MiB"), "{message}");
    assert!(world.sent("create").is_empty());

    // An environment that would outlive the provider's longest lifetime: 30 + 300 > 100.
    let world = World::new("refused-lifetime");
    let provider = world.provider_with(json!([]), json!({"max_lifetime_seconds": 100}));
    let spec = world.spec(claude(), Level::None, &provider);
    let message = refusal(&spec);
    assert!(
        message.contains("330") && message.contains("100"),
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
