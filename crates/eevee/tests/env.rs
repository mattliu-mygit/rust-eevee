//! A run's environment, its home, and the CLI registry: the environment holds only the allowlist
//! and the spec's additions, an isolated home links only the CLI's stored login, a missing CLI is
//! `cli_missing`, and level `full` is refused on this machine.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use eevee::env::{acp_env_from, process_env, run_env_from};
use eevee::error::Kind;
use eevee::home::RunHome;
use eevee::registry::Cli;
use eevee::spec::{
    Additions, Agent, ClaudeOptions, CodexOptions, CursorOptions, DevinOptions, Level, Login,
    Placement, Profile, RunSpec, Settings,
};
use eevee_sandbox::spawn::Spawn;
use support::{Folder, Recorded, recording_stand_in};

const ALL: [Cli; 4] = [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor];
/// The CLIs that get an isolated home; Claude runs in the user's.
const ISOLATED: [Cli; 3] = [Cli::Codex, Cli::Devin, Cli::Cursor];

/// The parent's environment: platform essentials, every CLI's login variables, and secrets no
/// run may see.
fn parent(path: &str, home: &Path) -> BTreeMap<String, String> {
    [
        ("PATH", path),
        ("HOME", &home.display().to_string()),
        ("TMPDIR", "/tmp/parent-tmp/"),
        ("LANG", "en_US.UTF-8"),
        ("LC_ALL", "en_US.UTF-8"),
        ("LC_CTYPE", "UTF-8"),
        ("TERM", "xterm-256color"),
        ("USER", "someone"),
        ("LOGNAME", "someone"),
        ("SHELL", "/bin/zsh"),
        ("TMP", "/tmp/parent-tmp"),
        ("TEMP", ""),
        ("LC_MESSAGES", "C"),
        ("EDITOR", "vi"),
        ("GH_TOKEN", "gh-secret"),
        ("GITHUB_TOKEN", "github-secret"),
        ("OPENAI_API_KEY", "openai-secret"),
        ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
        ("ANTHROPIC_API_KEY", "anthropic-secret"),
        ("HTTPS_PROXY", "http://proxy.example:8080"),
        ("CODEX_HOME", "/elsewhere/codex"),
        ("CLAUDE_CONFIG_DIR", "/elsewhere/claude"),
        ("CURSOR_API_KEY", "cursor-key"),
        ("CURSOR_AUTH_TOKEN", "cursor-token"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

const SECRETS: [&str; 6] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "OPENAI_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "ANTHROPIC_API_KEY",
    "HTTPS_PROXY",
];

fn additions() -> Additions {
    Additions {
        env: BTreeMap::from([("MY_TOOL_MODE".to_string(), "quiet".to_string())]),
        ..Additions::default()
    }
}

fn keys(env: &BTreeMap<String, String>) -> BTreeSet<&str> {
    env.keys().map(String::as_str).collect()
}

#[test]
fn the_environment_holds_only_the_allowlist_and_additions() {
    let folder = Folder::new("env");
    let real = folder.path().join("real-home");
    let workdir = folder.path().join("work");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();
    let parent_env = parent("/usr/bin:/bin", &real);
    // The platform essentials (an empty `TEMP` isn't passed on), the run's home, and the
    // spec's additions; not `TERM`, `LC_MESSAGES`, or `EDITOR`.
    let essentials = [
        "PATH",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "HOME",
        "MY_TOOL_MODE",
    ];

    for cli in ISOLATED {
        let isolated = RunHome::isolated_from(&parent_env, cli, &workdir).unwrap();
        let env = run_env_from(&isolated, cli, &additions(), &parent_env);
        let mut expected: BTreeSet<&str> = essentials.into();
        match cli {
            Cli::Codex => {
                expected.insert("CODEX_HOME");
            }
            Cli::Cursor => {
                expected.extend(["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]);
            }
            Cli::Claude | Cli::Devin => {}
        }
        assert_eq!(keys(&env), expected, "{cli:?} isolated");
        assert_eq!(env["HOME"], isolated.path().display().to_string());
        assert_eq!(env["PATH"], "/usr/bin:/bin");
        assert_eq!(env["TMPDIR"], "/tmp/parent-tmp/");
        assert_eq!(env["USER"], "someone");
        assert_eq!(env["MY_TOOL_MODE"], "quiet");
        if cli == Cli::Codex {
            let codex_home = isolated.codex_home().unwrap();
            assert_eq!(env["CODEX_HOME"], codex_home.display().to_string());
            // Codex's home, holding its login, is outside the run's.
            assert!(!codex_home.starts_with(isolated.path()));
        }
    }

    for cli in ALL {
        let user = RunHome::user_at(&real);
        let env = run_env_from(&user, cli, &additions(), &parent_env);
        let mut expected: BTreeSet<&str> = essentials.into();
        match cli {
            Cli::Codex => {
                expected.insert("CODEX_HOME");
            }
            Cli::Claude => {
                expected.insert("CLAUDE_CONFIG_DIR");
            }
            Cli::Cursor => {
                expected.extend(["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]);
            }
            Cli::Devin => {}
        }
        assert_eq!(keys(&env), expected, "{cli:?} user");
        assert_eq!(env["HOME"], real.display().to_string());
        if cli == Cli::Codex {
            assert_eq!(env["CODEX_HOME"], "/elsewhere/codex");
        }
        if cli == Cli::Claude {
            assert_eq!(env["CLAUDE_CONFIG_DIR"], "/elsewhere/claude");
        }
    }

    // Claude's config folder passes only when the parent sets it.
    let mut unset = parent_env.clone();
    unset.insert("CLAUDE_CONFIG_DIR".into(), String::new());
    let env = run_env_from(
        &RunHome::user_at(&real),
        Cli::Claude,
        &Additions::default(),
        &unset,
    );
    assert!(!env.contains_key("CLAUDE_CONFIG_DIR"));

    // A parent with no PATH still gives the CLI the system's folders, and empty values aren't
    // passed on.
    let mut bare = parent_env.clone();
    bare.remove("PATH");
    bare.insert("LANG".into(), String::new());
    let env = run_env_from(
        &RunHome::user_at(&real),
        Cli::Devin,
        &Additions::default(),
        &bare,
    );
    assert_eq!(env["PATH"], "/bin:/usr/bin");
    assert!(!env.contains_key("LANG"));

    // What a CLI started with that environment sees: none of the parent's secrets.
    let bin = folder.bin();
    let record = folder.path().join("record");
    recording_stand_in(&bin, "codex", &record, "");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let isolated = RunHome::isolated_from(&parent(&path, &real), Cli::Codex, &workdir).unwrap();
    let env = run_env_from(&isolated, Cli::Codex, &additions(), &parent(&path, &real));
    let status = Command::new(bin.join("codex"))
        .arg("exec")
        .env_clear()
        .envs(&env)
        .current_dir(&workdir)
        .stdin(Stdio::null())
        .status_locked()
        .unwrap();
    assert!(status.success());
    let seen = Recorded::read(&record);
    assert_eq!(seen.argv, ["exec"]);
    for secret in SECRETS {
        assert!(!seen.env.contains_key(secret), "{secret} reached the CLI");
        assert!(
            !seen.env.values().any(|v| v.contains("secret")),
            "a secret value reached the CLI: {:?}",
            seen.env
        );
    }
    assert_eq!(seen.env["MY_TOOL_MODE"], "quiet");
    assert_eq!(seen.env["HOME"], isolated.path().display().to_string());

    // From this process's environment, it still passes only the allowlist.
    let env = run_env_from(&isolated, Cli::Codex, &Additions::default(), &process_env());
    let allowed = |key: &str| {
        [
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
        ]
        .contains(&key)
    };
    assert!(env.keys().all(|k| allowed(k)), "{env:?}");
}

/// Each CLI's stored login under the user's home, and where its isolated home links it: under
/// the folder [`store`] names.
fn logins(cli: Cli) -> &'static [(&'static str, &'static str)] {
    match cli {
        Cli::Claude => &[],
        Cli::Codex => &[(".codex/auth.json", "auth.json")],
        Cli::Devin => &[(
            ".local/share/devin/credentials.toml",
            ".local/share/devin/credentials.toml",
        )],
        Cli::Cursor => &[("Library/Keychains", "Library/Keychains")],
    }
}

/// A parent environment holding only `HOME`, so each CLI's login is under `home`.
fn home_env(home: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([("HOME".to_string(), home.display().to_string())])
}

/// Where an isolated home keeps `cli`'s login: Codex's own home (`CODEX_HOME`), outside the
/// run's home, or the run's home.
fn store(home: &RunHome, cli: Cli) -> PathBuf {
    match cli {
        Cli::Codex => home.codex_home().unwrap().to_path_buf(),
        _ => home.path().to_path_buf(),
    }
}

/// Every file and link under `root`, relative to it; folders only when empty.
fn entries(root: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else {
                found.insert(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    found
}

#[test]
fn an_isolated_home_links_only_the_clis_stored_login() {
    let folder = Folder::new("home");
    let real = folder.path().join("real-home");
    let workdir = folder.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let mut files: Vec<&str> = ISOLATED
        .iter()
        .flat_map(|cli| logins(*cli).iter().map(|(real, _)| *real))
        .collect();
    // Decoys: each CLI's own settings, and the user's other secrets.
    files.extend([
        ".claude.json",
        ".claude/.credentials.json",
        ".claude/settings.json",
        ".claude/CLAUDE.md",
        ".codex/config.toml",
        ".codex/AGENTS.md",
        ".config/devin/config.json",
        ".local/share/devin/sessions.db",
        ".cursor/cli-config.json",
        ".cursor/mcp.json",
        ".gitconfig",
        ".ssh/id_ed25519",
        ".config/gh/hosts.yml",
    ]);
    for file in &files {
        let path = real.join(file);
        if *file == "Library/Keychains" {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("login.keychain-db"), "keychain").unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, *file).unwrap();
        }
    }

    for cli in ISOLATED {
        let home = RunHome::isolated_from(&home_env(&real), cli, &workdir).unwrap();
        let root = home.path().to_path_buf();
        let stored = store(&home, cli);
        for folder in [&root, &stored] {
            assert!(
                !folder.starts_with(&workdir),
                "the home sits outside the workdir"
            );
        }
        let expected: BTreeSet<PathBuf> = logins(cli)
            .iter()
            .map(|(_, linked)| PathBuf::from(linked))
            .collect();
        assert_eq!(entries(&stored), expected, "{cli:?}");
        for (login, linked) in logins(cli) {
            let link = stored.join(linked);
            assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_link(&link).unwrap(), real.join(login));
        }
        if cli == Cli::Codex {
            // The run's home is empty, so reading it can't reach the login.
            assert_eq!(entries(&root), BTreeSet::new());
            assert!(!stored.starts_with(&root));
        }

        // A second run gets a home of its own; dropping a home removes it and leaves the
        // user's login in place.
        let other = RunHome::isolated_from(&home_env(&real), cli, &workdir).unwrap();
        assert_ne!(other.path(), root);
        drop(home);
        assert!(!root.exists());
        assert!(!stored.exists());
        for (login, _) in logins(cli) {
            assert!(real.join(login).exists());
        }
    }

    // A login the user doesn't have is skipped: the CLI reports it.
    let empty = folder.path().join("empty-home");
    std::fs::create_dir_all(&empty).unwrap();
    for cli in ISOLATED {
        let home = RunHome::isolated_from(&home_env(&empty), cli, &workdir).unwrap();
        assert_eq!(entries(&store(&home, cli)), BTreeSet::new(), "{cli:?}");
    }

    // A home inside the workdir would let the run read its login as workspace: refused.
    let inside = RunHome::isolated_from(&home_env(&real), Cli::Codex, Path::new("/")).unwrap_err();
    assert_eq!(inside.kind, Kind::Refused);
}

#[test]
fn claudes_isolated_home_is_refused() {
    let folder = Folder::new("claude-home");
    let real = folder.path().join("real-home");
    let workdir = folder.path().join("work");
    std::fs::create_dir_all(real.join(".claude")).unwrap();
    std::fs::write(real.join(".claude/.credentials.json"), "login").unwrap();
    std::fs::create_dir_all(&workdir).unwrap();
    let error = RunHome::isolated_from(&home_env(&real), Cli::Claude, &workdir).unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert_eq!(
        error.message,
        "Claude runs in the user's home; its tools are turned off by its command line"
    );
}

#[test]
fn a_missing_cli_is_cli_missing_naming_it() {
    let folder = Folder::new("registry");
    let bin = folder.bin();
    let empty = folder.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    // Not executable, so not a CLI.
    std::fs::write(bin.join("devin"), "#!/bin/sh\n").unwrap();
    support::stand_in(&bin, "agent", "exit 0");
    let path = std::env::join_paths([empty.as_path(), bin.as_path()]).unwrap();

    for cli in [Cli::Claude, Cli::Codex, Cli::Devin] {
        let error = cli.check(&path).unwrap_err();
        assert_eq!(error.kind, Kind::CliMissing, "{cli:?}");
        assert!(
            error.message.contains(&format!("`{}`", cli.binary())),
            "{}",
            error.message
        );
    }
    assert_eq!(Cli::Cursor.check(&path).unwrap(), bin.join("agent"));
    assert!(Cli::Cursor.check(OsStr::new("")).is_err());

    let binaries: Vec<&str> = ALL.iter().map(|cli| cli.binary()).collect();
    assert_eq!(binaries, ["claude", "codex", "devin", "agent"]);
}

fn spec(level: Level) -> RunSpec {
    RunSpec {
        agent: Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        },
        profile: Profile {
            level,
            // Claude keeps settings off only at the levels without auto mode.
            settings: match level {
                Level::Ask | Level::Auto => Settings::User,
                _ => Settings::None,
            },
            folders: Vec::new(),
            network: true,
            web: false,
            effort: None,
            keep_session: false,
        },
        workdir: PathBuf::from("/work"),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(60),
        transcript_dir: PathBuf::from("/transcripts"),
        allow_full_locally: false,
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    }
}

#[test]
fn full_locally_is_refused() {
    let error = spec(Level::Full).check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(
        error.message.starts_with("full needs a provider placement"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("allow_full_locally"),
        "{}",
        error.message
    );
    for level in [Level::None, Level::ReadOnly, Level::Ask, Level::Auto] {
        assert_eq!(spec(level).check(), Ok(()), "{level:?}");
    }
    // Only by the user's own choice, which the product passes on.
    let mut chosen = spec(Level::Full);
    chosen.allow_full_locally = true;
    assert_eq!(chosen.check(), Ok(()));
}

#[test]
fn additions_cant_replace_an_isolated_homes_locations() {
    let folder = Folder::new("isolated-additions");
    let workdir = folder.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let agents = [
        Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        },
        Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        },
        Agent::Cursor {
            model: None,
            options: CursorOptions::default(),
        },
    ];
    for agent in agents {
        let mut base = spec(Level::None);
        base.agent = agent;
        base.workdir = workdir.clone();
        base.profile.network = false;
        base.transcript_dir = folder.path().join("transcripts");
        assert_eq!(base.check(), Ok(()), "{:?}", base.agent);
        for key in [
            "HOME",
            "CODEX_HOME",
            "DEVIN_SESSIONS_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            let mut moved = base.clone();
            moved.additions.env.insert(key.into(), "/home/user".into());
            let error = moved.check().unwrap_err();
            assert_eq!(error.kind, Kind::Refused, "{key} on {:?}", moved.agent);
            assert!(
                error.message.contains(&format!("additions.env sets {key}")),
                "{}",
                error.message
            );
        }
        // Other variables still go through.
        let mut other = base.clone();
        other
            .additions
            .env
            .insert("MY_TOOL_MODE".into(), "quiet".into());
        assert_eq!(other.check(), Ok(()));
    }

    // With the user's settings the run is in the user's home, which a product may name.
    let mut user = spec(Level::Auto);
    user.additions
        .env
        .insert("HOME".into(), "/home/user".into());
    assert_eq!(user.check(), Ok(()));
}

/// The variable naming the test a child test process runs.
const CHILD_VAR: &str = "EEVEE_ENV_TEST";

#[test]
fn a_parent_variable_that_isnt_utf8_is_skipped() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let name = "a_parent_variable_that_isnt_utf8_is_skipped";
    let folder = Folder::new("env-not-utf8");
    let real = folder.path().join("real-home");
    std::fs::create_dir_all(&real).unwrap();
    if std::env::var(CHILD_VAR).as_deref() != Ok(name) {
        // This test again, in a child whose environment holds a value and a name that aren't
        // UTF-8, which `std::env::vars` would crash on.
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads", "1"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", std::env::temp_dir())
            .env("USER", "someone")
            .env("LC_ALL", OsString::from_vec(b"en_US.\xff".to_vec()))
            .env(OsString::from_vec(b"NOT_\xffUTF8".to_vec()), "1")
            .env(CHILD_VAR, name)
            .output_locked()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let home = RunHome::user_at(&real);
    // `process_env` drops this process's variables whose name or value isn't UTF-8.
    let parent = process_env();
    for env in [
        run_env_from(&home, Cli::Codex, &Additions::default(), &parent),
        acp_env_from(&home, &BTreeMap::new(), &Additions::default(), &parent),
    ] {
        assert_eq!(
            keys(&env),
            BTreeSet::from(["HOME", "PATH", "TMPDIR", "USER"])
        );
        assert_eq!(env["PATH"], "/usr/bin:/bin");
    }
}
