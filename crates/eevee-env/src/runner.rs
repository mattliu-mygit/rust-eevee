//! Running a repository's environments on a provider: the setup environment that makes a
//! snapshot, and the work environment, one sandbox that work runs in, made from a snapshot.
//!
//! A [`Runner`] holds a started provider, the repository's environment file, the folder its
//! snapshots keep (the root, such as `/workspace`), and the product's [`Hooks`]. Everything the
//! runner creates carries the labels the hooks give for its [`Role`], and the hooks hear of each
//! environment as it is created and deleted, so the product can record them for its own cleanup;
//! they say when to stop, free room when the provider has none for a snapshot, and take the
//! runner's progress lines and timings.
//!
//! - [`Runner::prepare`] makes a snapshot ([`Prepare`]): it creates the setup environment from the
//!   image or from a snapshot (a dependency store's, to top it up), puts what the product gives
//!   in parts, runs its checkout command, reads the image's `PATH`, runs the setup with the
//!   secrets the product made just before it ([`crate::prepare::SETUP_RUN`]), runs the product's
//!   commands after it (such as archiving a store's folders), checks that no secret is left, and
//!   snapshots; then runs the file's teardown command and deletes the environment, however it
//!   ended.
//! - [`Runner::ask`] starts creating a work environment on a thread of its own, before the product
//!   knows it will use it, and [`Runner::open`] opens one ([`Open`]): it takes an environment
//!   asked for, or creates one, then readies it, running the product's checkout and the file's
//!   `start` command side by side. A `start` command can be held running ([`Sandbox::held`]), so
//!   what it leaves running, such as a database, lasts as long as the sandbox and ends with it.
//! - [`Runner::env`] gives the commands of an environment already made, such as a sandbox opened
//!   earlier and used again after a pause: [`Env::run`], [`Env::put_parts`], and the start
//!   command. Several runs share one sandbox through its id.
//! - [`Runner::teardown`], [`Runner::delete`], and [`Runner::sweep`] end what the runner made; the
//!   last deletes every environment the provider lists with the labels given.
//!
//! Everything blocks; the runner starts threads only to create and open a sandbox while the
//! product goes on, and to feed a command's input.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, Running};
use eevee_sandbox::error::{Error as SandboxError, ErrorKind};
use eevee_sandbox::types::{
    CreateRequest, EnvironmentDefinition, EnvironmentId, ExecRequest, Network, SnapshotId, Stream,
};

use crate::file::EnvironmentFile;
use crate::prepare;
use crate::secrets::Minted;

/// An environment's labels.
pub type Labels = BTreeMap<String, String>;

pub use eevee_sandbox::parts::{PUT_PART, part_tar};
/// The waits before each retry of a create the provider answered `no_response`, as CoreWeave does
/// when a sandbox didn't reach running in time or its API was briefly unavailable. A retry sends
/// the same idempotency key, so it gets back the environment the failed create made, if any.
pub const CREATE_RETRY_WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(15)];
/// How long the start command may take, and a sandbox's checkout, unless [`Runner::start_limit`]
/// says otherwise.
pub const START_LIMIT: Duration = Duration::from_secs(10 * 60);
/// What of the setup's time is left for reading its output back once its command ends.
const SETUP_RESERVE: Duration = Duration::from_secs(30);
/// The most of the setup's standard output [`Prepared::shown`] holds.
const SETUP_SHOWN: usize = 4096;
/// How long a held start command may take to start.
const START_ASK: Duration = Duration::from_secs(60);

/// The file's `start` command, run in the root as `sh -c START sh <start>`: what it leaves
/// running, such as a database, keeps running, and its output goes to a file, of which the last
/// lines are printed when it fails.
const START: &str = r#"log=$(mktemp) || exit 125
eval "$1" </dev/null >"$log" 2>&1
status=$?
[ "$status" = 0 ] || tail -c 2000 "$log"
rm -f "$log"
exit $status"#;
/// What a held start command prints once the start command has run.
const STARTED: &str = "eevee-env-start-command-ran";

/// What an environment the runner creates is for, which the product's labels may name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The setup environment, which [`Runner::prepare`] snapshots and deletes.
    Setup,
    /// A sandbox work runs in, from [`Runner::ask`] and [`Runner::open`].
    Work,
}

/// What the product tells the runner, and hears from it.
pub trait Hooks: Send + Sync {
    /// The labels of an environment the runner creates for role; the provider lists them by
    /// these, as [`Runner::sweep`] does.
    fn labels(&self, role: Role) -> Labels;
    /// Whether to stop now, such as when the product's user stopped the work: a command running
    /// is cancelled, a create waits no more, and the runner gives back [`Failure::Stopped`].
    fn stopped(&self) -> bool;
    /// Environment id, for role, exists now, until [`Hooks::deleted`] says otherwise: record it,
    /// so a cleanup after a crash finds it.
    fn created(&self, id: &EnvironmentId, role: Role);
    /// The runner deleted environment id, or, with an error, couldn't, which leaves it recorded.
    /// A provider that no longer knows it counts as deleted.
    fn deleted(&self, id: &EnvironmentId, result: Result<(), &SandboxError>);
    /// [`Runner::prepare`] made this snapshot, which outlives the setup environment: record it,
    /// before the teardown and the delete.
    fn snapshotted(&self, _made: &Prepared) {}
    /// The provider had no room for a snapshot of about needed bytes, when measured, and answered
    /// error: delete the product's snapshots that nothing needs, saying what was done. The
    /// snapshot is tried once more after.
    fn make_room(&self, _error: &SandboxError, _needed: Option<u64>) {}
    /// The file's teardown command ran in environment id, and exited so or failed.
    fn tore_down(&self, _id: &EnvironmentId, _result: Result<i32, &Failure>) {}
    /// A line for the product's log, such as a create the runner tries again.
    fn say(&self, line: &str);
    /// Step began now, such as `sandbox_asked`.
    fn began(&self, _step: &str) {}
    /// Step took since `since` until now, such as `setup_create`. The steps: `setup_create`,
    /// `setup_checkouts`, `setup_command`, `setup_archive_and_check`, `setup_snapshot`,
    /// `sandbox_create`, and `sandbox_ready`.
    fn took(&self, _step: &str, _since: Instant) {}
}

/// Why something the runner did failed.
#[derive(Debug)]
pub enum Failure {
    /// [`Hooks::stopped`] said to stop.
    Stopped,
    /// Doing what didn't end by deadline, the one the call was given or a command's own, such as
    /// the checkout's limit.
    Time { doing: String, deadline: Instant },
    /// The provider failed doing what, such as `create the setup environment`.
    Provider { doing: String, error: SandboxError },
    /// A command of stage's exited with code, having printed this.
    Exited {
        stage: Stage,
        code: i32,
        printed: String,
    },
    /// The setup left these secrets' values in these files, relative to the root: a secret's
    /// name and a file each.
    SecretsLeft(Vec<(String, String)>),
    /// Something on the product's machine, such as building a tar.
    Local(String),
}

/// Which command of [`Runner::prepare`]'s exited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The checkout command.
    Checkout,
    /// The setup.
    Setup,
    /// A command run after the setup, doing what.
    After(String),
}

impl Failure {
    /// Whether the provider had no room (`quota`).
    pub fn quota(&self) -> bool {
        matches!(self, Failure::Provider { error, .. } if error.kind == ErrorKind::Quota)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Stopped => write!(f, "stopped"),
            Failure::Time { doing, .. } => write!(f, "didn't {doing} in time"),
            Failure::Provider { doing, error } => {
                write!(f, "the provider couldn't {doing}: {error}")
            }
            Failure::Exited {
                stage,
                code,
                printed,
            } => {
                let what = match stage {
                    Stage::Checkout => "the checkout".to_string(),
                    Stage::Setup => "the setup".to_string(),
                    Stage::After(doing) => format!("the command to {doing}"),
                };
                write!(f, "{what} exited {code}: {}", printed.trim())
            }
            Failure::SecretsLeft(found) => {
                let found: Vec<String> = found
                    .iter()
                    .map(|(name, file)| format!("{file} holds the value of {name}"))
                    .collect();
                write!(
                    f,
                    "the setup left secrets' values behind: {}",
                    found.join("; ")
                )
            }
            Failure::Local(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for Failure {}

/// A command to run in an environment: its arguments, its folder (the root unless it says), its
/// variables, and what goes on its input, which closes after.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub input: Vec<u8>,
}

impl Command {
    pub fn new(argv: Vec<String>) -> Command {
        Command {
            argv,
            ..Command::default()
        }
    }

    /// `sh -c script sh args...`.
    pub fn sh<I, S>(script: &str, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut argv = vec!["sh".into(), "-c".into(), script.into(), "sh".into()];
        argv.extend(args.into_iter().map(Into::into));
        Command::new(argv)
    }

    pub fn cwd(mut self, cwd: impl Into<String>) -> Command {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, env: impl IntoIterator<Item = (String, String)>) -> Command {
        self.env.extend(env);
        self
    }

    pub fn input(mut self, input: Vec<u8>) -> Command {
        self.input = input;
        self
    }

    /// The command run without the variables in unset, through `env -u`, such as a login's
    /// secret that the sandbox holds for an agent but its other commands go without. No `--`,
    /// which BSD env takes for the program: a program's path holds no `=`.
    pub fn without(mut self, unset: &[String]) -> Command {
        if !unset.is_empty() {
            let mut argv = vec!["env".to_string()];
            for name in unset {
                argv.extend(["-u".to_string(), name.clone()]);
            }
            argv.append(&mut self.argv);
            self.argv = argv;
        }
        self
    }
}

/// Bytes to put in an environment at folder `at`, in parts named `part-NNNN`, which sort in
/// order, such as a repository's tar, which a checkout joins; doing names the put in a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Put {
    pub at: String,
    pub bytes: Vec<u8>,
    pub doing: String,
}

/// A checkout command, doing what in a failure's words, within limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    pub command: Command,
    pub doing: String,
    pub limit: Duration,
}

/// What [`Runner::prepare`] makes the snapshot from.
pub struct Prepare<'a> {
    /// The snapshot the setup environment starts from, such as a dependency store's to top up; the
    /// image's alone when None.
    pub from: Option<SnapshotId>,
    /// The create's idempotency key.
    pub key: String,
    /// How long the setup environment may live, which the provider enforces.
    pub lifetime: Duration,
    /// When the setup must have snapshotted.
    pub deadline: Instant,
    /// What goes in first.
    pub puts: Vec<Put>,
    /// The checkout command, within its limit and the deadline, failing as [`Stage::Checkout`].
    pub checkout: Option<Checkout>,
    /// The setup's script and what makes its secrets on the product's machine, just before it
    /// runs: None runs no setup, and the environment holds no provider secret.
    pub setup: Option<(String, &'a dyn Fn() -> Minted)>,
    /// Commands run after the setup, before the check for secrets left, each doing what: one with
    /// `true` fails the prepare when it exits other than 0, one with `false` only has its output
    /// noted.
    pub after: Vec<(Command, String, bool)>,
    /// Whether to measure the root's size before the snapshot ([`Prepared::bytes`]).
    pub measure: bool,
    /// Takes the setup's newest line about every second while it prints.
    pub noted: &'a dyn Fn(&str),
    /// Takes the setup's log, each secret's value replaced, once it ends, even when it failed.
    pub logged: &'a dyn Fn(&str),
}

/// What [`Runner::prepare`] made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    pub snapshot: SnapshotId,
    /// The image's `PATH`, as the setup environment had it, which an environment from the
    /// snapshot may need, since a snapshot keeps files, not variables.
    pub path: String,
    /// The root's size in bytes, when measured.
    pub bytes: Option<u64>,
    /// The start of what the setup printed on its standard output, trimmed; empty for none.
    pub shown: String,
    /// How long the setup took, when one ran.
    pub setup_took: Option<Duration>,
}

/// A work environment's request ([`Runner::work_request`]).
pub struct Work {
    /// The snapshot it starts from, such as a store's; the image's alone when None, as for a
    /// repository with no store, whose checkout and setup the product runs in it.
    pub from: Option<SnapshotId>,
    /// The hosts it reaches besides the file's `work_network`.
    pub hosts: Vec<String>,
    /// The provider's secrets it holds, such as an agent's login.
    pub secrets: Vec<String>,
    pub lifetime: Duration,
    pub key: String,
}

/// Whether [`Runner::open`] runs the file's `start` command, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// It doesn't run.
    None,
    /// It runs to its end ([`Env::run_start`]).
    Run,
    /// It is held running ([`Env::start_held`]) where the provider keeps a command's input open,
    /// so what it leaves running lasts as long as the sandbox; elsewhere it runs to its end.
    Hold,
}

/// How [`Runner::open`] readies a sandbox.
pub struct Open {
    pub request: CreateRequest,
    /// What goes in before the checkout runs.
    pub puts: Vec<Put>,
    /// The checkout command, what it is in a failure's words, such as `the checkout`, and its
    /// limit.
    pub checkout: Option<Checkout>,
    /// The file's `start` command, run beside the checkout.
    pub start: Start,
    /// The variables the checkout, the start command, and the teardown go without.
    pub unset: Vec<String>,
    /// When to stop creating it.
    pub deadline: Instant,
    /// What the sandbox is in a failure's and a retry's words, such as `the sandbox`.
    pub what: String,
}

/// A sandbox [`Runner::ask`] asked for: the snapshot it is from, when it was asked for, and the
/// thread creating it.
pub struct Asked {
    pub from: Option<SnapshotId>,
    pub since: Instant,
    creating: JoinHandle<Result<EnvironmentId, String>>,
}

impl Asked {
    /// Deletes the sandbox once its create ends, on a thread the caller may wait for.
    pub fn discard(self, runner: &Arc<Runner>) -> JoinHandle<()> {
        let runner = Arc::clone(runner);
        std::thread::spawn(move || {
            if let Ok(Ok(id)) = self.creating.join() {
                runner.delete(&id);
            }
        })
    }
}

/// A sandbox [`Runner::open`] is opening.
pub struct Opening(JoinHandle<Result<Sandbox, String>>);

impl Opening {
    /// The sandbox, once it opened, or why it didn't: a sandbox that failed to ready is deleted.
    pub fn wait(self) -> Result<Sandbox, String> {
        self.0
            .join()
            .unwrap_or_else(|_| Err("the thread opening the sandbox panicked".into()))
    }
}

/// An open sandbox: its id, and the start command, held running until [`Sandbox::release`] or
/// the sandbox's delete, or None when it ran to its end or there is none.
pub struct Sandbox {
    pub id: EnvironmentId,
    pub held: Option<Running>,
    /// The variables its commands go without.
    pub unset: Vec<String>,
}

impl Sandbox {
    /// Ends the held start command, and with it what the start command left running.
    pub fn release(&mut self) {
        if let Some(held) = self.held.take() {
            let _ = held.cancel();
        }
    }
}

/// A provider's environments for one repository's work.
pub struct Runner {
    provider: Arc<Provider>,
    name: String,
    file: EnvironmentFile,
    root: String,
    hooks: Arc<dyn Hooks>,
    part: usize,
    waits: Vec<Duration>,
    start_limit: Duration,
}

impl Runner {
    /// The runner of provider, named name in the product's config, for the repository whose
    /// environment file is file, with root the folder its snapshots keep, such as `/workspace`.
    pub fn new(
        provider: Arc<Provider>,
        name: impl Into<String>,
        file: EnvironmentFile,
        root: impl Into<String>,
        hooks: Arc<dyn Hooks>,
    ) -> Runner {
        Runner {
            provider,
            name: name.into(),
            file,
            root: root.into(),
            hooks,
            part: PUT_PART,
            waits: CREATE_RETRY_WAITS.to_vec(),
            start_limit: START_LIMIT,
        }
    }

    /// Puts bytes in parts of at most bytes, less than [`PUT_PART`], such as a test's.
    pub fn part_size(mut self, bytes: usize) -> Runner {
        self.part = bytes.clamp(1, PUT_PART);
        self
    }

    /// Waits these before retrying a create, such as a test's shorter ones.
    pub fn retry_waits(mut self, waits: Vec<Duration>) -> Runner {
        self.waits = waits;
        self
    }

    /// How long the start command may take, and a sandbox's checkout by default.
    pub fn start_limit(mut self, limit: Duration) -> Runner {
        self.start_limit = limit;
        self
    }

    pub fn provider(&self) -> &Arc<Provider> {
        &self.provider
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn file(&self) -> &EnvironmentFile {
        &self.file
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn hooks(&self) -> &Arc<dyn Hooks> {
        &self.hooks
    }

    /// The size of the parts [`Env::put_parts`] puts.
    pub fn part(&self) -> usize {
        self.part
    }

    /// Whether to stop: the hooks say so, or deadline passed.
    pub fn stopping(&self, deadline: Instant) -> bool {
        self.hooks.stopped() || Instant::now() >= deadline
    }

    /// Creates the environment request asks for, for what (such as `the setup`), retrying a
    /// `no_response` after each of the waits, saying so, unless the hooks say to stop, deadline
    /// passes, or the provider's connection has closed; tells the hooks of it. Returns the last
    /// error.
    pub fn create(
        &self,
        request: &CreateRequest,
        role: Role,
        what: &str,
        deadline: Instant,
    ) -> Result<EnvironmentId, SandboxError> {
        let mut waits = self.waits.iter();
        loop {
            let e = match self.provider.create(request) {
                Ok(id) => {
                    self.hooks.created(&id, role);
                    return Ok(id);
                }
                Err(e) => e,
            };
            let Some(wait) = waits.next() else {
                return Err(e);
            };
            if e.kind != ErrorKind::NoResponse || self.provider.is_closed() {
                return Err(e);
            }
            self.hooks.say(&format!(
                "the provider didn't start {what}'s environment ({e}); trying again in {} seconds",
                wait.as_secs()
            ));
            let until = Instant::now() + *wait;
            while Instant::now() < until {
                if self.stopping(deadline) {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if self.stopping(deadline) {
                return Err(e);
            }
        }
    }

    /// The commands of environment id, which what names in a failure's words, such as `the
    /// setup environment`.
    pub fn env(&self, id: &EnvironmentId, what: &str) -> Env<'_> {
        Env {
            runner: self,
            id: id.clone(),
            what: what.to_string(),
            abandoned: None,
        }
    }

    /// Deletes environment id, telling the hooks how it went.
    pub fn delete(&self, id: &EnvironmentId) {
        match self.provider.delete(id) {
            Err(e) if e.kind != ErrorKind::NotFound => self.hooks.deleted(id, Err(&e)),
            _ => self.hooks.deleted(id, Ok(())),
        }
    }

    /// Deletes every environment the provider lists with labels, such as all of one job's.
    pub fn sweep(&self, labels: &Labels) -> Result<(), SandboxError> {
        for listed in self.provider.list(labels)? {
            self.delete(&listed.id);
        }
        Ok(())
    }

    /// Runs the file's teardown command, if any, in the root of environment id, without the
    /// variables in unset, within limit, telling the hooks how it ended.
    pub fn teardown(&self, id: &EnvironmentId, unset: &[String], limit: Duration) {
        let Some(teardown) = &self.file.teardown else {
            return;
        };
        let command = Command::sh(teardown, Vec::<String>::new()).without(unset);
        let ran = self.env(id, "the environment").run(
            &command,
            Instant::now() + limit,
            "end the repo's teardown command",
            &mut |_, _| {},
        );
        self.hooks.tore_down(id, ran.as_ref().map(|c| *c));
    }

    /// The setup environment's request.
    fn setup_request(&self, prepare: &Prepare) -> CreateRequest {
        CreateRequest {
            definition: EnvironmentDefinition {
                image: self.file.image.clone(),
                install: None,
                workdir: self.root.clone(),
                resources: self.file.resources.clone(),
                lifetime_seconds: prepare.lifetime.as_secs(),
                network: self.file.setup_network.clone(),
                // The setup's secrets go only where it runs.
                secrets: match prepare.setup {
                    Some(_) => self
                        .file
                        .provider_secrets()
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    None => vec![],
                },
                services: None,
            },
            labels: self.hooks.labels(Role::Setup),
            idempotency_key: prepare.key.clone(),
            from_snapshot: prepare.from.clone(),
        }
    }

    /// Makes a snapshot as [`Prepare`] says, then runs the file's teardown command, unless the
    /// hooks say to stop, and deletes the setup environment, however it ended.
    pub fn prepare(&self, prepare: Prepare) -> Result<Prepared, Failure> {
        let deadline = prepare.deadline;
        let request = self.setup_request(&prepare);
        let since = Instant::now();
        let id = self
            .create(&request, Role::Setup, "the setup", deadline)
            .map_err(|e| self.failed(e, deadline, "create the setup environment"))?;
        self.hooks.took("setup_create", since);
        let made = self.set_up(&id, &prepare);
        if let Ok(made) = &made {
            self.hooks.snapshotted(made);
        }
        // However the setup ended, its environment, with the setup's secrets, goes now, after the
        // teardown command but for a stop, which leaves no time for it.
        if !self.hooks.stopped() {
            self.teardown(&id, &[], TEARDOWN_LIMIT);
        }
        self.delete(&id);
        made
    }

    /// The error of a call the runner made, before deadline: a stop, the time, or the
    /// provider's own, doing what.
    fn failed(&self, e: SandboxError, deadline: Instant, doing: &str) -> Failure {
        if self.hooks.stopped() {
            Failure::Stopped
        } else if Instant::now() >= deadline {
            Failure::Time {
                doing: doing.to_string(),
                deadline,
            }
        } else {
            Failure::Provider {
                doing: doing.to_string(),
                error: e,
            }
        }
    }

    fn set_up(&self, id: &EnvironmentId, prepare: &Prepare) -> Result<Prepared, Failure> {
        let deadline = prepare.deadline;
        let env = self.env(id, "the setup environment");
        let since = Instant::now();
        for put in &prepare.puts {
            env.put_parts(&put.at, &put.bytes, deadline, &put.doing)?;
        }
        if let Some(checkout) = &prepare.checkout {
            let (code, printed) = env.printed(
                &checkout.command,
                deadline.min(Instant::now() + checkout.limit),
                &checkout.doing,
            )?;
            if code != 0 {
                return Err(Failure::Exited {
                    stage: Stage::Checkout,
                    code,
                    printed,
                });
            }
        }
        self.hooks.took("setup_checkouts", since);
        let mut path = Vec::new();
        env.run(
            &Command::sh("printf %s \"$PATH\"", Vec::<String>::new()),
            deadline,
            "read the image's PATH",
            &mut |stream, data| {
                if stream == Stream::Stdout {
                    path.extend_from_slice(data)
                }
            },
        )?;
        let path = String::from_utf8_lossy(&path).into_owned();
        let (mut shown, mut minted, mut setup_took) = (String::new(), None, None);
        if let Some((script, mint)) = &prepare.setup {
            let made = mint();
            let started = Instant::now();
            shown = self.run_setup(&env, script, &made, prepare)?;
            setup_took = Some(started.elapsed());
            minted = Some(made);
            self.hooks.took("setup_command", started);
        }
        let since = Instant::now();
        for (command, doing, check) in &prepare.after {
            let (code, printed) = env.printed(command, deadline, doing)?;
            if !check {
                (prepare.noted)(printed.trim());
            } else if code != 0 {
                return Err(Failure::Exited {
                    stage: Stage::After(doing.clone()),
                    code,
                    printed,
                });
            }
        }
        if let Some(minted) = &minted {
            self.check_secrets(&env, minted, deadline)?;
        }
        self.hooks.took("setup_archive_and_check", since);
        let since = Instant::now();
        let bytes = match prepare.measure {
            true => Some(env.measure(deadline)?),
            false => None,
        };
        let snapshot = match self.provider.snapshot(id) {
            Err(e) if e.kind == ErrorKind::Quota => {
                self.hooks.make_room(&e, bytes.filter(|&b| b > 0));
                self.provider.snapshot(id)
            }
            other => other,
        }
        .map_err(|e| self.failed(e, deadline, "snapshot the setup environment"))?;
        self.hooks.took("setup_snapshot", since);
        Ok(Prepared {
            snapshot,
            path,
            bytes,
            shown,
            setup_took,
        })
    }

    /// Runs the setup script in the root of env until the deadline, less what reading its output
    /// back takes, with the secrets made on its input ([`prepare::SETUP_RUN`]), giving noted each
    /// newest line it says and logged its log, each secret's value replaced. Returns the start of
    /// its standard output.
    fn run_setup(
        &self,
        env: &Env,
        script: &str,
        minted: &Minted,
        prepare: &Prepare,
    ) -> Result<String, Failure> {
        let deadline = prepare.deadline;
        let doing = "end the repo's setup command";
        let left = deadline.saturating_duration_since(Instant::now());
        if left <= SETUP_RESERVE {
            return Err(Failure::Time {
                doing: doing.into(),
                deadline,
            });
        }
        let seconds = (left - SETUP_RESERVE).as_secs().max(1);
        let command = Command::new(prepare::setup_argv(
            seconds,
            &self.root,
            &self.file.provider_secrets(),
        ))
        .env(self.file.setup_network.dead_proxy())
        .input(prepare::setup_input(minted, script));
        // stderr goes through by whole lines, SETUP_RUN's own to noted, the rest to err.
        let (mut out, mut err, mut partial) = (Vec::new(), Vec::new(), Vec::new());
        let code = env.run(
            &command,
            deadline,
            doing,
            &mut |stream, data| match stream {
                Stream::Stdout => out.extend_from_slice(data),
                _ => {
                    partial.extend_from_slice(data);
                    while let Some(end) = partial.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = partial.drain(..=end).collect();
                        match line.strip_prefix(prepare::SETUP_LINE) {
                            Some(said) => (prepare.noted)(
                                &minted.hide(String::from_utf8_lossy(said).trim_end()),
                            ),
                            None => err.extend_from_slice(&line),
                        }
                    }
                }
            },
        )?;
        err.extend_from_slice(&partial);
        // SETUP_RUN replaced them already; this keeps them out should it have missed one.
        let (out, err) = (
            minted.hide(&String::from_utf8_lossy(&out)),
            minted.hide(&String::from_utf8_lossy(&err)),
        );
        (prepare.logged)(&match out.is_empty() {
            true => err.clone(),
            false => format!(
                "--- stdout ---\n{}\n--- stderr ---\n{err}",
                out.trim_end_matches('\n')
            ),
        });
        if code == 124 && Instant::now() + SETUP_RESERVE >= deadline {
            return Err(Failure::Time {
                doing: doing.into(),
                deadline,
            });
        }
        if code != 0 {
            return Err(Failure::Exited {
                stage: Stage::Setup,
                code,
                printed: String::new(),
            });
        }
        let mut end = out.len().min(SETUP_SHOWN);
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        Ok(out[..end].trim().to_string())
    }

    /// Fails when a file under the root of env holds a setup secret's value, which the snapshot
    /// would give everything started from it, naming the file and the secret, never its value.
    fn check_secrets(&self, env: &Env, minted: &Minted, deadline: Instant) -> Result<(), Failure> {
        let provider = self.file.provider_secrets();
        if provider.is_empty() && minted.0.is_empty() {
            return Ok(());
        }
        let command = Command::sh(prepare::SECRETS_LEFT, provider)
            .env(self.file.setup_network.dead_proxy())
            .input(minted.lines());
        let mut out = Vec::new();
        env.run(
            &command,
            deadline,
            &format!("look for setup secrets left in {}", self.root),
            &mut |stream, data| {
                if stream == Stream::Stdout {
                    out.extend_from_slice(data)
                }
            },
        )?;
        let found: Vec<(String, String)> = String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|line| {
                let (name, file) = line.split_once('\t')?;
                Some((name.to_string(), file.to_string()))
            })
            .collect();
        match found.is_empty() {
            true => Ok(()),
            false => Err(Failure::SecretsLeft(found)),
        }
    }

    /// The request of a work environment: from the snapshot, with the file's image, its
    /// `work_resources`, its `work_network`'s hosts and work's, work's secrets, and the
    /// provider's longest lifetime at most.
    pub fn work_request(&self, work: Work) -> CreateRequest {
        let mut hosts = work.hosts;
        for host in &self.file.work_hosts {
            if !hosts.contains(host) {
                hosts.push(host.clone());
            }
        }
        CreateRequest {
            definition: EnvironmentDefinition {
                image: self.file.image.clone(),
                install: None,
                workdir: self.root.clone(),
                resources: self.file.work_resources.clone(),
                lifetime_seconds: work
                    .lifetime
                    .as_secs()
                    .min(self.provider.capabilities().max_lifetime_seconds),
                network: match hosts.is_empty() {
                    true => Network::Off,
                    false => Network::Allow { hosts },
                },
                secrets: work.secrets,
                services: None,
            },
            labels: self.hooks.labels(Role::Work),
            idempotency_key: work.key,
            from_snapshot: work.from,
        }
    }

    /// Starts creating the sandbox request asks for, on a thread of its own, before the product
    /// knows it will use it: [`Runner::open`] takes it, or [`Asked::discard`] deletes it.
    pub fn ask(self: &Arc<Self>, request: CreateRequest, what: &str, deadline: Instant) -> Asked {
        let what = what.to_string();
        let runner = Arc::clone(self);
        let from = request.from_snapshot.clone();
        let since = Instant::now();
        let creating = std::thread::spawn(move || {
            runner.hooks.began("sandbox_asked");
            let id = runner
                .create(&request, Role::Work, &what, deadline)
                .map_err(|e| format!("provider {} couldn't create {what}: {e}", runner.name))?;
            runner.hooks.took("sandbox_create", since);
            Ok(id)
        });
        Asked {
            from,
            since,
            creating,
        }
    }

    /// Opens a sandbox on a thread of its own, as open says: takes asked, when it is of the same
    /// snapshot and its create succeeded, else creates one, then runs the checkout and the file's
    /// `start` command side by side. A sandbox that doesn't ready is deleted; a checkout that fails
    /// ends the start command at once, rather than waiting for its end.
    pub fn open(self: &Arc<Self>, open: Open, asked: Option<Asked>) -> Opening {
        let runner = Arc::clone(self);
        let asked = match asked {
            Some(asked) if asked.from == open.request.from_snapshot => Some(asked),
            Some(asked) => {
                let _ = asked.discard(self);
                None
            }
            None => None,
        };
        Opening(std::thread::spawn(move || runner.opened(open, asked)))
    }

    fn opened(&self, open: Open, asked: Option<Asked>) -> Result<Sandbox, String> {
        let since = asked.as_ref().map_or_else(Instant::now, |a| a.since);
        let created = match asked.map(|a| a.creating.join()) {
            Some(Ok(Ok(id))) => Ok(id),
            _ => {
                self.hooks.began("sandbox_asked");
                let id = self.create(&open.request, Role::Work, &open.what, open.deadline);
                if id.is_ok() {
                    self.hooks.took("sandbox_create", since);
                }
                id
            }
        };
        let id = created
            .map_err(|e| format!("provider {} couldn't create {}: {e}", self.name, open.what))?;
        let lifetime = Duration::from_secs(open.request.definition.lifetime_seconds);
        let abandoned = AtomicBool::new(false);
        let env = Env {
            abandoned: Some(&abandoned),
            ..self.env(&id, &open.what)
        };
        // A held start command stays running while the sandbox does, where the provider can keep
        // a command's stdin open, so what it leaves running, such as a database, ends with it as
        // with the sandbox; else it runs to its end.
        let hold = self.provider.capabilities().stdin;
        let readied = std::thread::scope(|scope| {
            let started = scope.spawn(|| match (self.file.start.as_deref(), open.start) {
                (Some(start), Start::Hold) if hold => {
                    env.start_held(start, &open.unset, lifetime).map(Some)
                }
                (Some(start), Start::Hold | Start::Run) => {
                    env.run_start(start, &open.unset).map(|()| None)
                }
                (None, _) | (_, Start::None) => Ok(None),
            });
            let checked = match &open.checkout {
                Some(checkout) => env.ready(
                    &open.puts,
                    &checkout.command,
                    &checkout.doing,
                    Instant::now() + checkout.limit,
                ),
                None => Ok(()),
            };
            if checked.is_err() {
                // The sandbox goes: the start command ends now, not at its own end, which may be
                // as late as its limit.
                abandoned.store(true, Ordering::SeqCst);
            }
            let started = started.join().unwrap_or_else(|_| {
                Err(format!(
                    "the repo's start command's thread panicked in {}",
                    open.what
                ))
            });
            match (checked, started) {
                (Ok(()), started) => started,
                (Err(why), started) => {
                    if let Ok(Some(held)) = started {
                        let _ = held.cancel();
                    }
                    Err(why)
                }
            }
        });
        match readied {
            Ok(held) => {
                self.hooks.took("sandbox_ready", since);
                Ok(Sandbox {
                    id,
                    held,
                    unset: open.unset,
                })
            }
            Err(why) => {
                self.delete(&id);
                Err(why)
            }
        }
    }
}

/// The teardown command's time limit in the setup environment.
pub const TEARDOWN_LIMIT: Duration = Duration::from_secs(2 * 60);

/// The commands of one environment ([`Runner::env`]).
pub struct Env<'a> {
    runner: &'a Runner,
    id: EnvironmentId,
    what: String,
    /// Set once the open readying it has failed ([`Runner::open`]): what it runs then ends as at
    /// a stop.
    abandoned: Option<&'a AtomicBool>,
}

impl Env<'_> {
    pub fn id(&self) -> &EnvironmentId {
        &self.id
    }

    /// Whether to end what runs now: the hooks say to stop, or the open it was for failed.
    fn stopped(&self) -> bool {
        self.runner.hooks.stopped() || self.abandoned.is_some_and(|a| a.load(Ordering::SeqCst))
    }

    /// [`Env::stopped`], or deadline passed.
    fn stopping(&self, deadline: Instant) -> bool {
        self.stopped() || Instant::now() >= deadline
    }

    /// Runs command, which is doing what, until deadline, the hooks' stop ending it at once,
    /// giving output what it prints. Returns how it exited.
    pub fn run(
        &self,
        command: &Command,
        deadline: Instant,
        doing: &str,
        output: &mut dyn FnMut(Stream, &[u8]),
    ) -> Result<i32, Failure> {
        let runner = self.runner;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::Time {
                doing: doing.into(),
                deadline,
            });
        }
        let request = ExecRequest {
            argv: command.argv.clone(),
            cwd: Some(command.cwd.clone().unwrap_or_else(|| runner.root.clone())),
            env: command.env.clone(),
            timeout_seconds: left.as_secs().max(1),
            stdin: !command.input.is_empty(),
        };
        let stopped = || self.stopping(deadline);
        if command.input.is_empty() {
            return runner
                .provider
                .exec(&self.id, &request, output, &stopped)
                .map_err(|e| self.failed(e, deadline, doing));
        }
        let running = runner
            .provider
            .start_within(&self.id, &request, left, &stopped)
            .map_err(|e| self.failed(e, deadline, doing))?;
        let ended = AtomicBool::new(false);
        let code = std::thread::scope(|scope| {
            // Provider::exec's cancel, for a command whose input this writes.
            scope.spawn(|| {
                while !ended.load(Ordering::SeqCst) {
                    if stopped() {
                        let _ = running.cancel();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            });
            let written = running.write_stdin(&command.input, true, &stopped);
            if written.is_err() {
                let _ = running.cancel();
            }
            while let Some((stream, data)) = running.next() {
                output(stream, &data);
            }
            let code = running.ended();
            ended.store(true, Ordering::SeqCst);
            written.and(code)
        });
        code.map_err(|e| self.failed(e, deadline, doing))
    }

    /// run, giving back how it exited and everything it printed.
    pub fn printed(
        &self,
        command: &Command,
        deadline: Instant,
        doing: &str,
    ) -> Result<(i32, String), Failure> {
        let mut printed = Vec::new();
        let code = self.run(command, deadline, doing, &mut |_, data| {
            printed.extend_from_slice(data)
        })?;
        Ok((code, String::from_utf8_lossy(&printed).into_owned()))
    }

    /// The error of a call in this environment: a stop, the time (a command's timeout too), or
    /// the provider's own, doing what in it.
    fn failed(&self, e: SandboxError, deadline: Instant, doing: &str) -> Failure {
        if self.stopped() {
            Failure::Stopped
        } else if Instant::now() >= deadline || e.kind == ErrorKind::CommandTimeout {
            Failure::Time {
                doing: doing.into(),
                deadline,
            }
        } else {
            Failure::Provider {
                doing: format!("{doing} in {}", self.what),
                error: e,
            }
        }
    }

    /// Puts bytes at folder at, in parts of the runner's size, one after another, each a tar of
    /// the file `part-NNNN`, which sorts in order: one put carries at most 64 MiB, and a
    /// repository's tar may be larger. Puts nothing for no bytes.
    pub fn put_parts(
        &self,
        at: &str,
        bytes: &[u8],
        deadline: Instant,
        doing: &str,
    ) -> Result<(), Failure> {
        let runner = self.runner;
        eevee_sandbox::parts::put_parts(
            &runner.provider,
            &self.id,
            at,
            bytes,
            runner.part,
            &|| deadline.saturating_duration_since(Instant::now()),
            &|| self.stopping(deadline),
        )
        .map_err(|e| self.failed(e, deadline, doing))
    }

    /// The root's size in bytes, as `du -sk` gives it.
    pub fn measure(&self, deadline: Instant) -> Result<u64, Failure> {
        let mut out = Vec::new();
        self.run(
            &Command::new(vec!["du".into(), "-sk".into(), ".".into()]),
            deadline,
            &format!("measure {}", self.runner.root),
            &mut |stream, data| {
                if stream == Stream::Stdout {
                    out.extend_from_slice(data)
                }
            },
        )?;
        Ok(String::from_utf8_lossy(&out)
            .split_whitespace()
            .next()
            .and_then(|k| k.parse::<u64>().ok())
            .unwrap_or_default()
            * 1024)
    }

    /// Puts puts, then runs command, which what names, such as `the checkout`, until deadline:
    /// a failure says what went wrong in the environment's words.
    pub fn ready(
        &self,
        puts: &[Put],
        command: &Command,
        what: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        for put in puts {
            self.put_parts(&put.at, &put.bytes, deadline, &put.doing)
                .map_err(|e| {
                    format!(
                        "provider {} couldn't {}: {}",
                        self.runner.name,
                        put.doing,
                        ended(&e)
                    )
                })?;
        }
        match self.printed(command, deadline, what) {
            Ok((0, _)) => Ok(()),
            Ok((code, printed)) => Err(format!(
                "{what} exited {code} in {}: {}",
                self.what,
                printed.trim()
            )),
            Err(e) => Err(format!("{what} didn't end in {}: {}", self.what, ended(&e))),
        }
    }

    /// Runs the file's start command, `start`, to its end in the root, within the start limit,
    /// without the variables in unset.
    pub fn run_start(&self, start: &str, unset: &[String]) -> Result<(), String> {
        let command = Command::sh(START, [start]).without(unset);
        match self.printed(
            &command,
            Instant::now() + self.runner.start_limit,
            "end the repo's start command",
        ) {
            Ok((0, _)) => Ok(()),
            Ok((code, printed)) => Err(format!(
                "the repo's start command exited {code} in {}: {}",
                self.what,
                printed.trim()
            )),
            Err(e) => Err(format!(
                "the repo's start command didn't end in {}: {}",
                self.what,
                ended(&e)
            )),
        }
    }

    /// Starts the start command, `start`, in the root without the variables in unset, and returns
    /// it still running once the command has: it then waits on its stdin, so what the command
    /// left running stays in its process group until the returned command is cancelled, which
    /// ends it all, as the environment's delete would, or lifetime ends. The start command itself
    /// has the start limit.
    pub fn start_held(
        &self,
        start: &str,
        unset: &[String],
        lifetime: Duration,
    ) -> Result<Running, String> {
        let runner = self.runner;
        let limit = runner.start_limit;
        let deadline = Instant::now() + limit;
        // The start command alone within its limit, in the held command's process group
        // (--foreground), so cancelling it ends what start left; START holds no `'`.
        let script = format!(
            "timeout --foreground {} sh -c '{START}' sh \"$1\" || exit $?\necho {STARTED}\nexec cat >/dev/null",
            limit.as_secs()
        );
        let command = Command::sh(&script, [start]).without(unset);
        let request = ExecRequest {
            argv: command.argv,
            cwd: Some(runner.root.clone()),
            env: BTreeMap::new(),
            timeout_seconds: lifetime.as_secs(),
            stdin: true,
        };
        let running = runner
            .provider
            .start_within(&self.id, &request, START_ASK, &|| self.stopping(deadline))
            .map_err(|e| {
                format!(
                    "provider {} couldn't start the repo's start command: {e}",
                    runner.name
                )
            })?;
        // A stop cancels the command from a thread of its own, as next waits for output, which
        // the start command sends to a file until it ends.
        let started = AtomicBool::new(false);
        let ended = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !started.load(Ordering::SeqCst) {
                    if self.stopped() {
                        let _ = running.cancel();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let mut printed = Vec::new();
            let ended = loop {
                match running.next() {
                    Some((Stream::Stdout, data)) => {
                        printed.extend_from_slice(&data);
                        if String::from_utf8_lossy(&printed).contains(STARTED) {
                            break None;
                        }
                    }
                    Some((_, data)) => printed.extend_from_slice(&data),
                    None => break Some(printed),
                }
            };
            started.store(true, Ordering::SeqCst);
            ended
        });
        if self.stopped() {
            let _ = running.cancel();
            return Err(format!(
                "the repo's start command didn't end in {}: stopped",
                self.what
            ));
        }
        match ended {
            None => Ok(running),
            Some(printed) => {
                let code = running.ended().unwrap_or(-1);
                Err(format!(
                    "the repo's start command exited {code} in {}: {}",
                    self.what,
                    String::from_utf8_lossy(&printed).trim()
                ))
            }
        }
    }
}

/// What a command that didn't end says: the provider's error itself, as a product's log showed it
/// before the runner.
fn ended(e: &Failure) -> String {
    match e {
        Failure::Provider { error, .. } => error.to_string(),
        Failure::Time { .. } => "command_timeout: it ran past its time".into(),
        e => e.to_string(),
    }
}
