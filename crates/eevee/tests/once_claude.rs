//! `run_once` for Claude Code: each (level, settings, options) keeps the command line the run it
//! is ported from uses, what Claude can't enforce is refused, the stream becomes events and an
//! outcome, a schema answer is checked, and a timeout or a cancel ends the whole process group.
//! The `claude` here is a stand-in on a temporary `PATH` that records how it was started and
//! replays a recorded stream.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::{AgentInfo, EndReason, Event, StepStatus, TokenCounts, ToolCall, ToolKind};
use eevee::once::{Outcome, Usage, run_once};
use eevee::spec::{
    Additions, Agent, ClaudeOptions, Effort, Level, Login, Placement, Profile, RunSpec, Settings,
};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};
use support::{Folder, Recorded, assert_same_command_line, recording_stand_in, stand_in};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude")
        .join(name)
}

/// A temporary folder with a stand-in `claude` on its `bin/`, a workdir, and a record folder.
struct Setup {
    folder: Folder,
}

impl Setup {
    /// A stand-in that records how it was started, then prints the fixture `stream`.
    fn replaying(name: &str, stream: &str) -> Setup {
        let setup = Setup::bare(name);
        let fixture = fixture(stream);
        recording_stand_in(
            &setup.folder.bin(),
            "claude",
            &setup.record(),
            &format!("/bin/cat '{}'", fixture.display()),
        );
        setup
    }

    /// A stand-in running `body`.
    fn running(name: &str, body: &str) -> Setup {
        let setup = Setup::bare(name);
        stand_in(&setup.folder.bin(), "claude", body);
        setup
    }

    fn bare(name: &str) -> Setup {
        let folder = Folder::new(name);
        std::fs::create_dir_all(folder.path().join("work")).unwrap();
        Setup { folder }
    }

    fn path(&self) -> &Path {
        self.folder.path()
    }

    fn record(&self) -> PathBuf {
        self.path().join("record")
    }

    fn recorded(&self) -> Recorded {
        Recorded::read(&self.record())
    }

    fn ran(&self) -> bool {
        self.record().join("argv").exists()
    }

    /// Claude at level `none` with `settings: none`, on this setup's `PATH`.
    fn spec(&self) -> RunSpec {
        let path = format!("{}:/usr/bin:/bin", self.folder.bin().display());
        RunSpec {
            agent: Agent::Claude {
                model: Some("claude-model".into()),
                options: ClaudeOptions::default(),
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
            workdir: self.path().join("work"),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions {
                env: BTreeMap::from([("PATH".to_string(), path)]),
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

fn options(spec: &mut RunSpec) -> &mut ClaudeOptions {
    match &mut spec.agent {
        Agent::Claude { options, .. } => options,
        _ => unreachable!(),
    }
}

fn set_model(spec: &mut RunSpec, name: &str) {
    if let Agent::Claude { model, .. } = &mut spec.agent {
        *model = Some(name.into());
    }
}

fn run(spec: &RunSpec, prompt: &str) -> Result<Outcome, eevee::error::Error> {
    run_once(spec, prompt, &AtomicBool::new(false), None)
}

/// The variables the run's command line sets for Claude itself.
fn claude_vars(recorded: &Recorded) -> BTreeMap<String, String> {
    recorded
        .env
        .iter()
        .filter(|(key, _)| key.starts_with("CLAUDE_CODE_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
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

#[test]
fn none_profile_runs_the_tool_disabled_command_line() {
    let setup = Setup::replaying("claude-none", "tool-and-subagent.jsonl");
    let mut spec = setup.spec();
    spec.system_prompt = Some("You rate agent sessions.\nBe strict.".into());
    spec.answer_schema = Some(schema());
    // The structured answer isn't in this stream; only the command line matters here.
    let _ = run(&spec, "Rate this turn:\n$ cargo test\n12 passed");

    let seen = setup.recorded();
    // The tool-disabled print-mode command line, in its streaming form, entry for entry.
    assert_same_command_line(
        &seen.argv,
        &[
            "-p",
            "--output-format",
            "stream-json",
            "--model",
            "claude-model",
            "--tools",
            "",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--safe-mode",
            "--disable-slash-commands",
            "--no-chrome",
            "--verbose",
            "--json-schema",
            &serde_json::to_string(&schema()).unwrap(),
            "--system-prompt",
            "You rate agent sessions.\nBe strict.",
        ],
    );
    assert_eq!(seen.stdin, "Rate this turn:\n$ cargo test\n12 passed");
    assert_eq!(claude_vars(&seen), BTreeMap::new());
    assert_eq!(seen.env["HOME"], std::env::var("HOME").unwrap());
    assert_eq!(seen.cwd, spec.workdir.canonicalize().unwrap());

    // Each effort is the value Claude's `--effort` takes.
    for (effort, value) in [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::XHigh, "xhigh"),
        (Effort::Max, "max"),
    ] {
        spec.profile.effort = Some(effort);
        let _ = run(&spec, "Rate it.");
        let line = support::CommandLine::read(&setup.recorded().argv);
        assert_eq!(line.flags["--effort"], [value], "{effort:?}");
    }

    // An empty system prompt leaves Claude's own.
    spec.system_prompt = Some(String::new());
    let _ = run(&spec, "Rate it.");
    let line = support::CommandLine::read(&setup.recorded().argv);
    assert!(!line.flags.contains_key("--system-prompt"), "{line:?}");
}

/// One source form: the spec that expresses it and the command line and variables it runs with.
struct Form {
    name: &'static str,
    spec: RunSpec,
    argv: Vec<String>,
    vars: BTreeMap<String, String>,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// Each form ported, with neutral paths and tool names. The source passes the prompt as `-p`'s
/// argument; here it goes on stdin (`-p` takes no value), and a schema is compact JSON.
fn forms(setup: &Setup) -> Vec<Form> {
    let base = setup.spec();
    let compact = serde_json::to_string(&schema()).unwrap();
    let chat = "mcp__chat__*";

    // A poll: no tools, the user's settings only, no memory and no project instructions.
    let mut poll = base.clone();
    set_model(&mut poll, "poll-model");
    poll.profile.settings = Settings::User;
    poll.profile.effort = Some(Effort::High);
    poll.answer_schema = Some(schema());
    options(&mut poll).disable_auto_memory = true;
    options(&mut poll).disable_project_instructions = true;
    let poll_argv = strings(&[
        "--effort",
        "high",
        "-p",
        "--model",
        "poll-model",
        "--setting-sources",
        "user",
        "--strict-mcp-config",
        "--tools",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--json-schema",
        &compact,
        "--output-format",
        "stream-json",
        "--verbose",
    ]);

    // A review: auto mode in the user's setup, with extra folders, a helper allowed by name, a
    // connector denied, a spending limit, and a structured answer.
    let mut review = base.clone();
    set_model(&mut review, "review-model");
    review.profile = Profile {
        level: Level::Auto,
        settings: Settings::User,
        folders: vec![
            "/runs/r1".into(),
            "/checkouts/base".into(),
            "/trees".into(),
            "/skills/cache".into(),
        ],
        network: true,
        web: true,
        effort: Some(Effort::Medium),
        keep_session: false,
    };
    review.answer_schema = Some(schema());
    *options(&mut review) = ClaudeOptions {
        allowed_tools: strings(&[
            "Bash(my-tool read *)",
            "Bash(/opt/my-tool/bin/my-tool read *)",
        ]),
        disallowed_tools: strings(&[chat]),
        budget_usd: Some(5.0),
        disable_auto_memory: true,
        ..ClaudeOptions::default()
    };
    let review_argv = strings(&[
        "--effort",
        "medium",
        "-p",
        "--model",
        "review-model",
        "--permission-mode",
        "auto",
        "--permission-prompts",
        "none",
        "--max-budget-usd",
        "5",
        "--add-dir",
        "/runs/r1",
        "--add-dir",
        "/checkouts/base",
        "--add-dir",
        "/trees",
        "--add-dir",
        "/skills/cache",
        "--allowedTools",
        "Bash(my-tool read *)",
        "Bash(/opt/my-tool/bin/my-tool read *)",
        "--disallowedTools",
        chat,
        "--json-schema",
        &compact,
        "--no-session-persistence",
        "--output-format",
        "stream-json",
        "--verbose",
    ]);

    // An ask: auto mode in the user's setup, the session kept and resumed, partial messages.
    let mut ask = base.clone();
    set_model(&mut ask, "ask-model");
    ask.workdir = setup.path().join("work");
    ask.profile = Profile {
        level: Level::Auto,
        settings: Settings::User,
        folders: vec![
            "/runs/r1".into(),
            "/asks/empty".into(),
            "/trees".into(),
            "/asks/workspace".into(),
        ],
        network: true,
        web: true,
        effort: Some(Effort::High),
        keep_session: true,
    };
    ask.resume = Some("s-prev".into());
    *options(&mut ask) = ClaudeOptions {
        partial_messages: true,
        disable_auto_memory: true,
        ..ClaudeOptions::default()
    };
    let ask_argv = strings(&[
        "--effort",
        "high",
        "-p",
        "--model",
        "ask-model",
        "--permission-mode",
        "auto",
        "--permission-prompts",
        "none",
        "--add-dir",
        "/runs/r1",
        "/asks/empty",
        "/trees",
        "/asks/workspace",
        "--resume",
        "s-prev",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--verbose",
    ]);

    // A read: read-only with only the workdir's project settings, its own tool list, reads
    // allowed by name, git and a connector denied, web tools on, partial messages.
    let mut read = base.clone();
    set_model(&mut read, "read-model");
    read.profile = Profile {
        level: Level::ReadOnly,
        settings: Settings::None,
        folders: vec![
            "/runs/r1".into(),
            "/home/user/.claude/skills".into(),
            "/trees".into(),
        ],
        network: true,
        web: true,
        effort: Some(Effort::High),
        keep_session: false,
    };
    let reads = [
        "Bash(my-tool view *)",
        "Bash(my-tool diff *)",
        "Bash(my-tool list *)",
        "Bash(my-tool checks *)",
        "Bash(helper read *)",
        "Bash(/opt/helper/bin/helper read *)",
    ];
    *options(&mut read) = ClaudeOptions {
        tools: Some(strings(&[
            "Read",
            "Grep",
            "Glob",
            "Skill",
            "Bash",
            "WebFetch",
            "WebSearch",
        ])),
        allowed_tools: strings(&reads),
        disallowed_tools: strings(&["Bash(git *)", chat]),
        partial_messages: true,
        disable_auto_memory: true,
        ..ClaudeOptions::default()
    };
    let mut read_argv = strings(&[
        "--effort",
        "high",
        "-p",
        "--model",
        "read-model",
        "--setting-sources",
        "project",
        "--strict-mcp-config",
        "--tools",
        "Read,Grep,Glob,Skill,Bash,WebFetch,WebSearch",
        "--allowedTools",
    ]);
    read_argv.extend(strings(&reads));
    read_argv.extend(strings(&[
        "WebFetch",
        "WebSearch",
        "--disallowedTools",
        "Bash(git *)",
        chat,
        "--permission-mode",
        "dontAsk",
        "--add-dir",
        "/runs/r1",
        "/home/user/.claude/skills",
        "/trees",
        "--no-session-persistence",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--verbose",
    ]));

    // A resolution: read-only with only the shell, which runs the reads allowed by name.
    let mut resolution = base.clone();
    set_model(&mut resolution, "review-model");
    resolution.profile = Profile {
        level: Level::ReadOnly,
        settings: Settings::None,
        folders: Vec::new(),
        network: true,
        web: false,
        effort: Some(Effort::High),
        keep_session: false,
    };
    let resolution_reads = [
        "Bash(my-tool list:*)",
        "Bash(my-tool view:*)",
        "Bash(my-tool search:*)",
    ];
    *options(&mut resolution) = ClaudeOptions {
        tools: Some(strings(&["Bash"])),
        allowed_tools: strings(&resolution_reads),
        disallowed_tools: strings(&[chat]),
        disable_auto_memory: true,
        ..ClaudeOptions::default()
    };
    let mut resolution_argv = strings(&[
        "--effort",
        "high",
        "-p",
        "--model",
        "review-model",
        "--setting-sources",
        "project",
        "--strict-mcp-config",
        "--tools",
        "Bash",
        "--allowedTools",
    ]);
    resolution_argv.extend(strings(&resolution_reads));
    resolution_argv.extend(strings(&[
        "--permission-mode",
        "dontAsk",
        "--disallowedTools",
        chat,
        "--no-session-persistence",
        "--output-format",
        "stream-json",
        "--verbose",
    ]));

    let memory_off = vars(&[("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")]);
    vec![
        Form {
            name: "poll",
            spec: poll,
            argv: poll_argv,
            vars: vars(&[
                ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
                ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
            ]),
        },
        Form {
            name: "review",
            spec: review,
            argv: review_argv,
            vars: memory_off.clone(),
        },
        Form {
            name: "ask",
            spec: ask,
            argv: ask_argv,
            vars: memory_off.clone(),
        },
        Form {
            name: "read",
            spec: read,
            argv: read_argv,
            vars: memory_off.clone(),
        },
        Form {
            name: "resolution",
            spec: resolution,
            argv: resolution_argv,
            vars: memory_off,
        },
    ]
}

#[test]
fn each_source_form_keeps_its_command_line() {
    let setup = Setup::replaying("claude-forms", "resumed.jsonl");
    for form in forms(&setup) {
        std::fs::remove_dir_all(setup.record()).unwrap();
        std::fs::create_dir_all(setup.record()).unwrap();
        let _ = run(&form.spec, "What changed?");
        let seen = setup.recorded();
        println!("form {}", form.name);
        assert_same_command_line(&seen.argv, &form.argv);
        assert_eq!(claude_vars(&seen), form.vars, "{}", form.name);
        assert_eq!(seen.stdin, "What changed?", "{}", form.name);
    }
}

#[test]
fn a_tools_entry_that_hides_commands_or_the_web_is_refused() {
    // Claude's `--tools` splits on commas and on spaces outside parentheses, and reads `default`
    // and `preset:default` as its default set, which holds the shell and the web tools: a list
    // eevee joins can't hide either from the check.
    let setup = Setup::replaying("claude-tools-hidden", "resumed.jsonl");
    let base = setup.spec();
    let mut cases: Vec<(String, RunSpec, &str)> = Vec::new();
    for tools in [
        &["Read,Bash"][..],
        &["default"],
        &[" Read , Bash "],
        &["Read", "Default"],
        &["Read Bash"],
        &["Read,preset:default"],
        &["Read Bash(git log *)"],
    ] {
        for level in [Level::ReadOnly, Level::Auto] {
            let mut spec = base.clone();
            spec.profile.level = level;
            if level == Level::Auto {
                spec.profile.settings = Settings::User;
            }
            spec.profile.web = true;
            options(&mut spec).tools = Some(strings(tools));
            cases.push((format!("{tools:?} at {level:?}"), spec, "network: false"));
        }
    }
    for tools in [
        &["Read,WebFetch"][..],
        &["default"],
        &["Read WebFetch"],
        &["Read,preset:default"],
    ] {
        for level in [Level::ReadOnly, Level::Auto] {
            let mut spec = base.clone();
            spec.profile.level = level;
            spec.profile.network = true;
            if level == Level::Auto {
                spec.profile.settings = Settings::User;
            }
            options(&mut spec).tools = Some(strings(tools));
            cases.push((
                format!("{tools:?} at {level:?}, web off"),
                spec,
                "web: false",
            ));
        }
    }
    // An empty name in a comma list, a preset other than the default, and a list that can't be
    // split.
    for (tools, word) in [
        (&["Read,,Grep"][..], "empty"),
        (&["Read,"], "empty"),
        (&["", "Read"], "empty"),
        (&["preset:minimal"], "preset"),
        (&["Read Bash(git"], "parenthes"),
    ] {
        let mut spec = base.clone();
        spec.profile.level = Level::ReadOnly;
        options(&mut spec).tools = Some(strings(tools));
        cases.push((format!("{tools:?}"), spec, word));
    }
    for (name, spec, word) in cases {
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        assert!(error.message.contains(word), "{name}: {word:?} in {error}");
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        assert!(!setup.ran(), "{name}: claude ran");
    }
    // A list without them still runs.
    let mut spec = base.clone();
    spec.profile.level = Level::ReadOnly;
    options(&mut spec).tools = Some(strings(&["Read,Grep", "Glob LS", " Read(src/**) "]));
    assert_eq!(spec.check(), Ok(()));
}

#[test]
fn a_padded_or_empty_tool_rule_is_refused_by_name() {
    // Whether Claude trims a rule is its own; eevee doesn't guess.
    let setup = Setup::replaying("claude-padded-rules", "resumed.jsonl");
    let base = setup.spec();
    for (field, rule) in [
        ("allowed_tools", " Bash(ls)"),
        ("allowed_tools", "Read "),
        ("allowed_tools", ""),
        ("disallowed_tools", "WebFetch\n"),
        ("disallowed_tools", ""),
    ] {
        let mut spec = base.clone();
        spec.profile.level = Level::ReadOnly;
        match field {
            "allowed_tools" => options(&mut spec).allowed_tools = strings(&["Read", rule]),
            _ => options(&mut spec).disallowed_tools = strings(&[rule]),
        }
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field} {rule:?}: {error}");
        for word in [field, &format!("{rule:?}")] {
            assert!(error.message.contains(word), "{word:?} in {error}");
        }
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(!setup.ran(), "claude ran");
    }
}

#[test]
fn network_false_with_the_users_mcp_servers_is_refused() {
    // At auto with the user's settings Claude loads the user's MCP servers, whose tools can reach
    // the network whatever its own tools are.
    let setup = Setup::replaying("claude-user-mcp", "resumed.jsonl");
    let mut spec = setup.spec();
    spec.profile.level = Level::Auto;
    spec.profile.settings = Settings::User;
    options(&mut spec).tools = Some(strings(&["Read", "Edit"]));
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    for word in ["claude", "network: false", "settings: user", "MCP"] {
        assert!(error.message.contains(word), "{word:?} in {error}");
    }
    assert_eq!(run(&spec, "Go.").unwrap_err().kind, Kind::Refused);
    assert!(!setup.ran());
    // With the network on, or the user's settings off on a provider's fresh home, it runs.
    spec.profile.network = true;
    assert_eq!(spec.check(), Ok(()));
    // A session at ask, and a run at full, load them too.
    for level in [Level::Ask, Level::Full] {
        let mut spec = setup.spec();
        spec.profile.level = level;
        spec.profile.settings = Settings::User;
        spec.allow_full_locally = true;
        options(&mut spec).tools = Some(strings(&["Read", "Edit"]));
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{level:?}: {error}");
        assert!(error.message.contains("MCP"), "{level:?}: {error}");
    }
}

#[test]
fn a_setting_claude_cant_enforce_is_refused() {
    let setup = Setup::replaying("claude-refused", "resumed.jsonl");
    let base = setup.spec();
    let with = |change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let cases: Vec<(RunSpec, &[&str])> = vec![
        // Claude's commands can always reach the network.
        (
            with(&|s| {
                s.profile.level = Level::Auto;
                s.profile.settings = Settings::User;
            }),
            &["claude", "network: false"],
        ),
        (
            with(&|s| {
                s.profile.level = Level::ReadOnly;
                options(s).tools = Some(strings(&["Read", "Bash"]));
            }),
            &["claude", "network: false"],
        ),
        // The user's allow rules would approve more than reads.
        (
            with(&|s| {
                s.profile.level = Level::ReadOnly;
                s.profile.settings = Settings::User;
            }),
            &["claude", "read_only", "settings: user"],
        ),
        // Web tools named while web is off.
        (
            with(&|s| {
                s.profile.level = Level::ReadOnly;
                options(s).tools = Some(strings(&["Read", "WebFetch"]));
            }),
            &["claude", "web: false", "WebFetch"],
        ),
        // Level none has no tools.
        (
            with(&|s| options(s).tools = Some(strings(&["Read"]))),
            &["claude", "none", "tools"],
        ),
        // Nobody answers an approval in a one-shot run.
        (
            with(&|s| {
                s.profile.level = Level::Ask;
                s.profile.network = true;
            }),
            &["claude", "ask"],
        ),
        // Auto mode with settings off has no source, and would still load MCP servers.
        (
            with(&|s| {
                s.profile.level = Level::Auto;
                s.profile.network = true;
            }),
            &["claude", "auto", "settings: none"],
        ),
        // Claude's lowest effort is low.
        (
            with(&|s| s.profile.effort = Some(Effort::Minimal)),
            &["claude", "effort", "minimal"],
        ),
        // And its highest is max: ultra is Codex's.
        (
            with(&|s| s.profile.effort = Some(Effort::Ultra)),
            &["claude", "effort", "ultra"],
        ),
        // A spending limit Claude can't hold.
        (
            with(&|s| options(s).budget_usd = Some(-1.0)),
            &["claude", "budget_usd"],
        ),
        (
            with(&|s| options(s).budget_usd = Some(f64::NAN)),
            &["claude", "budget_usd"],
        ),
        (
            with(&|s| options(s).budget_usd = Some(f64::INFINITY)),
            &["claude", "budget_usd"],
        ),
        // Everything allowed needs a provider.
        (
            with(&|s| {
                s.profile.level = Level::Full;
                s.profile.network = true;
            }),
            &["full"],
        ),
    ];
    for (spec, words) in cases {
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in words {
            assert!(
                error.message.contains(word),
                "{word:?} in {:?}",
                error.message
            );
        }
        assert!(!setup.ran(), "a refused run started claude: {error}");
    }

    // The same settings where Claude can enforce them run.
    let mut fine = base.clone();
    fine.profile.level = Level::ReadOnly;
    assert!(fine.check().is_ok());
    fine.profile.level = Level::Auto;
    fine.profile.settings = Settings::User;
    fine.profile.network = true;
    options(&mut fine).budget_usd = Some(0.0);
    assert!(fine.check().is_ok());
    let error = with(&|s| s.profile.level = Level::Auto)
        .check()
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
}

#[test]
fn a_workdirs_own_claude_settings_are_refused_with_settings_none() {
    for file in ["settings.json", "settings.local.json"] {
        let setup = Setup::replaying("claude-project-settings", "resumed.jsonl");
        let mut spec = setup.spec();
        spec.profile.level = Level::ReadOnly;
        spec.profile.network = true;
        assert!(spec.check().is_ok());

        // Its allow rules would approve commands under dontAsk, and its hooks would run.
        let settings = spec.workdir.join(".claude").join(file);
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, r#"{"permissions": {"allow": ["Bash"]}}"#).unwrap();
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in ["claude", "settings: none", &settings.display().to_string()] {
            assert!(
                error.message.contains(word),
                "{word:?} in {:?}",
                error.message
            );
        }
        assert!(!setup.ran(), "a refused run started claude");

        // Level none's safe mode turns project settings off too.
        spec.profile.level = Level::None;
        assert!(spec.check().is_ok());
    }
}

#[test]
fn a_workdirs_claude_folder_that_isnt_a_plain_folder_is_refused_with_settings_none() {
    // A link the check can't follow, such as one through `/proc/self/cwd`, which is Claude's own
    // workdir when it reads its settings, and a file where the folder would be.
    for name in ["link", "file"] {
        let setup = Setup::replaying(&format!("claude-project-folder-{name}"), "resumed.jsonl");
        let mut spec = setup.spec();
        spec.profile.level = Level::ReadOnly;
        spec.profile.network = true;
        let folder = spec.workdir.join(".claude");
        match name {
            "link" => std::os::unix::fs::symlink("/proc/self/cwd/sub", &folder).unwrap(),
            _ => std::fs::write(&folder, "").unwrap(),
        }
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        for word in ["claude", "settings: none", &folder.display().to_string()] {
            assert!(error.message.contains(word), "{name}: {word:?} in {error}");
        }
        assert!(!setup.ran(), "a refused run started claude");
    }
}

#[test]
fn the_schema_keeps_its_key_order() {
    let setup = Setup::replaying("claude-schema-order", "resumed.jsonl");
    let mut spec = setup.spec();
    let written = r#"{"type":"object","required":["verdict","reason"],"properties":{"verdict":{"type":"string"},"reason":{"type":"string"},"approval":{"type":"boolean"}},"additionalProperties":false}"#;
    spec.answer_schema = Some(serde_json::from_str(written).unwrap());
    let _ = run(&spec, "Judge it.");
    let line = support::CommandLine::read(&setup.recorded().argv);
    assert_eq!(line.flags["--json-schema"], [written]);
}

#[test]
fn a_failed_run_returns_its_error_and_keeps_its_stderr() {
    // Claude's own error, from its result line, with what it wrote to stderr kept in a file.
    let setup = Setup::bare("claude-failed");
    recording_stand_in(
        &setup.folder.bin(),
        "claude",
        &setup.record(),
        &format!(
            "echo 'structured output retries ran out' >&2\n/bin/cat '{}'\nexit 1",
            fixture("retries-exhausted.jsonl").display()
        ),
    );
    let outcome = run(&setup.spec(), "Rate it.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(outcome.exit_code, Some(1));
    assert_eq!(
        outcome.error.as_deref(),
        Some("error_max_structured_output_retries: x")
    );
    assert_eq!(
        std::fs::read_to_string(&outcome.transcript.stderr).unwrap(),
        "structured output retries ran out\n"
    );
    assert_eq!(
        outcome.transcript.stderr.parent(),
        outcome.transcript.raw.parent()
    );

    // A run that ended well has no error.
    let setup = Setup::replaying("claude-succeeded", "resumed.jsonl");
    let outcome = run(&setup.spec(), "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.signal, None);
    assert_eq!(
        std::fs::read_to_string(&outcome.transcript.stderr).unwrap(),
        ""
    );

    // A non-zero exit fails a run whose result said it succeeded, with the end of its stderr.
    let setup = Setup::bare("claude-exit");
    recording_stand_in(
        &setup.folder.bin(),
        "claude",
        &setup.record(),
        &format!(
            "/bin/cat '{}'\necho 'claude: lost the session file' >&2\nexit 2",
            fixture("resumed.jsonl").display()
        ),
    );
    let outcome = run(&setup.spec(), "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(outcome.exit_code, Some(2));
    assert_eq!(
        outcome.error.as_deref(),
        Some("claude: lost the session file")
    );

    // A CLI that dies without a result fails with the end of its stderr.
    let setup = Setup::running(
        "claude-crashed",
        "echo 'cannot reach the model' >&2\nexit 3",
    );
    let error = run(&setup.spec(), "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Failed);
    assert!(error.message.contains("cannot reach the model"), "{error}");
    assert_eq!(error.exit_code, Some(3));

    assert_eq!(error.signal, None);

    // A CLI a signal ended has no exit code, but the signal.
    let setup = Setup::running("claude-killed", "kill -9 $$");
    let error = run(&setup.spec(), "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert_eq!(error.exit_code, None);
    assert_eq!(error.signal, Some(9));
    // One a signal ended after its result fails the run, with the signal.
    let setup = Setup::running(
        "claude-terminated",
        &format!(
            "/bin/cat '{}'\nkill -TERM $$",
            fixture("resumed.jsonl").display()
        ),
    );
    let outcome = run(&setup.spec(), "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.signal, Some(15));
    // Nor has a refusal.
    let mut spec = setup.spec();
    spec.profile.level = Level::Ask;
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(error.exit_code, None);
}

#[test]
fn a_schema_answer_is_returned_and_checked() {
    let setup = Setup::replaying("claude-schema", "structured.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    let outcome = run(&spec, "Rate it.").unwrap();
    assert_eq!(
        outcome.structured,
        Some(json!({"score": 0.75, "tags": ["ok"]}))
    );
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.session_id.as_deref(), Some("s-schema"));
    assert_eq!(
        outcome.usage,
        Some(Usage {
            input_tokens: 300,
            output_tokens: 25,
            cache_read_tokens: 10,
            cache_write_tokens: 40,
            cost_usd: Some(0.02),
        })
    );

    for stream in ["structured-unfit.jsonl", "structured-missing.jsonl"] {
        let setup = Setup::replaying("claude-schema-bad", stream);
        let mut spec = setup.spec();
        spec.answer_schema = Some(schema());
        let error = run(&spec, "Rate it.").unwrap_err();
        assert_eq!(error.kind, Kind::AnswerInvalid, "{stream}: {error}");
    }

    // Claude giving up on the schema is a failed run, not an answer to check.
    let setup = Setup::replaying("claude-schema-gave-up", "retries-exhausted.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    let outcome = run(&spec, "Rate it.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(outcome.structured, None);

    // A schema that isn't one is refused before Claude starts.
    let setup = Setup::replaying("claude-schema-broken", "structured.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(json!({"type": 12}));
    assert_eq!(run(&spec, "Rate it.").unwrap_err().kind, Kind::Refused);
    assert!(!setup.ran());
}

#[test]
fn resume_passes_the_session_and_returns_its_id() {
    let setup = Setup::replaying("claude-resume", "resumed.jsonl");
    let mut spec = setup.spec();
    spec.profile.keep_session = true;
    spec.resume = Some("s-prev".into());
    let outcome = run(&spec, "Does it still pass?").unwrap();
    let line = support::CommandLine::read(&setup.recorded().argv);
    assert_eq!(line.flags["--resume"], ["s-prev"]);
    assert!(!line.flags.contains_key("--no-session-persistence"));
    assert_eq!(outcome.session_id.as_deref(), Some("s-prev"));
    assert_eq!(outcome.answer, "It still passes.");
    assert_eq!(outcome.structured, None);
    assert_eq!(outcome.end, EndReason::Completed);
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

/// The call `message` made to the tool `name`, with its `output` once it has one.
fn call(message: &str, name: &str, input: Value, output: Option<&str>) -> ToolCall {
    ToolCall {
        message_id: Some(message.into()),
        name: name.into(),
        input,
        output: output.map(str::to_string),
        outcome: None,
    }
}

fn turn_started(session: &str, version: Option<&str>) -> Event {
    Event::TurnStarted {
        turn_id: "turn-1".into(),
        session_id: Some(session.into()),
        agent: Some(AgentInfo {
            name: "claude-code".into(),
            version: version.map(str::to_string),
        }),
    }
}

fn info(message: &str, model: &str, input: u64, output: u64, cache_read: u64) -> Event {
    Event::MessageInfo {
        message_id: message.into(),
        model: Some(model.into()),
        usage: Some(TokenCounts {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
        }),
    }
}

fn raw(line: &str) -> Event {
    Event::Raw {
        source: "claude".into(),
        value: serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.into())),
    }
}

/// Runs the fixture `stream`, returning what the channel got, after checking the transcript
/// files hold the same: the stream as Claude printed it, and the events as JSON lines.
fn events_of(stream: &str) -> (Outcome, Vec<Event>) {
    let setup = Setup::replaying("claude-events", stream);
    let (sender, receiver) = mpsc::channel();
    let outcome = run_once(&setup.spec(), "Go.", &AtomicBool::new(false), Some(&sender)).unwrap();
    drop(sender);
    let sent: Vec<Event> = receiver.iter().collect();
    assert_eq!(
        std::fs::read(&outcome.transcript.raw).unwrap(),
        std::fs::read(fixture(stream)).unwrap()
    );
    let written: Vec<Event> = std::fs::read_to_string(&outcome.transcript.events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(written, sent);
    assert!(
        outcome
            .transcript
            .raw
            .starts_with(setup.path().join("transcripts"))
    );
    (outcome, sent)
}

#[test]
fn the_stream_becomes_events() {
    let lines: Vec<String> = std::fs::read_to_string(fixture("tool-and-subagent.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let (outcome, events) = events_of("tool-and-subagent.jsonl");
    let echo = json!({"command": "echo hi"});
    let task = json!({"description": "Say hi", "prompt": "Say hi in one word."});
    let in_subagent = |event: Event| Event::SubAgentEvent {
        agent_id: "toolu_task".into(),
        event: Box::new(event),
    };
    assert_eq!(
        events,
        vec![
            raw(&lines[0]),
            turn_started("c1", Some("2.1.314")),
            info("msg_1", "claude-sonnet-5-5", 120, 12, 80),
            Event::Thinking {
                text: "I should run echo first.".into(),
                message_id: Some("msg_1".into()),
            },
            info("msg_1", "claude-sonnet-5-5", 120, 20, 80),
            step(
                "toolu_echo",
                ToolKind::Execute,
                "echo hi",
                StepStatus::Running,
                call("msg_1", "Bash", echo.clone(), None),
            ),
            step(
                "toolu_echo",
                ToolKind::Execute,
                "echo hi",
                StepStatus::Completed,
                call("msg_1", "Bash", echo, Some("hi")),
            ),
            info("msg_2", "claude-sonnet-5-5", 150, 18, 0),
            Event::SubAgent {
                agent_id: "toolu_task".into(),
                title: "Say hi".into(),
                status: StepStatus::Running,
                call: Some(call("msg_2", "Task", task.clone(), None)),
                native_item_id: Some("toolu_task".into()),
                native_status: None,
            },
            // The subagent's own lines.
            in_subagent(Event::UserMessage {
                text: "Say hi in one word.".into(),
            }),
            in_subagent(info("msg_s1", "claude-haiku-5", 30, 2, 0)),
            in_subagent(Event::Message {
                message_id: "msg_s1".into(),
                text: "Hi".into(),
            }),
            Event::SubAgent {
                agent_id: "toolu_task".into(),
                title: "Say hi".into(),
                status: StepStatus::Completed,
                call: Some(call("msg_2", "Task", task, Some("Hi"))),
                native_item_id: Some("toolu_task".into()),
                native_status: None,
            },
            info("msg_3", "claude-sonnet-5-5", 200, 9, 0),
            Event::Message {
                message_id: "msg_3".into(),
                text: "{\"reply\": \"hi\"}".into()
            },
            Event::Usage {
                input_tokens: 470,
                output_tokens: 49,
                cache_read_tokens: 80,
                cache_write_tokens: 0,
                cost_usd: Some(0.01)
            },
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None
            },
        ]
    );
    assert_eq!(outcome.answer, "{\"reply\": \"hi\"}");
    assert_eq!(outcome.session_id.as_deref(), Some("c1"));
    assert_eq!(outcome.end, EndReason::Completed);

    // Partial messages: deltas as they come, then each message whole.
    let lines: Vec<String> = std::fs::read_to_string(fixture("partial-messages.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let (outcome, events) = events_of("partial-messages.jsonl");
    let read = json!({"file_path": "/work/diff.patch"});
    let delta = |id: &str, text: &str| Event::MessageDelta {
        message_id: id.into(),
        text: text.into(),
    };
    assert_eq!(
        events,
        vec![
            turn_started("s1", Some("2.1.314")),
            delta("msg_1", "Let me read "),
            delta("msg_1", "the diff."),
            raw(&lines[4]),
            Event::Message {
                message_id: "msg_1".into(),
                text: "Let me read the diff.".into()
            },
            step(
                "toolu_1",
                ToolKind::Read,
                "Read /work/diff.patch",
                StepStatus::Running,
                call("msg_1", "Read", read.clone(), None),
            ),
            step(
                "toolu_1",
                ToolKind::Read,
                "Read /work/diff.patch",
                StepStatus::Failed,
                call("msg_1", "Read", read, Some("no such file")),
            ),
            // A message whose start names no id gets one of its own.
            delta("message-1", "Nothing "),
            delta("message-1", "broke."),
            Event::Message {
                message_id: "message-1".into(),
                text: "Nothing broke.".into()
            },
            // The recording's boundary has no uuid.
            Event::Compacted {
                summary: None,
                native_id: Some("s1".into()),
                boundary_id: None,
            },
            raw("not json"),
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None
            },
        ]
    );
    assert_eq!(outcome.answer, "Nothing broke.");
    assert_eq!(outcome.usage, None);
}

#[test]
fn a_messages_text_blocks_join_with_a_blank_line_as_it_streams() {
    let (outcome, events) = events_of("text-blocks.jsonl");
    let delta = |text: &str| Event::MessageDelta {
        message_id: "msg_1".into(),
        text: text.into(),
    };
    let message = |text: &str| Event::Message {
        message_id: "msg_1".into(),
        text: text.into(),
    };
    assert_eq!(
        events,
        vec![
            turn_started("s-blocks", Some("2.1.314")),
            delta("First "),
            delta("part."),
            message("First part."),
            // The second block's text starts after a blank line, as the finished message has it.
            delta("\n\nSecond "),
            delta("part."),
            message("First part.\n\nSecond part."),
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None
            },
        ]
    );
    let streamed: String = events
        .iter()
        .filter_map(|event| match event {
            Event::MessageDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, "First part.\n\nSecond part.");
    assert_eq!(outcome.answer, "First part.\n\nSecond part.");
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

/// A stand-in that starts a child, writes both process ids, and waits.
const SLEEPER: &str = "here=\"${0%/*}/..\"\n\
     /bin/sleep 30 &\n\
     echo $! > \"$here/child.pid\"\n\
     echo $$ > \"$here/leader.pid\"\n\
     printf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-slow\"}'\n\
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

#[test]
fn a_timeout_kills_the_process_group() {
    let setup = Setup::running("claude-timeout", SLEEPER);
    let mut spec = setup.spec();
    spec.timeout = Duration::from_millis(1500);
    support::warm_version(&spec);
    let started = Instant::now();
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.exit_code, None);
    assert!(started.elapsed() < Duration::from_secs(10));
    // The error names the run's transcript, whose files are there to keep.
    let transcript = error.transcript.as_ref().expect("a transcript");
    assert!(
        transcript
            .stderr
            .starts_with(setup.path().join("transcripts"))
    );
    for file in [&transcript.raw, &transcript.events, &transcript.stderr] {
        assert!(file.exists(), "{}", file.display());
    }
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "the CLI outlived its timeout");
    assert!(gone_soon(child), "the CLI's child outlived its timeout");
}

#[test]
fn cancel_stops_it() {
    let setup = Setup::running("claude-cancel", SLEEPER);
    let spec = setup.spec();
    let cancel = AtomicBool::new(false);
    let (sender, receiver) = mpsc::channel();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Cancel once the CLI has started and said something.
            let first = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(first, turn_started("s-slow", Some("2.1.314")));
            cancel.store(true, Ordering::SeqCst);
            receiver
        });
        run_once(&spec, "Go.", &cancel, Some(&sender)).unwrap_err()
    });
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert_eq!(error.exit_code, None);
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "the CLI outlived its cancel");
    assert!(gone_soon(child), "the CLI's child outlived its cancel");

    // The events file says how the turn ended.
    let runs: Vec<PathBuf> = std::fs::read_dir(setup.path().join("transcripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        error.transcript.as_ref().map(|t| t.events.clone()),
        Some(runs[0].join("events.jsonl"))
    );
    let events = std::fs::read_to_string(runs[0].join("events.jsonl")).unwrap();
    let last: Event = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!(
        last,
        Event::TurnEnded {
            reason: EndReason::Interrupted,
            error: Some("cancelled".into())
        }
    );

    // A run cancelled before it starts never starts the CLI.
    let setup = Setup::replaying("claude-cancelled-early", "resumed.jsonl");
    let error = run_once(&setup.spec(), "Go.", &AtomicBool::new(true), None).unwrap_err();
    assert_eq!(error.kind, Kind::Cancelled);
    assert_eq!(error.transcript, None);
    assert!(!setup.ran());
}

#[test]
fn the_events_file_ends_with_the_runs_real_end() {
    use support::{assert_ends, run_with_events};

    // A run that went well ends completed.
    let setup = Setup::replaying("claude-end-ok", "resumed.jsonl");
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Completed);
    assert_ends(&sent, &written, EndReason::Completed, None);

    // An answer that doesn't fit the schema fails the run after its result said it completed.
    let setup = Setup::replaying("claude-end-unfit", "structured-unfit.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    let (result, sent, written) = run_with_events(&spec, "Rate it.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::AnswerInvalid);
    assert!(error.transcript.is_some(), "{error:?}");
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));

    // A non-zero exit after a result that said it succeeded.
    let setup = Setup::bare("claude-end-exit");
    recording_stand_in(
        &setup.folder.bin(),
        "claude",
        &setup.record(),
        &format!(
            "/bin/cat '{}'\necho 'claude: lost the session file' >&2\nexit 2",
            fixture("resumed.jsonl").display()
        ),
    );
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Failed);
    assert_ends(
        &sent,
        &written,
        EndReason::Failed,
        Some("claude: lost the session file"),
    );

    // A CLI that dies without a result.
    let setup = Setup::running(
        "claude-end-crash",
        "echo 'cannot reach the model' >&2\nexit 3",
    );
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    let error = result.unwrap_err();
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));
    let stderr = std::fs::read_to_string(&error.transcript.unwrap().stderr).unwrap();
    assert_eq!(stderr, "cannot reach the model\n");

    // A CLI that can't start: its interpreter is missing, once it has told eevee its version. The
    // new file keeps the stand-in's mode, so the start fails for the interpreter, not for a lost
    // execute bit. Under qemu's user-mode emulation, as in an amd64 container on an arm64 Mac, a
    // start that fails this way still spawns and exits 127, since qemu runs glibc's vfork as a fork
    // and the failure never reaches eevee; real Linux and macOS report it.
    let setup = Setup::running("claude-end-unstarted", "exit 0");
    support::bare_stand_in(
        &setup.folder.bin(),
        "claude",
        "[ \"$1\" = --version ] && echo '2.1.314 (Claude Code)'\n\
         printf '#!/nonexistent/interpreter\\n' > \"$0.new\" && /bin/chmod 755 \"$0.new\" && \
         /bin/mv \"$0.new\" \"$0\"",
    );
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.starts_with("can't start claude"), "{error}");
    // ENOENT, the missing interpreter, on macOS and Linux alike.
    assert!(error.message.ends_with("(os error 2)"), "{error}");
    assert!(error.transcript.is_some(), "{error:?}");
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));
}

#[test]
fn a_context_budget_or_settings_report_is_refused() {
    // Only a session's auto-compaction takes a context budget, and only a session's turns read
    // Claude's settings; no print-mode run does either.
    let session_only = [
        (
            "context_budget",
            ClaudeOptions {
                context_budget: Some(200_000),
                ..ClaudeOptions::default()
            },
        ),
        (
            "report_settings",
            ClaudeOptions {
                report_settings: true,
                ..ClaudeOptions::default()
            },
        ),
        (
            "session_id",
            ClaudeOptions {
                session_id: Some("0b1d6c56-4f2a-4c3e-9a51-2f7e8d9c0a1b".into()),
                ..ClaudeOptions::default()
            },
        ),
    ];
    for (name, options) in session_only {
        let setup = Setup::replaying(&format!("claude-{name}"), "resumed.jsonl");
        let mut spec = setup.spec();
        spec.agent = Agent::Claude {
            model: None,
            options,
        };
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(name), "{error}");
        assert!(!setup.ran(), "a refused run started claude");
    }
}

#[test]
fn a_timeout_too_far_off_to_say_is_no_deadline() {
    // `Duration::MAX` can't be added to the clock; the run has no deadline, as a session's turn
    // then has none, and ends when Claude does.
    let setup = Setup::replaying("claude-no-deadline", "resumed.jsonl");
    let mut spec = setup.spec();
    spec.timeout = Duration::MAX;
    let outcome = run(&spec, "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.exit_code, Some(0));
}

#[test]
fn a_flag_shaped_or_blank_id_or_model_is_refused() {
    // `--resume` takes an optional value, so a value starting with `-` would be read as a flag.
    let setup = Setup::replaying("claude-flag-values", "resumed.jsonl");
    let mut base = setup.spec();
    base.profile.keep_session = true;
    for bad in [
        "",
        "--dangerously-skip-permissions",
        "-r",
        "a b",
        "a\nb",
        "a\u{7}",
    ] {
        let mut spec = base.clone();
        spec.resume = Some(bad.into());
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{bad:?}: {error}");
        assert!(error.message.contains("resume"), "{bad:?}: {error}");
        assert_eq!(run(&spec, "Go.").unwrap_err().kind, Kind::Refused);
        let mut spec = base.clone();
        set_model(&mut spec, bad);
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{bad:?}: {error}");
        assert!(error.message.contains("model"), "{bad:?}: {error}");
    }
    // A folder or a tool rule shaped like a flag would be read as one after `--add-dir` or
    // `--allowedTools`.
    let mut spec = base.clone();
    spec.profile.folders = vec![PathBuf::from("-x")];
    let error = spec.check().unwrap_err();
    assert!(error.message.contains("profile.folders"), "{error}");
    for rules in [
        |o: &mut ClaudeOptions| o.allowed_tools = strings(&["--dangerously-skip-permissions"]),
        |o: &mut ClaudeOptions| o.disallowed_tools = strings(&["-x"]),
        |o: &mut ClaudeOptions| o.tools = Some(strings(&["-Read"])),
    ] {
        let mut spec = base.clone();
        spec.profile.level = Level::ReadOnly;
        rules(options(&mut spec));
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    assert!(!setup.ran());
    // Good ones go as one argument each, `--flag=value`.
    let mut spec = base.clone();
    spec.resume = Some("s-1".into());
    spec.system_prompt = Some("-starts with a dash".into());
    run(&spec, "Go.").unwrap();
    let argv = setup.recorded().argv;
    for arg in [
        "--resume=s-1",
        "--model=claude-model",
        "--system-prompt=-starts with a dash",
    ] {
        assert!(argv.iter().any(|a| a == arg), "{arg} in {argv:?}");
    }
}

#[test]
fn the_runs_timeout_covers_its_version_check() {
    let setup = Setup::bare("claude-slow-version");
    support::bare_stand_in(
        &setup.folder.bin(),
        "claude",
        "[ \"$1\" = --version ] && { /bin/sleep 2.5; echo '2.1.314 (Claude Code)'; exit 0; }\n\
         printf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}'\n\
         exec /bin/sleep 30",
    );
    let mut spec = setup.spec();
    spec.timeout = Duration::from_secs(3);
    let started = Instant::now();
    let error = run(&spec, "Go.").unwrap_err();
    let took = started.elapsed();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(error.message.contains("3s"), "{error}");
    // A timeout that started after the check would end 2.5 + 3 s in.
    assert!(
        took < Duration::from_millis(5300),
        "a 3 s run took {took:?}"
    );
}
