//! A provider run's test world: stand-in CLIs, the fake provider behind the provider double
//! `tests/fixtures/provider-proxy`, which records every message each way and injects faults, and
//! the logins the fake holds as secrets. Only the tests that start the fake provider (feature
//! `fake`) include it, as `#[path = "support/provider.rs"] mod provider;`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee::error::Error;
use eevee::events::Event;
use eevee::once::{Outcome, run_once};
use eevee::spec::{
    Agent, ClaudeOptions, CodexOptions, DevinOptions, Level, Login, Placement, ProviderPlacement,
    RunSpec, SNAPSHOT_FOLDER,
};
use eevee_sandbox::client::Provider;
use eevee_sandbox::types::{CreateRequest, EnvironmentDefinition, Network, Resources, SnapshotId};
use serde_json::{Value, json};

use crate::support::kill::gone;
use crate::support::{Folder, stand_in};
use eevee_os::spawn::Spawn;

pub const IMAGE: &str = "registry.example.com/agents:1";

/// The spec's provider placement, to change a field of it.
pub fn placement(spec: &mut RunSpec) -> &mut ProviderPlacement {
    match &mut spec.placement {
        Placement::Provider(placement) => placement,
        _ => panic!("the spec isn't on a provider"),
    }
}

/// Claude's login, as the provider holds it.
pub const CLAUDE_SECRET: &str = "claude-oauth-secret-value-1234";
/// Codex's tokens in its login, and the access token it refreshes to during the run.
pub const CODEX_TOKENS: [&str; 4] = [
    "eyJhbGciOi.id-token-part.sig1",
    "access-token-value-5678",
    "refresh-token-value-9012",
    "acct-0000-1111-2222",
];
pub const CODEX_REFRESHED: &str = "refreshed-access-token-3456";
/// Devin's API key in its login.
pub const DEVIN_TOKEN: &str = "devin-api-key-secret-7777";
/// A secret besides the logins (`ProviderPlacement::secrets`), as the provider holds it.
pub const GH_SECRET: &str = "gh-token-secret-value-4242";

/// Codex's login, the text of its `auth.json`.
pub fn codex_secret() -> String {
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

/// Codex's `auth.json` as the login step writes it from [`codex_secret`]: its refresh token
/// emptied.
pub fn codex_login_written() -> String {
    codex_secret().replace(
        &format!("\"refresh_token\":\"{}\"", CODEX_TOKENS[2]),
        "\"refresh_token\": \"\"",
    )
}

/// Devin's login, the text of its `credentials.toml`.
pub fn devin_secret() -> String {
    format!("devin_api_key = \"{DEVIN_TOKEN}\"\napi_server_url = \"https://devin.example.com\"\n")
}

/// Every secret value and token the tests' logins hold, and the other secret's, none of which
/// may reach eevee.
pub fn secrets() -> Vec<String> {
    let mut all = vec![CLAUDE_SECRET.to_string(), codex_secret(), devin_secret()];
    all.extend(CODEX_TOKENS.map(String::from));
    all.extend([
        CODEX_REFRESHED.to_string(),
        DEVIN_TOKEN.to_string(),
        GH_SECRET.to_string(),
    ]);
    all
}

pub fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

pub use crate::support::session::python;

/// A temporary folder holding the stand-ins' `bin/`, a workdir, the transcripts, the fake's
/// state, and the provider double's logs. Dropping it, even as a test panics, stops every
/// provider double it started and the fake behind each ([`stop_providers`]), which a run may
/// still hold, such as one whose environment's delete goes on after it, and fails the test
/// when any is still running after that.
pub struct World {
    pub folder: Folder,
    /// Where the test's sockets on this machine go: a short path, whatever `TMPDIR` says.
    pub sockets: Folder,
}

impl World {
    pub fn new(name: &str) -> World {
        let folder = Folder::new(name);
        for sub in ["work", "transcripts", "state", "log"] {
            std::fs::create_dir_all(folder.path().join(sub)).unwrap();
        }
        World {
            folder,
            sockets: Folder::short(),
        }
    }

    /// The path of a socket `name` on this machine, short enough to listen at.
    pub fn socket(&self, name: &str) -> PathBuf {
        self.sockets.path().join(name)
    }

    pub fn path(&self) -> &Path {
        self.folder.path()
    }

    pub fn bin(&self) -> PathBuf {
        self.folder.bin()
    }

    pub fn workdir(&self) -> PathBuf {
        self.path().join("work")
    }

    /// Writes the stand-in `name` running `body`, with `$dir` the test's folder.
    pub fn stand_in(&self, name: &str, body: &str) {
        stand_in(
            &self.bin(),
            name,
            &format!("dir='{}'\n{body}", self.path().display()),
        );
    }

    /// The fake provider behind the provider double, with `faults` (`PROXY_FAULTS`), holding
    /// every CLI's login as a secret, and `capabilities` overriding the fake's.
    pub fn provider_with(&self, faults: Value, capabilities: Value) -> Arc<Provider> {
        self.provider_holding(faults, capabilities, &codex_secret())
    }

    /// The fake provider behind the provider double, its Codex secret `codex_login`.
    pub fn provider_with_codex_login(&self, codex_login: &str) -> Arc<Provider> {
        self.provider_holding(json!([]), json!({}), codex_login)
    }

    fn provider_holding(
        &self,
        faults: Value,
        capabilities: Value,
        codex_login: &str,
    ) -> Arc<Provider> {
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
            // `/sbin` for macOS's `sha256sum`, which a session's save runs there.
            (
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin().display()),
            ),
            (
                "FAKE_PROVIDER_SECRET_CLAUDE_CODE_OAUTH_TOKEN",
                CLAUDE_SECRET.to_string(),
            ),
            (
                "FAKE_PROVIDER_SECRET_CODEX_AUTH_JSON",
                codex_login.to_string(),
            ),
            ("FAKE_PROVIDER_SECRET_DEVIN_CREDS", devin_secret()),
            (
                "FAKE_PROVIDER_SECRET_CURSOR_API_KEY",
                "cursor-api-key-secret-5555".to_string(),
            ),
            ("FAKE_PROVIDER_SECRET_GH_TOKEN", GH_SECRET.to_string()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();
        Arc::new(Provider::spawn(&command, &json!({}), &env).unwrap())
    }

    pub fn provider(&self) -> Arc<Provider> {
        self.provider_with(json!([]), json!({}))
    }

    /// A provider stand-in that only answers `initialize`, with the fake's capabilities, and
    /// answers every later request `invalid`, after writing it to `log/idle.log`
    /// ([`World::idle_requests`]): for a run refused before it asks the provider anything. It
    /// exits once the client closes its stdin, as the client's drop does.
    pub fn idle_provider(&self) -> Arc<Provider> {
        let script = r#"log=$0
IFS= read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
printf '{"jsonrpc":"2.0","id":%s,"result":{"contract_versions":[1],"capabilities":{"snapshots":true,"network_allowlist":true,"services":true,"stdin":true,"max_lifetime_seconds":86400,"max_cpu":null,"max_memory":null}}}\n' "$id"
while IFS= read -r line; do
    printf '%s\n' "$line" >>"$log"
    id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"the stand-in runs nothing","data":{"kind":"invalid"}}}\n' "$id"
done"#;
        let log = self.path().join("log/idle.log").display().to_string();
        let command = ["/bin/sh".to_string(), "-c".into(), script.into(), log];
        Arc::new(Provider::spawn(&command, &json!({}), &[]).unwrap())
    }

    /// Every request an [`World::idle_provider`] got after `initialize`.
    pub fn idle_requests(&self) -> String {
        std::fs::read_to_string(self.path().join("log/idle.log")).unwrap_or_default()
    }

    /// A spec for `agent` at `level` with `settings: none` on `provider`, labelled `team`.
    pub fn spec(&self, agent: Agent, level: Level, provider: &Arc<Provider>) -> RunSpec {
        let mut spec = crate::support::spec(agent, self.path());
        spec.profile.level = level;
        spec.placement = Placement::Provider(ProviderPlacement {
            provider: Arc::clone(provider),
            image: IMAGE.into(),
            labels: BTreeMap::from([("team".to_string(), "agents".to_string())]),
            cpu: "2".into(),
            memory: "4Gi".into(),
            read_only: Vec::new(),
            mounts: Vec::new(),
            outputs: Vec::new(),
            from_snapshot: None,
            environment: None,
            setup_timeout: eevee::spec::DEFAULT_SETUP_TIMEOUT,
            start_in: None,
            session: None,
            idle: None,
            secrets: Vec::new(),
        });
        spec.login = Login::Secret;
        spec
    }

    /// Every message the client sent, in order.
    pub fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path().join("log/requests.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The params of every request of `method`.
    pub fn sent(&self, method: &str) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|request| request["method"] == method)
            .map(|request| request["params"].clone())
            .collect()
    }

    /// The params of every `exec` of eevee's own step `name` ([`step_of`]), in order.
    pub fn steps(&self, name: &str) -> Vec<Value> {
        (self.sent("exec").into_iter())
            .filter(|exec| step_of(exec) == Some(name))
            .collect()
    }

    /// Every message either way, each followed by its base64 fields decoded.
    pub fn messages(&self) -> String {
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
    pub fn transcripts(&self) -> String {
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
    pub fn environments(&self) -> Vec<String> {
        std::fs::read_dir(self.path().join("state/envs"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// Asserts no message and no transcript file holds any login's secret or token.
    #[track_caller]
    pub fn assert_no_secret(&self) {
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

impl Drop for World {
    fn drop(&mut self) {
        let left = stop_providers(&self.path().join("log/pids"));
        if !left.is_empty() && !std::thread::panicking() {
            panic!("the provider double left processes running: {left:?}");
        }
    }
}

/// The name of eevee's own step an `exec`'s params run (its `EEVEE_STEP` variable), such as
/// `login` or `redact`; `None` for the CLI's command and the product's commands. Tests find a
/// step by its name, never by its interpreter or its arguments' positions, so a rewritten
/// script still finds its test.
pub fn step_of(exec: &Value) -> Option<&str> {
    exec["env"]["EEVEE_STEP"].as_str()
}

/// Stops each provider double in `pids` (the proxy's `$PROXY_LOG/pids`: its pid and the fake's
/// on each line) by SIGTERM, which makes it close the fake's stdin, so the fake stops its
/// commands and exits; waits up to 10 seconds for both; kills what is left; and returns it.
pub fn stop_providers(pids: &Path) -> Vec<i32> {
    let pids: Vec<i32> = std::fs::read_to_string(pids)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect();
    for pair in pids.chunks(2) {
        // SAFETY: as in `alive`.
        unsafe { libc::kill(pair[0], libc::SIGTERM) };
    }
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|&pid| !gone(pid)) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left: Vec<i32> = pids.into_iter().filter(|&pid| !gone(pid)).collect();
    for &pid in &left {
        // SAFETY: as in `alive`.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    left
}

pub fn claude() -> Agent {
    Agent::Claude {
        model: Some("claude-model".into()),
        options: ClaudeOptions::default(),
    }
}

pub fn codex() -> Agent {
    Agent::Codex {
        model: Some("codex-model".into()),
        options: CodexOptions {
            skip_git_repo_check: true,
            ..CodexOptions::default()
        },
    }
}

pub fn devin() -> Agent {
    Agent::Devin {
        model: Some("devin-model".into()),
        options: DevinOptions::default(),
    }
}

/// Runs `spec` on `prompt`, and returns its result and the events it sent.
pub fn run(spec: &RunSpec, prompt: &str) -> (Result<Outcome, Error>, Vec<Event>) {
    run_cancelled(spec, prompt, &AtomicBool::new(false))
}

pub fn run_cancelled(
    spec: &RunSpec,
    prompt: &str,
    cancel: &AtomicBool,
) -> (Result<Outcome, Error>, Vec<Event>) {
    let (sender, receiver) = mpsc::channel();
    let result = run_once(spec, prompt, cancel, Some(&sender));
    drop(sender);
    (result, receiver.iter().collect())
}

/// The variable naming the test a [`hermetic`] child runs.
pub const CHILD_VAR: &str = "EEVEE_PROVIDER_RUN_TEST";

/// Whether this process runs the test `name`'s body: in a child test process started for it,
/// yes; otherwise it starts that child, with this process's `PATH` and `TMPDIR`, a `HOME` of its
/// own holding a Devin login that names a server of its own, asserts it passed, and says no.
pub fn hermetic(name: &str) -> bool {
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
        .output_locked()
        .unwrap();
    assert!(
        child.status.success(),
        "{name}: {}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    false
}

/// Makes a setup environment whose `install` fills the snapshot's folder, snapshots it, and
/// deletes it: the snapshot's id.
pub fn snapshot_of(provider: &Provider, install: &str) -> String {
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

/// The create request a product makes for its own environment from `spec`'s snapshot
/// (`ProviderPlacement::environment`), as Whooper builds it: the placement's image and
/// resources, the snapshot's folder as its workdir, the CLI's hosts and the spec's, the CLI's
/// login secret and the placement's others, and its labels, living `lifetime_seconds`.
pub fn products_request(spec: &RunSpec, lifetime_seconds: u64) -> CreateRequest {
    let Placement::Provider(placement) = &spec.placement else {
        panic!("a product's environment is on a provider")
    };
    let cli = match spec.agent {
        Agent::Claude { .. } => eevee::registry::Cli::Claude,
        Agent::Codex { .. } => eevee::registry::Cli::Codex,
        Agent::Devin { .. } => eevee::registry::Cli::Devin,
        Agent::Cursor { .. } => eevee::registry::Cli::Cursor,
        Agent::Acp { .. } => panic!("an ACP agent runs only as a session"),
    };
    let home = spec.parent_env.as_ref().and_then(|env| env.get("HOME"));
    let mut hosts = cli
        .hosts(Path::new(home.map_or("/nonexistent", String::as_str)))
        .unwrap();
    hosts.extend(spec.additions.hosts.iter().cloned());
    CreateRequest {
        definition: EnvironmentDefinition {
            image: placement.image.clone(),
            install: None,
            workdir: SNAPSHOT_FOLDER.into(),
            resources: Resources {
                cpu: placement.cpu.clone(),
                memory: placement.memory.clone(),
            },
            lifetime_seconds,
            network: Network::Allow { hosts },
            secrets: std::iter::once(cli.secret().to_string())
                .chain(placement.secrets.iter().cloned())
                .collect(),
            services: None,
        },
        labels: placement.labels.clone(),
        idempotency_key: format!("products-{}", placement.from_snapshot.clone().unwrap()),
        from_snapshot: placement.from_snapshot.clone().map(SnapshotId),
    }
}
