//! The CLI registry and the environment rules a spec is checked against: a missing CLI is
//! `cli_missing`, level `full` is refused on this machine, and additions can't move an isolated
//! home's locations. What a run's environment and isolated home hold is tested in `src/env.rs`
//! and `src/home.rs`.

mod support;

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use eevee::error::Kind;
use eevee::registry::Cli;
use eevee::spec::{
    Agent, ClaudeOptions, CodexOptions, CursorOptions, DevinOptions, Level, RunSpec, Settings,
};
use support::Folder;

const ALL: [Cli; 4] = [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor];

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
    let mut spec = support::spec(
        Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        },
        Path::new("/"),
    );
    spec.profile.level = level;
    // Claude keeps settings off only at the levels without auto mode.
    spec.profile.settings = match level {
        Level::Ask | Level::Auto => Settings::User,
        _ => Settings::None,
    };
    spec.profile.network = true;
    spec.timeout = Duration::from_secs(60);
    spec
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
