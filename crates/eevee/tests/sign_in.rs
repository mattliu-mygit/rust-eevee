//! A product's sign-in check: `once::status_env`, the home and environment it runs with, which
//! hold the files a level `none` run puts in its isolated home, byte for byte what `run_once`
//! gave the CLI; and `once::signed_in`, which runs each CLI's own status command there. The CLIs
//! are stand-ins on a temporary `PATH`.

mod support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use eevee::error::Kind;
use eevee::once::{SignedIn, run_once, signed_in, status_env};
use eevee::registry::Cli;
use eevee::spec::{Agent, CursorOptions, DevinOptions};
use support::{Folder, Recorded, bare_stand_in, recording_stand_in, stand_in};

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
    let mut spec = support::spec(agent, folder.path());
    spec.workdir = workdir;
    spec.parent_env = Some(parent.clone());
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
        // Devin's keeps its first-run banner off stdout; Cursor's keeps the user's sign-in
        // details, with every tool denied.
        let config: serde_json::Value = serde_json::from_slice(&written).unwrap();
        match cli {
            Cli::Devin => assert_eq!(config["shell"]["setup_complete"], true),
            _ => {
                assert_eq!(config["authInfo"]["email"], "user@example.com");
                assert_eq!(
                    config["permissions"]["deny"],
                    serde_json::json!(["Shell(*)", "Read(**)", "Write(**)"])
                );
            }
        }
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

    // Codex's login is in a home of its own, which its CODEX_HOME names, and it gets no files.
    let (codex, env) = status_env(Cli::Codex, &parent).unwrap();
    let codex_home = codex.codex_home().unwrap();
    assert!(codex_home.join("auth.json").is_symlink());
    assert_eq!(tree(codex_home), ["auth.json", "home"]);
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

/// A parent environment whose `PATH` is `folder`'s `bin/` and the system's, and whose `HOME` is an
/// empty folder, so no stand-in reaches a real login.
fn check_parent(folder: &Folder) -> BTreeMap<String, String> {
    let home = folder.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    BTreeMap::from([
        (
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", folder.bin().display()),
        ),
        ("HOME".to_string(), home.display().to_string()),
    ])
}

/// `cli`'s sign-in check with its status command a stand-in running `body`.
fn check(folder: &Folder, cli: Cli, body: &str) -> Result<SignedIn, eevee::error::Error> {
    stand_in(&folder.bin(), cli.binary(), body);
    let (_home, env) = status_env(cli, &check_parent(folder)).unwrap();
    signed_in(cli, &env)
}

fn no(why: &str) -> SignedIn {
    SignedIn::No { why: why.into() }
}

#[test]
fn each_cli_runs_its_own_status_command_in_an_empty_folder() {
    let folder = Folder::new("signed-in-commands");
    for (cli, argv) in [
        (Cli::Claude, &["auth", "status", "--json"][..]),
        (Cli::Codex, &["login", "status"]),
        (Cli::Devin, &["models"]),
        (Cli::Cursor, &["status"]),
    ] {
        let record = folder.path().join(format!("record-{}", cli.binary()));
        let reply = match cli {
            Cli::Claude => "echo '{\"loggedIn\": true}'",
            _ => "echo signed in",
        };
        recording_stand_in(&folder.bin(), cli.binary(), &record, reply);
        let mut parent = check_parent(&folder);
        parent.insert("GH_TOKEN".into(), "a-secret-no-check-sees".into());
        let (home, mut env) = status_env(cli, &parent).unwrap();
        env.insert("PRODUCT_ADDS".into(), "1".into());
        assert_eq!(signed_in(cli, &env), Ok(SignedIn::Yes), "{cli:?}");
        let seen = Recorded::read(&record);
        assert_eq!(seen.argv, argv, "{cli:?}");
        // The check's own environment, nothing else of the parent's, and no stdin.
        assert_eq!(seen.env["HOME"], home.path().display().to_string());
        assert_eq!(seen.env["PRODUCT_ADDS"], "1");
        assert!(!seen.env.contains_key("GH_TOKEN"), "{cli:?}");
        assert_eq!(seen.stdin, "");
        // An empty folder of its own, removed once the check ends.
        let name = seen.cwd.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("eevee-check-"), "{}", seen.cwd.display());
        assert!(!seen.cwd.exists(), "{}", seen.cwd.display());
    }
}

#[test]
fn claudes_logged_in_decides_whatever_its_exit() {
    let folder = Folder::new("signed-in-claude");
    let claude = |body: &str| check(&folder, Cli::Claude, body).unwrap();
    // One report has it exit non-zero while signed in.
    assert_eq!(claude("echo '{\"loggedIn\": true}'; exit 1"), SignedIn::Yes);
    assert_eq!(
        claude("echo '{\"loggedIn\": false, \"authMethod\": \"none\"}'; exit 1"),
        no("Not logged in. Run claude auth login to authenticate.")
    );
    // Output that doesn't say isn't a login either way.
    for body in [
        "echo 'Logged in'",
        "echo '{\"loggedIn\": \"yes\"}'",
        "exit 0",
    ] {
        assert_eq!(
            claude(body),
            SignedIn::Unknown {
                why: "`claude auth status --json` printed no loggedIn".into()
            },
            "{body}"
        );
    }
}

#[test]
fn the_others_exit_code_decides_with_their_own_words() {
    let folder = Folder::new("signed-in-exit");
    assert_eq!(
        check(&folder, Cli::Codex, "echo 'Logged in using ChatGPT'").unwrap(),
        SignedIn::Yes
    );
    // The first line it printed, stderr first.
    assert_eq!(
        check(
            &folder,
            Cli::Codex,
            "echo 'see the docs'; printf '\\n  Not logged in  \\nmore\\n' >&2; exit 1"
        )
        .unwrap(),
        no("Not logged in")
    );
    assert_eq!(
        check(&folder, Cli::Devin, "exit 1").unwrap(),
        no("`devin models` reports no login")
    );
    assert_eq!(
        check(
            &folder,
            Cli::Devin,
            "echo 'Unauthorized: run devin auth login'; exit 2"
        )
        .unwrap(),
        no("Unauthorized: run devin auth login")
    );
    // Cursor's may exit 0 while it says it is signed out.
    assert_eq!(
        check(&folder, Cli::Cursor, "echo 'Logged in as user@example.com'").unwrap(),
        SignedIn::Yes
    );
    assert_eq!(
        check(&folder, Cli::Cursor, "echo 'Not logged in'").unwrap(),
        no("Not logged in")
    );
}

#[test]
fn a_check_that_doesnt_say_is_unknown() {
    let folder = Folder::new("signed-in-unknown");
    // More than 16 KiB on either stream.
    let big = "head -c 16385 /dev/zero | tr '\\0' x";
    for body in [big.to_string(), format!("{big} >&2")] {
        assert_eq!(
            check(&folder, Cli::Codex, &body).unwrap(),
            SignedIn::Unknown {
                why: "`codex login status` printed more than 16 KiB".into()
            },
            "{body}"
        );
    }
    // Exactly 16 KiB is read.
    assert_eq!(
        check(&folder, Cli::Codex, "head -c 16384 /dev/zero | tr '\\0' x").unwrap(),
        SignedIn::Yes
    );
    // Devin's `devin models` is its model list, which runs past 16 KiB (about 94 KB for
    // Devin 3000.11's 30 families): up to 1 MiB is read, and more is unknown.
    assert_eq!(
        check(&folder, Cli::Devin, "head -c 96000 /dev/zero | tr '\\0' x").unwrap(),
        SignedIn::Yes
    );
    assert_eq!(
        check(
            &folder,
            Cli::Devin,
            "head -c 1048576 /dev/zero | tr '\\0' x"
        )
        .unwrap(),
        SignedIn::Yes
    );
    let big = "head -c 1048577 /dev/zero | tr '\\0' x";
    for body in [big.to_string(), format!("{big} >&2")] {
        assert_eq!(
            check(&folder, Cli::Devin, &body).unwrap(),
            SignedIn::Unknown {
                why: "`devin models` printed more than 1 MiB".into()
            },
            "{body}"
        );
    }
    // Ended by a signal.
    let SignedIn::Unknown { why } = check(&folder, Cli::Devin, "kill -9 $$").unwrap() else {
        panic!("a killed check said something")
    };
    assert!(why.starts_with("`devin models` ended"), "{why}");
}

#[test]
fn a_check_that_doesnt_answer_in_time_is_unknown_and_stopped() {
    let name = "a_check_that_doesnt_answer_in_time_is_unknown_and_stopped";
    let mut timing = support::test_timing();
    timing.login_check = std::time::Duration::from_secs(1);
    if !support::with_timing(name, timing) {
        return;
    }
    let folder = Folder::new("signed-in-slow");
    let pid_file = folder.path().join("pid");
    let started = std::time::Instant::now();
    let answer = check(
        &folder,
        Cli::Claude,
        &format!("echo $$ >'{}'; exec sleep 30", pid_file.display()),
    )
    .unwrap();
    assert_eq!(
        answer,
        SignedIn::Unknown {
            why: "`claude auth status --json` didn't answer in 1 s".into()
        }
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    support::kill::assert_gone_soon(support::kill::sleeper_pid(&pid_file), "the status command");
}

#[test]
fn a_cli_no_run_would_start_is_an_error() {
    let folder = Folder::new("signed-in-errors");
    let parent = check_parent(&folder);
    let (_home, env) = status_env(Cli::Devin, &parent).unwrap();
    let error = signed_in(Cli::Devin, &env).unwrap_err();
    assert_eq!(error.kind, Kind::CliMissing, "{error}");
    // One older than eevee runs.
    bare_stand_in(
        &folder.bin(),
        "devin",
        "[ \"$1\" = --version ] && { echo 'devin 1.0.0 (0123456789ab)'; exit 0; }\nexit 0",
    );
    let error = signed_in(Cli::Devin, &env).unwrap_err();
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
}
