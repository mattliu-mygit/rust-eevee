//! eevee's steps in a provider's environment: setting it up for a run's or a session's CLI
//! ([`Setup`]), and what runs there once it is set up ([`Ops`]): eevee's own steps, each
//! reading its script's exit code ([`super::scripts`]), the before and after commands, and the
//! redaction that brings files back. A step that doesn't get to its result says why ([`Stop`]):
//! the attempt ended meanwhile, cancelled or out of its setup time, or it failed ([`Failure`]),
//! which a run retries in a new environment only when the provider's error passes and the CLI's
//! command hasn't started.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, Running, StdinBehind};
use eevee_sandbox::error::{Error as SandboxError, ErrorKind};
use eevee_sandbox::types::{CreateRequest, EnvironmentId, ExecRequest, Stream};

use super::bridge::{self, Bridges, Unstarted};
use super::environment::{Environment, Notes, OpenEnvironment, Services};
use super::exec::{Command, POLL, run_command};
use super::login;
use super::prepare::{Layout, redacted_secrets};
use super::redact::{self, Form, REDACT_LIMIT, Redacted, TreeEntry, redact_command, redacted};
use super::retry::{BACKOFF, RETRIES, retry_wait, sleep};
use super::scripts::{self, StartCheck};
use super::session::{self, SessionFile};
use super::staged::{self, Failed, Steps};
use super::user;
use super::{path_text, random_hex, refused, relative, whole_seconds};
use crate::error::{Error, Kind, tail};
use crate::once::{CommandLine, Ended};
use crate::registry::{Cli, SessionPath};
use crate::spec::{Agent, Level, Placement, ProviderPlacement, RunSpec, SNAPSHOT_FOLDER, Settings};

/// The variable each of eevee's own steps in an environment runs with, naming the step, such as
/// `login` or `redact`, so a provider double fails a step by its name, however its script is
/// written. The CLI's own command and the product's commands (before, after, and services)
/// don't get it.
pub(crate) const STEP_VAR: &str = "EEVEE_STEP";

/// `env` with [`STEP_VAR`] naming `step`.
pub(crate) fn step_env(step: &str, mut env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.insert(STEP_VAR.to_string(), step.to_string());
    env
}

/// How long the login step and the redaction may each run, in whole seconds: 60
/// (`Timing::step_timeout`, which a test process may shorten).
pub(super) fn step_seconds() -> u64 {
    whole_seconds(crate::timing::get().step_timeout).max(1)
}

/// How much of the before commands' output a failing one's error quotes.
const BEFORE_TAIL: usize = 4 * 1024;

/// The file the before commands' output goes to, in the run's folder.
const BEFORE_FILE: &str = "before.log";

/// The file the after commands' output goes to, in the run's folder.
const AFTER_FILE: &str = "after.log";

/// Which of the spec's command lists runs: `before` ([`RunSpec::before`]) or `after`
/// ([`RunSpec::after`]), each through [`BEFORE`](scripts::BEFORE).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Commands {
    Before,
    After,
}

impl Commands {
    /// Their name in the run's messages.
    fn name(self) -> &'static str {
        match self {
            Commands::Before => "before",
            Commands::After => "after",
        }
    }

    /// The file their output goes to, in the run's folder.
    fn file(self) -> &'static str {
        match self {
            Commands::Before => BEFORE_FILE,
            Commands::After => AFTER_FILE,
        }
    }
}

/// The file the services' output goes to, in the run's folder.
const SERVICES_FILE: &str = "services.log";

/// The project config a CLI at `level` would load from the folder it starts in or a folder
/// above it, and that would loosen a run with `settings: none`, as the local checks name it:
/// Claude's project settings, which `run_once` at a level with tools loads
/// (`--setting-sources project`), but neither its safe mode at `none` nor a session
/// (`session`, `--setting-sources=`, which loads no settings files); Codex's project config;
/// Devin's own folder below `full`, and at `none` the other tools' files it imports, which its
/// config at the levels with tools turns off; and Cursor's. Devin at `full` already runs every
/// call but those the run's deny rules name, which a project's allow rules don't override, so
/// its `.devin/` loads there: its hooks and MCP servers start, as the repository's own code
/// would. Codex's and Devin's sessions load what their runs do.
fn project_names(cli: Cli, level: Level, session: bool) -> Vec<&'static str> {
    match cli {
        Cli::Claude if level == Level::None || session => Vec::new(),
        Cli::Claude => vec![".claude/settings.json", ".claude/settings.local.json"],
        Cli::Codex => vec![".codex/config.toml"],
        Cli::Devin if level == Level::Full => Vec::new(),
        Cli::Devin if level == Level::None => std::iter::once(".devin")
            .chain(
                (crate::spec::DEVIN_PROJECT_FILES.iter().copied())
                    .filter(|file| !file.starts_with(".devin/")),
            )
            .collect(),
        Cli::Devin => vec![".devin"],
        Cli::Cursor => crate::spec::CURSOR_PROJECT_FILES.to_vec(),
    }
}

/// Whether the CLI at `level` needs an empty folder to start in, as it can't turn its reading
/// tools off: Devin at `none` and `read_only`, and Cursor.
fn needs_empty(cli: Cli, level: Level) -> bool {
    matches!(
        (cli, level),
        (Cli::Devin, Level::None | Level::ReadOnly) | (Cli::Cursor, _)
    )
}

/// Why an attempt has no outcome.
pub(super) enum Failure {
    /// A provider's error; `doing` says what eevee couldn't do, `exited` is the CLI's exit
    /// status when it had exited by then, and `cli_started` whether the CLI's command had been
    /// started, after which it is never retried.
    Provider {
        doing: String,
        error: SandboxError,
        exited: Option<ExitStatus>,
        cli_started: bool,
    },
    /// A failure no retry helps, such as a redaction that fails.
    Final(Error),
}

/// What a provider's error says, for the run's error.
pub(super) fn provider_message(cli: Cli, doing: &str, error: &SandboxError) -> String {
    format!(
        "{} couldn't {doing} on the provider: {}: {}",
        cli.binary(),
        error.kind,
        tail(error.message.as_bytes())
    )
}

impl Failure {
    /// The provider's `error` while eevee tried `doing`, before the CLI's command started.
    pub(super) fn setup(doing: String, error: SandboxError) -> Failure {
        Failure::Provider {
            doing,
            error,
            exited: None,
            cli_started: false,
        }
    }
}

/// Why a step didn't get to its result: the attempt ended meanwhile, cancelled or out of its
/// time, or it failed.
pub(super) enum Stop {
    Ended(Ended),
    Failed(Failure),
}

impl From<Failure> for Stop {
    fn from(failure: Failure) -> Stop {
        Stop::Failed(failure)
    }
}

/// A step's result, or why it has none.
pub(super) type Step<T> = Result<T, Stop>;

/// Whether `deadline` has passed; never without one.
pub(super) fn late(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// One of eevee's own steps: its name, which it runs with ([`STEP_VAR`]), its command from `/`,
/// and its variables besides.
pub(super) struct Script {
    pub(super) name: &'static str,
    pub(super) argv: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
}

impl Script {
    /// The step `name` running `argv` with no variables of its own.
    pub(super) fn new(name: &'static str, argv: Vec<String>) -> Script {
        Script {
            name,
            argv,
            env: BTreeMap::new(),
        }
    }
}

/// What eevee's steps in an open environment need, for a run's attempt or a session's save:
/// its environment's cancel is `'c`.
pub(super) struct Ops<'a, 'c> {
    pub(super) spec: &'a RunSpec,
    /// Shared with a create given up on, which deletes its environment once its id comes.
    pub(super) provider: &'a Arc<Provider>,
    pub(super) cli: Cli,
    pub(super) layout: &'a Layout,
    /// The CLI's variables there, which the before and after commands and services get too.
    pub(super) env: BTreeMap<String, String>,
    /// Where the CLI starts and the before and after commands and services run: the
    /// placement's `start_in`, else the run's own workdir.
    pub(super) start: PathBuf,
    pub(super) cancel: &'c AtomicBool,
    /// Where the run's notes go.
    pub(super) notes: Notes,
    /// How long its environment lives, in seconds.
    pub(super) lifetime: u64,
    /// Whether the after commands run as the session's agent's user
    /// ([`AFTER_AS_AGENT`](scripts::AFTER_AS_AGENT)), as a session's do, rather than as eevee's
    /// steps' user.
    pub(super) after_as_agent: bool,
}

/// What setting an environment up for its CLI needs besides ([`Setup::open`]), for each of a
/// run's or a session's attempts.
pub(super) struct Setup<'a, 'c> {
    pub(super) ops: Ops<'a, 'c>,
    pub(super) line: &'a CommandLine,
    /// The tar of the run's files, put at its root.
    pub(super) tar: Vec<u8>,
    /// The tar of the restored session's files ([`session::put_tar`]), put in parts after the
    /// run's files and mounts and unpacked at the root
    /// ([`UNPACK_PARTS`](scripts::UNPACK_PARTS)); `None` without any.
    pub(super) session: Option<Vec<u8>>,
    /// The tar of the placement's mounts, put in parts after the run's files and unpacked at
    /// `/` ([`UNPACK_PARTS`](scripts::UNPACK_PARTS)); `None` without any.
    pub(super) mounts: Option<Vec<u8>>,
    /// The placement's own outputs, besides the command line's.
    pub(super) outputs: Vec<PathBuf>,
    /// The run's folder on this machine, which a setup's timeout names.
    pub(super) folder: &'a Path,
    /// The placement's setup timeout, which the steps before the CLI's command share.
    pub(super) setup_timeout: Duration,
    /// Whether the start folder is the placement's, in the snapshot, which eevee checks there
    /// before the CLI starts ([`START_CHECK`](scripts::START_CHECK)), as it does the run's own
    /// workdir after before commands.
    pub(super) check_start: bool,
    /// The product's environment the run uses instead of creating one
    /// ([`ProviderPlacement::environment`]).
    pub(super) existing: Option<EnvironmentId>,
    /// Whether the CLI runs as a session's agent rather than as `run_once`'s, which for Claude
    /// changes what loads ([`project_names`]).
    pub(super) agent_session: bool,
}

impl<'c> Ops<'_, 'c> {
    pub(super) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// What is left of the time until `deadline` (all of it without one), or how the attempt
    /// ended first: cancelled, or out of its time.
    fn left(&self, deadline: Option<Instant>) -> Step<Duration> {
        if self.cancelled() {
            return Err(Stop::Ended(Ended::Cancelled));
        }
        let left = deadline.map_or(Duration::MAX, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            return Err(Stop::Ended(Ended::TimedOut));
        }
        Ok(left)
    }

    /// Runs `request` in environment `id` with this run's cancel ([`run_command`]).
    pub(super) fn command(
        &self,
        id: &EnvironmentId,
        request: &ExecRequest,
        stdin: Vec<u8>,
        until: Option<Instant>,
        behind: &mut Option<StdinBehind>,
        output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
    ) -> Result<Command, (&'static str, SandboxError)> {
        let cancel = || self.cancelled();
        run_command(
            self.provider,
            id,
            request,
            stdin,
            &cancel,
            until,
            behind,
            output,
        )
    }

    /// One of eevee's own steps, `script`, such as the login or the redaction, in environment
    /// `id`, for its minute or until `deadline`, whichever comes first, eevee stopping waiting
    /// then; `output` gets what it prints.
    pub(super) fn step(
        &self,
        id: &EnvironmentId,
        script: Script,
        deadline: Option<Instant>,
        output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
    ) -> Result<Command, (&'static str, SandboxError)> {
        let minute = Instant::now() + Duration::from_secs(step_seconds());
        let until = deadline.map_or(minute, |deadline| deadline.min(minute));
        let left = until.saturating_duration_since(Instant::now());
        let step = ExecRequest {
            argv: script.argv,
            cwd: Some("/".into()),
            env: step_env(script.name, script.env),
            timeout_seconds: (left.as_secs_f64().ceil() as u64).clamp(1, step_seconds()),
            stdin: false,
        };
        self.command(id, &step, Vec::new(), Some(until), &mut None, output)
    }

    /// Runs `script` as [`Ops::step`] does and reads how it ended: its exit code; how the
    /// attempt ended at a cancel, or at `deadline` once it passed; the provider's error as
    /// [`Failure::Provider`], couldn't `<step> <doing>`; and `failed`'s error, saying the step
    /// ran past its minute.
    fn script_step(
        &self,
        id: &EnvironmentId,
        script: Script,
        deadline: Option<Instant>,
        doing: &str,
        failed: &dyn Fn(String) -> Error,
        output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
    ) -> Step<i32> {
        match self.step(id, script, deadline, output) {
            Ok(Command::Exited(code)) => Ok(code),
            // The run's time ran out first.
            Ok(Command::TimedOut) if late(deadline) => Err(Stop::Ended(Ended::TimedOut)),
            Ok(Command::TimedOut) => Err(Failure::Final(failed(format!(
                "the step ran past {} seconds",
                step_seconds()
            )))
            .into()),
            Ok(Command::Cancelled) => Err(Stop::Ended(Ended::Cancelled)),
            Err((step, error)) => Err(Failure::setup(format!("{step} {doing}"), error).into()),
        }
    }

    /// Runs the spec's before or after commands (`which`) in environment `id`, in order, until
    /// `deadline`: the setup's for before commands, the CLI's for after commands. One that exits
    /// non-zero fails the run with the end of their output, read through the redaction. One that
    /// left processes running, which were stopped, is said in a note; for a before command it
    /// points to `services`, since a product may have meant it to start something the agent
    /// needs.
    pub(super) fn commands(
        &self,
        which: Commands,
        id: &EnvironmentId,
        deadline: Option<Instant>,
    ) -> Step<()> {
        let name = which.name();
        let log = self.layout.folder().join(which.file());
        let list = match which {
            Commands::Before => &self.spec.before,
            Commands::After => &self.spec.after,
        };
        let total = list.len();
        for (index, command) in list.iter().enumerate() {
            let left = self.left(deadline)?;
            let request = ExecRequest {
                argv: scripts::command(
                    self.cli.secret(),
                    relative(&log),
                    relative(&self.start),
                    command,
                    which == Commands::After && self.after_as_agent,
                ),
                cwd: Some("/".into()),
                env: self.env.clone(),
                timeout_seconds: whole_seconds(left).clamp(1, self.lifetime),
                stdin: false,
            };
            // Their output is in the file. The step prints only `stopped`, when it stopped what
            // the command left running; the rest of what comes back is dropped unread.
            let stopped = Arc::new(AtomicBool::new(false));
            let output = {
                let stopped = Arc::clone(&stopped);
                move |stream, data: Vec<u8>| {
                    if stream == Stream::Stdout && !data.is_empty() {
                        stopped.store(true, Ordering::Relaxed);
                    }
                }
            };
            match self.command(id, &request, Vec::new(), deadline, &mut None, output) {
                Ok(Command::Exited(0)) => {
                    if stopped.load(Ordering::Relaxed) {
                        let hint = match which {
                            Commands::Before => {
                                "; start what must keep running for the run, such as a \
                                 database, in services instead"
                            }
                            Commands::After => "",
                        };
                        (self.notes)(format!(
                            "{name} command {} of {total} left processes running, which were \
                             stopped when it ended{hint}",
                            index + 1
                        ));
                    }
                }
                Ok(Command::Exited(code)) => {
                    let exited = format!("{name} command {} of {total} exited {code}", index + 1);
                    let what = format!("{name} commands");
                    return Err(self.failed_with_output(id, &log, &exited, &what));
                }
                // The time ran out.
                Ok(Command::TimedOut) if late(deadline) => {
                    return Err(Stop::Ended(Ended::TimedOut));
                }
                // A provider that timed the command out before its timeout, which is what is
                // left of the time, broke the contract: not the run's timeout.
                Ok(Command::TimedOut) => {
                    return Err(Failure::Final(Error::new(
                        Kind::Failed,
                        format!(
                            "{name} command {} of {total} timed out on the provider before its \
                             timeout of {}s, what was left of the {}'s time",
                            index + 1,
                            request.timeout_seconds,
                            match which {
                                Commands::Before => "setup",
                                Commands::After => "run",
                            }
                        ),
                    ))
                    .into());
                }
                Ok(Command::Cancelled) => return Err(Stop::Ended(Ended::Cancelled)),
                Err((step, error)) => {
                    return Err(Failure::Provider {
                        doing: format!("{step} {name} command {}", index + 1),
                        error,
                        exited: None,
                        // After commands run once the CLI has acted: never again elsewhere.
                        cli_started: which == Commands::After,
                    }
                    .into());
                }
            }
        }
        Ok(())
    }

    /// Why a before command or a service that `exited` failed the run: cancelled when the run
    /// was cancelled while its output was read back, else a final failure quoting the last
    /// 4 KiB of the output in the file `log` (`what`'s), as the redaction prints it, or saying
    /// why it couldn't be read back. Never retried, as a retry would run it again.
    fn failed_with_output(&self, id: &EnvironmentId, log: &Path, exited: &str, what: &str) -> Stop {
        let read = match self.redact(id, &[log.to_path_buf()], &[]) {
            Ok((read, _)) => read,
            // A cancel while it was read back ends the run as cancelled.
            Err(_) if self.cancelled() => return Stop::Ended(Ended::Cancelled),
            Err(failure) => {
                let why = match failure {
                    Failure::Final(error) => error.message,
                    Failure::Provider { doing, error, .. } => {
                        provider_message(self.cli, &doing, &error)
                    }
                };
                return Failure::Final(Error::new(
                    Kind::Failed,
                    format!("{exited}; its output couldn't be read back: {why}"),
                ))
                .into();
            }
        };
        let output = read.into_iter().next().flatten().unwrap_or_default();
        let mut start = output.len().saturating_sub(BEFORE_TAIL);
        while start < output.len() && (output[start] & 0xc0) == 0x80 {
            start += 1;
        }
        let output = String::from_utf8_lossy(&output[start..]);
        Failure::Final(Error::new(
            Kind::Failed,
            format!(
                "{exited}; the end of the {what}' output, redacted:\n{}",
                output.trim_end()
            ),
        ))
        .into()
    }

    /// Reads `files` in environment `id` through the redaction, which prints them without the
    /// CLI's login, and the session's `trees` whole, which fail the read when they hold it. With
    /// trees, a save, the redaction's output comes back staged, in chunks ([`staged`]).
    pub(super) fn redact(
        &self,
        id: &EnvironmentId,
        files: &[PathBuf],
        trees: &[PathBuf],
    ) -> Result<Redacted, Failure> {
        let names: Vec<String> = files.iter().map(|file| path_text(file)).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let tree_names: Vec<String> = trees.iter().map(|tree| path_text(tree)).collect();
        let tree_names: Vec<&str> = tree_names.iter().map(String::as_str).collect();
        let login = self
            .layout
            .login_file(self.cli)
            .map(|file| path_text(&file))
            .unwrap_or_default();
        let secrets = redacted_secrets(self.cli, self.spec);
        let form = match trees.is_empty() {
            true => Form::Base64,
            false => Form::Raw,
        };
        let argv = redact_command(form, &secrets, &login, &tree_names, &names);
        // Each step its own minute, which the run's timeout doesn't cut short: the CLI's output
        // comes only through them.
        let mut step = |name: &'static str, argv: Vec<String>| {
            let stdout = Arc::new(Mutex::new(Vec::new()));
            let command = {
                let stdout = Arc::clone(&stdout);
                self.step(id, Script::new(name, argv), None, move |stream, data| {
                    if stream == Stream::Stdout {
                        stdout
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend(data);
                    }
                })
            };
            let printed = std::mem::take(&mut *stdout.lock().unwrap_or_else(|e| e.into_inner()));
            command.map(|command| (command, printed))
        };
        let (command, stdout) = match form {
            Form::Base64 => match step("redact", argv) {
                Ok((command, printed)) => (Ok(command), printed),
                Err(error) => (Err(error), Vec::new()),
            },
            Form::Raw => {
                // What the redaction may print: each file and the trees at their limits, and
                // room for the lines and paths.
                let limit = (REDACT_LIMIT as u64)
                    .saturating_mul(files.len() as u64 + 1)
                    .saturating_add(session::SESSION_LIMIT);
                let hex = || random_hex().map_err(Failure::Final);
                let folder = format!("tmp/eevee-save-{}{}", hex()?, hex()?);
                let wait = |failed: &Failed, n: u32| match failed {
                    Failed::Provider(_, error) => retry_wait(self.provider, error, n),
                    Failed::Damaged(_) => (n < RETRIES).then(|| BACKOFF * 2u32.pow(n)),
                    Failed::Ended(..) => None,
                };
                let sleep = |pause: Duration| sleep(pause, self.cancel);
                let steps = Steps {
                    run: &mut step,
                    wait: &wait,
                    sleep: &sleep,
                };
                match staged::fetch(argv, &folder, staged::CHUNK, limit, steps) {
                    Ok(out) => (Ok(Command::Exited(0)), out),
                    Err(Failed::Ended(command, printed)) => (Ok(command), printed),
                    Err(Failed::Provider(step, error)) => (Err((step, error)), Vec::new()),
                    Err(Failed::Damaged(why)) => {
                        return Err(Failure::Final(Error::new(
                            Kind::Unreadable,
                            format!(
                                "{}'s session couldn't be read back whole: {why}",
                                self.cli.binary()
                            ),
                        )));
                    }
                }
            }
        };
        let unread = |why: String| {
            Failure::Final(Error::new(
                Kind::Unreadable,
                format!(
                    "{}'s output couldn't be read without its login: {why}",
                    self.cli.binary()
                ),
            ))
        };
        match command {
            Ok(Command::Exited(0)) => {}
            Ok(Command::Exited(code)) => {
                return Err(Failure::Final(Error::new(
                    Kind::Unreadable,
                    redact::failed(self.cli.binary(), code, &stdout, form, &names, &tree_names),
                )));
            }
            Ok(Command::TimedOut) => {
                return Err(unread(format!(
                    "the redaction ran past {} seconds",
                    step_seconds()
                )));
            }
            Ok(Command::Cancelled) => return Err(unread("the run was cancelled".into())),
            Err((step, error)) => {
                return Err(Failure::Provider {
                    doing: format!("{step} the redaction"),
                    error,
                    exited: None,
                    cli_started: true,
                });
            }
        }
        redacted(form, &stdout, files.len(), trees.len()).map_err(unread)
    }

    /// The session's files the redaction read in `trees`, by their paths relative to the run's
    /// home, as an archive holds them: only the CLI's session paths and what their folders
    /// hold, taking at most [`session::SESSION_LIMIT`] as a tar, else the run fails, as the
    /// next run couldn't restore them.
    pub(super) fn session_files(
        &self,
        trees: Vec<Vec<TreeEntry>>,
    ) -> Result<Vec<SessionFile>, Failure> {
        let name = self.cli.binary();
        let fail = |why: String| {
            Failure::Final(Error::new(
                Kind::Unreadable,
                format!("{name}'s session {why}"),
            ))
        };
        let paths = self.cli.session_paths().unwrap_or_default();
        let home = relative(&self.layout.home_root());
        let mut files = Vec::new();
        for entry in trees.into_iter().flatten() {
            let path = (entry.path.strip_prefix(home.as_bytes()))
                .and_then(|path| path.strip_prefix(b"/"))
                .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
                .ok_or_else(|| {
                    fail(
                        "couldn't be read back: the redaction named a file outside its home".into(),
                    )
                })?;
            if !SessionPath::carries(paths, &path, entry.contents.is_none()) {
                return Err(fail(format!(
                    "holds {}, a {} where eevee carries only {}",
                    path.display(),
                    if entry.contents.is_none() {
                        "folder"
                    } else {
                        "file"
                    },
                    session::listed(paths)
                )));
            }
            files.push((path, entry.contents));
        }
        let size = session::put_size(&files);
        if size > session::SESSION_LIMIT {
            return Err(fail(format!(
                "takes {size} bytes as a tar, over the {} bytes (256 MiB) its archive may hold",
                session::SESSION_LIMIT
            )));
        }
        Ok(files)
    }
}

impl<'c> Setup<'_, 'c> {
    /// The attempt's environment, ready for the CLI: created, with the login written, the
    /// run's files and mounts put, the socket bridges listening, the before commands run, the
    /// services started, and the start folder checked; the steps all within `deadline`, when
    /// the run's setup time is up. `created` says whether an environment was made, which is
    /// deleted when the attempt ends first: cancelled, or out of its setup time
    /// (`Ended::TimedOut`).
    pub(super) fn open(
        &self,
        request: &CreateRequest,
        deadline: Option<Instant>,
        created: &mut bool,
    ) -> Step<OpenEnvironment<'c>> {
        let ops = &self.ops;
        let (id, kept) = match &self.existing {
            Some(id) => (id.clone(), Some(self.kept(id, deadline)?)),
            None => match self.create(request, deadline) {
                Ok(Some(id)) => (id, None),
                Ok(None) if ops.cancelled() => return Err(Stop::Ended(Ended::Cancelled)),
                Ok(None) => return Err(Stop::Ended(Ended::TimedOut)),
                Err(error) => {
                    return Err(Failure::setup("create the run's environment".into(), error).into());
                }
            },
        };
        *created = kept.is_none();
        let environment = Environment::new(
            Arc::clone(ops.provider),
            id,
            Arc::clone(&ops.notes),
            ops.cancel,
            deadline,
            kept,
        );
        let id = &environment.id;
        self.login(id, deadline)?;
        // Each put stops at the run's timeout or its cancel; the environment, deleted then, takes
        // whatever the provider still unpacks with it.
        if ops.cancelled() {
            return Err(Stop::Ended(Ended::Cancelled));
        }
        let wait = ops.provider.deadlines().transfer;
        let wait = match deadline {
            Some(deadline) => wait.min(deadline.saturating_duration_since(Instant::now())),
            None => wait,
        };
        let put =
            ops.provider
                .put_within(id, &path_text(&ops.layout.root), &self.tar, wait, &|| {
                    ops.cancelled()
                });
        match put {
            Ok(()) => {}
            Err(_) if ops.cancelled() => return Err(Stop::Ended(Ended::Cancelled)),
            Err(_) if late(deadline) => return Err(Stop::Ended(Ended::TimedOut)),
            Err(error) => return Err(Failure::setup("put the run's files".into(), error).into()),
        }
        if let Some(mounts) = &self.mounts {
            let parts = ops.layout.root.join("mount-parts");
            self.put_in_parts(
                id,
                mounts,
                &parts,
                Path::new("/"),
                "the run's mounts",
                deadline,
            )?;
        }
        if let Some(session) = &self.session {
            let parts = ops.layout.root.join("session-parts");
            let root = &ops.layout.root;
            self.put_in_parts(id, session, &parts, root, "the restored session", deadline)?;
        }
        if ops.cancelled() {
            return Err(Stop::Ended(Ended::Cancelled));
        }
        // The socket bridges listen before the before commands and the CLI run, and stop
        // when the CLI ends, or when this returns, before the environment is deleted.
        let bridges = self.bridges(id, deadline)?;
        ops.commands(Commands::Before, id, deadline)?;
        // Kept running until the environment is deleted, just before it.
        let services = self.services(id, deadline)?;
        self.check_start(id, deadline)?;
        if ops.cancelled() {
            return Err(Stop::Ended(Ended::Cancelled));
        }
        // A relay that ended during the setup ended every bridge: the CLI never starts without
        // them.
        if let Some(why) = bridges.as_ref().and_then(Bridges::ended) {
            return Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{}'s socket bridges ended before {} started: {why}",
                    ops.cli.binary(),
                    ops.cli.binary()
                ),
            ))
            .into());
        }
        // The services run on: the start folder is checked again just before the CLI starts.
        if !services.0.is_empty() {
            self.check_start(id, deadline)?;
        }
        Ok(OpenEnvironment {
            services,
            bridges,
            environment,
        })
    }

    /// What goes in place of the delete in the product's own environment `id`, relative to `/`.
    /// The environment is used as it is: nothing is created, and at the end only the run's folder
    /// goes, with the run's outputs, the placement's and the CLI's own, Devin's answer file among
    /// them, and its mounts, but those already there before it, so the next run there finds what
    /// it would in a new environment.
    fn kept(&self, id: &EnvironmentId, deadline: Option<Instant>) -> Step<Vec<String>> {
        let ops = &self.ops;
        let mounts = match &ops.spec.placement {
            Placement::Provider(placement) => placement.mounts.clone(),
            Placement::Local => Vec::new(),
        };
        let outputs: Vec<String> = (self.outputs.iter().chain(&self.line.outputs))
            .map(|output| match output.is_absolute() {
                true => relative(output),
                false => relative(&ops.start.join(output)),
            })
            .collect();
        // A mount's own path, which isn't there before it (a mount over what is there is
        // refused below), so its removal takes all the mount put.
        let mount_paths: Vec<String> = mounts.iter().map(|mount| relative(&mount.at)).collect();
        let mount_count = mount_paths.len();
        let outputs: Vec<String> = outputs.into_iter().chain(mount_paths).collect();
        // Those already there, as the snapshot's own files, stay, as in a new environment from
        // it. An output already there outside the snapshot's folder is an earlier run's, whose
        // removal failed, so the run is refused rather than take it for its own.
        let there = self.existing_files(id, &outputs, deadline)?;
        let snapshot = relative(Path::new(SNAPSHOT_FOLDER));
        let in_snapshot = |p: &String| *p == snapshot || p.starts_with(&format!("{snapshot}/"));
        let leftover = (outputs.iter().take(outputs.len() - mount_count))
            .find(|output| there.contains(output) && !in_snapshot(output));
        if let Some(leftover) = leftover {
            return Err(Failure::Final(Error::new(
                Kind::Refused,
                format!(
                    "output /{leftover} is already in the product's environment, outside the \
                     snapshot's folder: an earlier run's, whose removal failed"
                ),
            ))
            .into());
        }
        // A mount over what the environment has, a file or a folder, whose mode the put would
        // change, would leave its copy for the next run.
        let over =
            (outputs.iter().skip(outputs.len() - mount_count)).find(|path| there.contains(path));
        if let Some(over) = over {
            return Err(Failure::Final(Error::new(
                Kind::Refused,
                format!(
                    "a mount would put /{over} over what the product's environment has there, \
                     which would then stay changed for the next run"
                ),
            ))
            .into());
        }
        let mut kept = vec![relative(&ops.layout.root)];
        kept.extend(outputs.into_iter().filter(|output| !there.contains(output)));
        Ok(kept)
    }

    /// Writes the CLI's login in environment `id` from the provider's secret, when its login is
    /// a file ([`Cli::login_script`]), in its home relative to `/`, where the step runs.
    fn login(&self, id: &EnvironmentId, deadline: Option<Instant>) -> Step<()> {
        let ops = &self.ops;
        let Some(script) = ops.cli.login_script() else {
            return Ok(());
        };
        let place = match ops.cli {
            Cli::Codex => ("CODEX_HOME", ops.layout.home_root()),
            _ => ("HOME", ops.layout.home(ops.cli)),
        };
        if late(deadline) {
            return Err(Stop::Ended(Ended::TimedOut));
        }
        let login = Script {
            name: "login",
            argv: ["sh", "-c", script].map(String::from).to_vec(),
            env: BTreeMap::from([(place.0.to_string(), relative(&place.1))]),
        };
        let failed = |why: String| self.login_failed(&why);
        match ops.script_step(id, login, deadline, "the login step", &failed, |_, _| {})? {
            0 => Ok(()),
            login::CODEX_LOGIN_KEPT_REFRESH if ops.cli == Cli::Codex => {
                Err(Failure::Final(self.login_failed(
                    "its refresh token is in a form eevee can't empty, and a refresh in the \
                     environment would spend the secret's login",
                ))
                .into())
            }
            code => Err(Failure::Final(
                self.login_failed(&format!("the login step exited {code}")),
            )
            .into()),
        }
    }

    /// Puts `tar`, one of eevee's own (the mounts' or a restored session's), in environment `id`
    /// in parts ([`eevee_sandbox::parts`]) at the folder `parts`, one of the run's, each put
    /// waiting as long as the run's files' put, then unpacks it at the folder `into`
    /// ([`UNPACK_PARTS`](scripts::UNPACK_PARTS), one of eevee's steps); `what` names it in a
    /// failure.
    fn put_in_parts(
        &self,
        id: &EnvironmentId,
        tar: &[u8],
        parts: &Path,
        into: &Path,
        what: &str,
        deadline: Option<Instant>,
    ) -> Step<()> {
        let ops = &self.ops;
        if ops.cancelled() {
            return Err(Stop::Ended(Ended::Cancelled));
        }
        let wait = || {
            let wait = ops.provider.deadlines().transfer;
            match deadline {
                Some(deadline) => wait.min(deadline.saturating_duration_since(Instant::now())),
                None => wait,
            }
        };
        let put = eevee_sandbox::parts::put_parts(
            ops.provider,
            id,
            &path_text(parts),
            tar,
            eevee_sandbox::parts::PUT_PART,
            &wait,
            &|| ops.cancelled(),
        );
        match put {
            Ok(()) => {}
            Err(_) if ops.cancelled() => return Err(Stop::Ended(Ended::Cancelled)),
            Err(_) if late(deadline) => return Err(Stop::Ended(Ended::TimedOut)),
            Err(error) => return Err(Failure::setup(format!("put {what}"), error).into()),
        }
        let failed = |why: String| {
            Error::new(
                Kind::Failed,
                format!(
                    "{what} couldn't be unpacked in {}'s environment: {why}",
                    ops.cli.binary()
                ),
            )
        };
        let unpack = Script::new(
            "unpack",
            scripts::unpack_parts(relative(parts), relative(into)),
        );
        let doing = format!("the step that unpacks {what}");
        // Its output is dropped unread: the tar is eevee's own, packed here before the put.
        match ops.script_step(id, unpack, deadline, &doing, &failed, |_, _| {})? {
            0 => Ok(()),
            code => Err(Failure::Final(failed(format!(
                "the step exited {code}; the image needs `cat` and `tar`"
            )))
            .into()),
        }
    }

    /// Starts the spec's socket bridges in environment `id`, waiting until their relay listens:
    /// `None` without any.
    fn bridges(&self, id: &EnvironmentId, deadline: Option<Instant>) -> Step<Option<Bridges>> {
        let ops = &self.ops;
        let sockets = &ops.spec.additions.sockets;
        if sockets.is_empty() {
            return Ok(None);
        }
        let left = ops.left(deadline)?;
        let started = bridge::start(
            ops.provider,
            id,
            ops.cli.secret(),
            sockets,
            // It carries the CLI's connections too: what is left of the setup, then the CLI's
            // whole timeout.
            whole_seconds(left.saturating_add(ops.spec.timeout)).clamp(1, ops.lifetime),
            deadline,
            Instant::now() + Duration::from_secs(step_seconds()),
            &|| ops.cancelled(),
        );
        let failed = |why: String| -> Step<Option<Bridges>> {
            Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{}'s socket bridges couldn't start: {why}",
                    ops.cli.binary()
                ),
            ))
            .into())
        };
        match started {
            Ok(bridges) => Ok(Some(bridges)),
            Err(Unstarted::Cancelled) => Err(Stop::Ended(Ended::Cancelled)),
            Err(Unstarted::TimedOut) => Err(Stop::Ended(Ended::TimedOut)),
            Err(Unstarted::Slow) => failed(format!(
                "the relay didn't listen within {} seconds",
                step_seconds()
            )),
            Err(Unstarted::Ended(Some(code)))
                if code >= 10 && ((code - 10) as usize) < sockets.len() =>
            {
                failed(format!(
                    "the relay exited {code}: it couldn't listen at {}",
                    sockets[(code - 10) as usize].env_path
                ))
            }
            Err(Unstarted::Ended(Some(127))) => failed(
                "the relay exited 127 before it listened: perl not found, which the relay runs \
                 in; the image needs perl for socket bridges"
                    .into(),
            ),
            Err(Unstarted::Ended(code)) => failed(match code {
                Some(code) => format!("the relay exited {code} before it listened"),
                None => "the relay ended before it listened".into(),
            }),
            Err(Unstarted::Broke(why)) => failed(format!("{why}, before it listened")),
            Err(Unstarted::Provider(step, error)) => {
                Err(Failure::setup(format!("{step} the socket bridges' relay"), error).into())
            }
        }
    }

    /// Starts the spec's services in environment `id`, in order
    /// ([`SERVICE`](scripts::SERVICE)), each waited for until its command has returned, within
    /// the setup's deadline: they run on until the returned [`Services`] is dropped, or the
    /// environment is deleted. A service whose command fails fails the run, quoting their
    /// output.
    fn services(&self, id: &EnvironmentId, deadline: Option<Instant>) -> Step<Services> {
        let ops = &self.ops;
        let mut services = Services(Vec::new());
        let log = ops.layout.folder().join(SERVICES_FILE);
        let total = ops.spec.services.len();
        for (index, command) in ops.spec.services.iter().enumerate() {
            let number = index + 1;
            let left = ops.left(deadline)?;
            let request = ExecRequest {
                argv: scripts::service(
                    ops.cli.secret(),
                    relative(&log),
                    relative(&ops.start),
                    command,
                ),
                cwd: Some("/".into()),
                env: ops.env.clone(),
                // It runs for the CLI's whole timeout too.
                timeout_seconds: whole_seconds(left.saturating_add(ops.spec.timeout))
                    .clamp(1, ops.lifetime),
                stdin: false,
            };
            let running = match ops
                .provider
                .start_within(id, &request, left, &|| ops.cancelled())
            {
                Ok(running) => Arc::new(running),
                Err(_) if ops.cancelled() => return Err(Stop::Ended(Ended::Cancelled)),
                Err(_) if late(deadline) => return Err(Stop::Ended(Ended::TimedOut)),
                Err(error) => {
                    return Err(Failure::setup(format!("start service {number}"), error).into());
                }
            };
            // Its step prints only `ready`, once its command has returned; the rest of what
            // comes back is dropped unread.
            let (ready, returned) = mpsc::channel();
            let reader = std::thread::spawn({
                let running = Arc::clone(&running);
                move || {
                    let mut ready = Some(ready);
                    while let Some((stream, data)) = running.next() {
                        if stream == Stream::Stdout && !data.is_empty() {
                            ready.take().map(|ready| ready.send(()));
                        }
                    }
                }
            });
            loop {
                match returned.recv_timeout(POLL) {
                    Ok(()) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let _ = reader.join();
                        let exited = match Arc::try_unwrap(running).map(Running::wait) {
                            Ok(Ok(code)) => format!("service {number} of {total} exited {code}"),
                            Ok(Err(error)) => {
                                return Err(
                                    Failure::setup(format!("run service {number}"), error).into()
                                );
                            }
                            Err(_) => format!("service {number} of {total} ended"),
                        };
                        let exited = format!("{exited} before its command returned");
                        return Err(ops.failed_with_output(id, &log, &exited, "services"));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let over = late(deadline);
                if ops.cancelled() || over {
                    let _ = running.cancel();
                    return Err(Stop::Ended(match over {
                        true => Ended::TimedOut,
                        false => Ended::Cancelled,
                    }));
                }
            }
            services.0.push(running);
        }
        Ok(services)
    }

    /// Checks, in environment `id`, what eevee can't see from here
    /// ([`START_CHECK`](scripts::START_CHECK)): when the CLI starts in the snapshot, the start
    /// folder and the folders above it up to the snapshot's; after before commands, which may
    /// have changed the run's own workdir, that folder and the run's folder above it, and whether
    /// it is still empty for a CLI that needs it so; in either, the CLI's project config in them,
    /// and its answer file. Only the step's exit code is read.
    fn check_start(&self, id: &EnvironmentId, deadline: Option<Instant>) -> Step<()> {
        let ops = &self.ops;
        let snapshot = Path::new(SNAPSHOT_FOLDER);
        let before = !ops.spec.before.is_empty() || !ops.spec.services.is_empty();
        // In the product's own environment an earlier run's answer may be there too, wherever
        // it is.
        let answer = (self.line.answer_file.as_ref())
            .filter(|file| before || file.starts_with(snapshot) || self.existing.is_some());
        let top = match (self.check_start, before) {
            (true, _) => Some(snapshot.to_path_buf()),
            (false, true) => Some(ops.layout.root.clone()),
            (false, false) => None,
        };
        if top.is_none() && answer.is_none() {
            return Ok(());
        }
        if ops.cancelled() {
            return Err(Stop::Ended(Ended::Cancelled));
        }
        if late(deadline) {
            return Err(Stop::Ended(Ended::TimedOut));
        }
        let level = ops.spec.profile.level;
        // A Claude session loads no settings files with only eevee's own flags; flags of the
        // product's own could load them after all, so such a session is checked as a run.
        let session = self.agent_session
            && ops.spec.profile.settings == Settings::None
            && match &ops.spec.agent {
                Agent::Claude { options, .. } => options.extra_args_unchecked.is_empty(),
                _ => false,
            };
        let names = project_names(ops.cli, level, session);
        let empty = top.is_some() && needs_empty(ops.cli, level);
        let check = Script::new(
            "start-check",
            scripts::start_check(
                ops.cli.secret(),
                top.as_deref().map(relative).unwrap_or_default(),
                match top {
                    Some(_) => relative(&ops.start),
                    None => String::new(),
                },
                answer.map(|file| relative(file)).unwrap_or_default(),
                empty,
                &names,
            ),
        );
        let name = ops.cli.binary();
        let start = ops.start.display();
        let top = top.unwrap_or_default();
        let top = top.display();
        let refuse = |message: String| -> Step<()> { Err(Failure::Final(refused(message)).into()) };
        let failed = |why: String| {
            Error::new(
                Kind::Failed,
                format!("{name}'s start folder couldn't be checked: {why}"),
            )
        };
        // Its output is dropped unread: only its exit code says what it found.
        let code = ops.script_step(
            id,
            check,
            deadline,
            "the start folder's check",
            &failed,
            |_, _| {},
        )?;
        match StartCheck::of(code, names.len()) {
            StartCheck::Clear => Ok(()),
            StartCheck::NotAFolder => refuse(format!(
                "{name} can't start in {start}: it isn't a folder in the environment"
            )),
            StartCheck::Link => refuse(format!(
                "{name} can't start in {start}: it, or a folder above it in {top}, is a link, \
                 so what would load from it can't be checked"
            )),
            StartCheck::Answer => refuse(format!(
                "{name}'s answer file {} is already in the environment, where an earlier run's \
                 answer could become this one's",
                answer
                    .map(|file| file.display().to_string())
                    .unwrap_or_default()
            )),
            StartCheck::NotEmpty => refuse(format!(
                "{name}'s level {} needs an empty workdir, since it can't turn its reading tools \
                 off, and the before commands or services left files in {start}",
                level.name()
            )),
            StartCheck::Config(index) => refuse(format!(
                "{name} can't keep settings: none under project config in the environment: {} \
                 in {start} or a folder above it up to {top} would load, or a folder on the way \
                 to it is a link",
                names[index]
            )),
            StartCheck::Failed(code) => {
                Err(Failure::Final(failed(format!("the check exited {code}"))).into())
            }
        }
    }

    /// Readies, in environment `id`, the user a session's agent runs as
    /// ([`user::AGENT_SETUP`]): checks that eevee's steps there are root and that the agent's
    /// user can't reach their processes, then gives it the run's folders, the snapshot's, and the
    /// bridges' sockets.
    /// Bounded by the setup's `deadline`, not a step's minute, as the `chown` walks every file
    /// of the snapshot. Only the step's exit code is read.
    pub(super) fn agent_user(
        &self,
        id: &EnvironmentId,
        placement: &ProviderPlacement,
        deadline: Option<Instant>,
    ) -> Step<()> {
        let ops = &self.ops;
        let mut paths = vec![relative(&ops.layout.root)];
        if placement.from_snapshot.is_some() {
            paths.push(relative(Path::new(SNAPSHOT_FOLDER)));
        }
        // Not the mounts: one at a folder root's steps run programs from would become the
        // agent's.
        paths.extend(
            (ops.spec.additions.sockets.iter())
                .map(|socket| socket.env_path.trim_start_matches('/').to_string()),
        );
        let until =
            deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(step_seconds()));
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Stop::Ended(Ended::TimedOut));
        }
        // The agent's variables, so the check finds the `perl` and `setpriv` its command will.
        let step = ExecRequest {
            argv: user::setup_command(ops.cli.secret(), &paths),
            cwd: Some("/".into()),
            env: step_env("agent-setup", ops.env.clone()),
            timeout_seconds: (left.as_secs_f64().ceil() as u64).max(1),
            stdin: false,
        };
        let name = ops.cli.binary();
        let failed = |why: String| -> Step<()> {
            Err(Failure::Final(Error::new(
                Kind::Failed,
                format!("{name}'s agent user {why}"),
            ))
            .into())
        };
        // Its output is dropped unread: only its exit code says what it found.
        match ops.command(id, &step, Vec::new(), Some(until), &mut None, |_, _| {}) {
            Ok(Command::Exited(code)) => match user::setup_result(code) {
                Ok(()) => Ok(()),
                Err(user::Unready::Refused(why)) => Err(Failure::Final(refused(format!(
                    "{name}'s session on a provider runs its agent as a user of its own (uid {}), \
                     so it can't reach the redactor that its output passes: {why}",
                    user::AGENT_ID
                )))
                .into()),
                Err(user::Unready::Unowned) => failed(format!(
                    "couldn't be given its folders there: chown of {} failed",
                    paths.join(", ")
                )),
                Err(user::Unready::Failed) => {
                    failed(format!("couldn't be readied: the step exited {code}"))
                }
            },
            // The `chown` walks every file of the snapshot: say so, as a larger setup_timeout
            // is what helps.
            Ok(Command::TimedOut) => Err(Failure::Final(Error::new(
                Kind::Timeout,
                format!(
                    "{name}'s setup on the provider timed out after {}s (its setup_timeout) \
                     while giving the agent's user its folders and the snapshot (chown -R, \
                     about 5 s per 100,000 files); raise setup_timeout for a larger snapshot",
                    self.setup_timeout.as_secs_f64()
                ),
            ))
            .into()),
            Ok(Command::Cancelled) => Err(Stop::Ended(Ended::Cancelled)),
            Err((step, error)) => {
                Err(Failure::setup(format!("{step} the agent user's setup"), error).into())
            }
        }
    }

    /// Which of `paths` (relative to `/`) are in environment `id` already, before the run.
    fn existing_files(
        &self,
        id: &EnvironmentId,
        paths: &[String],
        deadline: Option<Instant>,
    ) -> Step<Vec<String>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let failed = |why: String| {
            Error::new(
                Kind::Failed,
                format!(
                    "couldn't list the run's outputs already in the product's environment: {why}"
                ),
            )
        };
        let listed = Arc::new(Mutex::new(Vec::new()));
        let list = Script::new("existing-outputs", scripts::existing_outputs(paths));
        let code = {
            let listed = Arc::clone(&listed);
            self.ops.script_step(
                id,
                list,
                deadline,
                "the listing of the outputs already there",
                &failed,
                move |stream, data| {
                    if stream == Stream::Stdout {
                        listed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend_from_slice(&data);
                    }
                },
            )?
        };
        if code != 0 {
            return Err(Failure::Final(failed(format!("the step exited {code}"))).into());
        }
        let listed = listed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(String::from_utf8_lossy(&listed)
            .lines()
            .filter(|line| paths.iter().any(|p| p == line))
            .map(str::to_string)
            .collect())
    }

    /// The run's error when its setup ran past its setup timeout, before the CLI started.
    pub(super) fn setup_timed_out(&self) -> Error {
        Error::new(
            Kind::Timeout,
            format!(
                "{}'s setup on the provider timed out after {}s (its setup_timeout), before it \
                 started: creating its environment, writing its login, putting its files, \
                 starting its socket bridges, and running its before commands (transcript in {})",
                self.ops.cli.binary(),
                self.setup_timeout.as_secs_f64(),
                self.folder.display()
            ),
        )
    }

    fn login_failed(&self, why: &str) -> Error {
        Error::new(
            Kind::Failed,
            format!(
                "{}'s login couldn't be written from the provider's secret {}: {why}",
                self.ops.cli.binary(),
                self.ops.cli.secret()
            ),
        )
    }

    /// Creates the run's environment on a thread of its own, holding the provider, and waits
    /// for it until `deadline` or a cancel: `None` when it stopped waiting first. A create
    /// given up on goes on there, and its environment is deleted once its id comes; one the
    /// provider never answers (it has `create`'s deadline, 10 minutes by default) leaves any
    /// environment it made to its lifetime.
    fn create(
        &self,
        request: &CreateRequest,
        deadline: Option<Instant>,
    ) -> Result<Option<EnvironmentId>, SandboxError> {
        let ops = &self.ops;
        // Set, under its lock, once the run stops waiting: the thread then deletes what comes.
        let abandoned = Arc::new(Mutex::new(false));
        let (send, created) = mpsc::channel();
        std::thread::spawn({
            let provider = Arc::clone(ops.provider);
            let request = request.clone();
            let abandoned = Arc::clone(&abandoned);
            move || {
                let result = provider.create(&request);
                let abandoned = abandoned.lock().unwrap_or_else(|e| e.into_inner());
                match (*abandoned, result) {
                    (false, result) => {
                        let _ = send.send(result);
                    }
                    (true, Ok(id)) => {
                        drop(abandoned);
                        let _ = provider.delete(&id);
                    }
                    (true, Err(_)) => {}
                }
            }
        });
        loop {
            match created.recv_timeout(POLL) {
                Ok(result) => return result.map(Some),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SandboxError {
                        kind: ErrorKind::Provider,
                        message: "the thread waiting for create ended without its answer".into(),
                        retry_after_seconds: None,
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if ops.cancelled() || late(deadline) {
                *abandoned.lock().unwrap_or_else(|e| e.into_inner()) = true;
                // An answer that came just before is this run's to delete.
                if let Ok(Ok(id)) = created.try_recv() {
                    drop(Environment::new(
                        Arc::clone(ops.provider),
                        id,
                        Arc::clone(&ops.notes),
                        ops.cancel,
                        deadline,
                        None,
                    ));
                }
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_check_looks_for_devins_own_config_only_below_full() {
        // At full Devin runs every call but those the deny rules name, which nothing in
        // `.devin/` overrides, and its config turns the other tools' imports off.
        assert!(project_names(Cli::Devin, Level::Full, false).is_empty());
        for level in [Level::ReadOnly, Level::Auto, Level::Ask] {
            assert_eq!(
                project_names(Cli::Devin, level, false),
                [".devin"],
                "{level:?}"
            );
        }
        let none = project_names(Cli::Devin, Level::None, false);
        assert!(
            none.contains(&".devin") && none.contains(&".mcp.json"),
            "{none:?}"
        );
        // The other CLIs' lists don't change at full.
        assert_eq!(
            project_names(Cli::Codex, Level::Full, false),
            [".codex/config.toml"]
        );
        assert_eq!(
            project_names(Cli::Claude, Level::Full, false),
            [".claude/settings.json", ".claude/settings.local.json"]
        );
    }

    #[test]
    fn the_start_check_looks_for_claudes_settings_only_where_they_load() {
        // run_once at a level with tools loads the project's settings
        // (`--setting-sources project`); a session (`--setting-sources=`) and safe mode don't.
        for level in [Level::ReadOnly, Level::Auto, Level::Full] {
            assert_eq!(
                project_names(Cli::Claude, level, false),
                [".claude/settings.json", ".claude/settings.local.json"],
                "{level:?}"
            );
        }
        assert!(project_names(Cli::Claude, Level::None, false).is_empty());
        for level in [Level::Ask, Level::Auto, Level::Full] {
            assert!(
                project_names(Cli::Claude, level, true).is_empty(),
                "{level:?}"
            );
        }
        // Codex's and Devin's sessions load what their runs do.
        for level in [Level::Ask, Level::Auto, Level::Full] {
            assert_eq!(
                project_names(Cli::Codex, level, true),
                project_names(Cli::Codex, level, false)
            );
            assert_eq!(
                project_names(Cli::Devin, level, true),
                project_names(Cli::Devin, level, false)
            );
        }
    }
}
