//! A run's environment: only platform essentials, the run's home, the login's variables, and
//! what the spec adds. Nothing else of the parent's, such as a GitHub token or a
//! proxy, reaches a CLI. The parent is the spec's [`crate::spec::RunSpec::parent_env`] when it
//! gives one, else this process's environment ([`process_env`]).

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

/// The environment `cli` runs with in `home`, filtered from the parent's environment `parent`
/// (such as [`process_env`]): the platform essentials, `HOME` the run's home, the CLI's login
/// variables, and the spec's additions, last.
pub(crate) fn run_env_from(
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

/// The environment a custom ACP agent runs with in `home`, filtered from the parent's environment
/// `parent` (such as [`process_env`]): the platform essentials, its home, the variables its
/// command names (`agent_env`), and the spec's additions, last.
pub(crate) fn acp_env_from(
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
    spec.parent_env.clone().unwrap_or_else(process_env)
}

/// This process's environment, without the variables whose name or value isn't UTF-8, which no
/// run is given: the parent environment a run uses when its spec gives none.
pub fn process_env() -> BTreeMap<String, String> {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;
    use crate::home::TempFolder;

    const ALL: [Cli; 4] = [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor];
    /// The CLIs that get an isolated home; Claude runs in the user's.
    const ISOLATED: [Cli; 3] = [Cli::Codex, Cli::Devin, Cli::Cursor];

    /// The parent's environment: platform essentials, every CLI's login variables, and secrets
    /// no run may see.
    fn parent(home: &Path) -> BTreeMap<String, String> {
        [
            ("PATH", "/usr/bin:/bin"),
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
        let folder = TempFolder::new("eevee-env-test").unwrap();
        let real = folder.path().join("real-home");
        let workdir = folder.path().join("work");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&workdir).unwrap();
        let parent_env = parent(&real);
        // The platform essentials (an empty `TEMP` isn't passed on), the run's home, and the
        // spec's additions; not `TERM`, `LC_MESSAGES`, or `EDITOR`, nor any secret.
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
            let isolated = RunHome::isolated(&parent_env, cli, Some(&workdir)).unwrap();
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

        // A parent with no PATH still gives the CLI the system's folders, and empty values
        // aren't passed on.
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

        // A custom ACP agent gets the essentials, its command's variables, and the additions.
        let env = acp_env_from(
            &RunHome::user_at(&real),
            &BTreeMap::from([("AGENT_MODE".to_string(), "on".to_string())]),
            &additions(),
            &parent_env,
        );
        let mut expected: BTreeSet<&str> = essentials.into();
        expected.insert("AGENT_MODE");
        assert_eq!(keys(&env), expected);
    }

    /// The variable naming the test a child test process runs.
    const CHILD_VAR: &str = "EEVEE_ENV_TEST";

    #[test]
    fn a_parent_variable_that_isnt_utf8_is_skipped() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::process::Command;

        use eevee_os::spawn::Spawn;

        let name = "env::tests::a_parent_variable_that_isnt_utf8_is_skipped";
        if std::env::var(CHILD_VAR).as_deref() != Ok(name) {
            // This test again, in a child whose environment holds a value and a name that
            // aren't UTF-8, which `std::env::vars` would crash on.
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
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success(),
                "{stdout}{}",
                String::from_utf8_lossy(&child.stderr)
            );
            assert!(stdout.contains("1 passed"), "{name} didn't run: {stdout}");
            return;
        }
        let folder = TempFolder::new("eevee-env-test").unwrap();
        let home = RunHome::user_at(folder.path());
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
}
