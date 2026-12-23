//! `run_once` for Devin: each (level, settings, options) keeps the command line the run it is
//! ported from uses, what Devin can't enforce is refused, its export becomes events and an
//! outcome, an answer file is read and checked against the schema, and every run that doesn't
//! keep its session deletes it, after a timeout or a cancel too. The `devin` here is a stand-in
//! on a temporary `PATH` that records how it was started, writes a recorded export, and records
//! the sessions `devin rm` deletes. The `none` command line is pinned against the golden record
//! in `tests/golden.rs`.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::{
    AgentInfo, EndReason, Event, FileChange, FileChangeKind, StepStatus, TokenCounts, ToolCall,
    ToolKind,
};
use eevee::once::{Outcome, Usage, run_once};
use eevee::spec::{
    Additions, Agent, DevinOptions, Effort, Level, Login, Placement, Profile, RunSpec, Settings,
};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};
use support::{Folder, Recorded, assert_same_command_line, stand_in};

/// The first line of every level `none` prompt.
const NO_TOOLS: &str = "You have no tools in this call. Any tool request is denied and ends the \
                        call with no answer. Answer from the text below alone.";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/devin")
        .join(name)
}

/// A temporary folder with a stand-in `devin` on its `bin/`, an empty workdir, a user's home
/// with a Devin config, and a record folder. The stand-in, on `devin rm <id>`, appends the id to
/// `record/removed`; on `devin list`, prints two sessions, one in the folder it runs in; on a
/// run, records how it was started and the files its flags name, copies `export` (when the setup
/// has one) to the file `--export` names, writes `answer` to the file `answer-to` names, prints
/// `stdout` and `stderr`, runs `then`, and exits with `code`.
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
        let config = setup.home().join(".config/devin/config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, USER_CONFIG).unwrap();
        let s = setup.path().display().to_string();
        let r = setup.record().display().to_string();
        let body = format!(
            "case \"$1\" in\n\
               rm) printf '%s\\n' \"$2\" >> '{r}/removed'\n\
                   printf '%s\\0' \"$@\" > '{r}/rm-argv'\n\
                   /bin/pwd -P > '{r}/rm-cwd'\n\
                   exit 0 ;;\n\
               list) /bin/pwd -P > '{r}/list-cwd'\n\
                   printf '[{{\"id\": \"s-listed\", \"working_directory\": \"%s\"}}, {{\"id\": \"s-other\", \"working_directory\": \"/elsewhere\"}}]' \"$(/bin/pwd -P)\"\n\
                   exit 0 ;;\n\
             esac\n\
             printf '%s\\0' \"$@\" > '{r}/argv'\n\
             /usr/bin/env > '{r}/env'\n\
             /bin/pwd -P > '{r}/cwd'\n\
             /bin/cat > '{r}/stdin'\n\
             prev=''; export_file=''\n\
             for arg in \"$@\"; do\n\
               case \"$prev\" in\n\
                 --prompt-file) /bin/cp \"$arg\" '{r}/prompt' ;;\n\
                 --config) /bin/cp \"$arg\" '{r}/config' ;;\n\
                 --export) export_file=\"$arg\" ;;\n\
               esac\n\
               prev=\"$arg\"\n\
             done\n\
             [ -n \"$export_file\" ] && [ -f '{s}/export' ] && /bin/cp '{s}/export' \"$export_file\"\n\
             [ -f '{s}/answer' ] && /bin/cp '{s}/answer' \"$(/bin/cat '{s}/answer-to')\"\n\
             [ -f '{s}/stdout' ] && /bin/cat '{s}/stdout'\n\
             [ -f '{s}/stderr' ] && /bin/cat '{s}/stderr' >&2\n\
             {then}\n\
             exit \"$(/bin/cat '{s}/code' 2>/dev/null || echo 0)\""
        );
        stand_in(&setup.folder.bin(), "devin", &body);
        setup
    }

    fn path(&self) -> &Path {
        self.folder.path()
    }

    fn workdir(&self) -> PathBuf {
        self.path().join("work")
    }

    /// The user's home for `settings: user` runs, through `additions.env`.
    fn home(&self) -> PathBuf {
        self.path().join("home")
    }

    fn record(&self) -> PathBuf {
        self.path().join("record")
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    /// The export the next runs write.
    fn exports(&self, fixture_name: &str) {
        std::fs::copy(fixture(fixture_name), self.path().join("export")).unwrap();
    }

    /// What the next runs print.
    fn prints(&self, stdout: &str) {
        self.write("stdout", stdout);
    }

    /// The answer the next runs write to `to` (relative to their working folder, or absolute).
    fn answers(&self, text: &str, to: &str) {
        self.write("answer", text);
        self.write("answer-to", to);
    }

    fn no_answer(&self) {
        let _ = std::fs::remove_file(self.path().join("answer"));
    }

    fn recorded(&self) -> Recorded {
        Recorded::read(&self.record())
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.record().join(name)).ok()
    }

    fn removed(&self) -> Vec<String> {
        self.read("removed")
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn ran(&self) -> bool {
        self.record().join("argv").exists()
    }

    /// Forgets what earlier runs recorded, and empties the workdir.
    fn reset(&self) {
        let _ = std::fs::remove_dir_all(self.record());
        std::fs::create_dir_all(self.record()).unwrap();
        let _ = std::fs::remove_dir_all(self.workdir());
        std::fs::create_dir_all(self.workdir()).unwrap();
    }

    fn path_env(&self) -> String {
        format!("{}:/usr/bin:/bin", self.folder.bin().display())
    }

    /// Devin at level `none` with `settings: none`, on this setup's `PATH`.
    fn spec(&self) -> RunSpec {
        RunSpec {
            agent: Agent::Devin {
                model: Some("devin-model".into()),
                options: DevinOptions::default(),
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
                env: BTreeMap::from([("PATH".to_string(), self.path_env())]),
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

    /// Devin at `level` with the user's settings, the user's home being this setup's.
    fn user_spec(&self, level: Level) -> RunSpec {
        let mut spec = self.spec();
        spec.profile.level = level;
        spec.profile.settings = Settings::User;
        spec.additions
            .env
            .insert("HOME".into(), self.home().display().to_string());
        spec
    }
}

/// The user's own Devin config in the setup's home.
const USER_CONFIG: &str = r#"{
  "agent": {"model": "user-model"},
  "permission_mode": "smart",
  "permissions": {"allow": ["Exec(ls)", "Read(**)"], "deny": ["Exec(sudo)"], "ask": ["Write(**/.env*)"]}
}"#;

fn options(spec: &mut RunSpec) -> &mut DevinOptions {
    match &mut spec.agent {
        Agent::Devin { options, .. } => options,
        _ => unreachable!(),
    }
}

fn set_model(spec: &mut RunSpec, name: &str) {
    if let Agent::Devin { model, .. } = &mut spec.agent {
        *model = Some(name.into());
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

/// The run folder a recorded run was given: its prompt file's folder, in the transcripts, which
/// also holds its export and, with the user's settings, its config.
fn run_folder(setup: &Setup, recorded: &Recorded) -> PathBuf {
    let line = support::CommandLine::read(&recorded.argv);
    let prompt = PathBuf::from(&line.flags["--prompt-file"][0]);
    assert_eq!(prompt.file_name().unwrap(), "prompt.txt", "{prompt:?}");
    let folder = prompt.parent().unwrap().to_path_buf();
    assert!(
        folder.starts_with(setup.path().join("transcripts")),
        "{folder:?}"
    );
    assert_eq!(
        line.flags["--export"],
        [folder.join("export.json").display().to_string()]
    );
    folder
}

/// The user's config as eevee hands it to a run: `allow` and `deny` replaced.
fn user_config(allow: Value, deny: Value) -> Value {
    let mut config: Value = serde_json::from_str(USER_CONFIG).unwrap();
    config["permissions"]["allow"] = allow;
    config["permissions"]["deny"] = deny;
    config
}

/// A form's command line, given the run's folder.
type Argv = Box<dyn Fn(&Path) -> Vec<String>>;

/// The user's deny rules with `more` added.
fn user_deny(more: &[&str]) -> Value {
    let mut deny = vec![json!("Exec(sudo)")];
    deny.extend(more.iter().map(|d| json!(d)));
    Value::Array(deny)
}

/// One source form: the spec that expresses it, its command line given its run folder, and the
/// config it gets.
struct Form {
    name: &'static str,
    spec: RunSpec,
    argv: Argv,
    config: Value,
    keeps_session: bool,
}

const CHAT: [&str; 2] = ["mcp__chat-remote__*", "mcp__chat__*"];

/// Each `devin -p` form ported, with neutral paths and names. The sources write the prompt as
/// `prompt.md` in the run's empty folder; here it is `prompt.txt` in the run's transcript folder,
/// outside the workdir, as level `none` has it. Every form keeps its sessions in a store of its
/// own (`DEVIN_SESSIONS_DIR`).
fn forms(setup: &Setup) -> Vec<Form> {
    let sessions = setup.path().join("sessions");
    let base = |level: Level| {
        let mut spec = setup.user_spec(level);
        options(&mut spec).sessions_dir = Some(sessions.clone());
        spec
    };
    let tail = |mode: &str| {
        let mode = mode.to_string();
        move |model: &str, folder: &Path| {
            let file = |name: &str| folder.join(name).display().to_string();
            strings(&[
                "-p",
                "--prompt-file",
                &file("prompt.txt"),
                "--config",
                &file("devin-config.json"),
                "--model",
                model,
                "--permission-mode",
                &mode,
                "--respect-workspace-trust",
                "false",
                "--export",
                &file("export.json"),
            ])
        }
    };

    // A poll: accept-edits in its empty folder, where it writes its answer, none of the user's
    // allow rules. The source passes no config at all.
    let mut poll = base(Level::ReadOnly);
    set_model(&mut poll, "poll-model");
    options(&mut poll).answer_file = Some("answer.json".into());
    let poll_tail = tail("accept-edits");

    // A resolution: as a poll, with gh's read-only PR commands allowed and the chat servers'
    // tools denied; its commands reach the network.
    let mut resolution = base(Level::ReadOnly);
    set_model(&mut resolution, "review-model");
    resolution.profile.network = true;
    *options(&mut resolution) = DevinOptions {
        allow: strings(&[
            "Exec(gh pr list)",
            "Exec(gh pr view)",
            "Exec(gh search prs)",
        ]),
        deny: strings(&CHAT),
        answer_file: Some("answer.md".into()),
        sessions_dir: Some(sessions.clone()),
        ..DevinOptions::default()
    };
    let resolution_tail = tail("accept-edits");

    // A Read run: as a resolution, with its own read command allowed, git denied, and web fetches
    // allowed (`web`).
    let mut read = base(Level::ReadOnly);
    set_model(&mut read, "read-model");
    read.profile.network = true;
    read.profile.web = true;
    *options(&mut read) = DevinOptions {
        allow: strings(&[
            "Exec(gh pr view)",
            "Exec(gh pr diff)",
            "Exec(gh pr list)",
            "Exec(gh pr checks)",
            "Exec(/opt/my-tool/bin/my-tool read)",
        ]),
        deny: strings(&["Exec(git)", CHAT[0], CHAT[1]]),
        answer_file: Some("answer.md".into()),
        sessions_dir: Some(sessions.clone()),
        ..DevinOptions::default()
    };
    let read_tail = tail("accept-edits");

    // An ask, when its ACP server doesn't start: smart mode in its workspace with the user's
    // config as it is, its answer in a folder of its own, its session kept for the next ask.
    let asks = setup.path().join("asks/empty");
    let mut ask = base(Level::Auto);
    set_model(&mut ask, "ask-model");
    ask.profile.network = true;
    ask.profile.web = true;
    ask.profile.keep_session = true;
    ask.workdir = setup.path().join("asks/workspace");
    options(&mut ask).answer_file = Some(asks.join("answer.md"));
    let ask_tail = tail("smart");
    let mut resumed = ask.clone();
    resumed.resume = Some("s-prev".into());
    let resumed_tail = tail("smart");

    // A review: smart mode in the user's config, with its own read command allowed and the
    // chat servers' tools denied; it writes its findings itself, and prints its answer.
    let mut review = base(Level::Auto);
    set_model(&mut review, "review-model");
    review.profile.network = true;
    review.profile.web = true;
    options(&mut review).allow = strings(&["Exec(my-tool read)"]);
    options(&mut review).deny = strings(&CHAT);
    let review_tail = tail("smart");

    let user = serde_json::from_str::<Value>(USER_CONFIG).unwrap();
    vec![
        Form {
            name: "review",
            spec: review,
            argv: Box::new(move |folder| review_tail("review-model", folder)),
            config: user_config(
                json!(["Exec(ls)", "Read(**)", "Exec(my-tool read)"]),
                user_deny(&CHAT),
            ),
            keeps_session: false,
        },
        Form {
            name: "poll",
            spec: poll,
            argv: Box::new(move |folder| poll_tail("poll-model", folder)),
            config: user_config(json!([]), user_deny(&[])),
            keeps_session: false,
        },
        Form {
            name: "resolution",
            spec: resolution,
            argv: Box::new(move |folder| resolution_tail("review-model", folder)),
            config: user_config(
                json!([
                    "Exec(gh pr list)",
                    "Exec(gh pr view)",
                    "Exec(gh search prs)"
                ]),
                user_deny(&CHAT),
            ),
            keeps_session: false,
        },
        Form {
            name: "read",
            spec: read,
            argv: Box::new(move |folder| read_tail("read-model", folder)),
            config: user_config(
                json!([
                    "Exec(gh pr view)",
                    "Exec(gh pr diff)",
                    "Exec(gh pr list)",
                    "Exec(gh pr checks)",
                    "Exec(/opt/my-tool/bin/my-tool read)",
                    "Fetch(https://*/*)",
                ]),
                user_deny(&["Exec(git)", CHAT[0], CHAT[1]]),
            ),
            keeps_session: false,
        },
        Form {
            name: "ask",
            spec: ask,
            argv: Box::new(move |folder| ask_tail("ask-model", folder)),
            config: user.clone(),
            keeps_session: true,
        },
        Form {
            name: "ask resumed",
            spec: resumed,
            argv: Box::new(move |folder| {
                let mut argv = resumed_tail("ask-model", folder);
                argv.extend(strings(&["--resume", "s-prev"]));
                argv
            }),
            config: user,
            keeps_session: true,
        },
    ]
}

#[test]
fn each_source_form_keeps_its_command_line() {
    let setup = Setup::new("devin-forms");
    setup.exports("answer.export.json");
    std::fs::create_dir_all(setup.path().join("asks/empty")).unwrap();
    std::fs::create_dir_all(setup.path().join("asks/workspace/src")).unwrap();
    std::fs::write(setup.path().join("asks/workspace/src/main.rs"), "").unwrap();
    for form in forms(&setup) {
        println!("form {}", form.name);
        setup.reset();
        // The answer file the prompt names, or, with none, what Devin prints.
        let answer = match &form.spec.agent {
            Agent::Devin { options, .. } => options.answer_file.clone(),
            _ => unreachable!(),
        }
        .map(|file| form.spec.workdir.join(file));
        match &answer {
            Some(file) => {
                setup.prints("");
                setup.answers("The answer.", &file.display().to_string());
            }
            None => {
                setup.no_answer();
                setup.prints("The answer.\n");
            }
        }
        let outcome = run(&form.spec, "What changed?").unwrap();
        if let Some(file) = &answer {
            std::fs::remove_file(file).unwrap();
        }
        assert_eq!(outcome.end, EndReason::Completed, "{:?}", outcome.error);
        assert_eq!(outcome.answer, "The answer.");
        let seen = setup.recorded();
        let folder = run_folder(&setup, &seen);
        assert_same_command_line(&seen.argv, &(form.argv)(&folder));
        assert_eq!(seen.stdin, "", "{}", form.name);
        assert_eq!(seen.cwd, form.spec.workdir.canonicalize().unwrap());
        // The prompt as given: only level none opens with its no-tools line.
        assert_eq!(setup.read("prompt").unwrap(), "What changed?");
        let config: Value = serde_json::from_str(&setup.read("config").unwrap()).unwrap();
        assert_eq!(config, form.config, "{}", form.name);
        assert_eq!(
            seen.env.get("DEVIN_SESSIONS_DIR").map(String::as_str),
            Some(setup.path().join("sessions").to_str().unwrap())
        );
        assert_eq!(seen.env["HOME"], setup.home().display().to_string());
        // A run that keeps no session deletes the one its export names, from the run's folder.
        if form.keeps_session {
            assert_eq!(setup.removed(), Vec::<String>::new(), "{}", form.name);
        } else {
            assert_eq!(setup.removed(), ["s-answer"], "{}", form.name);
            assert_eq!(
                setup.read("rm-argv").unwrap(),
                "rm\0s-answer\0--force\0",
                "{}",
                form.name
            );
            assert_eq!(
                PathBuf::from(setup.read("rm-cwd").unwrap().trim_end()),
                folder.canonicalize().unwrap()
            );
        }
        // The export stays in the run's folder.
        assert_eq!(
            outcome.transcript.export.as_deref(),
            Some(folder.join("export.json").as_path())
        );
    }

    // A review the user opted into Devin's dangerous mode for, which approves every call but
    // those its deny rules name: level full, which runs on this machine only when the user's own
    // setting says so.
    let mut review = setup.user_spec(Level::Full);
    set_model(&mut review, "review-model");
    review.profile.network = true;
    review.profile.web = true;
    options(&mut review).allow = strings(&["Exec(my-tool read)"]);
    options(&mut review).deny = strings(&CHAT);
    setup.reset();
    setup.no_answer();
    setup.prints("The answer.\n");
    let error = run(&review, "Review it.").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("allow_full_locally"), "{error}");
    assert!(!setup.ran());
    review.allow_full_locally = true;
    assert!(review.check().is_ok());
    let outcome = run(&review, "Review it.").unwrap();
    assert_eq!(outcome.answer, "The answer.");
    let seen = setup.recorded();
    let folder = run_folder(&setup, &seen);
    let file = |name: &str| folder.join(name).display().to_string();
    assert_same_command_line(
        &seen.argv,
        &strings(&[
            "-p",
            "--prompt-file",
            &file("prompt.txt"),
            "--config",
            &file("devin-config.json"),
            "--model",
            "review-model",
            "--permission-mode",
            "dangerous",
            "--respect-workspace-trust",
            "false",
            "--export",
            &file("export.json"),
        ]),
    );
    let config: Value = serde_json::from_str(&setup.read("config").unwrap()).unwrap();
    assert_eq!(
        config,
        user_config(
            json!(["Exec(ls)", "Read(**)", "Exec(my-tool read)"]),
            user_deny(&CHAT),
        )
    );
    assert_eq!(setup.removed(), ["s-answer"]);
}

#[test]
fn level_none_has_no_tools_in_an_isolated_home() {
    let setup = Setup::with_then(
        "devin-none",
        "/bin/ls -A \"$HOME\" > \"$(dirname \"$0\")/../record/home-entries\"\n\
         /bin/cp \"$HOME/.config/devin/config.json\" \"$(dirname \"$0\")/../record/home-config\"",
    );
    setup.exports("answer.export.json");
    setup.prints("The answer.\n");
    let mut spec = setup.spec();
    spec.system_prompt = Some("You rate agent sessions.\nBe strict.".into());
    let outcome = run(&spec, "Rate this turn.").unwrap();
    assert_eq!(outcome.answer, "The answer.");
    let seen = setup.recorded();
    let folder = run_folder(&setup, &seen);

    // The prompt opens by saying there are no tools, then the system prompt, then the prompt.
    assert_eq!(
        setup.read("prompt").unwrap(),
        format!("{NO_TOOLS}\n\nYou rate agent sessions.\nBe strict.\n\nRate this turn.")
    );
    // The run's own home, gone once it ends, holds the login and a config that denies every
    // tool, turns subagents and personal plugins off, and rejects any tool call by a hook.
    let home = PathBuf::from(&seen.env["HOME"]);
    assert_ne!(home, setup.home());
    assert!(!home.exists(), "the isolated home outlived its run");
    let line = support::CommandLine::read(&seen.argv);
    assert_eq!(
        line.flags["--config"],
        [home.join(".config/devin/config.json").display().to_string()]
    );
    let config: Value = serde_json::from_str(&setup.read("config").unwrap()).unwrap();
    assert_eq!(
        config,
        json!({
            "version": 1,
            "shell": {"setup_complete": true},
            "subagents_enabled": false,
            "read_config_from": {"cloud": false},
            "permissions": {"deny": ["read", "edit", "grep", "glob", "exec", "Fetch(*)", "mcp__*"]},
            "hooks": {"PreToolUse": [{"matcher": ".*", "hooks": [
                {"type": "command", "command": "echo 'This call has no tools.' >&2; exit 2"},
            ]}]},
        })
    );
    assert_eq!(setup.read("home-config"), setup.read("config"));
    let entries = setup.read("home-entries").unwrap();
    assert!(
        entries == ".config\n.local\n" || entries == ".config\n",
        "{entries:?}"
    );
    assert_same_command_line(
        &seen.argv,
        &strings(&[
            "-p",
            "--model",
            "devin-model",
            "--config",
            &home.join(".config/devin/config.json").display().to_string(),
            "--permission-mode",
            "auto",
            "--respect-workspace-trust",
            "false",
            "--prompt-file",
            &folder.join("prompt.txt").display().to_string(),
            "--export",
            &folder.join("export.json").display().to_string(),
        ]),
    );
    // Nothing of the parent's but the platform essentials and the home.
    let allowed = [
        "PATH", "USER", "LOGNAME", "SHELL", "TMPDIR", "TMP", "TEMP", "LANG", "LC_ALL", "LC_CTYPE",
        "HOME", "PWD", "SHLVL", "_", "OLDPWD",
    ];
    for key in seen.env.keys() {
        assert!(allowed.contains(&key.as_str()), "{key} reached devin");
    }
    // Its session goes with the run.
    assert_eq!(setup.removed(), ["s-answer"]);

    // An empty system prompt leaves the no-tools line and the prompt.
    spec.system_prompt = Some(String::new());
    let _ = run(&spec, "Rate this turn.").unwrap();
    assert_eq!(
        setup.read("prompt").unwrap(),
        format!("{NO_TOOLS}\n\nRate this turn.")
    );
}

#[test]
fn a_setting_devin_cant_enforce_is_refused() {
    let setup = Setup::new("devin-refused");
    let none = setup.spec();
    let user = |level: Level| {
        let mut spec = setup.user_spec(level);
        spec.profile.network = true;
        spec.profile.web = true;
        spec
    };
    let with = |base: &RunSpec, change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let full_workdir = setup.path().join("full");
    std::fs::create_dir_all(&full_workdir).unwrap();
    std::fs::write(full_workdir.join("notes.txt"), "notes").unwrap();
    let configured = setup.path().join("configured");
    std::fs::create_dir_all(configured.join(".devin")).unwrap();
    std::fs::write(configured.join(".devin/config.json"), "{}").unwrap();
    let cases: Vec<(RunSpec, Vec<String>)> = vec![
        // The user's hooks, plugins, and MCP servers would load.
        (
            with(&none, &|s| s.profile.settings = Settings::User),
            strings(&["devin", "none", "settings: user"]),
        ),
        // No run keeps a level with tools without the user's settings yet.
        (
            with(&user(Level::ReadOnly), &|s| {
                s.profile.settings = Settings::None
            }),
            strings(&["devin", "read_only", "settings: none"]),
        ),
        (
            with(&user(Level::Auto), &|s| s.profile.settings = Settings::None),
            strings(&["devin", "auto", "settings: none"]),
        ),
        // Nobody answers an approval in a one-shot run.
        (user(Level::Ask), strings(&["devin", "ask"])),
        // Everything allowed needs a provider.
        (user(Level::Full), strings(&["full"])),
        // Level none has no tools.
        (
            with(&none, &|s| options(s).allow = strings(&["Exec(ls)"])),
            strings(&["devin", "none", "options.allow"]),
        ),
        (
            with(&none, &|s| {
                options(s).answer_file = Some("answer.md".into())
            }),
            strings(&["devin", "none", "answer_file"]),
        ),
        // An answer file with `..`, relative or absolute, could name a file outside the
        // workdir that an earlier run left.
        (
            with(&user(Level::Auto), &|s| {
                options(s).answer_file = Some("../answer.md".into())
            }),
            strings(&["devin", "answer file", "`..`"]),
        ),
        (
            with(&user(Level::Auto), &|s| {
                options(s).answer_file = Some("/tmp/a/../answer.md".into())
            }),
            strings(&["devin", "answer file", "`..`"]),
        ),
        // Devin can't turn its tools off, so none starts in an empty folder; read_only edits
        // its workdir, where it writes its answer.
        (
            with(&none, &|s| s.workdir = full_workdir.clone()),
            strings(&["devin", "none", "empty workdir", "notes.txt"]),
        ),
        (
            with(&user(Level::ReadOnly), &|s| {
                s.workdir = full_workdir.clone()
            }),
            strings(&["devin", "read_only", "empty workdir", "notes.txt"]),
        ),
        // A workdir's own config would load, with its allow rules and hooks.
        (
            with(&none, &|s| s.workdir = configured.clone()),
            vec![
                "devin".into(),
                "settings: none".into(),
                configured.join(".devin").display().to_string(),
            ],
        ),
        // Commands it may run reach the network.
        (
            with(&user(Level::ReadOnly), &|s| {
                s.profile.network = false;
                options(s).allow = strings(&["Exec(gh pr view)"]);
            }),
            strings(&["devin", "network: false", "read_only"]),
        ),
        // So do the MCP tools it may call, which run outside it.
        (
            with(&user(Level::ReadOnly), &|s| {
                s.profile.network = false;
                options(s).allow = strings(&["mcp__chat__send"]);
            }),
            strings(&["devin", "network: false", "read_only", "mcp__chat__send"]),
        ),
        (
            with(&user(Level::Auto), &|s| s.profile.network = false),
            strings(&["devin", "network: false", "auto"]),
        ),
        // Web fetches.
        (
            with(&user(Level::ReadOnly), &|s| {
                s.profile.web = false;
                options(s).allow = strings(&["Fetch(https://example.com/*)"]);
            }),
            strings(&["devin", "web: false", "Fetch(https://example.com/*)"]),
        ),
        (
            with(&user(Level::Auto), &|s| s.profile.web = false),
            strings(&["devin", "web: false", "auto"]),
        ),
        // Devin has no flag for them.
        (
            with(&user(Level::Auto), &|s| {
                s.profile.folders = vec!["/trees".into()]
            }),
            strings(&["devin", "folders"]),
        ),
        (
            with(&none, &|s| s.profile.effort = Some(Effort::High)),
            strings(&["devin", "effort"]),
        ),
        (
            with(&none, &|s| s.profile.effort = Some(Effort::Minimal)),
            strings(&["devin", "effort"]),
        ),
        // An isolated home, where Devin keeps its sessions, is removed when the run ends.
        (
            with(&none, &|s| s.profile.keep_session = true),
            strings(&["devin", "keep_session", "settings: none"]),
        ),
        (
            with(&none, &|s| s.resume = Some("s-prev".into())),
            strings(&["devin", "resume", "settings: none"]),
        ),
        (
            with(&none, &|s| {
                options(s).sessions_dir = Some("/sessions".into())
            }),
            strings(&["devin", "sessions_dir", "settings: none"]),
        ),
        // The prompt file goes in the run's folder, which must sit outside the workdir.
        (
            with(&none, &|s| s.transcript_dir = s.workdir.join("transcripts")),
            strings(&["devin", "transcript", "inside the workdir"]),
        ),
    ];
    for (spec, words) in cases {
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in &words {
            assert!(
                error.message.contains(word.as_str()),
                "{word:?} in {:?}",
                error.message
            );
        }
        assert!(!setup.ran(), "a refused run started devin: {error}");
    }
    assert!(
        !setup.workdir().join("transcripts").exists(),
        "a refused run wrote in the workdir"
    );

    // A user's config eevee can't add rules to.
    let config = setup.home().join(".config/devin/config.json");
    std::fs::write(&config, "// a comment\n{}").unwrap();
    let error = run(&user(Level::Auto), "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error.message.contains(&config.display().to_string()),
        "{error}"
    );
    assert!(!setup.ran());
    std::fs::write(&config, USER_CONFIG).unwrap();

    // The same settings where Devin can enforce them run.
    assert!(none.check().is_ok());
    let mut fine = user(Level::ReadOnly);
    options(&mut fine).allow = strings(&["Exec(gh pr view)", "Fetch(https://*/*)"]);
    assert!(fine.check().is_ok());
    let mut fine = user(Level::Auto);
    fine.workdir = full_workdir.clone();
    fine.profile.keep_session = true;
    fine.resume = Some("s-prev".into());
    options(&mut fine).sessions_dir = Some("/sessions".into());
    assert!(fine.check().is_ok());
}

#[test]
fn a_schema_answer_is_written_to_a_file_and_checked() {
    let setup = Setup::new("devin-schema");
    setup.exports("answer.export.json");
    setup.prints("I wrote answer.json.\n");
    let mut spec = setup.user_spec(Level::ReadOnly);
    spec.answer_schema = Some(schema());
    options(&mut spec).answer_file = Some("answer.json".into());
    let to = setup.workdir().join("answer.json").display().to_string();

    // The file the prompt names is the answer, whole JSON or fenced, checked against the schema.
    for (written, structured) in [
        (
            r#"{"score": 0.5, "tags": ["ok"]}"#,
            json!({"score": 0.5, "tags": ["ok"]}),
        ),
        ("```json\n{\"score\": 0.9}\n```\n", json!({"score": 0.9})),
    ] {
        setup.reset();
        setup.answers(written, &to);
        let outcome = run(&spec, "Rate it.").unwrap();
        assert_eq!(outcome.answer, written);
        assert_eq!(outcome.structured, Some(structured));
        assert_eq!(outcome.end, EndReason::Completed);
        assert_eq!(outcome.session_id.as_deref(), Some("s-answer"));
        assert_eq!(
            outcome.usage,
            Some(Usage {
                input_tokens: 300,
                output_tokens: 25,
                cache_read_tokens: 100,
                cache_write_tokens: 0,
                cost_usd: None,
            })
        );
    }

    // An answer that doesn't fit the schema, that isn't JSON, or that was never written.
    for bad in [
        Some(r#"{"score": "high"}"#),
        Some(r#"{"score": 1, "tags": ["a", "a"]}"#),
        Some(r#"{"score": 1, "extra": true}"#),
        Some("no json here"),
        None,
    ] {
        setup.reset();
        match bad {
            Some(text) => setup.answers(text, &to),
            None => setup.no_answer(),
        }
        let error = run(&spec, "Rate it.").unwrap_err();
        assert_eq!(error.kind, Kind::AnswerInvalid, "{bad:?}: {error}");
    }

    // Without a schema, a run whose prompt names an answer file it never wrote has no answer,
    // whatever it printed.
    spec.answer_schema = None;
    setup.reset();
    let outcome = run(&spec, "Rate it.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert!(
        outcome.error.as_deref().unwrap().contains("no answer"),
        "{:?}",
        outcome.error
    );

    // Level none has no tools to write a file: what it prints is the answer, fenced or not.
    let mut none = setup.spec();
    none.answer_schema = Some(schema());
    setup.reset();
    setup.prints("```json\n{\"score\": 0.9}\n```\n");
    let outcome = run(&none, "Rate it.").unwrap();
    assert_eq!(outcome.answer, "```json\n{\"score\": 0.9}\n```");
    assert_eq!(outcome.structured, Some(json!({"score": 0.9})));
    setup.prints("Looks fine to me.\n");
    let error = run(&none, "Rate it.").unwrap_err();
    assert_eq!(error.kind, Kind::AnswerInvalid, "{error}");
    none.answer_schema = None;
    let outcome = run(&none, "Rate it.").unwrap();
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

fn edit(id: &str, path: &str, kind: FileChangeKind, call: ToolCall) -> Event {
    Event::ToolStep {
        step_id: id.into(),
        kind: ToolKind::Edit,
        title: path.into(),
        status: StepStatus::Completed,
        detail: None,
        files_changed: vec![FileChange {
            path: path.into(),
            kind,
        }],
        call: Some(call),
    }
}

/// The call export step `step` made to `name`, with the result its observation holds.
fn call(step: u32, name: &str, input: Value, output: Option<&str>) -> ToolCall {
    ToolCall {
        message_id: Some(format!("step-{step}")),
        name: name.into(),
        input,
        output: output.map(str::to_string),
        outcome: None,
    }
}

/// Export step `step`'s model and counts.
fn info(step: u32, counts: Option<[u64; 4]>) -> Event {
    Event::MessageInfo {
        message_id: format!("step-{step}"),
        model: Some("example-model".into()),
        usage: counts.map(|[input, output, read, write]| TokenCounts {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: read,
            cache_write_tokens: write,
        }),
    }
}

/// Runs with the export `fixture_name`, returning what the channel got, after checking the
/// transcript files hold the same: what Devin printed, the events as JSON lines, and its export.
fn events_of(setup: &Setup, fixture_name: &str) -> (Outcome, Vec<Event>) {
    setup.reset();
    setup.exports(fixture_name);
    let (sender, receiver) = mpsc::channel();
    let outcome = run_once(&setup.spec(), "Go.", &AtomicBool::new(false), Some(&sender)).unwrap();
    drop(sender);
    let sent: Vec<Event> = receiver.iter().collect();
    assert_eq!(
        std::fs::read(&outcome.transcript.raw).unwrap(),
        std::fs::read(setup.path().join("stdout")).unwrap()
    );
    let written: Vec<Event> = std::fs::read_to_string(&outcome.transcript.events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(written, sent);
    assert_eq!(
        std::fs::read(outcome.transcript.export.as_ref().unwrap()).unwrap(),
        std::fs::read(fixture(fixture_name)).unwrap()
    );
    (outcome, sent)
}

#[test]
fn the_stream_becomes_events() {
    let setup = Setup::new("devin-events");
    setup.prints("{\"reply\":\"hi\"}\n");
    let (outcome, events) = events_of(&setup, "tools.export.json");
    let export: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture("tools.export.json")).unwrap())
            .unwrap();
    assert_eq!(
        events,
        vec![
            // Only the last turn: the steps after the last prompt.
            Event::TurnStarted {
                turn_id: "turn-1".into(),
                session_id: Some("s-tools".into()),
                agent: Some(AgentInfo {
                    name: "devin".into(),
                    version: Some("3000.11.234".into()),
                }),
            },
            info(6, Some([500, 30, 200, 500])),
            Event::Thinking {
                text: "Checking the tests".into(),
                message_id: Some("step-6".into()),
            },
            step(
                "call_1",
                ToolKind::Execute,
                "cargo test",
                StepStatus::Completed,
                call(
                    6,
                    "exec",
                    json!({"command": "cargo test"}),
                    Some("test result: ok. 3 passed")
                )
            ),
            info(7, Some([500, 40, 1000, 0])),
            Event::Message {
                message_id: "step-7".into(),
                text: "I'll read the source.".into()
            },
            step(
                "call_2",
                ToolKind::Read,
                "/work/src/main.rs",
                StepStatus::Completed,
                call(
                    7,
                    "read",
                    json!({"file_path": "/work/src/main.rs"}),
                    Some("fn main() {}")
                )
            ),
            step(
                "call_3",
                ToolKind::Search,
                "fn main",
                StepStatus::Completed,
                call(
                    7,
                    "grep",
                    json!({"pattern": "fn main", "path": "/work"}),
                    Some("src/main.rs:1")
                )
            ),
            step(
                "call_4",
                ToolKind::Search,
                "**/*.rs",
                StepStatus::Completed,
                call(
                    7,
                    "find_file_by_name",
                    json!({"pattern": "**/*.rs"}),
                    Some("/work/src/main.rs")
                )
            ),
            info(8, None),
            edit(
                "call_5",
                "/work/notes.txt",
                FileChangeKind::Added,
                call(
                    8,
                    "write",
                    json!({"file_path": "/work/notes.txt", "content": "ok\n"}),
                    Some("File created successfully at: /work/notes.txt")
                )
            ),
            edit(
                "call_6",
                "/work/src/main.rs",
                FileChangeKind::Modified,
                call(
                    8,
                    "edit",
                    json!({"file_path": "/work/src/main.rs", "old_string": "{}",
                           "new_string": "{ }"}),
                    Some("The file /work/src/main.rs has been updated.")
                )
            ),
            info(9, None),
            // A rejected call failed, as did one with no result.
            step(
                "call_7",
                ToolKind::Execute,
                "git push",
                StepStatus::Failed,
                call(
                    9,
                    "exec",
                    json!({"command": "git push"}),
                    Some("Tool execution was rejected by the user")
                )
            ),
            step(
                "call_8",
                ToolKind::Fetch,
                "https://example.com/notes",
                StepStatus::Completed,
                call(
                    9,
                    "webfetch",
                    json!({"url": "https://example.com/notes"}),
                    Some("# Notes")
                )
            ),
            step(
                "call_9",
                ToolKind::Fetch,
                "latest stable Rust release",
                StepStatus::Completed,
                call(
                    9,
                    "web_search",
                    json!({"query": "latest stable Rust release"}),
                    Some("Rust 1.99")
                )
            ),
            step(
                "call_10",
                ToolKind::Other,
                "mcp__docs__search",
                StepStatus::Completed,
                call(
                    9,
                    "mcp_call_tool",
                    json!({"server_name": "docs", "tool_name": "search", "arguments": {}}),
                    Some("[]")
                )
            ),
            step(
                "call_11",
                ToolKind::Think,
                "todo_write",
                StepStatus::Completed,
                call(9, "todo_write", json!({"todos": []}), Some("Todos updated"))
            ),
            step(
                "call_12",
                ToolKind::Other,
                "skill review",
                StepStatus::Completed,
                call(
                    9,
                    "skill",
                    json!({"skill": "review"}),
                    Some("Instructions for the review skill")
                )
            ),
            step(
                "call_13",
                ToolKind::Other,
                "get_output",
                StepStatus::Failed,
                call(9, "get_output", json!({"shell_id": "a1"}), None)
            ),
            info(10, Some([200, 12, 1500, 100])),
            Event::Message {
                message_id: "step-10".into(),
                text: "{\"reply\":\"hi\"}".into()
            },
            Event::Raw {
                source: "devin".into(),
                value: export["steps"][10].clone(),
            },
            // The turn's steps' counts, less cache reads and writes in the input.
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
    // What Devin printed is the answer.
    assert_eq!(outcome.answer, "{\"reply\":\"hi\"}");
    assert_eq!(outcome.session_id.as_deref(), Some("s-tools"));
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.error, None);
    assert_eq!(setup.removed(), ["s-tools"]);

    // A failed exit, such as a rate limit: its stderr, and its session still deleted.
    setup.prints("");
    setup.write("stderr", "Error: rate limit reached (429)\n");
    setup.write("code", "1");
    let (outcome, events) = events_of(&setup, "answer.export.json");
    assert_eq!(
        events.last(),
        Some(&Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some("Error: rate limit reached (429)".into())
        })
    );
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(
        outcome.error.as_deref(),
        Some("Error: rate limit reached (429)")
    );
    assert_eq!(setup.removed(), ["s-answer"]);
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

/// After the run's export (when the setup has one) is written: starts a child, writes both
/// process ids, and waits.
const SLEEPER: &str = "here=\"$(dirname \"$0\")/..\"\n\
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
                assert!(start.elapsed() < Duration::from_secs(10), "devin never ran");
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::SeqCst);
        });
        run_once(spec, "Go.", &cancel, None).unwrap_err()
    })
}

#[test]
fn timeout_and_cancel_end_it_and_clean_its_session() {
    // A timeout before Devin exported anything: its isolated home's sessions in the workdir are
    // the run's, found with `devin list` there and deleted.
    let setup = Setup::with_then("devin-timeout", SLEEPER);
    let mut spec = setup.spec();
    spec.timeout = Duration::from_millis(1500);
    support::warm_version(&spec);
    let started = Instant::now();
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "devin outlived its timeout");
    assert!(gone_soon(child), "devin's child outlived its timeout");
    assert_eq!(setup.removed(), ["s-listed"]);
    assert_eq!(
        PathBuf::from(setup.read("list-cwd").unwrap().trim_end()),
        setup.workdir().canonicalize().unwrap()
    );
    let home = PathBuf::from(&setup.recorded().env["HOME"]);
    assert!(!home.exists(), "the isolated home outlived its run");

    // A cancel after Devin exported its session: the export names it. With the user's
    // settings, eevee never lists the user's sessions.
    let setup = Setup::with_then("devin-cancel", SLEEPER);
    setup.exports("answer.export.json");
    let mut spec = setup.user_spec(Level::Auto);
    spec.profile.network = true;
    spec.profile.web = true;
    let error = cancelled(&setup, &spec);
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "devin outlived its cancel");
    assert!(gone_soon(child), "devin's child outlived its cancel");
    assert_eq!(setup.removed(), ["s-answer"]);
    assert_eq!(setup.read("list-cwd"), None);
    // The events file says how the turn ended.
    let runs: Vec<PathBuf> = std::fs::read_dir(setup.path().join("transcripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(runs.len(), 1);
    let events = std::fs::read_to_string(runs[0].join("events.jsonl")).unwrap();
    let last: Event = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!(
        last,
        Event::TurnEnded {
            reason: EndReason::Interrupted,
            error: Some("cancelled".into())
        }
    );

    // A run that keeps its session leaves it for a later resume.
    let setup = Setup::with_then("devin-cancel-kept", SLEEPER);
    setup.exports("answer.export.json");
    let mut spec = setup.user_spec(Level::Auto);
    spec.profile.network = true;
    spec.profile.web = true;
    spec.profile.keep_session = true;
    let error = cancelled(&setup, &spec);
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert_eq!(setup.removed(), Vec::<String>::new());
}

#[test]
fn the_events_file_ends_with_the_runs_real_end() {
    use support::{assert_ends, run_with_events};

    let setup = Setup::new("devin-end");
    setup.exports("answer.export.json");
    setup.prints("The answer.\n");
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Completed);
    assert_ends(&sent, &written, EndReason::Completed, None);

    // A failed exit, with only its stderr to say why.
    setup.reset();
    setup.prints("");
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

    // An answer that doesn't fit the schema.
    setup.reset();
    std::fs::remove_file(setup.path().join("code")).unwrap();
    std::fs::remove_file(setup.path().join("stderr")).unwrap();
    setup.prints("{\"score\": \"high\"}\n");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    let (result, sent, written) = run_with_events(&spec, "Rate it.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::AnswerInvalid);
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));

    // No answer at all.
    setup.reset();
    setup.prints("");
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    let outcome = result.unwrap();
    assert!(outcome.error.as_deref().unwrap().contains("no answer"));
    assert_ends(&sent, &written, EndReason::Failed, outcome.error.as_deref());
}

#[test]
fn an_answer_file_that_already_exists_is_refused() {
    // A stale answer could become the run's.
    let setup = Setup::new("devin-stale");
    setup.exports("answer.export.json");
    let answers = setup.path().join("asks");
    std::fs::create_dir_all(&answers).unwrap();
    let stale = answers.join("answer.md");
    std::fs::write(&stale, "An answer from an earlier run.").unwrap();
    let mut spec = setup.user_spec(Level::Auto);
    spec.profile.network = true;
    spec.profile.web = true;
    options(&mut spec).answer_file = Some(stale.clone());
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    for word in ["devin", "answer file", &stale.display().to_string()] {
        assert!(error.message.contains(word), "{word:?} in {error}");
    }
    assert!(!setup.ran());

    // Once it's gone, the run writes its own.
    std::fs::remove_file(&stale).unwrap();
    setup.answers("A fresh answer.", &stale.display().to_string());
    let outcome = run(&spec, "Go.").unwrap();
    assert_eq!(outcome.answer, "A fresh answer.");
}

#[test]
fn a_devin_runs_trajectory_is_its_export_byte_for_byte() {
    let setup = Setup::new("devin-trajectory");
    setup.prints("{\"reply\":\"hi\"}\n");
    setup.exports("tools.export.json");
    let outcome = run(&setup.spec(), "Go.").unwrap();
    let export = outcome
        .transcript
        .export
        .expect("a Devin run keeps its export");
    assert_eq!(
        std::fs::read(&export).unwrap(),
        std::fs::read(fixture("tools.export.json")).unwrap()
    );
}

#[test]
fn a_padded_or_empty_permission_rule_is_refused_by_name() {
    // Whether Devin trims a rule, such as " Exec(curl)", is its own; eevee doesn't guess.
    let setup = Setup::new("devin-padded-rules");
    for (field, rule) in [
        ("allow", " Exec(curl)"),
        ("allow", "Read "),
        ("allow", ""),
        ("deny", "mcp__chat__*\t"),
        ("deny", ""),
    ] {
        let mut spec = setup.user_spec(Level::Auto);
        spec.profile.network = true;
        spec.profile.web = true;
        match field {
            "allow" => options(&mut spec).allow = vec!["Read".into(), rule.into()],
            _ => options(&mut spec).deny = vec![rule.into()],
        }
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field} {rule:?}: {error}");
        for word in [format!("options.{field}"), format!("{rule:?}")] {
            assert!(error.message.contains(&word), "{word:?} in {error}");
        }
    }
}

#[test]
fn project_config_above_the_workdir_is_refused_at_none() {
    // Devin loads project config and hooks from every folder up to the repository's root, and,
    // outside a repository, eevee checks every folder up to `/`.
    let files = [
        ".devin/config.json",
        ".devin/config.local.json",
        ".devin/hooks.v1.json",
        ".devin/mcp_config.json",
        ".devin/mcp_config.local.json",
        ".claude/settings.json",
        ".claude/settings.local.json",
        ".mcp.json",
        ".cursor/mcp.json",
        "opencode.json",
        ".zed/settings.json",
    ];
    for (i, file) in files.iter().enumerate() {
        for (marker, where_) in [(Some(".git"), "repo"), (Some(".jj"), "jj"), (None, "none")] {
            let setup = Setup::new(&format!("devin-ancestor-config-{i}-{where_}"));
            let repo = setup.path().join("repo");
            if let Some(marker) = marker {
                std::fs::create_dir_all(repo.join(marker)).unwrap();
            }
            let config = repo.join(file);
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(&config, "{}").unwrap();
            let workdir = repo.join("sub/empty");
            std::fs::create_dir_all(&workdir).unwrap();
            let mut spec = setup.spec();
            spec.workdir = workdir;
            let error = spec.check().unwrap_err();
            assert_eq!(error.kind, Kind::Refused, "{file} ({where_}): {error}");
            assert!(
                error.message.contains(&config.display().to_string())
                    || error
                        .message
                        .contains(&config.canonicalize().unwrap().display().to_string()),
                "{file} ({where_}): {error}"
            );
            assert_eq!(
                run(&spec, "Rate this turn.").unwrap_err().kind,
                Kind::Refused
            );
            assert!(!setup.ran(), "{file} ({where_})");
        }
    }
    // Above the repository's root, a project's config isn't Devin's.
    let setup = Setup::new("devin-ancestor-config-outside");
    std::fs::create_dir_all(setup.path().join(".devin")).unwrap();
    std::fs::write(setup.path().join(".devin/config.json"), "{}").unwrap();
    let repo = setup.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("empty")).unwrap();
    let mut spec = setup.spec();
    spec.workdir = repo.join("empty");
    assert_eq!(spec.check(), Ok(()));
}

#[test]
fn the_users_own_config_in_their_home_isnt_a_projects() {
    // Outside a repository the walk stops below the user's home, whose `.claude` and `.devin`
    // are the user's own config, which the run's isolated home replaces.
    let setup = Setup::new("devin-home-config");
    let home = setup.path().join("home");
    for file in [".claude/settings.json", ".devin/config.json", ".mcp.json"] {
        std::fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
        std::fs::write(home.join(file), "{}").unwrap();
    }
    let mut spec = setup.spec();
    spec.parent_env = Some(BTreeMap::from([(
        "HOME".to_string(),
        home.display().to_string(),
    )]));
    spec.workdir = home.join("scratch/empty");
    std::fs::create_dir_all(&spec.workdir).unwrap();
    assert_eq!(spec.check(), Ok(()));
    // A project's own between the home and the workdir is still refused.
    std::fs::create_dir_all(home.join("scratch/.devin")).unwrap();
    std::fs::write(home.join("scratch/.devin/hooks.v1.json"), "{}").unwrap();
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("hooks.v1.json"), "{error}");
}

#[test]
fn a_transcript_dir_that_isnt_a_plain_absolute_path_is_refused() {
    // A relative one, or one through `..`, can land the run folder inside the workdir, which
    // the "outside the workdir" check, comparing paths, can't see.
    let setup = Setup::new("devin-transcript-dir");
    for dir in [
        PathBuf::from("transcripts"),
        setup.path().join("missing/../work/transcripts"),
    ] {
        let mut spec = setup.spec();
        spec.transcript_dir = dir.clone();
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{dir:?}: {error}");
        assert!(error.message.contains("transcript_dir"), "{dir:?}: {error}");
    }
    assert!(!setup.workdir().join("transcripts").exists());
}

#[test]
fn an_empty_transcript_dir_needs_a_plain_absolute_workdir_below_the_root() {
    // Empty means the workdir's parent, which is outside the workdir only when the workdir is
    // absolute, without `..`, and not `/`.
    let setup = Setup::new("devin-empty-transcript-dir");
    for workdir in [
        PathBuf::from("work"),
        setup.path().join("missing/../work"),
        PathBuf::from("/"),
    ] {
        let mut spec = setup.spec();
        spec.transcript_dir = PathBuf::new();
        spec.workdir = workdir.clone();
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{workdir:?}: {error}");
        assert!(
            error.message.contains("transcript_dir is empty"),
            "{workdir:?}: {error}"
        );
    }
}

#[test]
fn rejected_rules_become_a_hook_and_deny_rules() {
    let setup = Setup::new("devin-reject");
    setup.prints("The answer.\n");
    let mut spec = setup.user_spec(Level::Auto);
    spec.profile.network = true;
    spec.profile.web = true;
    options(&mut spec).deny = strings(&CHAT);
    options(&mut spec).reject = strings(&["Exec(pkill)", "Write(~/it's/**)"]);
    // The user's own hooks stay, ahead of the run's.
    let mut user: Value = serde_json::from_str(USER_CONFIG).unwrap();
    let own = json!({"matcher": "exec", "hooks": [{"type": "command", "command": "true"}]});
    user["hooks"] = json!({"PreToolUse": [own], "PostToolUse": []});
    std::fs::write(
        setup.home().join(".config/devin/config.json"),
        user.to_string(),
    )
    .unwrap();
    run(&spec, "Fix it.").unwrap();
    let mut config: Value = serde_json::from_str(&setup.read("config").unwrap()).unwrap();

    // The rules are deny rules too, after the run's own.
    assert_eq!(
        config["permissions"]["deny"],
        user_deny(&[CHAT[0], CHAT[1], "Exec(pkill)", "Write(~/it's/**)"])
    );
    let pre = config["hooks"]["PreToolUse"].as_array().unwrap().clone();
    assert_eq!(pre.len(), 2, "{pre:?}");
    assert_eq!(pre[0], own);
    assert_eq!(pre[1]["matcher"], "");
    let command = pre[1]["hooks"][0]["command"].as_str().unwrap().to_string();
    assert_eq!(pre[1]["hooks"][0]["type"], "command");
    // A short command, which Devin shows when the hook rejects a call: a file beside the config
    // holds the rules and the script.
    let argv = setup.recorded().argv;
    let config_file = &argv[argv.iter().position(|a| a == "--config").unwrap() + 1];
    let hook_file = Path::new(config_file).with_file_name("devin-reject.pl");
    assert_eq!(command, format!("exec perl '{}'", hook_file.display()));
    let hook_text = std::fs::read_to_string(&hook_file).unwrap();
    assert!(
        hook_text.contains("\n@ARGV = ('Exec(pkill)', 'Write(~/it\\'s/**)');\n"),
        "{hook_text}"
    );
    config["hooks"]["PreToolUse"] = json!([own]);
    config["permissions"]["deny"] = user_deny(&[]);
    user["permissions"]["deny"] = user_deny(&[]);
    assert_eq!(config, user);

    // The command, run as Devin runs a hook, rejects the calls the rules name and no others.
    let hook = |call: Value| {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", &command])
            .env("HOME", setup.home())
            .current_dir(setup.workdir())
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn_locked()
            .unwrap();
        use std::io::Write;
        (child.stdin.take().unwrap())
            .write_all(call.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let exec = |command: &str| json!({"tool_name": "exec", "tool_input": {"command": command}});
    assert_eq!(
        hook(exec("make && pkill -f server")),
        (
            2,
            "The command `make && pkill -f server` is not allowed in this run: Exec(pkill). \
             Skip it and continue.\n"
                .into()
        )
    );
    let quoted = setup.home().join("it's/key");
    let write = json!({"tool_name": "write", "tool_input": {"file_path": quoted}});
    assert_eq!(hook(write).0, 2);
    assert_eq!(hook(exec("make test")), (0, String::new()));
}

#[test]
fn a_rejected_rule_the_hook_cant_evaluate_is_refused() {
    let setup = Setup::new("devin-reject-forms");
    for rule in [
        "exec",
        "mcp__chat__*",
        "Fetch(https://example.com/*)",
        "Exec()",
        "Exec( )",
        "Exec(pkill",
        "Edit(~/.gitconfig)",
        " Exec(pkill)",
        "",
    ] {
        let mut spec = setup.user_spec(Level::Auto);
        spec.profile.network = true;
        spec.profile.web = true;
        options(&mut spec).reject = vec![rule.into()];
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{rule:?}: {error}");
        for word in ["options.reject".to_string(), format!("{rule:?}")] {
            assert!(error.message.contains(&word), "{word:?} in {error}");
        }
    }
    for rule in ["Exec(pkill)", "Write(/x/**)", "Read(.env)"] {
        let mut spec = setup.user_spec(Level::Auto);
        spec.profile.network = true;
        spec.profile.web = true;
        options(&mut spec).reject = vec![rule.into()];
        assert!(spec.check().is_ok(), "{rule}");
    }

    // A user's config whose hooks eevee can't add to is refused, not dropped.
    for hooks in [json!([]), json!({"PreToolUse": {}})] {
        let mut user: Value = serde_json::from_str(USER_CONFIG).unwrap();
        user["hooks"] = hooks;
        std::fs::write(
            setup.home().join(".config/devin/config.json"),
            user.to_string(),
        )
        .unwrap();
        let mut spec = setup.user_spec(Level::Auto);
        spec.profile.network = true;
        spec.profile.web = true;
        options(&mut spec).reject = strings(&["Exec(pkill)"]);
        let error = run(&spec, "Fix it.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("hooks"), "{error}");
    }
}

#[test]
fn a_products_own_config_takes_rejected_rules_as_a_run_does() {
    let folder = Folder::new("devin-product-reject");
    // The script goes where the product says, which may be a folder not made yet.
    let script = folder.path().join("it's hooks/reject.pl");
    let mut config = json!({"permissions": {"deny": ["Exec(sudo)"]}, "hooks": {"Stop": []}});
    let rules = strings(&["Exec(pkill)", "Write(~/it's/**)"]);
    eevee::once::add_devin_reject(&mut config, &rules, &script).unwrap();
    assert_eq!(
        config["permissions"]["deny"],
        json!(["Exec(sudo)", "Exec(pkill)", "Write(~/it's/**)"])
    );
    assert_eq!(config["hooks"]["Stop"], json!([]));
    // A short command naming the file, as a run's config has, never the script itself.
    assert_eq!(
        config["hooks"]["PreToolUse"],
        json!([{"matcher": "", "hooks": [{"type": "command",
            "command": format!("exec perl '{}'", script.display().to_string().replace('\'', r"'\''"))}]}])
    );
    let text = std::fs::read_to_string(&script).unwrap();
    assert!(
        text.contains("\n@ARGV = ('Exec(pkill)', 'Write(~/it\\'s/**)');\n"),
        "{text}"
    );
    // The command, run as Devin runs a hook, rejects the calls the rules name and no others.
    let command = config["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let hook = |call: Value| {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", command])
            .current_dir(folder.path())
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn_locked()
            .unwrap();
        use std::io::Write;
        (child.stdin.take().unwrap())
            .write_all(call.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap().status.code().unwrap()
    };
    let exec = |command: &str| json!({"tool_name": "exec", "tool_input": {"command": command}});
    assert_eq!(hook(exec("make && pkill -f server")), 2);
    assert_eq!(hook(exec("make test")), 0);

    // No rules change nothing and write nothing.
    let mut config = json!({"permissions": []});
    let unused = folder.path().join("unused.pl");
    eevee::once::add_devin_reject(&mut config, &[], &unused).unwrap();
    assert_eq!(config, json!({"permissions": []}));
    assert!(!unused.exists());

    for (mut config, rule, words) in [
        (
            json!({}),
            "mcp__chat__*",
            vec!["options.reject", "\"mcp__chat__*\""],
        ),
        (json!([]), "Exec(pkill)", vec!["isn't a JSON object"]),
        (
            json!({"permissions": []}),
            "Exec(pkill)",
            vec!["permissions"],
        ),
        (
            json!({"permissions": {"deny": {}}}),
            "Exec(pkill)",
            vec!["permissions.deny"],
        ),
        (json!({"hooks": []}), "Exec(pkill)", vec!["hooks"]),
        (
            json!({"hooks": {"PreToolUse": {}}}),
            "Exec(pkill)",
            vec!["hooks.PreToolUse"],
        ),
    ] {
        let error =
            eevee::once::add_devin_reject(&mut config, &[rule.into()], &unused).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in words {
            assert!(error.message.contains(word), "{word:?} in {error}");
        }
        assert!(!unused.exists(), "{rule}");
    }
}
