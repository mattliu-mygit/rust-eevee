//! A caller's parent environment (`RunSpec::parent_env`): eevee filters it instead of this
//! process's environment, and its `HOME` is the user's home for everything eevee reads there
//! (stored logins, Devin's and Cursor's user settings), in `run_once` and in sessions.
//!
//! Each test runs in a child test process ([`hermetic`]) whose own environment holds a variable
//! no run may see, login variables of its own, and a decoy home with logins and settings of its
//! own, and whose `PATH` has no stand-ins: a run that read this process's environment or home
//! would show it. The stand-ins record their environment and what their home links to.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use eevee::once::run_once;
use eevee::session::Session;
use eevee::spec::{
    Additions, Agent, ClaudeOptions, CodexOptions, CursorOptions, DevinOptions, Level, Login,
    Placement, Profile, RunSpec, Settings,
};
use eevee_sandbox::spawn::Spawn;
use support::{Folder, stand_in};

/// The variable naming the test a child test process runs.
const CHILD_VAR: &str = "EEVEE_PARENT_ENV_TEST";
/// A variable only the child test process's own environment holds.
const PROCESS_ONLY: &str = "EEVEE_PROCESS_ONLY";
const PROCESS_VALUE: &str = "from-this-process";

/// The variable naming the `python3` that runs the session stand-ins, for a child whose `PATH`
/// is the system's alone.
const PYTHON_VAR: &str = "EEVEE_PARENT_ENV_PYTHON";
/// The only `PATH`, besides the stand-ins', a test gives a child or a run: the system's, which
/// holds no agent CLI, so no real CLI can start.
const SYSTEM_PATH: &str = "/usr/bin:/bin";

/// Whether this process runs the test `name`'s body: in a child test process started for it,
/// yes; otherwise it starts that child, with the system's `PATH`, this `TMPDIR`, a decoy `HOME`
/// holding logins and settings of its own, [`PROCESS_ONLY`], and login variables of its own,
/// asserts it passed, and says no.
fn hermetic(name: &str) -> bool {
    if std::env::var(CHILD_VAR).as_deref() == Ok(name) {
        return true;
    }
    let decoy = Folder::new(&format!("parent-env-decoy-{name}"));
    give_logins(decoy.path(), "decoy");
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads", "1"])
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env(PYTHON_VAR, python())
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", decoy.path())
        .env("USER", "process-user")
        .env(PROCESS_ONLY, PROCESS_VALUE)
        .env("CURSOR_API_KEY", "process-cursor-key")
        .env("CLAUDE_CONFIG_DIR", "/process/claude")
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

/// Gives `home` each CLI's stored login and settings, each naming `whose`.
fn give_logins(home: &Path, whose: &str) {
    let write = |path: &str, text: String| {
        let path = home.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(".codex/auth.json", format!("{{\"whose\": \"{whose}\"}}"));
    write(
        ".local/share/devin/credentials.toml",
        format!(
            "devin_api_key = \"{whose}-key\"\napi_server_url = \"https://{whose}.example.com\"\n"
        ),
    );
    write(
        ".config/devin/config.json",
        format!("{{\"whose\": \"{whose}\"}}"),
    );
    write(
        ".cursor/cli-config.json",
        format!("{{\"version\": 1, \"whose\": \"{whose}\"}}"),
    );
    write("Library/Keychains/login", whose.to_string());
}

/// The `python3` that runs the session stand-ins: in a child, the one its parent named; else the
/// one on this process's `PATH`.
fn python() -> PathBuf {
    if let Some(python) = std::env::var_os(PYTHON_VAR) {
        return PathBuf::from(python);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

/// A temporary folder holding the stand-ins' `bin/`, an empty workdir, the transcripts, the
/// stand-ins' records, and the user's home the parent environment names.
struct World {
    folder: Folder,
}

impl World {
    fn new(name: &str) -> World {
        let folder = Folder::new(name);
        for sub in ["work", "transcripts", "record", "home"] {
            std::fs::create_dir_all(folder.path().join(sub)).unwrap();
        }
        let world = World { folder };
        give_logins(&world.home(), "parent");
        world
    }

    fn home(&self) -> PathBuf {
        self.folder.path().join("home")
    }

    fn record(&self) -> PathBuf {
        self.folder.path().join("record")
    }

    /// Writes the stand-in `name` running `body`, with `$record` the record folder.
    fn stand_in(&self, name: &str, body: &str) {
        stand_in(
            &self.folder.bin(),
            name,
            &format!("record='{}'\n{body}", self.record().display()),
        );
    }

    /// The parent environment: the stand-ins first on its `PATH`, the user's home, essentials,
    /// login variables, and a secret no run may see.
    fn parent_env(&self) -> BTreeMap<String, String> {
        let path = format!("{}:{SYSTEM_PATH}", self.folder.bin().display());
        [
            ("PATH", path),
            ("HOME", self.home().display().to_string()),
            ("USER", "parent-user".into()),
            ("LANG", "C".into()),
            ("GH_TOKEN", "parent-gh-secret".into()),
            ("CURSOR_API_KEY", "parent-cursor-key".into()),
            ("CLAUDE_CONFIG_DIR", "/parent/claude".into()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
    }

    /// `agent` at `level` with `settings`, on the parent environment and nothing else.
    fn spec(&self, agent: Agent, level: Level, settings: Settings) -> RunSpec {
        let tools = level != Level::None;
        RunSpec {
            agent,
            profile: Profile {
                level,
                settings,
                folders: Vec::new(),
                network: tools,
                web: tools,
                effort: None,
                keep_session: false,
            },
            workdir: self.folder.path().join("work"),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions::default(),
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(30),
            transcript_dir: self.folder.path().join("transcripts"),
            allow_full_locally: false,
            parent_env: Some(self.parent_env()),
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        }
    }

    /// The environment the stand-in recorded as `name`.
    fn env(&self, name: &str) -> BTreeMap<String, String> {
        std::fs::read_to_string(self.record().join(format!("{name}.env")))
            .unwrap_or_else(|e| panic!("{name} recorded no environment: {e}"))
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    /// What the stand-in recorded in the file `name`.
    fn recorded(&self, name: &str) -> String {
        std::fs::read_to_string(self.record().join(name))
            .unwrap_or_else(|e| panic!("nothing recorded as {name}: {e}"))
    }

    /// Asserts `env` came from the parent environment, filtered, and holds nothing of this
    /// process's.
    #[track_caller]
    fn assert_from_parent(&self, env: &BTreeMap<String, String>) {
        assert!(!env.contains_key(PROCESS_ONLY), "{env:?}");
        assert!(
            env.values()
                .all(|value| !value.contains(PROCESS_VALUE) && !value.contains("decoy")),
            "{env:?}"
        );
        assert!(
            !env.contains_key("GH_TOKEN"),
            "the allowlist still applies: {env:?}"
        );
        assert_eq!(env.get("USER").map(String::as_str), Some("parent-user"));
        assert_eq!(env.get("LANG").map(String::as_str), Some("C"));
        assert_eq!(env.get("PATH"), self.parent_env().get("PATH"));
    }
}

fn run(spec: &RunSpec) -> eevee::once::Outcome {
    run_once(spec, "Go.", &AtomicBool::new(false), None).unwrap()
}

/// Records the environment as `$1.env` in the record folder.
const RECORD_ENV: &str = "/usr/bin/env >\"$record/$1.env\"";

#[test]
fn run_once_uses_the_parent_env_and_its_home() {
    if !hermetic("run_once_uses_the_parent_env_and_its_home") {
        return;
    }

    // Claude runs in the parent's home, with its CLAUDE_CONFIG_DIR.
    let world = World::new("parent-claude");
    world.stand_in(
        "claude",
        &format!(
            "set -- claude\n{RECORD_ENV}\ncat >/dev/null\n\
             printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s1\"}}\\n'"
        ),
    );
    let agent = Agent::Claude {
        model: None,
        options: ClaudeOptions::default(),
    };
    assert_eq!(
        run(&world.spec(agent, Level::None, Settings::None)).answer,
        "ok"
    );
    let env = world.env("claude");
    world.assert_from_parent(&env);
    assert_eq!(env["HOME"], world.home().display().to_string());
    assert_eq!(env["CLAUDE_CONFIG_DIR"], "/parent/claude");

    // Codex's isolated home links the parent home's login.
    let world = World::new("parent-codex");
    world.stand_in(
        "codex",
        &format!(
            "set -- codex\n{RECORD_ENV}\ncat >/dev/null\n\
             readlink \"$CODEX_HOME/auth.json\" >\"$record/codex.login\"\n\
             echo '{{\"type\":\"thread.started\",\"thread_id\":\"t\"}}'\n\
             echo '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"i\",\"type\":\"agent_message\",\"text\":\"ok\"}}}}'\n\
             echo '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"cached_input_tokens\":0,\"output_tokens\":1}}}}'"
        ),
    );
    let agent = Agent::Codex {
        model: None,
        options: CodexOptions {
            skip_git_repo_check: true,
            ..CodexOptions::default()
        },
    };
    assert_eq!(
        run(&world.spec(agent, Level::None, Settings::None)).answer,
        "ok"
    );
    world.assert_from_parent(&world.env("codex"));
    assert_eq!(
        world.recorded("codex.login").trim_end(),
        world.home().join(".codex/auth.json").display().to_string()
    );

    // Devin's isolated home links the parent home's login; with the user's settings, its
    // config is the parent home's with the run's rules.
    let devin = r#"[ "$1" = -p ] || exit 0
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="$arg"
  [ "$prev" = "--config" ] && cp "$arg" "$record/devin.config"
  prev="$arg"
done
set -- devin
/usr/bin/env >"$record/devin.env"
readlink "$HOME/.local/share/devin/credentials.toml" >"$record/devin.login"
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","message":"ok"}]}' >"$export"
echo ok
"#;
    let agent = || Agent::Devin {
        model: None,
        options: DevinOptions {
            allow: vec!["Exec(ls)".into()],
            ..DevinOptions::default()
        },
    };
    let world = World::new("parent-devin-none");
    world.stand_in("devin", devin);
    let mut spec = world.spec(agent(), Level::None, Settings::None);
    if let Agent::Devin { options, .. } = &mut spec.agent {
        options.allow.clear();
    }
    assert_eq!(run(&spec).answer, "ok");
    world.assert_from_parent(&world.env("devin"));
    assert_eq!(
        world.recorded("devin.login").trim_end(),
        world
            .home()
            .join(".local/share/devin/credentials.toml")
            .display()
            .to_string()
    );
    let world = World::new("parent-devin-user");
    world.stand_in("devin", devin);
    assert_eq!(
        run(&world.spec(agent(), Level::Auto, Settings::User)).answer,
        "ok"
    );
    let env = world.env("devin");
    world.assert_from_parent(&env);
    assert_eq!(env["HOME"], world.home().display().to_string());
    let config: serde_json::Value = serde_json::from_str(&world.recorded("devin.config")).unwrap();
    assert_eq!(config["whose"], "parent", "{config}");

    // Cursor's isolated home holds the parent home's settings and links its keychain; its login
    // variable is the parent's.
    let world = World::new("parent-cursor");
    world.stand_in(
        "agent",
        &format!(
            "set -- cursor\n{RECORD_ENV}\ncat >/dev/null\n\
             cp \"$HOME/.cursor/cli-config.json\" \"$record/cursor.config\"\n\
             readlink \"$HOME/Library/Keychains\" >\"$record/cursor.login\"\n\
             cat '{}'",
            fixture("cursor/read.jsonl").display()
        ),
    );
    let agent = Agent::Cursor {
        model: None,
        options: CursorOptions::default(),
    };
    run(&world.spec(agent, Level::None, Settings::None));
    let env = world.env("cursor");
    world.assert_from_parent(&env);
    assert_eq!(env["CURSOR_API_KEY"], "parent-cursor-key");
    let config: serde_json::Value = serde_json::from_str(&world.recorded("cursor.config")).unwrap();
    assert_eq!(config["whose"], "parent", "{config}");
    assert_eq!(
        world.recorded("cursor.login").trim_end(),
        world.home().join("Library/Keychains").display().to_string()
    );
}

#[test]
fn sessions_use_the_parent_env_and_its_home() {
    if !hermetic("sessions_use_the_parent_env_and_its_home") {
        return;
    }
    let python = python();

    // Devin with the user's settings: the parent's home, and its config with the run's rules.
    let world = World::new("parent-session-devin");
    world.stand_in(
        "devin",
        &format!(
            "prev=''\nfor arg in \"$@\"; do\n  [ \"$prev\" = --config ] && cp \"$arg\" \"$record/devin.config\"\n  prev=\"$arg\"\ndone\n\
             /usr/bin/env >\"$record/devin.env\"\nexec '{}' '{}' \"$@\"",
            python.display(),
            fixture("acp-agent").display()
        ),
    );
    let mut spec = world.spec(
        Agent::Devin {
            model: None,
            options: DevinOptions {
                allow: vec!["Exec(ls)".into()],
                ..DevinOptions::default()
            },
        },
        Level::Auto,
        Settings::User,
    );
    spec.profile.keep_session = true;
    let session = Session::start(&spec).unwrap();
    session.stop().unwrap();
    let env = world.env("devin");
    world.assert_from_parent(&env);
    assert_eq!(env["HOME"], world.home().display().to_string());
    let config: serde_json::Value = serde_json::from_str(&world.recorded("devin.config")).unwrap();
    assert_eq!(config["whose"], "parent", "{config}");

    // A custom ACP command, found on the parent's PATH.
    let world = World::new("parent-session-acp");
    world.stand_in(
        "custom-acp",
        &format!(
            "/usr/bin/env >\"$record/acp.env\"\nexec '{}' '{}' \"$@\"",
            python.display(),
            fixture("acp-agent").display()
        ),
    );
    let mut spec = world.spec(
        Agent::Acp {
            command: vec!["custom-acp".into()],
            env: BTreeMap::new(),
        },
        Level::Ask,
        Settings::User,
    );
    spec.profile.keep_session = true;
    let session = Session::start(&spec).unwrap();
    session.stop().unwrap();
    let env = world.env("acp");
    world.assert_from_parent(&env);
    assert_eq!(env["HOME"], world.home().display().to_string());

    // Claude, found on the parent's PATH, in the parent's home.
    let world = World::new("parent-session-claude");
    world.stand_in(
        "claude",
        &format!(
            "/usr/bin/env >\"$record/claude.env\"\nexec '{}' '{}' \"$@\"",
            python.display(),
            fixture("claude-session").display()
        ),
    );
    let mut spec = world.spec(
        Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        },
        Level::Ask,
        Settings::None,
    );
    spec.profile.keep_session = true;
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("replay text-blocks").unwrap();
    turn.wait().unwrap();
    session.stop().unwrap();
    let env = world.env("claude");
    world.assert_from_parent(&env);
    assert_eq!(env["HOME"], world.home().display().to_string());
    assert_eq!(env["CLAUDE_CONFIG_DIR"], "/parent/claude");
}
