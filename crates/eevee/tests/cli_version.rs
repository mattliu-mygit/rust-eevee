//! The CLI version policy: before a run or a session starts a CLI, eevee reads its version
//! (`<cli> --version`, in the run's environment), refuses one older than the CLI's
//! `minimum_version` or one whose version it can't read (`Kind::CliVersion`), runs one newer than
//! its `last_tested_version` with one `Event::Status` warning, and records the version in
//! `TurnStarted.agent.version` when the CLI doesn't say it itself. The version is read once per
//! binary (its path and modification time) for the process's life. Custom ACP agents aren't
//! checked. A product's own check (`eevee::version::check`) gives the same answers from the same
//! cache. Every CLI here is a stand-in on a `PATH` holding only it and `/usr/bin:/bin`.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use eevee::error::Kind;
use eevee::events::{AgentInfo, Event};
use eevee::once::run_once;
use eevee::registry::Cli;
use eevee::session::Session;
use eevee::spec::{
    Additions, Agent, ClaudeOptions, CodexOptions, CursorOptions, DevinOptions, Level, Login,
    Placement, Profile, RunSpec, Settings,
};
use support::{Folder, bare_stand_in, run_with_events};

const SYSTEM_PATH: &str = "/usr/bin:/bin";

const CLIS: [Cli; 4] = [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor];

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

/// What `cli --version` prints for `version`, in the CLI's own format.
fn version_line(cli: Cli, version: &str) -> String {
    match cli {
        Cli::Claude => format!("{version} (Claude Code)"),
        Cli::Codex => format!("codex-cli {version}"),
        Cli::Devin => format!("devin {version} (92c83011d113)"),
        Cli::Cursor => format!("{version}-3564be9"),
    }
}

/// A version just below `version`: its last number less one.
fn older(version: &str) -> String {
    let mut parts: Vec<u64> = version.split('.').map(|p| p.parse().unwrap()).collect();
    *parts.last_mut().unwrap() -= 1;
    parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// A version just above `version`: its first number plus one.
fn newer(version: &str) -> String {
    let mut parts: Vec<u64> = version.split('.').map(|p| p.parse().unwrap()).collect();
    parts[0] += 1;
    parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// The recorded stream a stand-in replays for `cli`'s run to complete, when there is one.
fn stream(cli: Cli) -> Option<PathBuf> {
    match cli {
        Cli::Claude => Some(fixture("claude/text-blocks.jsonl")),
        Cli::Codex => Some(fixture("codex/echo.jsonl")),
        Cli::Cursor => Some(fixture("cursor/read.jsonl")),
        Cli::Devin => None,
    }
}

/// A temporary folder with a workdir, transcripts, a user's home, and the stand-ins' `bin/`.
struct World {
    folder: Folder,
}

impl World {
    fn new(name: &str) -> World {
        let folder = Folder::new(name);
        for sub in ["work", "transcripts", "home"] {
            std::fs::create_dir_all(folder.path().join(sub)).unwrap();
        }
        World { folder }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// The stand-in `cli`: `--version` prints `printed` and counts itself in `<binary>.versions`;
    /// anything else marks `<binary>.ran` and replays `cli`'s stream, when it has one.
    fn stand_in(&self, cli: Cli, printed: &str) -> PathBuf {
        let name = cli.binary();
        let replay = match stream(cli) {
            Some(stream) => format!("/bin/cat '{}'", stream.display()),
            None => String::new(),
        };
        bare_stand_in(
            &self.folder.bin(),
            name,
            &format!(
                "if [ \"$1\" = --version ]; then\n\
                   echo x >> '{versions}'\n\
                   printf '%s\\n' '{printed}'\n\
                   exit 0\n\
                 fi\n\
                 touch '{ran}'\n\
                 /bin/cat >/dev/null\n\
                 {replay}",
                versions = self.file(&format!("{name}.versions")).display(),
                ran = self.file(&format!("{name}.ran")).display(),
            ),
        )
    }

    /// How many times the stand-in `cli` was asked its version.
    fn versions_read(&self, cli: Cli) -> usize {
        std::fs::read_to_string(self.file(&format!("{}.versions", cli.binary())))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    /// Whether the stand-in `cli` ran for anything but `--version`.
    fn ran(&self, cli: Cli) -> bool {
        self.file(&format!("{}.ran", cli.binary())).exists()
    }

    fn parent_env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "PATH".to_string(),
                format!("{}:{SYSTEM_PATH}", self.folder.bin().display()),
            ),
            ("HOME".to_string(), self.file("home").display().to_string()),
        ])
    }

    fn spec(&self, agent: Agent, level: Level, settings: Settings) -> RunSpec {
        RunSpec {
            agent,
            profile: Profile {
                level,
                settings,
                folders: Vec::new(),
                network: level != Level::None,
                web: level != Level::None,
                effort: None,
                keep_session: level != Level::None,
            },
            workdir: self.file("work"),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions::default(),
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(30),
            transcript_dir: self.file("transcripts"),
            allow_full_locally: false,
            parent_env: Some(self.parent_env()),
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        }
    }

    /// `cli` at level `none`, as `run_once` runs it.
    fn once(&self, cli: Cli) -> RunSpec {
        let agent = match cli {
            Cli::Claude => Agent::Claude {
                model: None,
                options: ClaudeOptions::default(),
            },
            Cli::Codex => Agent::Codex {
                model: None,
                options: CodexOptions::default(),
            },
            Cli::Devin => Agent::Devin {
                model: None,
                options: DevinOptions::default(),
            },
            Cli::Cursor => Agent::Cursor {
                model: None,
                options: CursorOptions::default(),
            },
        };
        self.spec(agent, Level::None, Settings::None)
    }
}

fn run(spec: &RunSpec) -> Result<eevee::once::Outcome, eevee::error::Error> {
    run_once(spec, "Go.", &AtomicBool::new(false), None)
}

/// The `Status` events in `events` that warn about a version.
fn warnings(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Status { text } if text.contains("newer") => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn started_version(events: &[Event]) -> Option<String> {
    events.iter().find_map(|event| match event {
        Event::TurnStarted {
            agent: Some(AgentInfo { version, .. }),
            ..
        } => version.clone(),
        _ => None,
    })
}

#[test]
fn each_cli_has_a_minimum_and_a_last_tested_version() {
    // The minimum is the oldest version known to work: Codex's the one the session protocol was
    // ported from, the others' their last tested until a live check lowers them.
    let expected = [
        (Cli::Claude, "2.1.314", "2.1.314"),
        (Cli::Codex, "0.153.4", "0.162.1"),
        (Cli::Devin, "3000.11.234", "3000.11.234"),
        (Cli::Cursor, "2026.12.04", "2026.12.04"),
    ];
    for (cli, minimum, tested) in expected {
        assert_eq!(cli.minimum_version(), minimum, "{cli:?}");
        assert_eq!(cli.last_tested_version(), tested, "{cli:?}");
    }
}

#[test]
fn a_cli_at_its_minimum_runs_without_a_warning() {
    let world = World::new("version-minimum");
    world.stand_in(Cli::Codex, &version_line(Cli::Codex, "0.153.4"));
    let (result, sent, _) = run_with_events(&world.once(Cli::Codex), "Go.");
    result.unwrap();
    assert_eq!(warnings(&sent), Vec::<String>::new());
    assert_eq!(started_version(&sent).as_deref(), Some("0.153.4"));
}

#[test]
fn a_pre_release_sorts_before_its_release() {
    // Devin's minimum is 3000.11.234: its pre-release is older, so refused.
    let world = World::new("version-pre-release");
    world.stand_in(Cli::Devin, "devin 3000.11.234-rc.1 (92c83011d113)");
    let error = run(&world.once(Cli::Devin)).unwrap_err();
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert!(error.message.contains("3000.11.234-rc.1"), "{error}");
    assert!(!world.ran(Cli::Devin));
    // Cursor's `-<hash>` is its build, not a pre-release.
    let world = World::new("version-cursor-build");
    world.stand_in(Cli::Cursor, "2026.12.04-0000000");
    if let Err(error) = run(&world.once(Cli::Cursor)) {
        assert_ne!(error.kind, Kind::CliVersion, "{error}");
    }
    assert!(world.ran(Cli::Cursor));
}

#[test]
fn clis_behind_one_shared_shim_each_get_their_own_version() {
    // A version manager's shim: one script that every CLI's name links to, which runs the CLI
    // its name says. Its modification time doesn't change when a CLI behind it updates, so
    // eevee asks it every time, and never gives one CLI's version to another.
    let world = World::new("version-shim");
    let shims = world.file("shims");
    std::fs::create_dir_all(&shims).unwrap();
    bare_stand_in(
        &shims,
        "shim",
        &format!(
            "name=$(basename \"$0\")\n\
             if [ \"$1\" = --version ]; then\n\
               echo x >> '{asked}'\n\
               case \"$name\" in\n\
                 codex) echo 'codex-cli 0.162.1' ;;\n\
                 devin) echo 'devin 3000.11.234 (92c83011d113)' ;;\n\
               esac\n\
               exit 0\n\
             fi\n\
             touch '{root}/'\"$name\".ran\n\
             /bin/cat >/dev/null\n\
             [ \"$name\" = codex ] && /bin/cat '{stream}'\n\
             exit 0",
            asked = world.file("shim.asked").display(),
            root = world.folder.path().display(),
            stream = fixture("codex/echo.jsonl").display(),
        ),
    );
    for cli in [Cli::Codex, Cli::Devin] {
        std::os::unix::fs::symlink(shims.join("shim"), world.folder.bin().join(cli.binary()))
            .unwrap();
    }
    run(&world.once(Cli::Codex)).unwrap();
    if let Err(error) = run(&world.once(Cli::Devin)) {
        assert_ne!(error.kind, Kind::CliVersion, "{error}");
    }
    assert!(world.ran(Cli::Devin), "devin didn't run");
    run(&world.once(Cli::Codex)).unwrap();
    let asked = std::fs::read_to_string(world.file("shim.asked")).unwrap();
    assert_eq!(asked.lines().count(), 3, "a shim is asked every time");
}

#[test]
fn reading_the_version_keeps_to_the_runs_timeout_and_its_cancel() {
    let world = World::new("version-slow");
    bare_stand_in(
        &world.folder.bin(),
        "codex",
        "[ \"$1\" = --version ] && { sleep 20; echo 'codex-cli 0.162.1'; exit 0; }\ntouch ran",
    );
    // A run's timeout shorter than the check's own 10 s bounds it: a timeout.
    let mut spec = world.once(Cli::Codex);
    spec.timeout = Duration::from_secs(1);
    let started = Instant::now();
    let error = run(&spec).unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert!(error.message.contains("--version"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );

    // A cancel stops it.
    let spec = world.once(Cli::Codex);
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::SeqCst);
        });
        run_once(&spec, "Go.", &cancel, None).unwrap_err()
    });
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_cli_older_than_its_minimum_is_refused_before_it_runs() {
    for cli in CLIS {
        let world = World::new(&format!("version-older-{}", cli.binary()));
        let found = older(cli.minimum_version());
        world.stand_in(cli, &version_line(cli, &found));
        let error = run(&world.once(cli)).unwrap_err();
        assert_eq!(error.kind, Kind::CliVersion, "{cli:?}: {error}");
        assert!(error.message.contains(&found), "{cli:?}: {error}");
        assert!(
            error.message.contains(cli.minimum_version()),
            "{cli:?}: {error}"
        );
        assert!(!world.ran(cli), "{cli:?} ran");
    }
}

#[test]
fn a_cli_at_its_last_tested_version_runs_without_a_warning() {
    for cli in CLIS {
        let world = World::new(&format!("version-equal-{}", cli.binary()));
        let printed = version_line(cli, cli.last_tested_version());
        world.stand_in(cli, &printed);
        let (result, sent, _) = run_with_events(&world.once(cli), "Go.");
        if let Err(error) = &result {
            assert_ne!(error.kind, Kind::CliVersion, "{cli:?}: {error}");
        }
        assert!(world.ran(cli), "{cli:?} didn't run");
        assert_eq!(warnings(&sent), Vec::<String>::new(), "{cli:?}");
    }
}

#[test]
fn a_cli_newer_than_last_tested_runs_with_one_warning_and_records_its_version() {
    for cli in [Cli::Codex, Cli::Cursor] {
        let world = World::new(&format!("version-newer-{}", cli.binary()));
        let found = newer(cli.last_tested_version());
        world.stand_in(cli, &version_line(cli, &found));
        let (result, sent, written) = run_with_events(&world.once(cli), "Go.");
        let outcome = result.unwrap_or_else(|e| panic!("{cli:?}: {e}"));
        assert!(world.ran(cli));
        assert_eq!(sent, written, "{cli:?}");
        let warned = warnings(&sent);
        assert_eq!(warned.len(), 1, "{cli:?}: {sent:?}");
        assert!(warned[0].contains(&found), "{}", warned[0]);
        assert!(
            warned[0].contains(cli.last_tested_version()),
            "{}",
            warned[0]
        );
        // Neither Codex's nor Cursor's stream says its version: the one eevee read is recorded,
        // as printed.
        let printed = version_line(cli, &found);
        let recorded = printed.rsplit(' ').next().unwrap();
        assert_eq!(started_version(&sent).as_deref(), Some(recorded), "{cli:?}");
        assert!(!outcome.answer.is_empty());
    }
}

#[test]
fn a_version_eevee_cant_read_is_refused_saying_what_it_read() {
    for (cli, printed) in [
        (Cli::Codex, "codex-cli unknown"),
        (Cli::Claude, "Claude Code"),
        (Cli::Devin, ""),
        (Cli::Cursor, "nightly-3564be9"),
    ] {
        let world = World::new(&format!("version-unreadable-{}", cli.binary()));
        world.stand_in(cli, printed);
        let error = run(&world.once(cli)).unwrap_err();
        assert_eq!(error.kind, Kind::CliVersion, "{cli:?}: {error}");
        assert!(error.message.contains("--version"), "{error}");
        if !printed.is_empty() {
            assert!(error.message.contains(printed), "{error}");
        }
        assert!(!world.ran(cli), "{cli:?} ran");
    }
}

#[test]
fn a_version_command_that_fails_is_refused() {
    let world = World::new("version-fails");
    bare_stand_in(
        &world.folder.bin(),
        "codex",
        "[ \"$1\" = --version ] && { echo 'no such flag' >&2; exit 2; }\ntouch ran",
    );
    let error = run(&world.once(Cli::Codex)).unwrap_err();
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert!(error.message.contains("exit"), "{error}");
}

#[test]
fn the_version_is_read_once_per_binary_until_it_changes() {
    let world = World::new("version-cache");
    let binary = world.stand_in(Cli::Codex, &version_line(Cli::Codex, "0.162.1"));
    let spec = world.once(Cli::Codex);
    run(&spec).unwrap();
    run(&spec).unwrap();
    assert_eq!(world.versions_read(Cli::Codex), 1);

    // An update replaces the binary: its new version is read, and a too-old one refused.
    world.stand_in(Cli::Codex, &version_line(Cli::Codex, "0.150.0"));
    let file = std::fs::File::options().write(true).open(&binary).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    drop(file);
    let error = run(&spec).unwrap_err();
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert_eq!(world.versions_read(Cli::Codex), 2);
}

/// A Devin session at level `auto` on the ACP stand-in, with the user's settings.
fn devin_session(world: &World) -> RunSpec {
    world.spec(
        Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        },
        Level::Auto,
        Settings::User,
    )
}

/// The ACP stand-in as `devin`, whose `--version` prints `printed`.
fn acp_devin(world: &World, printed: &str) {
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH");
    bare_stand_in(
        &world.folder.bin(),
        "devin",
        &format!(
            "if [ \"$1\" = --version ]; then printf '%s\\n' '{printed}'; exit 0; fi\n\
             exec '{}' '{}' \"$@\"",
            python.display(),
            fixture("acp-agent").display()
        ),
    );
}

#[test]
fn a_session_refuses_a_cli_older_than_its_minimum() {
    let world = World::new("version-session-older");
    acp_devin(&world, "devin 3000.11.1 (92c83011d113)");
    let error = Session::start(&devin_session(&world))
        .err()
        .expect("refused");
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert!(error.message.contains("3000.11.1"), "{error}");
    assert!(error.message.contains("3000.11.234"), "{error}");
}

#[test]
fn a_session_warns_once_about_a_newer_cli() {
    let world = World::new("version-session-newer");
    acp_devin(&world, "devin 3001.0.0 (92c83011d113)");
    let session = Session::start(&devin_session(&world)).unwrap();
    let mut all = Vec::new();
    for _ in 0..2 {
        let turn = session.turn("Hello.").unwrap();
        all.extend(turn.events().iter());
        turn.wait().unwrap();
    }
    session.stop().unwrap();
    assert_warned_first(&all, "3001.0.0", "3000.11.234");
}

/// Asserts `events`, a session's turns', hold one version warning naming `found` and `tested`,
/// sent first, before the first turn's `TurnStarted`.
#[track_caller]
fn assert_warned_first(events: &[Event], found: &str, tested: &str) {
    let warned = warnings(events);
    assert_eq!(warned.len(), 1, "{events:?}");
    assert!(warned[0].contains(found), "{}", warned[0]);
    assert!(warned[0].contains(tested), "{}", warned[0]);
    assert!(
        matches!(&events[0], Event::Status { text } if *text == warned[0]),
        "{events:?}"
    );
    assert!(matches!(events[1], Event::TurnStarted { .. }), "{events:?}");
}

/// A Python stand-in `fixture` as `cli`, whose `--version` prints `printed`.
fn python_stand_in(world: &World, cli: Cli, fixture_name: &str, printed: &str) {
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH");
    bare_stand_in(
        &world.folder.bin(),
        cli.binary(),
        &format!(
            "if [ \"$1\" = --version ]; then printf '%s\\n' '{printed}'; exit 0; fi\n\
             exec '{}' '{}' \"$@\"",
            python.display(),
            fixture(fixture_name).display()
        ),
    );
}

/// A Claude session at level `ask`, as its stand-in runs it.
fn claude_session(world: &World) -> RunSpec {
    world.spec(
        Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        },
        Level::Ask,
        Settings::None,
    )
}

/// A Codex session at level `auto` with the user's settings, as its stand-in runs it.
fn codex_session(world: &World) -> RunSpec {
    world.spec(
        Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        },
        Level::Auto,
        Settings::User,
    )
}

/// Runs two turns of `session` and returns their events, in order.
fn two_turns(session: Session) -> Vec<Event> {
    let mut all = Vec::new();
    for _ in 0..2 {
        let turn = session.turn("Hello.").unwrap();
        all.extend(turn.events().iter());
        turn.wait().unwrap();
    }
    session.stop().unwrap();
    all
}

#[test]
fn a_claude_session_checks_claudes_version() {
    let world = World::new("version-session-claude-older");
    python_stand_in(&world, Cli::Claude, "claude-session", "2.1.1 (Claude Code)");
    let error = Session::start(&claude_session(&world))
        .err()
        .expect("refused");
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert!(error.message.contains("2.1.1"), "{error}");

    let world = World::new("version-session-claude-newer");
    python_stand_in(&world, Cli::Claude, "claude-session", "3.0.0 (Claude Code)");
    let all = two_turns(Session::start(&claude_session(&world)).unwrap());
    assert_warned_first(&all, "3.0.0", "2.1.314");
}

#[test]
fn a_codex_session_checks_codexs_version() {
    let world = World::new("version-session-codex-older");
    python_stand_in(&world, Cli::Codex, "codex-app-server", "codex-cli 0.150.0");
    let error = Session::start(&codex_session(&world))
        .err()
        .expect("refused");
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert!(error.message.contains("0.150.0"), "{error}");
    assert!(error.message.contains("0.153.4"), "{error}");

    let world = World::new("version-session-codex-newer");
    python_stand_in(&world, Cli::Codex, "codex-app-server", "codex-cli 0.170.0");
    let all = two_turns(Session::start(&codex_session(&world)).unwrap());
    assert_warned_first(&all, "0.170.0", "0.162.1");
}

#[test]
fn a_custom_acp_agent_isnt_asked_its_version() {
    let world = World::new("version-custom-acp");
    // Named as Devin's binary, but run as a custom command: nothing asks it `--version`.
    acp_devin(&world, "not a version");
    let mut spec = devin_session(&world);
    spec.agent = Agent::Acp {
        command: vec!["devin".into()],
        env: BTreeMap::new(),
    };
    spec.profile.level = Level::Ask;
    let session = Session::start(&spec).unwrap();
    session.stop().unwrap();
}

#[test]
fn a_product_checks_a_cli_on_its_own_with_the_runs_policy_and_cache() {
    for cli in CLIS {
        let env = |world: &World| world.parent_env();

        let world = World::new(&format!("version-check-older-{}", cli.binary()));
        let found = older(cli.minimum_version());
        let binary = world.stand_in(cli, &version_line(cli, &found));
        let error = eevee::version::check(cli, &binary, &env(&world)).unwrap_err();
        assert_eq!(error.kind, Kind::CliVersion, "{cli:?}: {error}");
        assert!(error.message.contains(&found), "{cli:?}: {error}");
        assert!(
            error.message.contains(cli.minimum_version()),
            "{cli:?}: {error}"
        );
        assert!(!world.ran(cli), "{cli:?} ran");

        let world = World::new(&format!("version-check-newer-{}", cli.binary()));
        let found = newer(cli.last_tested_version());
        let binary = world.stand_in(cli, &version_line(cli, &found));
        let checked = eevee::version::check(cli, &binary, &env(&world)).unwrap();
        let warning = checked.warning.expect("a newer CLI gets a warning");
        assert!(warning.contains(&found), "{warning}");
        assert!(warning.contains(cli.last_tested_version()), "{warning}");

        // At its last tested version: no warning, and a run afterwards reads the version from
        // the same cache rather than asking again.
        let world = World::new(&format!("version-check-equal-{}", cli.binary()));
        let printed = version_line(cli, cli.last_tested_version());
        let binary = world.stand_in(cli, &printed);
        let checked = eevee::version::check(cli, &binary, &env(&world)).unwrap();
        assert_eq!(checked.warning, None, "{cli:?}");
        assert!(printed.contains(&checked.version), "{cli:?}: {checked:?}");
        assert_eq!(world.versions_read(cli), 1, "{cli:?}");
        let _ = run(&world.once(cli));
        assert!(world.ran(cli), "{cli:?} didn't run");
        assert_eq!(world.versions_read(cli), 1, "{cli:?}");
    }
}
