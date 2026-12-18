//! `once::write_none_home`: the files a level `none` run puts in its isolated home, written into
//! a home for a product's sign-in check. Each must be byte for byte what `run_once` gave the CLI,
//! since both come from the same code. `once::status_env` builds that home and the environment
//! the check runs with.

mod support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use eevee::error::Kind;
use eevee::home::RunHome;
use eevee::once::{run_once, status_env, write_none_home};
use eevee::registry::Cli;
use eevee::spec::{
    Additions, Agent, CursorOptions, DevinOptions, Level, Login, Placement, Profile, RunSpec,
    Settings,
};
use support::{Folder, stand_in};

/// The user's own Cursor settings, with a sign-in detail a check needs.
const CURSOR_USER: &str = r#"{"version": 1, "authInfo": {"email": "user@example.com"}, "permissions": {"allow": ["Shell(*)"], "deny": []}}"#;

/// A user's home holding Devin's and Cursor's stored logins and Cursor's own settings, and
/// stand-ins on `bin` that copy the settings file they were given into `record`.
fn setup(folder: &Folder) -> (std::path::PathBuf, BTreeMap<String, String>) {
    let home = folder.path().join("home");
    let record = folder.path().join("record");
    std::fs::create_dir_all(home.join(".local/share/devin")).unwrap();
    std::fs::write(
        home.join(".local/share/devin/credentials.toml"),
        "token = 'x'\n",
    )
    .unwrap();
    std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    std::fs::write(home.join(".cursor/cli-config.json"), CURSOR_USER).unwrap();
    std::fs::create_dir_all(&record).unwrap();
    let bin = folder.bin();
    let r = record.display();
    stand_in(
        &bin,
        "devin",
        &format!(
            "prev=\"\"\nfor arg in \"$@\"; do [ \"$prev\" = --config ] && /bin/cp \"$arg\" '{r}/devin'; \
             prev=\"$arg\"; done\n/bin/cat >/dev/null\necho '{{\"score\": 1}}'"
        ),
    );
    stand_in(
        &bin,
        "agent",
        &format!(
            "/bin/cp \"$HOME/.cursor/cli-config.json\" '{r}/agent'\n/bin/cat >/dev/null\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}}'"
        ),
    );
    let parent = BTreeMap::from([
        (
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", bin.display()),
        ),
        ("HOME".to_string(), home.display().to_string()),
    ]);
    (home, parent)
}

/// What `cli`'s level `none` run gave it as its settings file, as its stand-in copied it.
fn run_none(folder: &Folder, cli: Cli, parent: &BTreeMap<String, String>) -> Vec<u8> {
    let workdir = folder.path().join(format!("work-{}", cli.binary()));
    std::fs::create_dir_all(&workdir).unwrap();
    let agent = match cli {
        Cli::Devin => Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        },
        Cli::Cursor => Agent::Cursor {
            model: None,
            options: CursorOptions::default(),
        },
        _ => unreachable!(),
    };
    let spec = RunSpec {
        agent,
        profile: Profile {
            level: Level::None,
            settings: Settings::None,
            folders: Vec::new(),
            network: false,
            web: false,
            effort: None,
            keep_session: false,
        },
        workdir,
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(30),
        transcript_dir: folder.path().join("transcripts"),
        allow_full_locally: false,
        parent_env: Some(parent.clone()),
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    };
    run_once(&spec, "hi", &AtomicBool::new(false), None).unwrap();
    std::fs::read(folder.path().join("record").join(cli.binary())).unwrap()
}

/// Every file under `root`, relative to it, links included.
fn tree(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            found.push(path.strip_prefix(root).unwrap().display().to_string());
            if path.is_dir() && !path.is_symlink() {
                stack.push(path);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_check_home_holds_the_files_a_none_run_gets() {
    let folder = Folder::new("none-home");
    let (home, parent) = setup(&folder);
    let check = folder.path().join("check");
    std::fs::create_dir_all(&check).unwrap();

    for (cli, file) in [
        (Cli::Devin, ".config/devin/config.json"),
        (Cli::Cursor, ".cursor/cli-config.json"),
    ] {
        let ran = run_none(&folder, cli, &parent);
        let isolated = RunHome::isolated_from(&parent, cli, &check).unwrap();
        write_none_home(cli, &isolated, &home).unwrap();
        let written = std::fs::read(isolated.path().join(file)).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&written),
            String::from_utf8_lossy(&ran),
            "{}",
            cli.binary()
        );
    }
    // Devin's keeps its first-run banner off stdout; Cursor's keeps the user's sign-in details.
    let devin = RunHome::isolated_from(&parent, Cli::Devin, &check).unwrap();
    write_none_home(Cli::Devin, &devin, &home).unwrap();
    let config: serde_json::Value = serde_json::from_slice(
        &std::fs::read(devin.path().join(".config/devin/config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["shell"]["setup_complete"], true);
    let cursor = RunHome::isolated_from(&parent, Cli::Cursor, &check).unwrap();
    write_none_home(Cli::Cursor, &cursor, &home).unwrap();
    let config: serde_json::Value = serde_json::from_slice(
        &std::fs::read(cursor.path().join(".cursor/cli-config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["authInfo"]["email"], "user@example.com");
    assert_eq!(
        config["permissions"]["deny"],
        serde_json::json!(["Shell(*)", "Read(**)", "Write(**)"])
    );
}

#[test]
fn codex_gets_no_files_and_the_users_home_is_refused() {
    let folder = Folder::new("none-home-other");
    let (home, parent) = setup(&folder);
    let check = folder.path().join("check");
    std::fs::create_dir_all(&check).unwrap();
    let codex = RunHome::isolated_from(&parent, Cli::Codex, &check).unwrap();
    let before = tree(codex.path());
    write_none_home(Cli::Codex, &codex, &home).unwrap();
    assert_eq!(tree(codex.path()), before);

    let before = tree(&home);
    let refused = write_none_home(Cli::Cursor, &RunHome::user_at(&home), &home).unwrap_err();
    assert_eq!(refused.kind, Kind::Refused, "{refused}");
    assert_eq!(tree(&home), before, "the user's home is untouched");
}

#[test]
fn status_env_is_the_home_and_environment_a_none_run_gets() {
    let folder = Folder::new("status-env");
    let (home, mut parent) = setup(&folder);
    parent.insert("GH_TOKEN".into(), "a-secret-no-check-sees".into());
    parent.insert("CURSOR_API_KEY".into(), "cursor-key".into());
    parent.insert("CLAUDE_CONFIG_DIR".into(), "/home/user/.claude-alt".into());
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::write(home.join(".codex/auth.json"), "{}").unwrap();

    for (cli, file) in [
        (Cli::Devin, ".config/devin/config.json"),
        (Cli::Cursor, ".cursor/cli-config.json"),
    ] {
        let ran = run_none(&folder, cli, &parent);
        let (isolated, env) = status_env(cli, &parent).unwrap();
        assert!(isolated.is_isolated());
        let written = std::fs::read(isolated.path().join(file)).unwrap();
        assert_eq!(written, ran, "{}", cli.binary());
        assert_eq!(env["HOME"], isolated.path().display().to_string());
        assert_eq!(env["PATH"], parent["PATH"]);
        assert!(!env.contains_key("GH_TOKEN"), "{env:?}");
        assert_eq!(
            env.get("CURSOR_API_KEY").map(String::as_str),
            (cli == Cli::Cursor).then_some("cursor-key"),
            "{}",
            cli.binary()
        );
    }

    // Codex's login is in a home of its own, which its CODEX_HOME names.
    let (codex, env) = status_env(Cli::Codex, &parent).unwrap();
    let codex_home = codex.codex_home().unwrap();
    assert!(codex_home.join("auth.json").is_symlink());
    assert_eq!(env["CODEX_HOME"], codex_home.display().to_string());
    assert_eq!(env["HOME"], codex.path().display().to_string());

    // Claude always runs in the user's home, with its CLAUDE_CONFIG_DIR.
    let (claude, env) = status_env(Cli::Claude, &parent).unwrap();
    assert!(!claude.is_isolated());
    assert_eq!(claude.path(), home);
    assert_eq!(env["HOME"], home.display().to_string());
    assert_eq!(env["CLAUDE_CONFIG_DIR"], "/home/user/.claude-alt");

    // The isolated homes go when dropped.
    let (devin, _) = status_env(Cli::Devin, &parent).unwrap();
    let path = devin.path().to_path_buf();
    drop(devin);
    assert!(!path.exists());
}

#[test]
fn codexs_isolated_home_links_the_login_in_the_users_codex_home() {
    // A user who keeps Codex under `CODEX_HOME` has its login there, not in `~/.codex`.
    let folder = Folder::new("status-env-codex-home");
    let codex_home = folder.path().join("elsewhere/codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::write(codex_home.join("auth.json"), "{}").unwrap();
    let parent = BTreeMap::from([
        ("HOME".to_string(), String::new()),
        ("CODEX_HOME".to_string(), codex_home.display().to_string()),
    ]);

    let (codex, env) = status_env(Cli::Codex, &parent).unwrap();
    let linked = codex.codex_home().unwrap().join("auth.json");
    assert_eq!(
        std::fs::read_link(&linked).unwrap(),
        codex_home.join("auth.json")
    );
    // The run's CODEX_HOME is still its own home, never the user's.
    assert_eq!(
        env["CODEX_HOME"],
        codex.codex_home().unwrap().display().to_string()
    );
}
