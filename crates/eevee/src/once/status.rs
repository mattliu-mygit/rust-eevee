//! A product's check of a CLI on this machine before it offers it: [`status_env`], the home and
//! environment the check runs with, and [`signed_in`], which asks the CLI's own status command
//! whether it is signed in, without a model call.
//!
//! Each CLI says it its own way, ported from a product's provider check:
//!
//! - Claude: `claude auth status --json`, whose `loggedIn` decides, whatever its exit code (one
//!   report has it exit non-zero while signed in). Output with no `loggedIn` is [`SignedIn::Unknown`].
//! - Codex: `codex login status`, signed in when it exits 0. It only reads Codex's saved file, so
//!   an expired login still reads as signed in.
//! - Devin: `devin models`, which asks Devin's servers, signed in when it exits 0. (`devin auth
//!   status` only looks for the credentials file, and exits 0 either way.)
//! - Cursor: `agent status`, signed in when it exits 0 and says none of "not logged in", "not
//!   authenticated", "unauthenticated", or "logged out", since it may exit 0 while signed out.
//!   Whether it asks Cursor's servers isn't known.
//!
//! The command runs with the check's environment, from an empty folder of its own, with no stdin,
//! in a process group of its own, for at most 15 s (`crate::timing`'s `login_check`; Claude, a
//! Node program, can take over 5 s to start on a loaded machine), and stopped with everything it
//! started when it ends. It may print at most [`output_limit`] on each of stdout and stderr; more
//! is [`SignedIn::Unknown`], as is a command that doesn't answer in time, can't start, or is ended
//! by a signal. The cap, 16 KiB, comes from a desktop chat app's output cap for these commands.
//! Devin's is 1 MiB: its status command is `devin models`, the whole model list, which ran past
//! 16 KiB as Devin's families grew (about 94 KB for Devin 3000.11's 30), so a signed-in Devin
//! read as unknown. 1 MiB is ten times that, and still bounded.

use std::collections::BTreeMap;
use std::process::Command;

use crate::env::run_env_from;
use crate::error::Error;
use crate::home::{RunHome, TempFolder, user_home_in};
use crate::registry::Cli;
use eevee_os::process::{self, Limits, RunError};

use super::{cursor, devin, write_files};

/// The most a CLI's status command may print on each of stdout and stderr: 16 KiB.
const OUTPUT_LIMIT: usize = 16 * 1024;

/// The most `devin models`, Devin's status command and its model list, may print: 1 MiB.
const DEVIN_OUTPUT_LIMIT: usize = 1024 * 1024;

/// The most `cli`'s status command may print on each of stdout and stderr: [`OUTPUT_LIMIT`],
/// or [`DEVIN_OUTPUT_LIMIT`] for Devin's model list.
fn output_limit(cli: Cli) -> usize {
    match cli {
        Cli::Devin => DEVIN_OUTPUT_LIMIT,
        Cli::Claude | Cli::Codex | Cli::Cursor => OUTPUT_LIMIT,
    }
}

/// `bytes` for people: whole MiB as "1 MiB", else whole KiB as "16 KiB".
fn size(bytes: usize) -> String {
    if bytes.is_multiple_of(1024 * 1024) {
        format!("{} MiB", bytes / (1024 * 1024))
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

/// What Claude says when it isn't signed in, which `--json` doesn't.
const CLAUDE_SIGNED_OUT: &str = "Not logged in. Run claude auth login to authenticate.";

/// What Cursor's `agent status` may say, exiting 0, when it isn't signed in.
const CURSOR_SIGNED_OUT: [&str; 4] = [
    "not logged in",
    "not authenticated",
    "unauthenticated",
    "logged out",
];

/// Whether a CLI is signed in, as its own status command says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignedIn {
    Yes,
    /// The CLI says it isn't: `why` is its own words, the first line it printed (stderr first),
    /// or Claude's fixed sentence, or, when it printed nothing, the command and that it reports
    /// no login.
    No {
        why: String,
    },
    /// The command didn't say: `why` says what happened, such as that it didn't answer in time.
    Unknown {
        why: String,
    },
}

/// The home and environment a product's sign-in check for `cli` runs the CLI's own status
/// command with: those its level `none` runs with `settings: none` get, from the parent
/// environment `parent_env` (such as [`crate::env::process_env`]), whose `HOME` is the user's.
/// For Codex, Devin, and Cursor that is a fresh isolated home linking only the CLI's stored
/// login, with the files a level `none` run puts there (Devin's config, which keeps its first-run
/// banner off stdout, and Cursor's settings, which may hold its sign-in), removed when the
/// returned [`RunHome`] is dropped; for Claude, which always runs in the user's home, that home.
/// The environment is the run's with no additions: platform essentials, `HOME` the returned
/// home, and the CLI's login variables.
pub fn status_env(
    cli: Cli,
    parent_env: &BTreeMap<String, String>,
) -> Result<(RunHome, BTreeMap<String, String>), Error> {
    let user_home = user_home_in(parent_env);
    let home = match cli {
        Cli::Claude => RunHome::user_at(&user_home),
        Cli::Codex | Cli::Devin | Cli::Cursor => {
            let home = RunHome::isolated(parent_env, cli, None)?;
            let files = match cli {
                Cli::Devin => {
                    let (path, text) = devin::none_home_file(home.path())?;
                    vec![(path, text.into_bytes())]
                }
                Cli::Cursor => vec![cursor::none_home_file(
                    home.path(),
                    &cursor::user_settings(&user_home),
                )?],
                Cli::Claude | Cli::Codex => Vec::new(),
            };
            write_files(&files)?;
            home
        }
    };
    let env = run_env_from(&home, cli, &crate::spec::Additions::default(), parent_env);
    Ok((home, env))
}

/// Whether `cli` is signed in on this machine, as its own status command says (the module's
/// docs list each). `env` is the environment the command runs with: [`status_env`]'s, whose home
/// the caller keeps until this returns, with whatever the product adds to its runs. The CLI is
/// the one a run with `env` would start: the first named [`Cli::binary`] on its `PATH`.
///
/// Fails with [`crate::error::Kind::CliMissing`] when there is none, and with
/// [`crate::error::Kind::CliVersion`] when its version is one a run refuses
/// ([`crate::version::check`]), since every run would then fail whatever its login; and when the
/// command's folder can't be made.
pub fn signed_in(cli: Cli, env: &BTreeMap<String, String>) -> Result<SignedIn, Error> {
    let path = env.get("PATH").map(String::as_str).unwrap_or_default();
    let binary = cli.check(path.as_ref())?;
    crate::version::check(cli, &binary, env)?;
    let args: &[&str] = match cli {
        Cli::Claude => &["auth", "status", "--json"],
        Cli::Codex => &["login", "status"],
        Cli::Devin => &["models"],
        Cli::Cursor => &["status"],
    };
    let command_text = format!("`{} {}`", cli.binary(), args.join(" "));
    let folder = TempFolder::new("eevee-check")?;
    let mut command = Command::new(&binary);
    command
        .args(args)
        .env_clear()
        .envs(env)
        .current_dir(folder.path());
    let limit = crate::timing::get().login_check;
    let limits = Limits {
        limit: Some(limit),
        stop: None,
    };
    let output_limit = output_limit(cli);
    let ran = match process::run(&mut command, None, output_limit + 1, limits) {
        Ok(ran) => ran,
        Err(RunError::TimedOut) => {
            return Ok(unknown(format!(
                "{command_text} didn't answer in {} s",
                limit.as_secs_f64()
            )));
        }
        Err(RunError::Spawn(e)) => {
            return Ok(unknown(format!("{command_text} couldn't start: {e}")));
        }
        Err(RunError::Output(e)) => {
            return Ok(unknown(format!(
                "{command_text}'s output couldn't be read: {e}"
            )));
        }
        Err(RunError::Stopped) => unreachable!("the check has no stop"),
    };
    if ran.stdout.len() > output_limit || ran.stderr.len() > output_limit {
        return Ok(unknown(format!(
            "{command_text} printed more than {}",
            size(output_limit)
        )));
    }
    let Some(code) = ran.status.code() else {
        return Ok(unknown(format!("{command_text} ended: {}", ran.status)));
    };
    let stdout = String::from_utf8_lossy(&ran.stdout);
    let stderr = String::from_utf8_lossy(&ran.stderr);
    let yes = match cli {
        Cli::Claude => {
            let logged_in = serde_json::from_str::<serde_json::Value>(&stdout)
                .ok()
                .and_then(|status| status.get("loggedIn")?.as_bool());
            return Ok(match logged_in {
                Some(true) => SignedIn::Yes,
                Some(false) => SignedIn::No {
                    why: CLAUDE_SIGNED_OUT.into(),
                },
                None => unknown(format!("{command_text} printed no loggedIn")),
            });
        }
        Cli::Codex | Cli::Devin => code == 0,
        Cli::Cursor => {
            let said = format!("{stdout}\n{stderr}").to_lowercase();
            code == 0 && !CURSOR_SIGNED_OUT.iter().any(|words| said.contains(words))
        }
    };
    if yes {
        return Ok(SignedIn::Yes);
    }
    let why = [&stderr, &stdout]
        .into_iter()
        .flat_map(|text| text.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || format!("{command_text} reports no login"),
            str::to_string,
        );
    Ok(SignedIn::No { why })
}

fn unknown(why: String) -> SignedIn {
    SignedIn::Unknown { why }
}
