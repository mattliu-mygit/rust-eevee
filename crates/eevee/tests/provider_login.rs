//! Provider placements and secret logins: each CLI's provider secret, the hosts its environment
//! may reach, the script that writes its login from the secret, and the refusals of a login that
//! doesn't fit its placement.

mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use eevee::error::Kind;
use eevee::registry::Cli;
use eevee::spec::{
    Additions, Agent, ClaudeOptions, Level, Login, Placement, Profile, ProviderPlacement, RunSpec,
    Settings,
};
use eevee_sandbox::client::Provider;
use eevee_sandbox::spawn::Spawn;
use support::{Folder, stand_in};

const ALL: [Cli; 4] = [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor];

#[test]
fn each_cli_names_its_secret_and_hosts() {
    let secrets: Vec<&str> = ALL.iter().map(|cli| cli.secret()).collect();
    assert_eq!(
        secrets,
        [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CODEX_AUTH_JSON",
            "DEVIN_CREDS",
            "CURSOR_API_KEY"
        ]
    );

    // A home with no stored logins: each CLI's own hosts only.
    let home = Folder::new("hosts-home");
    let hosts = |cli: Cli| cli.hosts(home.path()).unwrap();
    assert_eq!(hosts(Cli::Claude), ["api.anthropic.com"]);
    assert_eq!(hosts(Cli::Codex), ["api.openai.com", "chatgpt.com"]);
    assert_eq!(hosts(Cli::Devin), ["api.devin.ai", "app.devin.ai"]);
    assert_eq!(
        hosts(Cli::Cursor),
        ["api2.cursor.sh", "api2direct.cursor.sh"]
    );
}

#[test]
fn devin_hosts_include_its_logins_servers() {
    let home = Folder::new("devin-login-home");
    let login = home.path().join(".local/share/devin");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(
        login.join("credentials.toml"),
        "[auth]\n\
         token = \"https://ignored.example.net/not-a-real-token\"\n\
         api_server_url = \"https://devin.example.com/api/v1\"\n\
         devin_webapp_host = app.example.com\n\
         devin_api_url = 'https://API.example.org:8443/path?x=1'\n\
         api_server_url = \"https://api.devin.ai\"\n\
         devin_api_url = \"not a host\"\n\
         other_url = \"https://other.example.com\"\n",
    )
    .unwrap();
    assert_eq!(
        Cli::Devin.hosts(home.path()).unwrap(),
        [
            "api.devin.ai",
            "app.devin.ai",
            "devin.example.com",
            "app.example.com",
            "api.example.org",
        ]
    );
    // Only Devin's login names servers; the other CLIs' hosts don't read it.
    assert_eq!(
        Cli::Codex.hosts(home.path()).unwrap(),
        ["api.openai.com", "chatgpt.com"]
    );
    assert_eq!(
        Cli::Claude.hosts(home.path()).unwrap(),
        ["api.anthropic.com"]
    );
}

#[test]
fn devin_hosts_fail_on_a_login_that_cant_be_read() {
    // Only a missing login means no extra hosts; one that exists but can't be read is an error
    // naming it, rather than an allowlist missing the servers it names.
    for (name, write) in [
        (
            "not-utf8",
            (|path: &Path| std::fs::write(path, [0xff, 0xfe, 0x00]).unwrap()) as fn(&Path),
        ),
        ("a-folder", |path: &Path| {
            std::fs::create_dir_all(path).unwrap()
        }),
    ] {
        let home = Folder::new(name);
        let login = home.path().join(".local/share/devin/credentials.toml");
        std::fs::create_dir_all(login.parent().unwrap()).unwrap();
        write(&login);
        let error = Cli::Devin.hosts(home.path()).unwrap_err();
        assert_eq!(error.kind, Kind::Failed, "{name}: {error}");
        assert!(
            error.message.contains(&login.display().to_string()),
            "{name}: {error}"
        );
        // The other CLIs don't read it.
        Cli::Codex.hosts(home.path()).unwrap();
    }
}

/// A stand-in provider: answers `initialize`, then waits for its stdin to close. Nothing else is
/// called in these tests.
fn stand_in_provider(folder: &Folder) -> Arc<Provider> {
    let script = stand_in(
        &folder.bin(),
        "provider",
        r#"read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
printf '{"jsonrpc":"2.0","id":%s,"result":{"contract_versions":[1],"capabilities":{"snapshots":false,"network_allowlist":true,"services":false,"stdin":true,"max_lifetime_seconds":3600,"max_cpu":null,"max_memory":null}}}\n' "$id"
cat >/dev/null"#,
    );
    let command = [script.display().to_string()];
    Arc::new(Provider::spawn(&command, &serde_json::json!({}), &[]).unwrap())
}

fn placement(provider: &Arc<Provider>, labels: &[(&str, &str)]) -> Placement {
    Placement::Provider(ProviderPlacement {
        provider: Arc::clone(provider),
        image: "registry.example.com/agents:1".into(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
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
    })
}

fn spec(workdir: &Path, level: Level, placement: Placement, login: Login) -> RunSpec {
    RunSpec {
        agent: Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        },
        profile: Profile {
            level,
            settings: match level {
                Level::Ask | Level::Auto | Level::Full => Settings::User,
                _ => Settings::None,
            },
            folders: Vec::new(),
            network: true,
            web: false,
            effort: None,
            keep_session: level == Level::Ask,
        },
        workdir: workdir.to_path_buf(),
        placement,
        login,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(60),
        transcript_dir: workdir.with_file_name("transcripts"),
        allow_full_locally: false,
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    }
}

fn refusal(spec: &RunSpec) -> String {
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    error.message
}

#[test]
fn mismatched_login_and_placement_are_refused() {
    let folder = Folder::new("placements");
    let workdir = folder.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let provider = stand_in_provider(&folder);
    let on_provider = || placement(&provider, &[("team", "agents")]);

    // A secret login exists only in a provider's environment.
    let message = refusal(&spec(
        &workdir,
        Level::None,
        Placement::Local,
        Login::Secret,
    ));
    assert!(
        message.contains("secret login needs a provider placement"),
        "{message}"
    );

    // A provider's environment can't reach the login stored on this machine.
    let message = refusal(&spec(&workdir, Level::None, on_provider(), Login::Stored));
    assert!(
        message.contains("provider placement needs a secret login"),
        "{message}"
    );

    // Matched: both pass, and level full needs no opt-in on a provider.
    spec(&workdir, Level::None, Placement::Local, Login::Stored)
        .check()
        .unwrap();
    spec(&workdir, Level::None, on_provider(), Login::Secret)
        .check()
        .unwrap();
    spec(&workdir, Level::Full, on_provider(), Login::Secret)
        .check()
        .unwrap();

    // A label that breaks the contract's rule is refused, naming it.
    for (key, value) in [("team", "agents-"), ("te am", "agents"), ("team", "")] {
        let bad = spec(
            &workdir,
            Level::None,
            placement(&provider, &[("job", "rate"), (key, value)]),
            Login::Secret,
        );
        let message = refusal(&bad);
        assert!(message.contains(&format!("{key:?}")), "{message}");
    }

    // Hosts widen a provider environment's allowlist; a local run has none, so it ignores them,
    // and a product keeps one `Additions` for both placements.
    let mut local = spec(&workdir, Level::None, Placement::Local, Login::Stored);
    local.additions.hosts = vec!["pypi.org".into()];
    local.check().unwrap();
    let mut remote = spec(&workdir, Level::None, on_provider(), Login::Secret);
    remote.additions.hosts = vec!["pypi.org".into(), "files.pythonhosted.org".into()];
    remote.check().unwrap();

    // Each host is a plain host name, as the allowlist takes it: anything else is refused on a
    // provider, naming it.
    for host in [
        "https://pypi.org",
        "pypi.org:443",
        "pypi.org/simple",
        "*.example.com",
        "localhost",
        "PyPI.org",
        "pypi..org",
        ".pypi.org",
        "-pypi.org",
        "",
    ] {
        let mut bad = spec(&workdir, Level::None, on_provider(), Login::Secret);
        bad.additions.hosts = vec!["pypi.org".into(), host.into()];
        let message = refusal(&bad);
        assert!(
            message.contains("additions.hosts") && message.contains(&format!("{host:?}")),
            "{host}: {message}"
        );
    }

    // A custom ACP agent has no secret to sign in with.
    let mut acp = spec(&workdir, Level::Ask, on_provider(), Login::Secret);
    acp.agent = Agent::Acp {
        command: vec!["my-agent".into()],
        env: BTreeMap::new(),
    };
    acp.profile.web = true;
    let message = refusal(&acp);
    assert!(message.contains("ACP agent"), "{message}");
}

/// The variables a script reads: every `$NAME` and `${NAME...}`.
fn variables(script: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = script;
    while let Some(at) = rest.find('$') {
        rest = &rest[at + 1..];
        let name: String = rest
            .trim_start_matches('{')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

#[test]
fn login_scripts_read_only_the_environment_variable() {
    assert_eq!(Cli::Claude.login_script(), None);
    assert_eq!(Cli::Cursor.login_script(), None);

    // A value with what a careless script would mangle: quotes, a newline, `%`, a backslash.
    let fake = "{\"token\": \"fake-'value' %s \\n\"}\nsecond line";
    for (cli, home_var, file) in [
        (Cli::Codex, "CODEX_HOME", "codex/auth.json"),
        (
            Cli::Devin,
            "HOME",
            "home/.local/share/devin/credentials.toml",
        ),
    ] {
        let script = cli.login_script().unwrap();
        // It reads its secret by name and where the file goes, nothing else, and holds no
        // literal secret of any CLI's.
        let mut read = variables(script);
        read.sort();
        let mut expected = vec![cli.secret().to_string(), home_var.to_string()];
        expected.sort();
        assert_eq!(read, expected, "{cli:?}: {script}");
        assert!(!script.contains(fake));
        for other in ALL.iter().filter(|other| **other != cli) {
            assert!(!script.contains(other.secret()), "{cli:?}: {script}");
        }

        let folder = Folder::new("login-script");
        let root = folder.path();
        let output = Command::new("sh")
            .args(["-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("CODEX_HOME", root.join("codex"))
            .env(cli.secret(), fake)
            .current_dir(root)
            .output_locked()
            .unwrap();
        assert!(output.status.success(), "{cli:?}: {output:?}");
        let printed = [output.stdout, output.stderr].concat();
        assert!(
            printed.is_empty(),
            "{cli:?}: {}",
            String::from_utf8_lossy(&printed)
        );

        // Nothing but the login file was written: list every file under the folder.
        let mut files = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.push(path.strip_prefix(root).unwrap().to_path_buf());
                }
            }
        }
        assert_eq!(files, [PathBuf::from(file)], "{cli:?}");

        let written = root.join(file);
        assert_eq!(std::fs::read_to_string(&written).unwrap(), fake, "{cli:?}");
        let mode = std::fs::metadata(&written).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{cli:?}: {mode:o}");

        // Without its secret it fails rather than write an empty login.
        let missing = Folder::new("login-script-missing");
        let output = Command::new("sh")
            .args(["-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", missing.path().join("home"))
            .env("CODEX_HOME", missing.path().join("codex"))
            .output_locked()
            .unwrap();
        assert!(!output.status.success(), "{cli:?}");
        assert!(!missing.path().join(file).exists(), "{cli:?}");
    }
}

/// Runs Codex's login script with `secret` in a folder of its own: whether it succeeded, what it
/// printed, and the `auth.json` it left, if any.
fn codex_login(secret: &str) -> (Option<i32>, Vec<u8>, Option<String>) {
    let folder = Folder::new("codex-login");
    let output = Command::new("sh")
        .args(["-c", Cli::Codex.login_script().unwrap()])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("CODEX_HOME", folder.path().join("codex"))
        .env("CODEX_AUTH_JSON", secret)
        .current_dir(folder.path())
        .output_locked()
        .unwrap();
    let written = std::fs::read_to_string(folder.path().join("codex/auth.json")).ok();
    (
        output.status.code(),
        [output.stdout, output.stderr].concat(),
        written,
    )
}

#[test]
fn codexs_login_step_empties_the_refresh_token() {
    // As JSON writes it compactly, with escapes in the token, and as Codex writes it, pretty.
    let compact = r#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"id-1","access_token":"access-1","refresh_token":"rt-\"quoted\\-1","account_id":"acct-1"},"last_refresh":"2026-12-01T00:00:00Z"}"#;
    let pretty = "{\n  \"auth_mode\": \"chatgpt\",\n  \"tokens\": {\n    \"access_token\": \
                  \"access-2\",\n    \"refresh_token\" :\n      \"rt-2\"\n  }\n}";
    for secret in [compact, pretty] {
        let (code, printed, written) = codex_login(secret);
        assert_eq!(code, Some(0), "{}", String::from_utf8_lossy(&printed));
        assert!(printed.is_empty(), "{}", String::from_utf8_lossy(&printed));
        let written = written.unwrap();
        assert!(!written.contains("rt-"), "{written}");
        let login: serde_json::Value = serde_json::from_str(&written).unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(secret).unwrap();
        expected["tokens"]["refresh_token"] = "".into();
        assert_eq!(login, expected, "everything but the refresh token is kept");
    }

    // An API-key login, and one already without a refresh token, are written as they are.
    for secret in [
        r#"{"OPENAI_API_KEY":"sk-test-key-1234","tokens":null}"#,
        r#"{"tokens": {"access_token": "access-3", "refresh_token": ""}}"#,
    ] {
        let (code, _, written) = codex_login(secret);
        assert_eq!(code, Some(0));
        assert_eq!(written.as_deref(), Some(secret));
    }

    // A refresh token in a form it doesn't empty fails the step, leaving no login.
    let (code, printed, written) =
        codex_login(r#"{"tokens": {"refresh_token": ["rt-4"], "access_token": "access-4"}}"#);
    assert_eq!(code, Some(3));
    assert!(printed.is_empty(), "{}", String::from_utf8_lossy(&printed));
    assert_eq!(written, None);

    // Any other failure keeps its own status, so it isn't told as a refresh token's: here a
    // `PATH` without `perl`.
    let folder = Folder::new("codex-login-no-perl");
    let bin = folder.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for tool in ["mkdir", "rm"] {
        std::os::unix::fs::symlink(Path::new("/bin").join(tool), bin.join(tool)).unwrap();
    }
    let output = Command::new("/bin/sh")
        .args(["-c", Cli::Codex.login_script().unwrap()])
        .env_clear()
        .env("PATH", &bin)
        .env("CODEX_HOME", folder.path().join("codex"))
        .env("CODEX_AUTH_JSON", "{}")
        .current_dir(folder.path())
        .output_locked()
        .unwrap();
    assert_eq!(output.status.code(), Some(127), "{output:?}");
    assert!(!folder.path().join("codex/auth.json").exists());
}
