//! A run's environment: only platform essentials, the run's home, the login's variables, and
//! what the spec adds. Nothing else of the parent's, such as a GitHub token or a
//! proxy, reaches a CLI. The parent is the spec's [`crate::spec::RunSpec::parent_env`] when it
//! gives one, else this process's environment.

use std::collections::BTreeMap;

use crate::home::RunHome;
use crate::registry::Cli;
use crate::spec::{Additions, RunSpec};

/// The platform essentials a run keeps from its parent, when set and not empty. eevee doesn't
/// give a CLI a terminal, so `TERM` isn't kept.
const ESSENTIALS: [&str; 10] = [
    "PATH", "USER", "LOGNAME", "SHELL", "TMPDIR", "TMP", "TEMP", "LANG", "LC_ALL", "LC_CTYPE",
];

/// `PATH` when the parent has none.
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The variables that carry a Cursor login, passed on only to Cursor.
const CURSOR_LOGIN_ENV: [&str; 2] = ["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"];

/// The environment `cli` runs with in `home`, from this process's environment.
pub fn run_env(home: &RunHome, cli: Cli, additions: &Additions) -> BTreeMap<String, String> {
    run_env_from(home, cli, additions, &parent_env())
}

/// [`run_env`] with the parent's environment `parent`.
pub fn run_env_from(
    home: &RunHome,
    cli: Cli,
    additions: &Additions,
    parent: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let passed = |key: &str| parent.get(key).filter(|value| !value.is_empty());
    let mut env = essentials(home, parent);
    match cli {
        // An isolated home holds Codex's login in Codex's own home, outside the run's; the
        // user's home keeps the user's `CODEX_HOME`, if any.
        Cli::Codex if home.is_isolated() => {
            if let Some(codex_home) = home.codex_home() {
                env.insert("CODEX_HOME".into(), codex_home.display().to_string());
            }
        }
        Cli::Codex => {
            if let Some(dir) = passed("CODEX_HOME") {
                env.insert("CODEX_HOME".into(), dir.clone());
            }
        }
        // Claude always runs in the user's home.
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

/// The environment a custom ACP agent runs with in `home`, from this process's environment: the
/// platform essentials, its home, the variables its command names (`agent_env`), and the spec's
/// additions, last.
pub fn acp_env(
    home: &RunHome,
    agent_env: &BTreeMap<String, String>,
    additions: &Additions,
) -> BTreeMap<String, String> {
    acp_env_from(home, agent_env, additions, &parent_env())
}

/// [`acp_env`] with the parent's environment `parent`.
pub fn acp_env_from(
    home: &RunHome,
    agent_env: &BTreeMap<String, String>,
    additions: &Additions,
    parent: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = essentials(home, parent);
    env.extend(agent_env.clone());
    env.extend(additions.env.clone());
    env
}

/// The environment `spec`'s run is filtered from: its [`RunSpec::parent_env`], else this
/// process's.
pub(crate) fn parent_of(spec: &RunSpec) -> BTreeMap<String, String> {
    spec.parent_env.clone().unwrap_or_else(parent_env)
}

/// This process's environment, without the variables whose name or value isn't UTF-8, which no
/// run is given.
fn parent_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// The platform essentials `parent` sets, `PATH` defaulted, and `HOME` the run's home.
fn essentials(home: &RunHome, parent: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = parent
        .iter()
        .filter(|(key, value)| !value.is_empty() && ESSENTIALS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    env.entry("PATH".into())
        .or_insert_with(|| DEFAULT_PATH.into());
    env.insert("HOME".into(), home.path().display().to_string());
    env
}
