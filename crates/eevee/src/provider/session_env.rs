//! A session's environment on a provider ([`SessionEnvironment`]): set up as a run's is, with the
//! agent's own user readied, where the session's agent commands start, and its after commands
//! and outputs at each save of a carried session or at the finish in the product's own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, Running};
use eevee_sandbox::types::{EnvironmentId, ExecRequest};

use super::environment::{Notes, OpenEnvironment};
use super::exec::{Command, run_command};
use super::prepare::{
    Layout, Prepared, check_saved_outputs, environment, prepare, redacted_secrets, refuse,
};
use super::redact::stream_command;
use super::retry::{GaveUp, Retries};
use super::session;
use super::steps::{Commands, Failure, Ops, Setup, Stop, provider_message, step_env, step_seconds};
use super::user;
use super::{now_seconds, path_text, random_hex, refused};
use crate::error::{Error, Kind};
use crate::once::CommandLine;
use crate::registry::Cli;
use crate::spec::{Placement, ProviderPlacement, RunSpec};

/// A session's environment on a provider ([`SessionEnvironment::open`]): set up as a run's is,
/// with the agent's own user readied, where the session's agent commands start
/// ([`SessionEnvironment::start`]): one for an ACP agent or Codex, one per turn for Claude.
/// Dropping it deletes the environment; in the product's own (`ProviderPlacement::environment`)
/// it stops every process of the agent's user there and removes only the run's folder and the
/// outputs it made, leaving the environment to the product.
pub(crate) struct SessionEnvironment {
    provider: Arc<Provider>,
    cli: Cli,
    /// The agent's variables besides those its command line adds: its home (and Codex's own)
    /// and the spec's additions.
    env: BTreeMap<String, String>,
    layout: Layout,
    /// The folder the agent starts in, there.
    start: PathBuf,
    /// How long the environment, and each agent command, may live, in seconds.
    lifetime: u64,
    /// When its lifetime ends, give or take the create's time; `None` past what an `Instant`
    /// holds, as for a provider whose lifetimes don't end.
    ends: Option<Instant>,
    /// What saving the session ([`SessionEnvironment::save_session`]) needs: the spec, and
    /// where notes go.
    spec: RunSpec,
    notes: Notes,
    /// Whether it is the product's own environment (`ProviderPlacement::environment`), which
    /// never pauses and brings its outputs back once, at its finish
    /// ([`SessionEnvironment::finish`]).
    product: bool,
    environment: OpenEnvironment<'static>,
}

impl Drop for SessionEnvironment {
    fn drop(&mut self) {
        // The product's environment stays: nothing the agent's user left running there goes on
        // into the product's later steps. The removal of the run's folder follows, as the open
        // environment drops.
        if self.product
            && let Err(error) = self.stop_agent_processes()
        {
            (self.notes)(error.message);
        }
    }
}

/// Never set: a session's environment has no run's cancel, and its stop deletes it.
static NO_CANCEL: AtomicBool = AtomicBool::new(false);

impl SessionEnvironment {
    /// Opens a session's environment on `placement` for `cli`: set up as a run's is
    /// ([`Setup::open`], retried as a run's steps before its CLI are), with the files of the
    /// command line `line` gives for the run's home, then the agent's own user readied there
    /// ([`Setup::agent_user`], refused when eevee's steps aren't root or the switch doesn't keep
    /// it out of their processes). Returns it with that command line. Notes go to `notes`,
    /// and the transcript folder named in errors is `folder`.
    ///
    /// The environment lives the provider's longest lifetime, since a session has no end eevee
    /// knows. With session carry, the run's folder is a carried run's
    /// (`/tmp/eevee-run-session`) and the carry's `restore` goes in its home, as for a run.
    /// In the product's own environment (`ProviderPlacement::environment`), which a session
    /// without carry may use, nothing is created: it is set up as a run's there is, and its
    /// outputs and after commands come back once, at [`SessionEnvironment::finish`].
    /// Refused besides what a run refuses: a provider without stdin; the product's environment
    /// with session carry, since a carried session pauses by deleting its environment; outputs
    /// and after commands without session carry outside the product's environment, as they run
    /// at each save, and outputs without a folder to come back into ([`check_saved_outputs`]);
    /// and session carry without `keep_session`; without carry, `keep_session` is Claude's
    /// alone, whose turns resume the session the turn before saved there, which ends with the
    /// environment, or with the run's folder in the product's.
    pub(crate) fn open(
        spec: &RunSpec,
        placement: &ProviderPlacement,
        cli: Cli,
        line: impl FnOnce(&Path) -> Result<CommandLine, Error>,
        folder: &Path,
        notes: Notes,
    ) -> Result<(SessionEnvironment, CommandLine), Error> {
        if placement.environment.is_some() && placement.session.is_some() {
            return Err(refused(format!(
                "{}: a session that carries its session (ProviderPlacement::session) pauses by \
                 deleting its environment, so it can't use the product's own \
                 (ProviderPlacement::environment); one without carry can, and never pauses",
                cli.binary()
            )));
        }
        if cli == Cli::Claude && spec.profile.keep_session && placement.session.is_none() {
            let mut kept = spec.clone();
            kept.profile.keep_session = false;
            refuse(&kept, placement, cli)?;
        } else {
            refuse(spec, placement, cli)?;
        }
        let name = cli.binary();
        let provider = &placement.provider;
        let capabilities = provider.capabilities();
        if !capabilities.stdin {
            return Err(refused(format!(
                "the provider can't give a command stdin, where {name}'s session reads its \
                 messages"
            )));
        }
        if placement.session.is_some() && !spec.profile.keep_session {
            return Err(refused(format!(
                "{name}: a session that carries its session (ProviderPlacement::session) must \
                 keep it (keep_session: true), or there is nothing to resume"
            )));
        }
        check_saved_outputs(spec, placement, name)?;
        let lifetime = capabilities.max_lifetime_seconds;
        let prepared = prepare(spec, placement, cli, lifetime, |layout, _| {
            line(&layout.home(cli))
        })?;
        let Prepared {
            layout,
            start,
            line,
            tar,
            session,
            mounts,
            request,
            env: line_env,
        } = prepared;
        // The agent's variables besides those its command line adds, which each command
        // started there adds itself.
        let env = environment(
            spec,
            cli,
            &layout,
            &CommandLine::default(),
            &request.definition.network,
        );
        let setup = Setup {
            ops: Ops {
                spec,
                provider,
                cli,
                layout: &layout,
                env: line_env,
                start: start.clone(),
                cancel: &NO_CANCEL,
                notes: Arc::clone(&notes),
                lifetime,
                after_as_agent: true,
            },
            line: &line,
            tar,
            session,
            mounts,
            // In the product's environment, so the outputs it makes go at its end, and one an
            // earlier run left refuses it, as for a run there.
            outputs: match placement.environment {
                Some(_) => placement.outputs.clone(),
                None => Vec::new(),
            },
            folder,
            setup_timeout: placement.setup_timeout,
            check_start: placement.start_in.is_some(),
            existing: placement.environment.clone().map(EnvironmentId),
            agent_session: true,
        };
        let created_at = Instant::now();
        let mut retries = Retries::new(provider, cli, placement.setup_timeout, request);
        let environment = loop {
            let mut created = false;
            let deadline = retries.deadline();
            let opened =
                (setup.open(retries.request(), deadline, &mut created)).and_then(|environment| {
                    setup.agent_user(&environment.environment.id, placement, deadline)?;
                    Ok(environment)
                });
            let (doing, error) = match opened {
                Ok(environment) => break environment,
                // Never cancelled: the setup ran out of its time.
                Err(Stop::Ended(_)) => return Err(setup.setup_timed_out()),
                Err(Stop::Failed(Failure::Final(error))) => return Err(error),
                Err(Stop::Failed(Failure::Provider { doing, error, .. })) => (doing, error),
            };
            match retries.again(&doing, error, false, created, &*notes, &NO_CANCEL) {
                Ok(()) => {}
                Err(GaveUp::Failed(error)) => return Err(error),
                Err(GaveUp::OutOfTime(reason)) => {
                    return Err(Error::new(Kind::Timeout, format!("{name}'s {reason}")));
                }
                Err(GaveUp::Cancelled) => unreachable!("a session's setup is never cancelled"),
            }
        };
        drop(setup);
        // From here on dropping it deletes the environment, waiting as a run that ended in time
        // does.
        environment.environment.deadline.set(None);
        let opened = SessionEnvironment {
            provider: Arc::clone(provider),
            cli,
            env,
            layout,
            start,
            lifetime,
            ends: created_at.checked_add(Duration::from_secs(lifetime)),
            spec: spec.clone(),
            notes,
            product: placement.environment.is_some(),
            environment,
        };
        Ok((opened, line))
    }

    /// The folder the agent starts in, there.
    pub(crate) fn start_folder(&self) -> &Path {
        &self.start
    }

    /// Starts the CLI with `line`'s arguments and variables as the agent's user, in the folder
    /// it starts in, its stdin held open, and its stdout and stderr each through
    /// [`super::redact::REDACT_STREAM`] ([`stream_command`]), which stays root, so its output
    /// comes back as it goes, with the login replaced. A CLI whose login is a file runs without
    /// the secret's variable, as a run's does. The command lives as long as the environment. A
    /// provider's error starting it isn't retried, as the agent may have started.
    pub(crate) fn start(&self, line: &CommandLine) -> Result<Running, Error> {
        let cli = self.cli;
        let login_file =
            (self.layout.login_file(cli).as_deref()).map_or_else(String::new, path_text);
        let mut agent = vec![cli.binary().to_string()];
        agent.extend(line.args.iter().cloned());
        let mut env = self.env.clone();
        env.extend(line.env.clone());
        let command = ExecRequest {
            argv: stream_command(
                &redacted_secrets(cli, &self.spec),
                cli.login_script().is_some(),
                &login_file,
                &path_text(&self.start),
                &agent,
            ),
            cwd: Some("/".into()),
            env,
            timeout_seconds: self.lifetime,
            stdin: true,
        };
        let wait = Duration::from_secs(step_seconds());
        (self.provider)
            .start_within(&self.environment.environment.id, &command, wait, &|| false)
            .map_err(|error| {
                Error::new(
                    Kind::Sandbox(error.kind),
                    provider_message(cli, "start the session's agent", &error),
                )
            })
    }

    /// When the environment's lifetime ends; `None` when it doesn't.
    pub(crate) fn ends(&self) -> Option<Instant> {
        self.ends
    }

    /// Saves the session to the placement's carry archive (`SessionCarry::save`), as a run does
    /// once its CLI has exited, without ending anything: first the after commands run, as the
    /// agent's user ([`AFTER_AS_AGENT`](super::scripts::AFTER_AS_AGENT)), within the session's `timeout`; then the redaction reads
    /// the placement's outputs and the CLI's session paths there, the latter whole, failing when
    /// they hold a value it would replace; each output goes into `SessionCarry::outputs` by its
    /// file name (one the environment lacked is removed there), and the archive is replaced
    /// whole. Taken while the agent runs, between its turns, it is a checkpoint, as consistent as
    /// the CLI's store is then. An after command that fails or runs out of time fails the save,
    /// which then writes nothing. Returns where the archive went; `None` without carry.
    pub(crate) fn save_session(&self) -> Result<Option<PathBuf>, Error> {
        let Placement::Provider(placement) = &self.spec.placement else {
            return Ok(None);
        };
        let Some(carry) = &placement.session else {
            return Ok(None);
        };
        let ops = self.ops();
        self.after_commands(&ops, "before its save")?;
        let id = &self.environment.environment.id;
        let trees = self.layout.session_paths(self.cli);
        let (read, read_trees) =
            (ops.redact(id, &placement.outputs, &trees)).map_err(|failure| self.failed(failure))?;
        let files = (ops.session_files(read_trees)).map_err(|failure| self.failed(failure))?;
        if let Some(folder) = &carry.outputs {
            for (output, contents) in placement.outputs.iter().zip(read) {
                let Some(file) = output.file_name() else {
                    continue;
                };
                keep_output(&folder.join(file), contents.as_deref()).map_err(|e| {
                    Error::new(
                        Kind::Failed,
                        format!(
                            "couldn't write the session's output {} into {}: {e}",
                            output.display(),
                            folder.display()
                        ),
                    )
                })?;
            }
        }
        session::save(&carry.save, &files, now_seconds())?;
        Ok(Some(carry.save.clone()))
    }

    /// Ends the session's use of its environment, once its agent was stopped
    /// (`crate::session::Session::finish`). In the product's own environment
    /// (`ProviderPlacement::environment`): stops every process of the agent's user there
    /// ([`user::STOP_AGENT`]), runs the after commands as that user ([`AFTER_AS_AGENT`](super::scripts::AFTER_AS_AGENT)),
    /// within the session's `timeout`, then reads the placement's outputs there through the
    /// redaction ([`REDACT_SCRIPT`](super::redact::REDACT_SCRIPT)), as a run's, each by its
    /// path, a missing one absent. Anywhere, the `env_path` of each socket bridge, all of them,
    /// once the bridges' relay ended before this. A sweep, an after command, or a redaction
    /// that fails fails it, saying why and never what an output held; the environment is left
    /// to the product either way, without the run's folder, once the last holder drops it.
    pub(crate) fn finish(&self) -> Result<crate::session::Finished, Error> {
        let mut finished = crate::session::Finished::default();
        if (self.environment.bridges.as_ref()).is_some_and(|bridges| bridges.ended().is_some()) {
            finished.bridges_failed = (self.spec.additions.sockets.iter())
                .map(|socket| socket.env_path.clone())
                .collect();
        }
        let Placement::Provider(placement) = &self.spec.placement else {
            return Ok(finished);
        };
        if !self.product {
            return Ok(finished);
        }
        self.stop_agent_processes()?;
        let ops = self.ops();
        self.after_commands(&ops, "at its finish")?;
        if placement.outputs.is_empty() {
            return Ok(finished);
        }
        let id = &self.environment.environment.id;
        let (read, _) =
            (ops.redact(id, &placement.outputs, &[])).map_err(|failure| self.failed(failure))?;
        finished.outputs = (placement.outputs.iter().zip(read))
            .filter_map(|(path, contents)| Some((path.clone(), contents?)))
            .collect();
        Ok(finished)
    }

    /// What a save or a finish runs the after commands and the redaction with, there.
    fn ops(&self) -> Ops<'_, 'static> {
        Ops {
            spec: &self.spec,
            provider: &self.provider,
            cli: self.cli,
            layout: &self.layout,
            env: self.env.clone(),
            start: self.start.clone(),
            cancel: &NO_CANCEL,
            notes: Arc::clone(&self.notes),
            lifetime: self.lifetime,
            after_as_agent: true,
        }
    }

    /// Runs the spec's after commands with `ops`, as the agent's user, within the session's
    /// `timeout`; `when` says when, in a timeout's message.
    fn after_commands(&self, ops: &Ops<'_, '_>, when: &str) -> Result<(), Error> {
        if self.spec.after.is_empty() {
            return Ok(());
        }
        let id = &self.environment.environment.id;
        let deadline = Instant::now().checked_add(self.spec.timeout);
        match ops.commands(Commands::After, id, deadline) {
            Ok(()) => Ok(()),
            Err(Stop::Ended(_)) => Err(Error::new(
                Kind::Timeout,
                format!(
                    "{}'s after commands ran past the session's timeout of {}s {when}",
                    self.cli.binary(),
                    self.spec.timeout.as_secs_f64()
                ),
            )),
            Err(Stop::Failed(failure)) => Err(self.failed(failure)),
        }
    }

    /// The error a step's `failure` makes.
    fn failed(&self, failure: Failure) -> Error {
        match failure {
            Failure::Final(error) => error,
            Failure::Provider { doing, error, .. } => Error::new(
                Kind::Sandbox(error.kind),
                provider_message(self.cli, &doing, &error),
            ),
        }
    }

    /// Stops every process of the agent's user there ([`user::STOP_AGENT`]), such as what a
    /// Claude turn's process left running, so nothing it does on its own after its turn
    /// reaches the next. Only the step's exit code is read.
    pub(crate) fn stop_agent_processes(&self) -> Result<(), Error> {
        let name = self.cli.binary();
        let step = ExecRequest {
            argv: ["perl", "-e", user::STOP_AGENT, "--"]
                .into_iter()
                .map(String::from)
                .chain([user::AGENT_ID.to_string()])
                .collect(),
            cwd: Some("/".into()),
            env: step_env("stop-agent", BTreeMap::new()),
            timeout_seconds: step_seconds(),
            stdin: false,
        };
        let id = &self.environment.environment.id;
        // Bounded as eevee's own steps are: a provider that never answers fails it.
        let until = Instant::now() + Duration::from_secs(step_seconds());
        let ran = run_command(
            &self.provider,
            id,
            &step,
            Vec::new(),
            &|| false,
            Some(until),
            &mut None,
            |_, _| {},
        );
        let failed = |why: String| {
            Err(Error::new(
                Kind::Failed,
                format!("couldn't stop what {name} left running there: {why}"),
            ))
        };
        match ran {
            Ok(Command::Exited(0)) => Ok(()),
            Ok(Command::Exited(code)) => failed(format!("the step exited {code}")),
            Ok(Command::TimedOut | Command::Cancelled) => failed(format!(
                "the step didn't end within {} seconds",
                step_seconds()
            )),
            Err((step, error)) => Err(Error::new(
                Kind::Sandbox(error.kind),
                provider_message(
                    self.cli,
                    &format!("{step} the step that stops what the agent left running"),
                    &error,
                ),
            )),
        }
    }
}

/// Writes `contents` to `path` whole (to a file of a random name beside it, then renamed, as the
/// session's archive is; removed when that fails), or removes `path` when there are none.
fn keep_output(path: &Path, contents: Option<&[u8]>) -> std::io::Result<()> {
    let Some(contents) = contents else {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(
        ".{}.partial",
        random_hex().map_err(std::io::Error::other)?
    ));
    let beside = PathBuf::from(beside);
    let written = std::fs::write(&beside, contents).and_then(|()| std::fs::rename(&beside, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written
}
