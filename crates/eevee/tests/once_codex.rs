//! `run_once` for Codex: each (level, settings, options) keeps the command line the run it is
//! ported from uses, what Codex can't enforce is refused, the `--json` stream becomes events and
//! an outcome, a schema answer is written to a file and checked, and a timeout or a cancel ends
//! the whole process group without touching a kept session. The `codex` here is a stand-in on a
//! temporary `PATH` that records how it was started and replays a recorded stream. The `none`
//! command line is pinned against the golden record in `tests/golden.rs`. `run_once_on` checks
//! the effort against a shared app-server, the stand-in `tests/fixtures/codex-app-server`.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::{
    AgentInfo, EndReason, Event, FileChange, FileChangeKind, StepStatus, ToolCall, ToolKind,
};
use eevee::once::{Outcome, Usage, run_once, run_once_on};
use eevee::session::CodexServer;
use eevee::spec::{
    Additions, Agent, CodexOptions, Effort, Level, Login, Placement, Profile, RunSpec, Settings,
};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};
use support::{
    Folder, Recorded, assert_ends_soon, assert_same_command_line, bare_stand_in, detached_sleeper,
    recording_stand_in, sleeper_pid, stand_in,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex")
        .join(name)
}

/// Shell that writes the file `-o` names with the setup's `answer` file, when both exist, and
/// copies the file `--output-schema` names into the record folder.
fn answering(record: &Path, answer: &Path) -> String {
    format!(
        "prev=''; out=''; schema=''\n\
         for arg in \"$@\"; do\n\
           [ \"$prev\" = -o ] && out=\"$arg\"\n\
           [ \"$prev\" = --output-schema ] && schema=\"$arg\"\n\
           prev=\"$arg\"\n\
         done\n\
         [ -n \"$schema\" ] && /bin/cp \"$schema\" '{record}/schema'\n\
         [ -n \"$out\" ] && [ -f '{answer}' ] && /bin/cat '{answer}' > \"$out\"\n",
        record = record.display(),
        answer = answer.display(),
    )
}

/// A temporary folder with a stand-in `codex` on its `bin/`, a workdir, and a record folder.
struct Setup {
    folder: Folder,
}

impl Setup {
    /// A stand-in that records how it was started, writes the answer file when the setup has an
    /// answer, then prints the fixture `stream`.
    fn replaying(name: &str, stream: &str) -> Setup {
        let setup = Setup::bare(name);
        let then = format!(
            "{}/bin/cat '{}'",
            answering(&setup.record(), &setup.answer()),
            fixture(stream).display()
        );
        recording_stand_in(&setup.folder.bin(), "codex", &setup.record(), &then);
        setup
    }

    /// A stand-in running `body`.
    fn running(name: &str, body: &str) -> Setup {
        let setup = Setup::bare(name);
        stand_in(&setup.folder.bin(), "codex", body);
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

    /// What the stand-in writes to the file `-o` names, once written.
    fn answer(&self) -> PathBuf {
        self.path().join("answer")
    }

    fn answers(&self, text: &str) {
        std::fs::write(self.answer(), text).unwrap();
    }

    fn recorded(&self) -> Recorded {
        Recorded::read(&self.record())
    }

    fn ran(&self) -> bool {
        self.record().join("argv").exists()
    }

    /// Codex at level `none` with `settings: none`, on this setup's `PATH`.
    fn spec(&self) -> RunSpec {
        let path = format!("{}:/usr/bin:/bin", self.folder.bin().display());
        RunSpec {
            agent: Agent::Codex {
                model: Some("codex-model".into()),
                options: CodexOptions {
                    skip_git_repo_check: true,
                    ..CodexOptions::default()
                },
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

fn options(spec: &mut RunSpec) -> &mut CodexOptions {
    match &mut spec.agent {
        Agent::Codex { options, .. } => options,
        _ => unreachable!(),
    }
}

fn set_model(spec: &mut RunSpec, name: &str) {
    if let Agent::Codex { model, .. } = &mut spec.agent {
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
            "note": {"type": "string"},
        },
        "required": ["score"],
        "additionalProperties": false,
    })
}

/// A form's command line, given the answer file eevee chose for the run (`-o`).
type Argv = Box<dyn Fn(&str) -> Vec<String>>;

/// One source form: the spec that expresses it and the command line it runs with.
struct Form {
    name: &'static str,
    spec: RunSpec,
    argv: Argv,
}

/// Each form ported, with neutral paths and names. The source passes the prompt as an argument
/// after `--` and its model as `-m`; here the prompt goes on stdin (`-`), the model as `--model`,
/// the run starts in its workdir also by `-C` (`codex exec resume` takes none), and the last
/// message goes to the run's answer file (`-o`).
fn forms(setup: &Setup) -> Vec<Form> {
    let base = setup.spec();
    let workdir = base.workdir.display().to_string();
    let with = |change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let tail = move |answer: &str| strings(&["-o", answer, "-C", &workdir, "-"]);

    // A poll: the read-only sandbox, none of the user's config, no web search.
    let poll = with(&|s| {
        set_model(s, "poll-model");
        s.profile.level = Level::ReadOnly;
        s.profile.effort = Some(Effort::High);
    });
    let poll_tail = tail.clone();
    let poll_argv = move |answer: &str| {
        let mut argv = strings(&[
            "exec",
            "--json",
            "--model",
            "poll-model",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--ignore-user-config",
            "--ignore-rules",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "web_search=\"disabled\"",
        ]);
        argv.extend(poll_tail(answer));
        argv
    };

    // A Read run: as a poll, with Codex's web search.
    let read = with(&|s| {
        set_model(s, "read-model");
        s.profile.level = Level::ReadOnly;
        s.profile.web = true;
        s.profile.effort = Some(Effort::High);
    });
    let read_tail = tail.clone();
    let read_argv = move |answer: &str| {
        let mut argv = strings(&[
            "exec",
            "--json",
            "--model",
            "read-model",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--ignore-user-config",
            "--ignore-rules",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "web_search=\"live\"",
        ]);
        argv.extend(read_tail(answer));
        argv
    };

    // A resolution: the workspace-write sandbox in its empty folder with the network on, none of
    // the user's config, no web search.
    let resolution = with(&|s| {
        set_model(s, "review-model");
        s.profile.level = Level::Auto;
        s.profile.network = true;
        s.profile.effort = Some(Effort::High);
    });
    let resolution_tail = tail.clone();
    let resolution_argv = move |answer: &str| {
        let mut argv = strings(&[
            "exec",
            "--json",
            "--model",
            "review-model",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "workspace-write",
            "--ignore-user-config",
            "--ignore-rules",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            "web_search=\"disabled\"",
        ]);
        argv.extend(resolution_tail(answer));
        argv
    };

    // A review: the workspace-write sandbox with the network on, in the user's config, with
    // extra writable folders and the user's chat MCP servers turned off.
    let review_folders = [
        "/runs/r1",
        "/checkouts/base",
        "/trees",
        "/cache/go",
        "/clone/.git",
    ];
    let review = with(&|s| {
        set_model(s, "review-model");
        s.profile = Profile {
            level: Level::Auto,
            settings: Settings::User,
            folders: review_folders.iter().map(PathBuf::from).collect(),
            network: true,
            web: true,
            effort: Some(Effort::Medium),
            keep_session: false,
        };
        *options(s) = CodexOptions {
            disabled_mcp_servers: strings(&["team-chat", "chat_2"]),
            ..CodexOptions::default()
        };
    });
    let review_tail = tail.clone();
    let review_argv = move |answer: &str| {
        let mut argv = strings(&[
            "exec",
            "--json",
            "--model",
            "review-model",
            "-c",
            "model_reasoning_effort=\"medium\"",
            "--ephemeral",
            "--sandbox",
            "workspace-write",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            "mcp_servers.team-chat.enabled=false",
            "-c",
            "mcp_servers.chat_2.enabled=false",
        ]);
        for folder in review_folders {
            argv.extend(strings(&["--add-dir", folder]));
        }
        argv.extend(review_tail(answer));
        argv
    };

    // An ask: workspace-write in the user's config with the session kept, its sandbox and
    // writable folders as config, which `codex exec resume` also takes.
    let ask_folders = [
        "/runs/r1",
        "/asks/empty",
        "/trees",
        "/asks/workspace",
        "/cache/go",
        "/clone/.git",
    ];
    let ask = with(&|s| {
        set_model(s, "ask-model");
        s.profile = Profile {
            level: Level::Auto,
            settings: Settings::User,
            folders: ask_folders.iter().map(PathBuf::from).collect(),
            network: true,
            web: true,
            effort: Some(Effort::High),
            keep_session: true,
        };
    });
    let ask_head = move |resume: bool| {
        let mut argv = strings(&["exec"]);
        if resume {
            argv.push("resume".into());
        }
        argv.extend(strings(&[
            "--json",
            "--model",
            "ask-model",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--skip-git-repo-check",
            "-c",
            "sandbox_mode=\"workspace-write\"",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            &format!(
                "sandbox_workspace_write.writable_roots={}",
                json!(ask_folders)
            ),
        ]));
        argv
    };
    let ask_tail = tail.clone();
    let ask_argv = move |answer: &str| {
        let mut argv = ask_head(false);
        argv.extend(ask_tail(answer));
        argv
    };
    let mut resumed = ask.clone();
    resumed.resume = Some("s-prev".into());
    let resumed_argv = move |answer: &str| {
        let mut argv = ask_head(true);
        argv.extend(strings(&["-o", answer, "s-prev", "-"]));
        argv
    };

    vec![
        Form {
            name: "poll",
            spec: poll,
            argv: Box::new(poll_argv),
        },
        Form {
            name: "read",
            spec: read,
            argv: Box::new(read_argv),
        },
        Form {
            name: "resolution",
            spec: resolution,
            argv: Box::new(resolution_argv),
        },
        Form {
            name: "review",
            spec: review,
            argv: Box::new(review_argv),
        },
        Form {
            name: "ask",
            spec: ask,
            argv: Box::new(ask_argv),
        },
        Form {
            name: "ask resumed",
            spec: resumed,
            argv: Box::new(resumed_argv),
        },
    ]
}

#[test]
fn a_resume_that_keeps_no_session_passes_its_sandbox_as_config() {
    // `codex exec resume` takes no `--sandbox` or `--add-dir`.
    let setup = Setup::replaying("codex-resume-ephemeral", "answer.jsonl");
    let mut spec = setup.spec();
    set_model(&mut spec, "ask-model");
    spec.profile = Profile {
        level: Level::Auto,
        settings: Settings::User,
        folders: vec!["/runs/r1".into(), "/trees".into()],
        network: true,
        web: true,
        effort: None,
        keep_session: false,
    };
    spec.resume = Some("s-prev".into());
    let _ = run(&spec, "And now?");
    let seen = setup.recorded();
    let answer = answer_file(&setup, &seen);
    assert_same_command_line(
        &seen.argv,
        &strings(&[
            "exec",
            "resume",
            "--json",
            "--model",
            "ask-model",
            "--ephemeral",
            "--skip-git-repo-check",
            "-c",
            "sandbox_mode=\"workspace-write\"",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            "sandbox_workspace_write.writable_roots=[\"/runs/r1\",\"/trees\"]",
            "-o",
            &answer,
            "s-prev",
            "-",
        ]),
    );
}

#[test]
fn a_workdirs_own_codex_config_is_refused_with_settings_none() {
    let setup = Setup::replaying("codex-project-config", "answer.jsonl");
    let mut spec = setup.spec();
    assert!(spec.check().is_ok());
    let config = spec.workdir.join(".codex/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "sandbox_mode = \"danger-full-access\"\n").unwrap();
    for level in [Level::None, Level::ReadOnly, Level::Auto] {
        spec.profile.level = level;
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in ["codex", "settings: none", &config.display().to_string()] {
            assert!(error.message.contains(word), "{word:?} in {error}");
        }
        assert!(!setup.ran(), "a refused run started codex");
    }

    // The user's own settings are the user's.
    spec.profile.settings = Settings::User;
    spec.profile.network = true;
    assert!(spec.check().is_ok());
}

#[test]
fn a_workdirs_codex_folder_that_is_a_link_is_refused_with_settings_none() {
    let setup = Setup::replaying("codex-project-folder-link", "answer.jsonl");
    let spec = setup.spec();
    let folder = spec.workdir.join(".codex");
    std::os::unix::fs::symlink("/proc/self/cwd/sub", &folder).unwrap();
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    for word in ["codex", "settings: none", &folder.display().to_string()] {
        assert!(error.message.contains(word), "{word:?} in {error}");
    }
    assert!(!setup.ran(), "a refused run started codex");
}

#[test]
fn a_failed_exit_or_no_answer_fails_the_run() {
    // A non-zero exit fails the run even after its turn completed, with the end of its stderr.
    let setup = Setup::bare("codex-exit");
    recording_stand_in(
        &setup.folder.bin(),
        "codex",
        &setup.record(),
        &format!(
            "/bin/cat '{}'\necho 'codex: could not save the session' >&2\nexit 3",
            fixture("answer.jsonl").display()
        ),
    );
    let outcome = run(&setup.spec(), "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(
        outcome.error.as_deref(),
        Some("codex: could not save the session")
    );

    // A turn that completed with no message and no answer file has no answer.
    let setup = Setup::replaying("codex-no-answer", "no-answer.jsonl");
    let outcome = run(&setup.spec(), "Go.").unwrap();
    assert_eq!(outcome.end, EndReason::Failed);
    assert!(
        outcome.error.as_deref().unwrap().contains("no answer"),
        "{:?}",
        outcome.error
    );
}

/// The answer file the recorded run was given: in the run's own transcript folder.
fn answer_file(setup: &Setup, recorded: &Recorded) -> String {
    let line = support::CommandLine::read(&recorded.argv);
    let answer = line.flags["-o"][0].clone();
    assert!(
        Path::new(&answer).starts_with(setup.path().join("transcripts")),
        "{answer}"
    );
    assert!(answer.ends_with("/answer.txt"), "{answer}");
    answer
}

#[test]
fn each_source_form_keeps_its_command_line() {
    let setup = Setup::replaying("codex-forms", "answer.jsonl");
    for form in forms(&setup) {
        let _ = std::fs::remove_dir_all(setup.record());
        std::fs::create_dir_all(setup.record()).unwrap();
        let _ = run(&form.spec, "What changed?");
        let seen = setup.recorded();
        println!("form {}", form.name);
        let answer = answer_file(&setup, &seen);
        assert_same_command_line(&seen.argv, &(form.argv)(&answer));
        assert_eq!(seen.stdin, "What changed?", "{}", form.name);
        assert_eq!(seen.cwd, form.spec.workdir.canonicalize().unwrap());
    }
}

#[test]
fn the_system_prompt_opens_the_prompt() {
    let setup = Setup::replaying("codex-system", "answer.jsonl");
    let mut spec = setup.spec();
    spec.system_prompt = Some("You rate agent sessions.\nBe strict.".into());
    let _ = run(&spec, "Rate this turn.");
    assert_eq!(
        setup.recorded().stdin,
        "You rate agent sessions.\nBe strict.\n\nRate this turn."
    );

    // An empty one leaves the prompt as it is.
    spec.system_prompt = Some(String::new());
    let _ = run(&spec, "Rate this turn.");
    assert_eq!(setup.recorded().stdin, "Rate this turn.");

    // Each effort is the value Codex's `model_reasoning_effort` takes.
    for (effort, value) in [
        (Effort::Minimal, "minimal"),
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::XHigh, "xhigh"),
        (Effort::Max, "max"),
        (Effort::Ultra, "ultra"),
    ] {
        spec.profile.effort = Some(effort);
        let _ = run(&spec, "Rate it.");
        let line = support::CommandLine::read(&setup.recorded().argv);
        assert!(
            line.flags["-c"].contains(&format!("model_reasoning_effort=\"{value}\"")),
            "{effort:?}: {line:?}"
        );
    }
}

#[test]
fn settings_none_runs_in_an_isolated_home_and_settings_user_in_the_users() {
    let setup = Setup::bare("codex-homes");
    let record = setup.record();
    // The user's home is a temporary one holding Codex's login, and the parent sets no
    // CODEX_HOME, so nothing here reads the real home.
    let user_home = setup.path().join("user-home");
    let login = user_home.join(".codex/auth.json");
    std::fs::create_dir_all(login.parent().unwrap()).unwrap();
    std::fs::write(&login, "{}").unwrap();
    let parent = BTreeMap::from([
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ("HOME".to_string(), user_home.display().to_string()),
    ]);
    let mut spec = setup.spec();
    spec.parent_env = Some(parent.clone());
    // What the run's home and Codex's home hold while it runs, and where the login links.
    let then = format!(
        "/bin/ls -A \"$HOME\" > '{r}/home-entries'\n\
         /bin/ls -A \"$CODEX_HOME\" > '{r}/codex-home-entries'\n\
         /usr/bin/readlink \"$CODEX_HOME/auth.json\" > '{r}/login-link'\n\
         /bin/cat '{}'",
        fixture("answer.jsonl").display(),
        r = record.display(),
    );
    recording_stand_in(&setup.folder.bin(), "codex", &record, &then);
    let _ = run(&spec, "Go.").unwrap();
    let seen = setup.recorded();
    let home = PathBuf::from(&seen.env["HOME"]);
    assert_ne!(home, user_home);
    assert!(
        home.canonicalize().is_err(),
        "the isolated home {} outlived its run",
        home.display()
    );
    // The login sits in Codex's home, outside the run's empty home, so reading the home can't
    // reach it.
    let codex_home = PathBuf::from(&seen.env["CODEX_HOME"]);
    assert!(!codex_home.starts_with(&home), "{}", codex_home.display());
    assert!(codex_home.canonicalize().is_err());
    let read = |name: &str| std::fs::read_to_string(record.join(name)).unwrap();
    assert_eq!(read("home-entries"), "");
    assert_eq!(read("codex-home-entries"), "auth.json\nhome\n");
    assert_eq!(read("login-link"), format!("{}\n", login.display()));
    // Nothing of the parent's but the platform essentials, the home, and Codex's login.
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
        "CODEX_HOME",
        "PWD",
        "SHLVL",
        "_",
        "OLDPWD",
    ];
    for key in seen.env.keys() {
        assert!(allowed.contains(&key.as_str()), "{key} reached codex");
    }

    // The user's own home, with the parent's CODEX_HOME when it has one.
    let mut user = spec.clone();
    user.profile.level = Level::Auto;
    user.profile.settings = Settings::User;
    user.profile.network = true;
    let _ = run(&user, "Go.").unwrap();
    let seen = setup.recorded();
    assert_eq!(seen.env["HOME"], user_home.display().to_string());
    assert_eq!(seen.env.get("CODEX_HOME"), None);
    let codex_home = setup.path().join("users-codex-home");
    let mut parent = parent.clone();
    parent.insert("CODEX_HOME".into(), codex_home.display().to_string());
    user.parent_env = Some(parent);
    let _ = run(&user, "Go.").unwrap();
    let seen = setup.recorded();
    assert_eq!(seen.env["HOME"], user_home.display().to_string());
    assert_eq!(seen.env["CODEX_HOME"], codex_home.display().to_string());
}

#[test]
fn a_setting_codex_cant_enforce_is_refused() {
    let setup = Setup::replaying("codex-refused", "answer.jsonl");
    let base = setup.spec();
    let with = |change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let cases: Vec<(RunSpec, &[&str])> = vec![
        // The user's MCP servers would load, and their tools run outside any sandbox.
        (
            with(&|s| s.profile.settings = Settings::User),
            &["codex", "none", "settings: user"],
        ),
        (
            with(&|s| {
                s.profile.level = Level::ReadOnly;
                s.profile.settings = Settings::User;
            }),
            &["codex", "read_only", "settings: user"],
        ),
        // The read-only sandbox has no network.
        (
            with(&|s| {
                s.profile.level = Level::ReadOnly;
                s.profile.network = true;
            }),
            &["codex", "read_only", "network: true"],
        ),
        // Nobody answers an approval in a one-shot run.
        (
            with(&|s| {
                s.profile.level = Level::Ask;
                s.profile.settings = Settings::User;
            }),
            &["codex", "ask"],
        ),
        // An isolated home, where Codex keeps its sessions, is removed when the run ends.
        (
            with(&|s| s.profile.keep_session = true),
            &["codex", "keep_session", "settings: none"],
        ),
        (
            with(&|s| s.resume = Some("s-prev".into())),
            &["codex", "resume", "settings: none"],
        ),
        // Settings off load no MCP server to turn off.
        (
            with(&|s| options(s).disabled_mcp_servers = strings(&["chat"])),
            &["codex", "disabled_mcp_servers", "settings: none"],
        ),
        // Codex reads a dotted or quoted name as another server, so this one would stay on.
        (
            with(&|s| {
                s.profile.level = Level::Auto;
                s.profile.settings = Settings::User;
                s.profile.network = true;
                options(s).disabled_mcp_servers = strings(&["chat", "my.chat"]);
            }),
            &["codex", "my.chat"],
        ),
        // Everything allowed needs a provider.
        (
            with(&|s| {
                s.profile.level = Level::Full;
                s.profile.network = true;
            }),
            &["full"],
        ),
        // A context budget is a session's.
        (
            with(&|s| options(s).context_budget = Some(200_000)),
            &["codex", "context_budget", "session"],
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
        assert!(!setup.ran(), "a refused run started codex: {error}");
    }

    // The same settings where Codex can enforce them run.
    let mut fine = base.clone();
    fine.profile.level = Level::ReadOnly;
    assert!(fine.check().is_ok());
    fine.profile.level = Level::Auto;
    fine.profile.settings = Settings::User;
    // The user's MCP servers load with the user's settings, and can reach the network.
    fine.profile.network = true;
    fine.profile.keep_session = true;
    fine.resume = Some("s-prev".into());
    options(&mut fine).disabled_mcp_servers = strings(&["team-chat", "chat_2"]);
    assert!(fine.check().is_ok());
}

#[test]
fn a_schema_answer_is_written_to_a_file_and_checked() {
    let setup = Setup::replaying("codex-schema", "answer.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    // The answer file wins over the stream's last message, and the nulls Codex gives for fields
    // the schema left optional are dropped.
    setup.answers(r#"{"score": 0.5, "tags": ["ok"], "note": null}"#);
    let outcome = run(&spec, "Rate it.").unwrap();
    assert_eq!(
        outcome.answer,
        r#"{"score": 0.5, "tags": ["ok"], "note": null}"#
    );
    assert_eq!(
        outcome.structured,
        Some(json!({"score": 0.5, "tags": ["ok"]}))
    );
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.session_id.as_deref(), Some("t-answer"));
    assert_eq!(
        outcome.usage,
        // Codex's input count holds its cache reads; eevee's doesn't.
        Some(Usage {
            input_tokens: 290,
            output_tokens: 25,
            cache_read_tokens: 10,
            cache_write_tokens: 0,
            cost_usd: None,
        })
    );

    // Codex got the schema as its strict mode takes it: every property required, the optional
    // ones nullable, no `uniqueItems`, in the schema's own key order, in the run's folder.
    let seen = setup.recorded();
    let line = support::CommandLine::read(&seen.argv);
    let file = PathBuf::from(&line.flags["--output-schema"][0]);
    assert_eq!(file.parent(), outcome.transcript.raw.parent());
    let written = std::fs::read_to_string(setup.record().join("schema")).unwrap();
    assert_eq!(
        written,
        r#"{"type":"object","properties":{"score":{"type":"number"},"tags":{"type":["array","null"],"items":{"type":"string"}},"note":{"type":["string","null"]}},"required":["note","score","tags"],"additionalProperties":false}"#
    );
    assert_eq!(
        PathBuf::from(answer_file(&setup, &seen)).parent(),
        outcome.transcript.raw.parent()
    );

    // An answer that doesn't fit the schema, as given, or that isn't JSON.
    for bad in [
        r#"{"score": "high"}"#,
        r#"{"score": 1, "tags": ["a", "a"]}"#,
        r#"{"score": 1, "extra": true}"#,
        "no json here",
    ] {
        setup.answers(bad);
        let error = run(&spec, "Rate it.").unwrap_err();
        assert_eq!(error.kind, Kind::AnswerInvalid, "{bad}: {error}");
    }

    // Without an answer file, the stream's last message is the answer.
    std::fs::remove_file(setup.answer()).unwrap();
    let outcome = run(&spec, "Rate it.").unwrap();
    assert_eq!(
        outcome.structured,
        Some(json!({"score": 0.75, "tags": ["ok"]}))
    );

    // Without a schema, there is no schema file and no structured answer.
    spec.answer_schema = None;
    let outcome = run(&spec, "Rate it.").unwrap();
    let line = support::CommandLine::read(&setup.recorded().argv);
    assert!(!line.flags.contains_key("--output-schema"), "{line:?}");
    assert_eq!(outcome.structured, None);
    assert_eq!(
        outcome.answer,
        r#"{"score":0.75,"tags":["ok"],"note":null}"#
    );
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

/// An item's call to `name`, with its `output` and `outcome` once completed.
fn call(name: &str, input: Value, output: Option<&str>, outcome: Option<Value>) -> ToolCall {
    ToolCall {
        message_id: None,
        name: name.into(),
        input,
        output: output.map(str::to_string),
        outcome,
    }
}

fn turn_started(session: &str) -> Event {
    Event::TurnStarted {
        turn_id: "turn-1".into(),
        session_id: Some(session.into()),
        agent: Some(AgentInfo {
            // The version eevee read from `--version`, which the stream doesn't say.
            name: "codex".into(),
            version: Some("0.162.1".into()),
        }),
    }
}

fn raw(line: &str) -> Event {
    Event::Raw {
        source: "codex".into(),
        value: serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.into())),
    }
}

/// Runs the fixture `stream`, returning what the channel got, after checking the transcript
/// files hold the same: the stream as Codex printed it, and the events as JSON lines.
fn events_of(stream: &str) -> (Outcome, Vec<Event>) {
    let setup = Setup::replaying("codex-events", stream);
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
    (outcome, sent)
}

#[test]
fn the_stream_becomes_events() {
    let lines: Vec<String> = std::fs::read_to_string(fixture("tools.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let (outcome, events) = events_of("tools.jsonl");
    let changes = json!({"changes": [{"path": "/work/notes.txt", "kind": "add"},
                                     {"path": "/work/src/main.rs", "kind": "update"}]});
    let edit = |status, call| Event::ToolStep {
        step_id: "item_4".into(),
        kind: ToolKind::Edit,
        title: "Edit /work/notes.txt, /work/src/main.rs".into(),
        status,
        detail: None,
        files_changed: vec![
            FileChange {
                path: "/work/notes.txt".into(),
                kind: FileChangeKind::Added,
            },
            FileChange {
                path: "/work/src/main.rs".into(),
                kind: FileChangeKind::Modified,
            },
        ],
        call: Some(call),
    };
    let cargo_test = json!({"command": "/bin/zsh -lc 'cargo test'"});
    let grep = json!({"command": "/bin/bash -lc \"grep -n 'fn main' src/main.rs\""});
    let mcp = json!({"server": "docs", "tool": "search", "arguments": {"query": "retry"}});
    assert_eq!(
        events,
        vec![
            turn_started("00000000-0000-4000-8000-00000000c0de"),
            Event::Thinking {
                text: "**Checking the tests**".into(),
                message_id: None,
            },
            Event::Message {
                message_id: "item_1".into(),
                text: "I'll run the tests first.".into()
            },
            // A command shows without the shell Codex runs it in.
            step(
                "item_2",
                ToolKind::Execute,
                "cargo test",
                StepStatus::Running,
                call("command_execution", cargo_test.clone(), None, None),
            ),
            step(
                "item_2",
                ToolKind::Execute,
                "cargo test",
                StepStatus::Completed,
                call(
                    "command_execution",
                    cargo_test,
                    Some("12 passed\n"),
                    Some(json!({"exit_code": 0, "status": "completed"})),
                ),
            ),
            step(
                "item_3",
                ToolKind::Execute,
                "grep -n 'fn main' src/main.rs",
                StepStatus::Running,
                call("command_execution", grep.clone(), None, None),
            ),
            step(
                "item_3",
                ToolKind::Execute,
                "grep -n 'fn main' src/main.rs",
                StepStatus::Failed,
                call(
                    "command_execution",
                    grep,
                    Some(""),
                    Some(json!({"exit_code": 1, "status": "failed"})),
                ),
            ),
            edit(
                StepStatus::Running,
                call("file_change", changes.clone(), None, None),
            ),
            edit(
                StepStatus::Completed,
                call(
                    "file_change",
                    changes,
                    Some(""),
                    Some(json!({"status": "completed"})),
                ),
            ),
            step(
                "item_5",
                ToolKind::Other,
                "mcp__docs__search",
                StepStatus::Running,
                call("mcp_tool_call", mcp.clone(), None, None),
            ),
            step(
                "item_5",
                ToolKind::Other,
                "mcp__docs__search",
                StepStatus::Failed,
                call(
                    "mcp_tool_call",
                    mcp,
                    Some("{\"message\":\"not found\"}"),
                    Some(json!({"status": "failed"})),
                ),
            ),
            step(
                "ws_1",
                ToolKind::Fetch,
                "web search",
                StepStatus::Running,
                call(
                    "web_search",
                    json!({"query": "", "action": {"type": "other"}}),
                    None,
                    None,
                ),
            ),
            step(
                "ws_1",
                ToolKind::Fetch,
                "latest stable Rust release",
                StepStatus::Completed,
                call(
                    "web_search",
                    json!({"query": "latest stable Rust release",
                           "action": {"type": "search", "query": "latest stable Rust release"}}),
                    Some(""),
                    None,
                ),
            ),
            raw(&lines[14]),
            raw("not json"),
            Event::Message {
                message_id: "item_7".into(),
                text: "{\"reply\":\"hi\"}".into()
            },
            Event::Usage {
                input_tokens: 15891,
                output_tokens: 53,
                cache_read_tokens: 32000,
                cache_write_tokens: 12,
                cost_usd: None
            },
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None
            },
        ]
    );
    // No answer file: the last message is the answer.
    assert_eq!(outcome.answer, "{\"reply\":\"hi\"}");
    assert_eq!(
        outcome.session_id.as_deref(),
        Some("00000000-0000-4000-8000-00000000c0de")
    );
    assert_eq!(outcome.end, EndReason::Completed);
    assert_eq!(outcome.error, None);

    // A failed turn: its error, after the status lines before it.
    let (outcome, events) = events_of("failed.jsonl");
    assert_eq!(
        events,
        vec![
            turn_started("t-failed"),
            Event::Status {
                text: "Reconnecting... 1/5".into()
            },
            Event::TurnEnded {
                reason: EndReason::Failed,
                error: Some("stream disconnected before completion".into())
            },
        ]
    );
    assert_eq!(outcome.end, EndReason::Failed);
    assert_eq!(
        outcome.error.as_deref(),
        Some("stream disconnected before completion")
    );
    assert_eq!(outcome.session_id.as_deref(), Some("t-failed"));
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

/// A stand-in that writes its argv, its home, and a session file in `$CODEX_HOME/sessions` when
/// the run isn't ephemeral, as Codex does, then starts a child, writes both process ids, and
/// waits.
const SLEEPER: &str = "here=\"${0%/*}/..\"\n\
     printf '%s\\n' \"$@\" > \"$here/argv\"\n\
     printf '%s' \"$HOME\" > \"$here/home\"\n\
     case \" $* \" in *' --ephemeral '*) ;; *)\n\
       /bin/mkdir -p \"$CODEX_HOME/sessions\" && echo '{}' > \"$CODEX_HOME/sessions/s-slow.jsonl\" ;;\n\
     esac\n\
     /bin/sleep 30 &\n\
     echo $! > \"$here/child.pid\"\n\
     echo $$ > \"$here/leader.pid\"\n\
     printf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"s-slow\"}' '{\"type\":\"turn.started\"}'\n\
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
fn timeout_and_cancel_end_it_and_clean_its_session() {
    // A timeout ends an ephemeral run, which leaves no session: its isolated home is gone.
    let setup = Setup::running("codex-timeout", SLEEPER);
    let mut spec = setup.spec();
    spec.timeout = Duration::from_millis(1500);
    support::warm_version(&spec);
    let started = Instant::now();
    let error = run(&spec, "Go.").unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "codex outlived its timeout");
    assert!(gone_soon(child), "codex's child outlived its timeout");
    let argv = std::fs::read_to_string(setup.path().join("argv")).unwrap();
    assert!(argv.lines().any(|arg| arg == "--ephemeral"), "{argv}");
    let home = std::fs::read_to_string(setup.path().join("home")).unwrap();
    assert!(
        !Path::new(&home).exists(),
        "the isolated home {home} outlived its run"
    );

    // A cancel ends a run that keeps its session, which eevee leaves for a later resume.
    let setup = Setup::running("codex-cancel", SLEEPER);
    let mut spec = setup.spec();
    spec.profile.level = Level::Auto;
    spec.profile.settings = Settings::User;
    spec.profile.network = true;
    spec.profile.keep_session = true;
    let codex_home = setup.path().join("codex-home");
    spec.additions
        .env
        .insert("CODEX_HOME".into(), codex_home.display().to_string());
    let cancel = AtomicBool::new(false);
    let (sender, receiver) = mpsc::channel();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Cancel once codex has started and said something.
            let first = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(first, turn_started("s-slow"));
            cancel.store(true, Ordering::SeqCst);
            receiver
        });
        run_once(&spec, "Go.", &cancel, Some(&sender)).unwrap_err()
    });
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    let (leader, child) = pids(&setup);
    assert!(gone_soon(leader), "codex outlived its cancel");
    assert!(gone_soon(child), "codex's child outlived its cancel");
    let argv = std::fs::read_to_string(setup.path().join("argv")).unwrap();
    assert!(!argv.lines().any(|arg| arg == "--ephemeral"), "{argv}");
    assert!(codex_home.join("sessions/s-slow.jsonl").exists());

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
}

/// A stand-in that starts a detached sleeper (`sleeper.pid`), `lingering` as
/// [`support::detached_sleeper`] says, then runs `then`.
fn detaching(name: &str, lingering: bool, then: &str) -> Setup {
    let setup = Setup::bare(name);
    let sleeper = detached_sleeper(&setup.path().join("sleeper.pid"), lingering);
    stand_in(&setup.folder.bin(), "codex", &format!("{sleeper}{then}"));
    setup
}

#[test]
fn commands_it_detached_end_with_the_run() {
    // A run that ends normally: what the CLI left running below its group goes with it.
    let setup = detaching(
        "codex-detached-end",
        true,
        &format!("/bin/cat '{}'", fixture("answer.jsonl").display()),
    );
    let _ = run(&setup.spec(), "Go.");
    assert_ends_soon(
        sleeper_pid(&setup.path().join("sleeper.pid")),
        "after the run ended",
    );

    // A timeout: the sleeper's parent is the CLI itself, which the stop ends first.
    let hang = "printf '%s\\n' '{\"type\":\"turn.started\"}'\nwait";
    let setup = detaching("codex-detached-timeout", false, hang);
    let mut spec = setup.spec();
    spec.timeout = Duration::from_millis(1500);
    support::warm_version(&spec);
    assert_eq!(run(&spec, "Go.").unwrap_err().kind, Kind::Timeout);
    assert_ends_soon(
        sleeper_pid(&setup.path().join("sleeper.pid")),
        "after a timeout",
    );

    // A cancel.
    let setup = detaching("codex-detached-cancel", false, hang);
    let cancel = AtomicBool::new(false);
    let pid_file = setup.path().join("sleeper.pid");
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !pid_file.exists() {
                assert!(start.elapsed() < Duration::from_secs(10), "codex never ran");
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::SeqCst);
        });
        run_once(&setup.spec(), "Go.", &cancel, None).unwrap_err()
    });
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert_ends_soon(sleeper_pid(&pid_file), "after a cancel");

    // The version check before the run.
    let setup = Setup::bare("codex-detached-version");
    let sleeper = detached_sleeper(&setup.path().join("sleeper.pid"), true);
    bare_stand_in(
        &setup.folder.bin(),
        "codex",
        &format!(
            "if [ \"$1\" = --version ]; then\n{sleeper}echo 'codex-cli 0.162.1'; exit 0; fi\n\
             /bin/cat '{}'",
            fixture("answer.jsonl").display()
        ),
    );
    let _ = run(&setup.spec(), "Go.");
    assert_ends_soon(
        sleeper_pid(&setup.path().join("sleeper.pid")),
        "after the version check",
    );
}

#[test]
fn the_events_file_ends_with_the_runs_real_end() {
    use support::{assert_ends, run_with_events};

    let setup = Setup::replaying("codex-end-ok", "answer.jsonl");
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Completed);
    assert_ends(&sent, &written, EndReason::Completed, None);

    // A non-zero exit after the turn completed.
    let setup = Setup::bare("codex-end-exit");
    recording_stand_in(
        &setup.folder.bin(),
        "codex",
        &setup.record(),
        &format!(
            "/bin/cat '{}'\necho 'codex: could not save the session' >&2\nexit 3",
            fixture("answer.jsonl").display()
        ),
    );
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    assert_eq!(result.unwrap().end, EndReason::Failed);
    assert_ends(
        &sent,
        &written,
        EndReason::Failed,
        Some("codex: could not save the session"),
    );

    // A completed turn with no answer.
    let setup = Setup::replaying("codex-end-no-answer", "no-answer.jsonl");
    let (result, sent, written) = run_with_events(&setup.spec(), "Go.");
    let outcome = result.unwrap();
    assert_ends(&sent, &written, EndReason::Failed, outcome.error.as_deref());
    assert!(outcome.error.unwrap().contains("no answer"));

    // An answer that doesn't fit the schema.
    let setup = Setup::replaying("codex-end-unfit", "answer.jsonl");
    setup.answers(r#"{"score": "high"}"#);
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema());
    let (result, sent, written) = run_with_events(&spec, "Rate it.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::AnswerInvalid);
    assert_ends(&sent, &written, EndReason::Failed, Some(&error.message));
}

#[test]
fn a_path_that_isnt_utf8_is_refused_by_name() {
    // A path eevee turns into a CLI's flag or config would crash or change on the way; none
    // needs to exist for the check.
    use std::os::unix::ffi::OsStringExt;
    let setup = Setup::replaying("codex-not-utf8", "answer.jsonl");
    let base = setup.spec();
    let bad = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff-name".to_vec()));
    let cases: Vec<(&str, RunSpec)> = vec![
        ("profile.folders", {
            let mut spec = base.clone();
            spec.profile.level = Level::Auto;
            spec.profile.keep_session = true;
            spec.profile.folders = vec![bad.clone()];
            spec
        }),
        ("workdir", {
            let mut spec = base.clone();
            spec.workdir = bad.clone();
            spec
        }),
        ("transcript_dir", {
            let mut spec = base.clone();
            spec.transcript_dir = bad.clone();
            spec
        }),
    ];
    for (field, spec) in cases {
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field}: {error}");
        for word in [field, "UTF-8", "bad-"] {
            assert!(error.message.contains(word), "{field}: {word:?} in {error}");
        }
        let error = run(&spec, "Go.").unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{field}: {error}");
        assert!(!setup.ran(), "{field}: codex ran");
    }
}

#[test]
fn network_false_with_the_users_mcp_servers_is_refused() {
    // At auto with the user's settings Codex loads the user's MCP servers, whose tools run
    // outside its sandbox and can reach the network.
    let setup = Setup::replaying("codex-user-mcp", "answer.jsonl");
    let mut spec = setup.spec();
    spec.profile.level = Level::Auto;
    spec.profile.settings = Settings::User;
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    for word in ["codex", "network: false", "settings: user", "MCP"] {
        assert!(error.message.contains(word), "{word:?} in {error}");
    }
    assert_eq!(run(&spec, "Go.").unwrap_err().kind, Kind::Refused);
    assert!(!setup.ran());
    // A session at ask loads them too.
    spec.profile.level = Level::Ask;
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("MCP"), "{error}");
    spec.profile.network = true;
    assert_eq!(spec.check(), Ok(()));
}

/// Runs Codex with `schema`, answering `answer`, and returns the structured answer and the
/// strict schema Codex got.
fn structured_with(name: &str, schema: Value, answer: &str) -> (Option<Value>, Value) {
    let setup = Setup::replaying(name, "answer.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema);
    setup.answers(answer);
    let outcome = run(&spec, "Rate it.").unwrap_or_else(|e| panic!("{name}: {e}"));
    let written = std::fs::read_to_string(setup.record().join("schema")).unwrap();
    (outcome.structured, serde_json::from_str(&written).unwrap())
}

#[test]
fn optional_nulls_are_dropped_through_refs_and_combinators() {
    // Codex's strict schema makes every optional field required and nullable, wherever it is;
    // the nulls it gives for them are dropped before the answer is checked against the schema
    // as given.
    let item = json!({
        "type": "object",
        "properties": {"name": {"type": "string"}, "note": {"type": "string"}},
        "required": ["name"],
        "additionalProperties": false
    });
    let other = json!({
        "type": "object",
        "properties": {"count": {"type": "number"}, "why": {"type": "string"}},
        "required": ["count"],
        "additionalProperties": false
    });
    let wrapped = |inner: Value, defs: Option<(&str, Value)>| {
        let mut schema = json!({
            "type": "object",
            "properties": {"item": inner},
            "required": ["item"],
            "additionalProperties": false
        });
        if let Some((key, value)) = defs {
            schema[key] = value;
        }
        schema
    };
    let cases = [
        (
            "ref-defs",
            wrapped(
                json!({"$ref": "#/$defs/Item"}),
                Some(("$defs", json!({"Item": item}))),
            ),
        ),
        (
            "ref-definitions",
            wrapped(
                json!({"$ref": "#/definitions/Item"}),
                Some(("definitions", json!({"Item": item}))),
            ),
        ),
        ("any-of", wrapped(json!({"anyOf": [other, item]}), None)),
        ("one-of", wrapped(json!({"oneOf": [other, item]}), None)),
        ("all-of", wrapped(json!({"allOf": [item]}), None)),
    ];
    for (name, schema) in cases {
        let (structured, strict) = structured_with(
            &format!("codex-nulls-{name}"),
            schema,
            r#"{"item": {"name": "a", "note": null}}"#,
        );
        assert!(
            jsonschema::is_valid(&strict, &json!({"item": {"name": "a", "note": null}})),
            "{name}: Codex's strict schema forbids the null: {strict}"
        );
        assert_eq!(structured, Some(json!({"item": {"name": "a"}})), "{name}");
    }
}

#[test]
fn an_optional_enum_or_const_can_be_left_out() {
    // Codex must give every field; null is how it leaves an optional one out, so an optional
    // enum or const field allows null in its strict schema, and the null is dropped.
    for (name, field) in [
        ("enum", json!({"type": "string", "enum": ["low", "high"]})),
        ("enum-untyped", json!({"enum": ["low", "high"]})),
        ("const", json!({"const": "low"})),
    ] {
        let (structured, strict) = structured_with(
            &format!("codex-optional-{name}"),
            json!({
                "type": "object",
                "properties": {"score": {"type": "number"}, "severity": field},
                "required": ["score"]
            }),
            r#"{"score": 1, "severity": null}"#,
        );
        assert!(
            jsonschema::is_valid(&strict, &json!({"score": 1, "severity": null})),
            "{name}: Codex's strict schema forbids null for the optional field: {strict}"
        );
        assert!(
            !jsonschema::is_valid(&strict, &json!({"score": 1, "severity": "medium"})),
            "{name}: {strict}"
        );
        assert_eq!(structured, Some(json!({"score": 1})), "{name}");
    }
}

#[test]
fn a_null_for_a_field_one_union_branch_leaves_optional_is_dropped() {
    // `line` is required for a bug and optional for a note: Codex's strict schema lets it give
    // null for a note's, which is left out, while a bug's null line stays and fails.
    let schema = json!({
        "type": "object",
        "properties": {"item": {"anyOf": [
            {
                "type": "object",
                "properties": {"kind": {"const": "bug"}, "line": {"type": "integer"}},
                "required": ["kind", "line"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {"kind": {"const": "note"}, "line": {"type": "integer"}},
                "required": ["kind"],
                "additionalProperties": false
            }
        ]}},
        "required": ["item"],
        "additionalProperties": false
    });
    let (structured, _) = structured_with(
        "codex-nulls-union",
        schema.clone(),
        r#"{"item": {"kind": "note", "line": null}}"#,
    );
    assert_eq!(structured, Some(json!({"item": {"kind": "note"}})));
    let (structured, _) = structured_with(
        "codex-nulls-union-bug",
        schema.clone(),
        r#"{"item": {"kind": "bug", "line": 3}}"#,
    );
    assert_eq!(
        structured,
        Some(json!({"item": {"kind": "bug", "line": 3}}))
    );
    let setup = Setup::replaying("codex-nulls-union-bad", "answer.jsonl");
    let mut spec = setup.spec();
    spec.answer_schema = Some(schema);
    setup.answers(r#"{"item": {"kind": "bug", "line": null}}"#);
    let error = run(&spec, "Rate it.").unwrap_err();
    assert_eq!(error.kind, Kind::AnswerInvalid, "{error}");
}

#[test]
fn optional_nulls_are_dropped_in_a_recursive_schema() {
    let (structured, _) = structured_with(
        "codex-nulls-tree",
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "note": {"type": "string"},
                "children": {"type": "array", "items": {"$ref": "#"}}
            },
            "required": ["name", "children"],
            "additionalProperties": false
        }),
        r#"{"name": "root", "note": null, "children": [
            {"name": "a", "note": null, "children": [
                {"name": "b", "note": "kept", "children": []}
            ]}
        ]}"#,
    );
    assert_eq!(
        structured,
        Some(json!({"name": "root", "children": [
            {"name": "a", "children": [{"name": "b", "note": "kept", "children": []}]}
        ]}))
    );
}

#[test]
fn optional_nulls_inside_array_items_are_dropped() {
    let schema = json!({
        "type": "object",
        "properties": {"items": {"type": "array", "items": {
            "type": "object",
            "properties": {"name": {"type": "string"}, "note": {"type": "string"}},
            "required": ["name"],
            "additionalProperties": false
        }}},
        "required": ["items"],
        "additionalProperties": false
    });
    let (structured, _) = structured_with(
        "codex-nulls-array",
        schema,
        r#"{"items": [{"name": "a", "note": null}, {"name": "b", "note": "x"}]}"#,
    );
    assert_eq!(
        structured,
        Some(json!({"items": [{"name": "a"}, {"name": "b", "note": "x"}]}))
    );
}

#[test]
fn an_optional_typed_const_can_be_left_out() {
    // Pydantic writes `Literal["low"]` as a const with a type.
    let (structured, strict) = structured_with(
        "codex-optional-typed-const",
        json!({
            "type": "object",
            "properties": {
                "score": {"type": "number"},
                "severity": {"type": "string", "const": "low"}
            },
            "required": ["score"]
        }),
        r#"{"score": 1, "severity": null}"#,
    );
    assert!(
        jsonschema::is_valid(&strict, &json!({"score": 1, "severity": null})),
        "Codex's strict schema forbids null for the optional field: {strict}"
    );
    assert_eq!(structured, Some(json!({"score": 1})));
}

#[test]
fn a_codex_config_above_the_workdir_in_its_repository_is_refused_with_settings_none() {
    // Codex loads `.codex/config.toml` from each folder between the repository's root and its
    // workdir.
    let setup = Setup::replaying("codex-ancestor-config", "answer.jsonl");
    let repo = setup.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join(".codex")).unwrap();
    std::fs::write(repo.join(".codex/config.toml"), "").unwrap();
    std::fs::create_dir_all(repo.join("sub/work")).unwrap();
    let mut spec = setup.spec();
    spec.profile.settings = Settings::None;
    spec.profile.keep_session = false;
    spec.workdir = repo.join("sub/work");
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains(".codex/config.toml"), "{error}");
    assert!(!setup.ran());
}

/// A shared app-server for `setup`'s runs: the stand-in `tests/fixtures/codex-app-server` as
/// `codex` on a `bin/` of its own, started in `server-work/`, where it logs what it read, with
/// `STAND_IN_MODELS` set to `models` when given. Its `model/list` lists the recording's
/// invented-model with low, medium, high, and xhigh, and stand-in-model.
fn models_server(setup: &Setup, models: Option<&str>) -> std::sync::Arc<CodexServer> {
    let bin = setup.path().join("server-bin");
    bare_stand_in(
        &bin,
        "codex",
        &format!(
            "if [ \"$1\" = --version ]; then echo 'codex-cli 0.162.1'; exit 0; fi\n\
             exec python3 '{}' \"$@\"",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/codex-app-server")
                .display()
        ),
    );
    // Naming no model, so the stand-in adds only its own, stand-in-model, to the list.
    let mut spec = setup.spec();
    if let Agent::Codex { model, .. } = &mut spec.agent {
        *model = None;
    }
    spec.profile.level = Level::Auto;
    spec.workdir = setup.path().join("server-work");
    std::fs::create_dir_all(&spec.workdir).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    spec.additions.env = BTreeMap::from([("PATH".into(), format!("{}:{path}", bin.display()))]);
    if let Some(models) = models {
        spec.additions
            .env
            .insert("STAND_IN_MODELS".into(), models.into());
    }
    CodexServer::start(&spec).unwrap()
}

/// How many `model/list` requests (pages) the server of [`models_server`] has read.
fn lists_read(setup: &Setup) -> usize {
    std::fs::read_to_string(setup.path().join("server-work/agent-log.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["event"] == "read" && entry["message"]["method"] == "model/list")
        .count()
}

#[test]
fn run_once_on_refuses_an_effort_the_shared_app_servers_model_list_doesnt_list() {
    let setup = Setup::replaying("codex-once-on", "echo.jsonl");
    let server = models_server(&setup, None);
    let on = |spec: &RunSpec| run_once_on(&server, spec, "Go.", &AtomicBool::new(false), None);
    let mut spec = setup.spec();
    set_model(&mut spec, "invented-model");

    // invented-model lists low to xhigh: codex exec would take max without an error.
    spec.profile.effort = Some(Effort::Max);
    let error = on(&spec).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error.message.contains(
            "the model invented-model takes the efforts low, medium, high, xhigh, not max"
        ),
        "{error}"
    );
    assert!(!setup.ran());
    // The recording's list comes in two pages.
    assert_eq!(lists_read(&setup), 2);

    // A listed one runs, sent as run_once sends it.
    spec.profile.effort = Some(Effort::High);
    on(&spec).unwrap();
    let line = support::CommandLine::read(&setup.recorded().argv);
    assert!(
        line.flags["-c"].contains(&"model_reasoning_effort=\"high\"".to_string()),
        "{line:?}"
    );
    assert_eq!(lists_read(&setup), 4);
    std::fs::remove_file(setup.record().join("argv")).unwrap();

    // A model the list doesn't hold, or none named, leaves the effort unchecked: refused.
    set_model(&mut spec, "codex-model");
    let error = on(&spec).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error
            .message
            .contains("doesn't list the run's model codex-model"),
        "{error}"
    );
    if let Agent::Codex { model, .. } = &mut spec.agent {
        *model = None;
    }
    let error = on(&spec).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("names none"), "{error}");
    assert!(!setup.ran());

    // No effort: it runs as run_once does, asking for no list.
    let read = lists_read(&setup);
    spec.profile.effort = None;
    on(&spec).unwrap();
    assert!(setup.ran());
    assert_eq!(lists_read(&setup), read);

    // Another agent, and a list that can't be had, which says why.
    let claude = RunSpec {
        agent: Agent::Claude {
            model: None,
            options: Default::default(),
        },
        ..spec.clone()
    };
    assert_eq!(on(&claude).unwrap_err().kind, Kind::Refused);
    let setup = Setup::replaying("codex-once-on-refused", "echo.jsonl");
    let server = models_server(&setup, Some("refuse"));
    let mut spec = setup.spec();
    set_model(&mut spec, "invented-model");
    spec.profile.effort = Some(Effort::High);
    let error = run_once_on(&server, &spec, "Go.", &AtomicBool::new(false), None).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error
            .message
            .contains("the effort high can't be checked against model/list: "),
        "{error}"
    );
    assert!(error.message.contains("no models today"), "{error}");
    assert!(!setup.ran());
}
