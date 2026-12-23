//! The scripts eevee's own steps run in a run's or a session's environment, each with the
//! command line that runs it and, where its exit code says more than whether it worked, what each
//! code means. Every step runs from `/`, its paths relative to it, so a provider that runs
//! commands outside the environment's own `/`, as the fake does, still keeps them inside the
//! environment. The redaction's, the agent user's, the bridges' relay's, and the logins' scripts
//! are beside the code that reads them (`super::redact`, `super::user`, `super::bridge`,
//! `super::login`).

use super::user;

/// Runs the CLI wrapper's command (`$4` on) in the folder `$3`, with its stdout in the file `$1`
/// and its stderr in `$2`, all relative to `/`, where it starts.
const WRAPPER: &str = include_str!("scripts/wrapper.sh");

/// [`WRAPPER`] for a CLI whose login is a file: it also unsets the variable `$4`, the login's
/// secret, and runs the command from `$5` on.
const WRAPPER_UNSET: &str = include_str!("scripts/wrapper-unset.sh");

/// Runs the command `$2` on with the variable `$1`, the login's secret, unset: a CLI whose login
/// is a file, at level `none`.
pub(crate) const UNSET: &str = include_str!("scripts/unset.sh");

/// Runs a before command (`$4`) in the folder `$3` with the login's variable `$1` unset, its
/// stdout and stderr added to the file `$2`, all relative to `/`, where it starts, through
/// [`BEFORE_SCRIPT`] (`$5`), which stops every process it left once it ends, and says so on
/// the step's own stdout, the only thing it prints there.
pub(super) const BEFORE: &str = include_str!("scripts/before.sh");

/// Runs the command `$ARGV[0]` as `sh -c` in a session of its own, waits for it, then stops
/// every process still in that session, such as one it left in the background, and exits as
/// the command did (`128 + n` at signal `n`), so nothing a before command started can change
/// the environment after the start check ([`START_CHECK`]). The session's processes are found
/// in `/proc` (Linux); without it (the fake provider on macOS) only the session's first
/// process group is. They are killed until none is left, for at most 2 seconds. When it stopped
/// any, it prints `stopped` on file descriptor 3, the step's stdout, which the command never
/// has. A watcher in the session, told by a pipe from this process when this process ends,
/// stops what is left the same way when the provider kills this process first, at a timeout
/// or a cancel, since the session is out of the process group a provider kills. A process that
/// leaves the session (`setsid`, such as a daemon detaching) isn't stopped.
pub(super) const BEFORE_SCRIPT: &str = include_str!("scripts/before-script.pl");

/// [`BEFORE`] for a session's after commands, which read what its agent left: it switches to the
/// agent's user `$6` through [`user::AS_AGENT`] (`$7`) first, and only then opens the log `$2`,
/// goes to the folder `$3`, and runs the command `$4` through [`BEFORE_SCRIPT`] (`$5`), so nothing
/// the agent wrote, such as a repository's config, a program it put on the way, or a link it left
/// in place of the log in the run's folder, which is the agent's, is followed or run as root, where
/// it could reach the redactors. The switch exits 126 when it can't be made, running nothing.
pub(super) const AFTER_AS_AGENT: &str = include_str!("scripts/after-as-agent.sh");

/// Starts a service (`$4`) in the folder `$3` with the login's variable `$1` unset, its stdout
/// and stderr added to the file `$2`, all relative to `/`, where it starts; once its command
/// has returned, prints `ready` on the step's own stdout, the only thing it prints there, and
/// stays, so the provider keeps the service's command, and what it left running in its process
/// group, until eevee cancels it or the environment is deleted. A command that fails ends the
/// step with its exit code, before `ready`.
pub(super) const SERVICE: &str = include_str!("scripts/service.sh");

/// Checks, from `/`, what a CLI would load where it starts, without the login's variable `$1`:
/// from the start folder `$3` up to the folder `$2` (all relative to `/`), the snapshot's or the
/// run's own, that each folder is a plain folder, not a link (`$2` aside, which is the
/// provider's or eevee's), and that none holds any of the project config files `$6` on, nor a
/// folder on the way to one that is a link or not a folder; that the start folder is empty
/// when `$5` is `1`; then that the answer file `$4` isn't there yet. An empty `$3` or `$4`
/// skips that part. It prints nothing eevee reads: it exits 0 when all is well, 3 when a folder
/// on the way isn't one, 4 at a link, 5 when the answer file is there, 6 when the start folder
/// isn't empty, and `10 + i` at the config file `$(6 + i)`.
pub(super) const START_CHECK: &str = include_str!("scripts/start-check.sh");

/// Unpacks a tar put in parts at `$1` in the folder `$2`, both relative to `/`, where it runs,
/// keeping each entry's mode but not its owner, as a provider's `put` does, then removes the
/// parts. Run as `sh -c UNPACK_PARTS sh <parts> <folder>`; exits non-zero, having unpacked what
/// it could, when the first part is missing or `tar` fails, as it does on a stream cut short.
/// The tars are eevee's own ([`Setup::put_in_parts`](super::steps::Setup)): the placement's mounts (`prepare::pack_mounts`),
/// and a restored session's files, which [`session::restore`](super::session::restore) checked here: only folders and
/// plain files under the CLI's session paths.
pub(super) const UNPACK_PARTS: &str = include_str!("scripts/unpack-parts.sh");

/// Lists which of `$1` on (paths relative to `/`) are there, a link included, each on a line of
/// its own.
const EXISTING_OUTPUTS: &str = include_str!("scripts/existing-outputs.sh");

/// `script` run as `sh -c`, its arguments following.
fn sh(script: &str) -> Vec<String> {
    ["sh", "-c", script, "sh"].map(String::from).to_vec()
}

/// What comes before the CLI's own command line: with its output going to the files `stdout`
/// and `stderr` (`to_files`), [`WRAPPER`] run in the folder `start`, or [`WRAPPER_UNSET`] for a
/// CLI whose login is a file, whose secret `unset` names; else [`UNSET`] for such a CLI; else
/// nothing. Paths are relative to `/`.
pub(super) fn cli_command(to_files: Option<[String; 3]>, unset: Option<&str>) -> Vec<String> {
    match (to_files, unset) {
        (None, None) => Vec::new(),
        (None, Some(secret)) => [sh(UNSET), vec![secret.into()]].concat(),
        (Some([stdout, stderr, start]), unset) => {
            let mut argv = sh(if unset.is_some() {
                WRAPPER_UNSET
            } else {
                WRAPPER
            });
            argv.extend([stdout, stderr, start]);
            argv.extend(unset.map(String::from));
            argv
        }
    }
}

/// A before or after command, `command`, run in the folder `start` without the login's variable
/// `secret`, its output added to the file `log`: through [`BEFORE`], or with `as_agent` as the
/// session's agent's user through [`AFTER_AS_AGENT`]. Paths are relative to `/`.
pub(super) fn command(
    secret: &str,
    log: String,
    start: String,
    command: &str,
    as_agent: bool,
) -> Vec<String> {
    let mut argv = sh(if as_agent { AFTER_AS_AGENT } else { BEFORE });
    argv.extend([
        secret.to_string(),
        log,
        start,
        command.to_string(),
        BEFORE_SCRIPT.to_string(),
    ]);
    if as_agent {
        argv.extend([user::AGENT_ID.to_string(), user::AS_AGENT.to_string()]);
    }
    argv
}

/// A service, `command`, started through [`SERVICE`] in the folder `start` without the login's
/// variable `secret`, its output added to the file `log`. Paths are relative to `/`.
pub(super) fn service(secret: &str, log: String, start: String, command: &str) -> Vec<String> {
    let mut argv = sh(SERVICE);
    argv.extend([secret.to_string(), log, start, command.to_string()]);
    argv
}

/// [`START_CHECK`] without the login's variable `secret`: from the folder `start` up to `top`
/// (none, empty), the project config `names` and, with `empty`, that `start` is empty; then
/// that the answer file `answer` (none, empty) isn't there. Paths are relative to `/`.
pub(super) fn start_check(
    secret: &str,
    top: String,
    start: String,
    answer: String,
    empty: bool,
    names: &[&str],
) -> Vec<String> {
    let mut argv = sh(START_CHECK);
    argv.extend([
        secret.to_string(),
        top,
        start,
        answer,
        if empty { "1" } else { "" }.to_string(),
    ]);
    argv.extend(names.iter().map(|name| name.to_string()));
    argv
}

/// What [`START_CHECK`] found, by its exit code.
pub(super) enum StartCheck {
    /// 0: all is well.
    Clear,
    /// 3: the start folder, or a folder above it, isn't a folder.
    NotAFolder,
    /// 4: the start folder, or a folder above it, is a link.
    Link,
    /// 5: the answer file is there already.
    Answer,
    /// 6: the start folder isn't empty.
    NotEmpty,
    /// `10 + i`: the project config `names[i]` is there, or a folder on the way to it is a link.
    Config(usize),
    /// Any other code: the check itself failed.
    Failed(i32),
}

impl StartCheck {
    /// What the check of `names` project config files exiting `code` found.
    pub(super) fn of(code: i32, names: usize) -> StartCheck {
        match code {
            0 => StartCheck::Clear,
            3 => StartCheck::NotAFolder,
            4 => StartCheck::Link,
            5 => StartCheck::Answer,
            6 => StartCheck::NotEmpty,
            code if (10..10 + names as i32).contains(&code) => {
                StartCheck::Config((code - 10) as usize)
            }
            code => StartCheck::Failed(code),
        }
    }
}

/// [`UNPACK_PARTS`] of the parts in the folder `parts` into the folder `into`, both relative to
/// `/`, which is itself `.`, where the step runs.
pub(super) fn unpack_parts(parts: String, into: String) -> Vec<String> {
    let into = match into.is_empty() {
        true => ".".to_string(),
        false => into,
    };
    let mut argv = sh(UNPACK_PARTS);
    argv.extend([parts, into]);
    argv
}

/// [`EXISTING_OUTPUTS`] of `paths`, relative to `/`.
pub(super) fn existing_outputs(paths: &[String]) -> Vec<String> {
    let mut argv = sh(EXISTING_OUTPUTS);
    argv.extend(paths.iter().cloned());
    argv
}
