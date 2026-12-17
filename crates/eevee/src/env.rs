//! A run's environment: only platform essentials, the run's home, the login's location
//! variables, and what the spec adds. Nothing else of the parent's, such as a GitHub token or a
//! proxy, reaches a CLI.

use std::collections::BTreeMap;

use crate::home::RunHome;
use crate::registry::Cli;
use crate::spec::Additions;

/// The parent's variables a run keeps: the CLI is found on `PATH`, and `TMPDIR`, `LANG`, and
/// `LC_*` are the platform's. eevee doesn't give a CLI a terminal, so `TERM` isn't kept.
const ESSENTIALS: [&str; 3] = ["PATH", "TMPDIR", "LANG"];

/// `PATH` when the parent has none.
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The variables that carry a Cursor login, passed on only to Cursor.
const CURSOR_LOGIN_ENV: [&str; 2] = ["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"];

/// The environment `cli` runs with in `home`, from this process's environment.
pub fn run_env(home: &RunHome, cli: Cli, additions: &Additions) -> BTreeMap<String, String> {
    run_env_from(home, cli, additions, &std::env::vars().collect())
}

/// [`run_env`] with the parent's environment `parent`.
pub fn run_env_from(
    home: &RunHome,
    cli: Cli,
    additions: &Additions,
    parent: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let passed = |key: &str| parent.get(key).filter(|value| !value.is_empty());
    let mut env: BTreeMap<String, String> = parent
        .iter()
        .filter(|(key, value)| {
            !value.is_empty() && (ESSENTIALS.contains(&key.as_str()) || key.starts_with("LC_"))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    env.entry("PATH".into())
        .or_insert_with(|| DEFAULT_PATH.into());
    env.insert("HOME".into(), home.path().display().to_string());
    match cli {
        // An isolated home holds Codex's login in its own `.codex`; the user's home keeps the
        // user's `CODEX_HOME`, if any.
        Cli::Codex if home.is_isolated() => {
            env.insert(
                "CODEX_HOME".into(),
                home.path().join(".codex").display().to_string(),
            );
        }
        Cli::Codex => {
            if let Some(dir) = passed("CODEX_HOME") {
                env.insert("CODEX_HOME".into(), dir.clone());
            }
        }
        // An isolated home holds Claude Code's login where it looks without the variable.
        Cli::Claude if home.is_isolated() => {}
        Cli::Claude => {
            if let Some(dir) = passed("CLAUDE_CONFIG_DIR") {
                env.insert("CLAUDE_CONFIG_DIR".into(), dir.clone());
            }
        }
        Cli::Cursor => {
            for key in CURSOR_LOGIN_ENV {
                if let Some(value) = passed(key) {
                    env.insert(key.into(), value.clone());
                }
            }
        }
        Cli::Devin => {}
    }
    env.extend(additions.env.clone());
    env
}
