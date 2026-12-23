//! `run_once` for Cursor's `agent`: level `none` with `settings: none`, the only form a product
//! runs, keeps its command line and runs in an isolated home whose `cli-config.json` denies every
//! tool; every other form is refused, as is a workdir that isn't empty or sits under a project's
//! Cursor config; the `stream-json` stream becomes events and an outcome; a schema answer is
//! checked; and a timeout or a cancel ends the whole process group and removes the run's home,
//! where Cursor keeps its chat. The `agent` here is a stand-in on a temporary `PATH` that records
//! how it was started and replays a stream. The `none` command line is pinned against the golden
//! record in `tests/golden.rs`.
//!
//! An isolated home is made from the user's home (`HOME`): it links Cursor's login there and
//! reads Cursor's settings there. So that no test reads the real ones, each test that runs
//! `agent` runs again in a child test process whose `HOME` is a temporary user's home of its own
//! ([`hermetic`]).

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::{
    AgentInfo, EndReason, Event, FileChange, FileChangeKind, StepStatus, ToolCall, ToolKind,
};
use eevee::once::{Outcome, Usage, run_once};
use eevee::spec::{
    Additions, Agent, CursorOptions, Effort, Level, Login, Placement, Profile, RunSpec, Settings,
};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};
use support::{Folder, Recorded, assert_same_command_line, stand_in};

/// The first line of every level `none` prompt.
const NO_TOOLS: &str = "You have no tools in this call. Any tool request is denied and ends the \
                        call with no answer. Answer from the text below alone.";

/// Variables a [`hermetic`] child's parent environment holds besides the essentials: Cursor's
/// login, which reaches Cursor, and a token, which doesn't.
const PARENT_SECRETS: [(&str, &str); 3] = [
    ("CURSOR_API_KEY", "parent-cursor-key"),
    ("CURSOR_AUTH_TOKEN", "parent-cursor-token"),
    ("GITHUB_TOKEN", "parent-github-token"),
];

/// The variable naming the test a child test process runs ([`hermetic`]).
const CHILD_VAR: &str = "EEVEE_CURSOR_TEST";

/// Whether this process should run the test `name`'s body: in a child test process started for
/// it, yes; otherwise it starts that child, with an empty environment but for `PATH`, `TMPDIR`,
/// a `HOME` of its own (an empty temporary folder, which the body fills as the user's home), and
/// [`PARENT_SECRETS`], asserts it passed, and says no.
fn hermetic(name: &str) -> bool {
    if std::env::var(CHILD_VAR).as_deref() == Ok(name) {
        return true;
    }
    let home = Folder::new(&format!("cursor-user-{name}"));
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads", "1"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", home.path())
        .envs(PARENT_SECRETS)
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

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cursor")
        .join(name)
}

/// The user's own Cursor settings, in the user's home.
const USER_CONFIG: &str = r#"{"version": 1, "editor": {"vimMode": true}, "permissions": {"allow": ["Shell(*)"], "deny": []}, "model": {"modelId": "user-model"}}"#;

/// A temporary folder with a stand-in `agent` on its `bin/`, an empty workdir, and a record
/// folder. The stand-in records how it was started, its home's settings (`config`), its home's
/// tree and links, and its home's path; prints `stream` and `stderr` (when the setup has them);
/// runs `then`; and exits with `code`.
struct Setup {
    folder: Folder,
}

impl Setup {
    fn new(name: &str) -> Setup {
        Setup::with_then(name, "")
    }

    fn with_then(name: &str, then: &str) -> Setup {
        let folder = Folder::new(name);
        let setup = Setup { folder };
        std::fs::create_dir_all(setup.workdir()).unwrap();
        std::fs::create_dir_all(setup.record()).unwrap();
        let s = setup.path().display().to_string();
        let r = setup.record().display().to_string();
        let body = format!(
            "printf '%s\\0' \"$@\" > '{r}/argv'\n\
             /usr/bin/env > '{r}/env'\n\
             /bin/pwd -P > '{r}/cwd'\n\
             /bin/cat > '{r}/stdin'\n\
             printf '%s' \"$HOME\" > '{r}/home-path'\n\
             [ -f \"$HOME/.cursor/cli-config.json\" ] && /bin/cp \"$HOME/.cursor/cli-config.json\" '{r}/config'\n\
             (cd \"$HOME\" && /usr/bin/find . | LC_ALL=C /usr/bin/sort) > '{r}/home'\n\
             (cd \"$HOME\" && /usr/bin/find . -type l | while read -r link; do\n\
               printf '%s -> %s\\n' \"$link\" \"$(/usr/bin/readlink \"$link\")\"\n\
             done) > '{r}/links'\n\
             [ -f '{s}/stream' ] && /bin/cat '{s}/stream'\n\
             [ -f '{s}/stderr' ] && /bin/cat '{s}/stderr' >&2\n\
             {then}\n\
             exit \"$(/bin/cat '{s}/code' 2>/dev/null || echo 0)\""
        );
        stand_in(&setup.folder.bin(), "agent", &body);
        setup
    }

    fn path(&self) -> &Path {
        self.folder.path()
    }

    fn workdir(&self) -> PathBuf {
        self.path().join("work")
    }

    fn record(&self) -> PathBuf {
        self.path().join("record")
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    /// The stream the next runs print: a fixture.
    fn streams(&self, fixture_name: &str) {
        std::fs::copy(fixture(fixture_name), self.path().join("stream")).unwrap();
    }

    /// The stream the next runs print: these lines.
    fn prints(&self, lines: &[Value]) {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        self.write("stream", &text);
    }

    fn recorded(&self) -> Recorded {
        Recorded::read(&self.record())
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.record().join(name)).ok()
    }

    fn ran(&self) -> bool {
        self.record().join("argv").exists()
    }

    /// Forgets what earlier runs recorded.
    fn reset(&self) {
        let _ = std::fs::remove_dir_all(self.record());
        std::fs::create_dir_all(self.record()).unwrap();
    }

    /// Cursor at level `none` with `settings: none`, on this setup's `PATH`.
    fn spec(&self) -> RunSpec {
        RunSpec {
            agent: Agent::Cursor {
                model: Some("cursor-model".into()),
                options: CursorOptions::default(),
            },
            profile: Profile {
                level: Level::None,
                settings: Settings::None,
                folders: Vec::new(),
                network: false,
                web: false,
                effort: None,
                keep_session: false,
            },
            workdir: self.workdir(),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions {
                env: BTreeMap::from([(
                    "PATH".to_string(),
                    format!("{}:/usr/bin:/bin", self.folder.bin().display()),
                )]),
                ..Additions::default()
            },
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(30),
            transcript_dir: self.path().join("transcripts"),
            allow_full_locally: false,
            parent_env: None,
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        }
    }
}

/// The user's home a [`hermetic`] child runs with.
fn user_home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap())
}

/// Gives the user's home Cursor's login folder and, when `config` is some, its settings.
fn user_has(config: Option<&str>) {
    let home = user_home();
    std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
    let settings = home.join(".cursor/cli-config.json");
    match config {
        Some(text) => {
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(&settings, text).unwrap();
        }
        None => {
            let _ = std::fs::remove_file(&settings);
        }
    }
}

fn run(spec: &RunSpec, prompt: &str) -> Result<Outcome, eevee::error::Error> {
    run_once(spec, prompt, &AtomicBool::new(false), None)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "score": {"type": "number"},
            "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
        },
        "required": ["score"],
        "additionalProperties": false,
    })
}

/// A stream that answers `text`.
fn answers(text: &str) -> Vec<Value> {
    vec![
        json!({"type": "system", "subtype": "init", "session_id": "s-answer"}),
        json!({"type": "assistant", "message": {"role": "assistant",
               "content": [{"type": "text", "text": text}]}, "session_id": "s-answer"}),
        json!({"type": "result", "subtype": "success", "is_error": false, "result": text,
               "session_id": "s-answer"}),
    ]
}

/// The settings every level `none` home gets: the user's, with every tool denied.
fn denied(mut user: Value) -> Value {
    user["permissions"] = json!({"allow": [], "deny": ["Shell(*)", "Read(**)", "Write(**)"]});
    user
}

#[test]
fn level_none_has_no_tools_in_an_isolated_home() {
    if !hermetic("level_none_has_no_tools_in_an_isolated_home") {
        return;
    }
    user_has(Some(USER_CONFIG));
    let setup = Setup::new("cursor-none");
    setup.prints(&answers("The answer."));
    let mut spec = setup.spec();
    spec.system_prompt = Some("You rate agent sessions.\nBe strict.".into());
    let outcome = run(&spec, "Rate this turn.").unwrap();
    assert_eq!(outcome.answer, "The answer.");
    assert_eq!(outcome.session_id.as_deref(), Some("s-answer"));
    assert_eq!(outcome.end, EndReason::Completed);
    let seen = setup.recorded();

    // Read-only ask mode, its stream, auto-update off, and the workspace trusted.
    assert_same_command_line(
        &seen.argv,
        &strings(&[
            "-p",
            "--output-format",
            "stream-json",
            "--model",
            "cursor-model",
            "--mode",
            "ask",
            "--trust",
            "--disable-auto-update",
        ]),
    );
    // The prompt on stdin opens by saying there are no tools, then the system prompt.
    assert_eq!(
        seen.stdin,
        format!("{NO_TOOLS}\n\nYou rate agent sessions.\nBe strict.\n\nRate this turn.")
    );
    assert_eq!(seen.cwd, setup.workdir().canonicalize().unwrap());
    // The run's own home, gone once it ends, links only the login and holds the user's settings
    // with every tool denied.
    let home = PathBuf::from(setup.read("home-path").unwrap());
    assert_eq!(seen.env["HOME"], home.display().to_string());
    assert!(!home.starts_with(user_home()), "{home:?}");
    assert!(!home.exists(), "the isolated home outlived its run");
    assert_eq!(
        setup.read("home").unwrap(),
        ".\n./.cursor\n./.cursor/cli-config.json\n./Library\n./Library/Keychains\n"
    );
    assert_eq!(
        setup.read("links").unwrap(),
        format!(
            "./Library/Keychains -> {}\n",
            user_home().join("Library/Keychains").display()
        )
    );
    let config: Value = serde_json::from_str(&setup.read("config").unwrap()).unwrap();
    assert_eq!(
        serde_json::to_string(&config).unwrap(),
        serde_json::to_string(&denied(serde_json::from_str(USER_CONFIG).unwrap())).unwrap(),
        "the user's settings in their own order, with every tool denied"
    );
    // Nothing of the parent's but the platform essentials, the home, and Cursor's login, which
    // comes from the parent's environment.
    assert_eq!(seen.env["CURSOR_API_KEY"], "parent-cursor-key");
    assert_eq!(seen.env["CURSOR_AUTH_TOKEN"], "parent-cursor-token");
    assert!(!seen.env.contains_key("GITHUB_TOKEN"), "{:?}", seen.env);
    let allowed = [
        "PATH",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "HOME",
        "CURSOR_API_KEY",
        "CURSOR_AUTH_TOKEN",
        "PWD",
        "SHLVL",
        "_",
        "OLDPWD",
    ];
    for key in seen.env.keys() {
        assert!(allowed.contains(&key.as_str()), "{key} reached agent");
    }

    // Without a model, an empty system prompt, and with an extra argument.
    spec.agent = Agent::Cursor {
        model: None,
        options: CursorOptions {
            extra_args_unchecked: strings(&["--new-flag"]),
        },
    };
    spec.system_prompt = Some(String::new());
    setup.reset();
    let _ = run(&spec, "Rate this turn.").unwrap();
    let seen = setup.recorded();
    assert_eq!(
        seen.argv,
        strings(&[
            "-p",
            "--output-format",
            "stream-json",
            "--mode",
            "ask",
            "--trust",
            "--disable-auto-update",
            "--new-flag",
        ])
    );
    assert_eq!(seen.stdin, format!("{NO_TOOLS}\n\nRate this turn."));

    // Settings that are missing, aren't JSON, or aren't an object: a version, every tool denied.
    for user in [None, Some("{not json"), Some("[1, 2]")] {
        user_has(user);
        setup.reset();
        let _ = run(&setup.spec(), "Go.").unwrap();
        let config: Value = serde_json::from_str(&setup.read("config").unwrap()).unwrap();
        assert_eq!(config, denied(json!({"version": 1})), "{user:?}");
    }
}

#[test]
fn a_setting_cursor_cant_enforce_is_refused() {
    let setup = Setup::new("cursor-refused");
    let none = setup.spec();
    let with = |change: &dyn Fn(&mut RunSpec)| {
        let mut spec = none.clone();
        change(&mut spec);
        spec
    };
    let full_workdir = setup.path().join("full");
    std::fs::create_dir_all(&full_workdir).unwrap();
    std::fs::write(full_workdir.join("notes.txt"), "notes").unwrap();
    // A repository whose root holds Cursor's project settings, with an empty folder inside.
    let repo = setup.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    std::fs::write(
        repo.join(".cursor/cli.json"),
        r#"{"permissions": {"allow": ["Shell(*)"]}}"#,
    )
    .unwrap();
    let nested = repo.join("calls/one");
    std::fs::create_dir_all(&nested).unwrap();
    // A repository whose root holds Claude's project settings, whose hooks Cursor runs.
    let claude_repo = setup.path().join("claude-repo");
    std::fs::create_dir_all(claude_repo.join(".git")).unwrap();
    std::fs::create_dir_all(claude_repo.join(".claude")).unwrap();
    std::fs::write(claude_repo.join(".claude/settings.json"), "{}").unwrap();
    std::fs::create_dir_all(claude_repo.join("work")).unwrap();
    // Repositories whose root holds a settings folder that is a link this check can't follow,
    // such as one through `/proc/self/cwd`, which is Cursor's own workdir when it reads it.
    let linked: Vec<(PathBuf, PathBuf)> = [".cursor", ".claude"]
        .iter()
        .map(|folder| {
            let repo = setup.path().join(format!("linked{folder}"));
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::create_dir_all(repo.join("work")).unwrap();
            std::os::unix::fs::symlink("/proc/self/cwd/sub", repo.join(folder)).unwrap();
            (repo.join("work"), repo.join(folder))
        })
        .collect();
    let mut cases: Vec<(RunSpec, Vec<String>)> = Vec::new();
    // Only level none without the user's settings runs; nothing else has a source yet. Level ask
    // with the user's settings is a session's (which keeps its chat in the user's home), which
    // the check allows and run_once refuses.
    let ask = with(&|s| {
        s.profile.level = Level::Ask;
        s.profile.settings = Settings::User;
        s.profile.network = true;
        s.profile.web = true;
        s.profile.keep_session = true;
    });
    assert_eq!(ask.check(), Ok(()));
    let error = run(&ask, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error.message.contains("cursor") && error.message.contains("session"),
        "{error}"
    );
    assert!(!setup.ran(), "agent ran at ask");
    for level in [Level::ReadOnly, Level::Ask, Level::Auto, Level::Full] {
        for settings in [Settings::None, Settings::User] {
            if (level, settings) == (Level::Ask, Settings::User) {
                continue;
            }
            cases.push((
                with(&|s| {
                    s.profile.level = level;
                    s.profile.settings = settings;
                    s.profile.network = true;
                    s.profile.web = true;
                    // The user's opt-in to full doesn't open it on Cursor.
                    s.allow_full_locally = true;
                }),
                vec!["cursor".into(), level.name().into()],
            ));
        }
    }
    cases.extend([
        (
            with(&|s| s.profile.settings = Settings::User),
            strings(&["cursor", "none", "settings: user"]),
        ),
        // Its isolated home, where it keeps its chat, goes when the run ends.
        (
            with(&|s| s.profile.keep_session = true),
            strings(&["cursor", "keep_session"]),
        ),
        (
            with(&|s| s.resume = Some("chat-1".into())),
            strings(&["cursor", "resume"]),
        ),
        (
            with(&|s| s.profile.folders = vec!["/elsewhere".into()]),
            strings(&["cursor", "folders"]),
        ),
        (
            with(&|s| s.profile.effort = Some(Effort::High)),
            strings(&["cursor", "effort"]),
        ),
        (
            with(&|s| s.profile.effort = Some(Effort::Minimal)),
            strings(&["cursor", "effort"]),
        ),
        // Cursor's reading tools are off only by its settings, so it starts in an empty folder.
        (
            with(&|s| s.workdir = full_workdir.clone()),
            strings(&["cursor", "empty workdir", "notes.txt"]),
        ),
        // Its project settings load from every folder between the repository's root and the
        // workdir.
        (
            with(&|s| s.workdir = nested.clone()),
            vec![
                "cursor".into(),
                "settings: none".into(),
                repo.join(".cursor/cli.json").display().to_string(),
            ],
        ),
        (
            with(&|s| s.workdir = claude_repo.join("work")),
            vec![
                "cursor".into(),
                "settings: none".into(),
                claude_repo
                    .join(".claude/settings.json")
                    .display()
                    .to_string(),
            ],
        ),
    ]);
    for (workdir, folder) in &linked {
        cases.push((
            with(&|s| s.workdir = workdir.clone()),
            vec![
                "cursor".into(),
                "settings: none".into(),
                folder.display().to_string(),
            ],
        ));
    }
    cases.extend([
        // Its transcript would sit in the workdir it reads.
        (
            with(&|s| s.transcript_dir = s.workdir.join("runs")),
            strings(&["cursor", "transcript", "inside the workdir"]),
        ),
    ]);
    for (spec, words) in cases {
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in &words {
            assert!(error.message.contains(word.as_str()), "{word:?} in {error}");
        }
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(!setup.ran(), "agent ran for {words:?}");
    }
    // Project settings outside any repository don't load, and a run there is fine.
    let loose = setup.path().join("loose");
    std::fs::create_dir_all(loose.join(".cursor")).unwrap();
    std::fs::write(loose.join(".cursor/cli.json"), "{}").unwrap();
    std::fs::create_dir_all(loose.join("work")).unwrap();
    let fine = with(&|s| {
        s.workdir = loose.join("work");
        s.profile.network = true;
        s.profile.web = true;
    });
    assert!(fine.check().is_ok(), "{:?}", fine.check());
}

#[test]
fn a_schema_answer_is_written_to_a_file_and_checked() {
    if !hermetic("a_schema_answer_is_written_to_a_file_and_checked") {
        return;
    }
    user_has(Some(USER_CONFIG));
    let setup = Setup::new("cursor-schema");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());

    // Cursor takes no schema: its answer, whole JSON or fenced, is checked against it.
    for (text, structured) in [
        (
            r#"{"score": 0.5, "tags": ["ok"]}"#,
            json!({"score": 0.5, "tags": ["ok"]}),
        ),
        ("```json\n{\"score\": 0.9}\n```", json!({"score": 0.9})),
    ] {
        setup.reset();
        setup.prints(&answers(text));
        let outcome = run(&spec, "Rate it.").unwrap();
        assert_eq!(outcome.answer, text);
        assert_eq!(outcome.structured, Some(structured));
        assert_eq!(outcome.end, EndReason::Completed);
        let line = support::CommandLine::read(&setup.recorded().argv);
        assert!(
            line.flags.keys().all(|flag| !flag.contains("schema")),
            "{line:?}"
        );
    }

    // An answer that doesn't fit the schema, that isn't JSON, or that is empty.
    for bad in [
        r#"{"score": "high"}"#,
        r#"{"score": 1, "tags": ["a", "a"]}"#,
        "Looks fine to me.",
        "",
    ] {
        setup.reset();
        setup.prints(&answers(bad));
        let error = run(&spec, "Rate it.").unwrap_err();
        assert_eq!(error.kind, Kind::AnswerInvalid, "{bad:?}: {error}");
    }

    // Without a schema, the answer is its text.
    spec.answer_schema = None;
    setup.prints(&answers("Looks fine to me."));
    let outcome = run(&spec, "Rate it.").unwrap();
    assert_eq!(outcome.answer, "Looks fine to me.");
    assert_eq!(outcome.structured, None);
}

fn step(id: &str, kind: ToolKind, title: &str, status: StepStatus, call: ToolCall) -> Event {
    Event::ToolStep {
        step_id: id.into(),
        kind,
        title: title.into(),
        status,
        detail: None,
        files_changed: Vec::new(),
        call: Some(call),
    }
}

fn edit(id: &str, path: &str, kind: FileChangeKind, status: StepStatus, call: ToolCall) -> Event {
    Event::ToolStep {
        step_id: id.into(),
        kind: ToolKind::Edit,
        title: path.into(),
        status,
        detail: None,
        files_changed: vec![FileChange {
            path: path.into(),
            kind,
        }],
        call: Some(call),
    }
}

/// A call to the tool `name` with the arguments `input`, and its `output` once completed.
fn call(name: &str, input: Value, output: Option<&str>) -> ToolCall {
    ToolCall {
        message_id: None,
        name: name.into(),
        input,
        output: output.map(str::to_string),
        outcome: None,
    }
}

fn turn_started(session: &str) -> Event {
    Event::TurnStarted {
        turn_id: "turn-1".into(),
        session_id: Some(session.into()),
        agent: Some(AgentInfo {
            // The version eevee read from `--version`, which the stream doesn't say.
            name: "cursor-agent".into(),
            version: Some("2026.12.04-3564be9".into()),
        }),
    }
}

/// Runs with the stream `fixture_name`, returning what the channel got, after checking the
/// transcript files hold the same: the stream as Cursor printed it and the events as JSON lines.
fn events_of(setup: &Setup, fixture_name: &str) -> (Outcome, Vec<Event>) {
    setup.reset();
    setup.streams(fixture_name);
    let (sender, receiver) = mpsc::channel();
    let outcome = run_once(&setup.spec(), "Go.", &AtomicBool::new(false), Some(&sender)).unwrap();
    drop(sender);
    let sent: Vec<Event> = receiver.iter().collect();
    assert_eq!(
        std::fs::read(&outcome.transcript.raw).unwrap(),
        std::fs::read(fixture(fixture_name)).unwrap()
    );
    let written: Vec<Event> = std::fs::read_to_string(&outcome.transcript.events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(written, sent);
    assert_eq!(outcome.transcript.export, None);
    (outcome, sent)
}

#[test]
fn the_stream_becomes_events() {
    if !hermetic("the_stream_becomes_events") {
        return;
    }
    user_has(Some(USER_CONFIG));
    let setup = Setup::new("cursor-events");

    // A recorded stream: thinking, a read, and the answer.
    let (outcome, events) = events_of(&setup, "read.jsonl");
    let read = |status, output| {
        step(
            "0_tool_00000000-0000-4000-8000-000000000001",
            ToolKind::Read,
            "/work/note.txt",
            status,
            call("read", json!({"path": "/work/note.txt"}), output),
        )
    };
    assert_eq!(
        events,
        vec![
            turn_started("00000000-0000-4000-8000-0000000c0501"),
            // The prompt Cursor echoes says nothing new.
            Event::Thinking {
                text: "**Processing User's Direct Instruction**\n\nI'm prioritizing the user's \
                       explicit instruction to read a file and format the output as JSON. My \
                       focus is on executing this specific task accurately and solely.\n\n"
                    .into(),
                message_id: None,
            },
            read(StepStatus::Running, None),
            read(
                StepStatus::Completed,
                Some("The note says: pin the toolchain.\n")
            ),
            Event::Thinking {
                text: "**Clarifying the reply**\n\nI'm grappling with the precise phrasing for \
                       the \"reply.\" I'm examining whether it should be just `\"pin the \
                       toolchain.\"` or the full `\"The note says: pin the toolchain.\"` based \
                       on the exact content of `note.txt` and the prompt's wording.\n\n"
                    .into(),
                message_id: None,
            },
            Event::Message {
                message_id: "message-1".into(),
                text: "{\"reply\": \"The note says: pin the toolchain.\"}".into()
            },
            // Its input count leaves its cache reads out already.
            Event::Usage {
                input_tokens: 14365,
                output_tokens: 445,
                cache_read_tokens: 23816,
                cache_write_tokens: 0,
                cost_usd: None
            },
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None
            },
        ]
    );
    assert_eq!(
        outcome.answer,
        "{\"reply\": \"The note says: pin the toolchain.\"}"
    );
    assert_eq!(
        outcome.session_id.as_deref(),
        Some("00000000-0000-4000-8000-0000000c0501")
    );
    assert_eq!(
        outcome.usage,
        Some(Usage {
            input_tokens: 14365,
            output_tokens: 445,
            cache_read_tokens: 23816,
            cache_write_tokens: 0,
            cost_usd: None,
        })
    );
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.error, None);

    // Every kind of tool call, a refused one, and a line the reader doesn't know.
    let (outcome, events) = events_of(&setup, "tools.jsonl");
    let lines: Vec<Value> = std::fs::read_to_string(fixture("tools.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    use StepStatus::{Completed, Failed, Running};
    let cargo_test = json!({"command": "cargo test"});
    let grep = json!({"pattern": "fn main", "path": "/work"});
    let main_rs = json!({"path": "/work/src/main.rs"});
    assert_eq!(
        events,
        vec![
            turn_started("s-tools"),
            Event::Message {
                message_id: "message-1".into(),
                text: "I'll run the tests.".into()
            },
            step(
                "c1",
                ToolKind::Execute,
                "cargo test",
                Running,
                call("shell", cargo_test.clone(), None)
            ),
            // A result without text content is its JSON.
            step(
                "c1",
                ToolKind::Execute,
                "cargo test",
                Completed,
                call(
                    "shell",
                    cargo_test,
                    Some(r#"{"success":{"exitCode":0,"stdout":"test result: ok"}}"#)
                )
            ),
            step(
                "c2",
                ToolKind::Search,
                "fn main",
                Running,
                call("grep", grep.clone(), None)
            ),
            step(
                "c2",
                ToolKind::Search,
                "fn main",
                Completed,
                call("grep", grep, Some("src/main.rs:1:fn main() {"))
            ),
            step(
                "c3",
                ToolKind::Search,
                "**/*.rs",
                Completed,
                call(
                    "glob",
                    json!({"globPattern": "**/*.rs"}),
                    Some(r#"{"success":{"files":["/work/src/main.rs"]}}"#)
                )
            ),
            edit(
                "c4",
                "/work/src/main.rs",
                FileChangeKind::Modified,
                Running,
                call("edit", main_rs.clone(), None)
            ),
            edit(
                "c4",
                "/work/src/main.rs",
                FileChangeKind::Modified,
                Completed,
                call(
                    "edit",
                    main_rs,
                    Some(r#"{"success":{"linesAdded":1,"linesRemoved":0}}"#)
                )
            ),
            edit(
                "c5",
                "/work/old.txt",
                FileChangeKind::Deleted,
                Completed,
                call(
                    "delete",
                    json!({"path": "/work/old.txt"}),
                    Some(r#"{"success":{}}"#)
                )
            ),
            // A refused call failed, as did one with no result.
            step(
                "c6",
                ToolKind::Execute,
                "git push",
                Failed,
                call(
                    "shell",
                    json!({"command": "git push"}),
                    Some(r#"{"rejected":{"reason":"Denied by permissions"}}"#)
                )
            ),
            step(
                "c7",
                ToolKind::Execute,
                "ls",
                Failed,
                call("shell", json!({"command": "ls"}), Some(""))
            ),
            step(
                "c8",
                ToolKind::Fetch,
                "latest stable Rust release",
                Completed,
                call(
                    "webSearch",
                    json!({"searchTerm": "latest stable Rust release"}),
                    Some(r#"{"success":{"references":[]}}"#)
                )
            ),
            step(
                "c9",
                ToolKind::Other,
                "mcp__docs__search",
                Completed,
                call(
                    "mcp",
                    json!({"providerIdentifier": "docs", "toolName": "search",
                           "args": {"q": "x"}}),
                    Some(r#"{"success":{"content":[]}}"#)
                )
            ),
            step(
                "c10",
                ToolKind::Think,
                "updateTodos",
                Completed,
                call(
                    "updateTodos",
                    json!({"todos": [{"content": "Run the tests", "status": "completed"}]}),
                    Some(r#"{"success":{}}"#)
                )
            ),
            step(
                "c11",
                ToolKind::Other,
                "teleport",
                Completed,
                call(
                    "teleport",
                    json!({"to": "/elsewhere"}),
                    Some(r#"{"success":{}}"#)
                )
            ),
            Event::Raw {
                source: "cursor".into(),
                value: lines[17].clone(),
            },
            Event::Message {
                message_id: "message-2".into(),
                text: "{\"reply\":\"hi\"}".into()
            },
            Event::Usage {
                input_tokens: 1200,
                output_tokens: 82,
                cache_read_tokens: 2700,
                cache_write_tokens: 600,
                cost_usd: None
            },
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None
            },
        ]
    );
    assert_eq!(outcome.answer, "{\"reply\":\"hi\"}");
    assert_eq!(outcome.session_id.as_deref(), Some("s-tools"));

    // A message of several text blocks: one line each, as before.
    setup.reset();
    setup.prints(&[
        json!({"type": "system", "subtype": "init", "session_id": "s-blocks"}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "First part."},
            {"type": "text", "text": "Second part."},
        ]}, "session_id": "s-blocks"}),
        json!({"type": "result", "subtype": "success", "is_error": false,
               "result": "First part.\nSecond part.", "session_id": "s-blocks"}),
    ]);
    let (sender, receiver) = mpsc::channel();
    let outcome = run_once(&setup.spec(), "Go.", &AtomicBool::new(false), Some(&sender)).unwrap();
    drop(sender);
    let messages: Vec<Event> = receiver
        .iter()
        .filter(|event| matches!(event, Event::Message { .. }))
        .collect();
    assert_eq!(
        messages,
        [Event::Message {
            message_id: "message-1".into(),
            text: "First part.\nSecond part.".into()
        }]
    );
    assert_eq!(outcome.answer, "First part.\nSecond part.");

    // A result that says it failed, and a failed exit with no result: their errors.
    setup.reset();
    setup.prints(&[
        json!({"type": "system", "subtype": "init", "session_id": "s-failed"}),
        json!({"type": "result", "subtype": "error", "is_error": true,
               "result": "Rate limit reached", "session_id": "s-failed"}),
    ]);
    let outcome = run(&setup.spec(), "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(outcome.error.as_deref(), Some("Rate limit reached"));
    setup.prints(&[]);
    setup.write("stderr", "Error: usage limit reached\n");
    setup.write("code", "1");
    let error = run(&setup.spec(), "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error.message.contains("Error: usage limit reached"),
        "{error}"
    );
}

/// Whether a process `pid` still runs (a zombie counts as gone).
fn alive(pid: i32) -> bool {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output_locked()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

fn gone_soon(pid: i32) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// After the stream: saves a chat in the run's home, as Cursor does, starts a child, writes both
/// process ids, and waits.
const SLEEPER: &str = "here=\"$(dirname \"$0\")/..\"\n\
     /bin/mkdir -p \"$HOME/.cursor/chats/c1\" && echo chat > \"$HOME/.cursor/chats/c1/store.db\"\n\
     /bin/sleep 30 &\n\
     echo $! > \"$here/child.pid\"\n\
     echo $$ > \"$here/leader.pid\"\n\
     wait";

fn pids(setup: &Setup) -> (i32, i32) {
    let read = |name: &str| -> i32 {
        std::fs::read_to_string(setup.path().join(name))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    (read("leader.pid"), read("child.pid"))
}

/// Cancels `spec`'s run once the stand-in has started its child.
fn cancelled(setup: &Setup, spec: &RunSpec) -> eevee::error::Error {
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !setup.path().join("leader.pid").exists() {
                assert!(start.elapsed() < Duration::from_secs(10), "agent never ran");
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::SeqCst);
        });
        run_once(spec, "Go.", &cancel, None).unwrap_err()
    })
}

/// The events file of the one run in `setup`'s transcripts ends with `reason` and `error`.
fn last_event(setup: &Setup) -> Event {
    let runs: Vec<PathBuf> = std::fs::read_dir(setup.path().join("transcripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(runs.len(), 1);
    let events = std::fs::read_to_string(runs[0].join("events.jsonl")).unwrap();
    serde_json::from_str(events.lines().last().unwrap()).unwrap()
}

#[test]
fn timeout_and_cancel_end_it_and_clean_its_session() {
    if !hermetic("timeout_and_cancel_end_it_and_clean_its_session") {
        return;
    }
    user_has(Some(USER_CONFIG));
    // A timeout: the whole group stops, and the run's home, with the chat Cursor saved there,
    // is removed. The workdir is the caller's, left as it was.
    let setup = Setup::with_then("cursor-timeout", SLEEPER);
    setup.prints(&answers("Partial."));
    let mut spec = setup.spec();
    spec.timeout = Duration::from_millis(1500);
    support::warm_version(&spec);
    let started = Instant::now();
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "agent outlived its timeout");
    assert!(gone_soon(child), "agent's child outlived its timeout");
    let home = PathBuf::from(setup.read("home-path").unwrap());
    assert!(!home.exists(), "the isolated home outlived its run");
    assert_eq!(std::fs::read_dir(setup.workdir()).unwrap().count(), 0);
    assert!(matches!(
        last_event(&setup),
        Event::TurnEnded {
            reason: EndReason::Interrupted,
            ..
        }
    ));

    // A cancel, the same.
    let setup = Setup::with_then("cursor-cancel", SLEEPER);
    let error = cancelled(&setup, &setup.spec());
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "agent outlived its cancel");
    assert!(gone_soon(child), "agent's child outlived its cancel");
    let home = PathBuf::from(setup.read("home-path").unwrap());
    assert!(!home.exists(), "the isolated home outlived its run");
    assert_eq!(
        last_event(&setup),
        Event::TurnEnded {
            reason: EndReason::Interrupted,
            error: Some("cancelled".into())
        }
    );
    // Nothing of the run is left in the system's temporary folder.
    let left: Vec<String> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&format!("eevee-home-{}-", std::process::id())))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn the_events_file_ends_with_the_runs_real_end() {
    use support::{assert_ends, run_with_events};
    if !hermetic("the_events_file_ends_with_the_runs_real_end") {
        return;
    }
    user_has(Some(USER_CONFIG));
    let setup = Setup::new("cursor-end");
    setup.prints(&answers("The answer."));
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Completed);
    assert_ends(&sent, &written, EndReason::Completed, None);

    // A failed exit after a result that said it completed, with only its stderr to say why.
    setup.write("stderr", "Error: rate limit reached (429)\n");
    setup.write("code", "1");
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Failed);
    assert_ends(
        &sent,
        &written,
        EndReason::Failed,
        Some("Error: rate limit reached (429)"),
    );
    std::fs::remove_file(setup.path().join("code")).unwrap();
    std::fs::remove_file(setup.path().join("stderr")).unwrap();

    // A result that says it failed.
    setup.prints(&[
        json!({"type": "result", "subtype": "error", "is_error": true,
                          "result": "Rate limit reached"}),
    ]);
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Failed);
    assert_ends(
        &sent,
        &written,
        EndReason::Failed,
        Some("Rate limit reached"),
    );

    // An answer that doesn't fit the schema.
    setup.prints(&answers("{\"score\": \"high\"}"));
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    let (result, sent, written) = run_with_events(&spec, "Rate it.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::AnswerInvalid);
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));

    // No answer at all.
    setup.prints(&answers(""));
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    let outcome = result.unwrap();
    assert!(outcome.error.as_deref().unwrap().contains("no answer"));
    assert_ends(&sent, &written, EndReason::Failed, outcome.error.as_deref());

    // No result line.
    setup.prints(&answers("Cut off.")[..2]);
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Failed);
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));
}
