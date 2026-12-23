//! `run_once` on a provider: the same print-mode command line a run on this machine uses, run in
//! an environment of its own.
//!
//! ```text
//! each attempt: create an environment from the placement's image, reaching only the CLI's
//!               hosts and the spec's, with the CLI's login secret and the caller's labels (and
//!               `job`), living its setup timeout and the run's timeout plus 5 minutes;
//!               write the login from the secret; put the run's files at
//!               /tmp/eevee-run-<random>, then the placement's mounts at their absolute
//!               paths; start the socket bridges' relay and wait until it listens; run the
//!               before commands, in order (all of that within the setup timeout); run the
//!               CLI (Codex's and Devin's with the secret's variable unset), within the run's
//!               timeout, then stop the bridges; once it exited, run the after commands, in
//!               order, within what is left of its timeout; read its output files there
//!               through the redaction, which prints them without the login; delete the
//!               environment, on every path, a panic included
//! ```
//!
//! The run's files sit in the environment as `work/` (the local workdir's contents, which the
//! CLI starts in), `run/` (the files the CLI's builder names for the run's folder, such as
//! Devin's prompt and Codex's schema, and the outputs it writes there), and `home/` (a fresh home
//! of the run's own, Claude's included; Codex's `CODEX_HOME`, with its `HOME` inside, as on this
//! machine). Nothing of this machine's home is put: `settings: user` is refused. The CLI, its
//! before and after commands, and its services get proxy variables that fail a request to a host the
//! network doesn't allow at once ([`Network::dead_proxy`](eevee_sandbox::types::Network::dead_proxy)), unless the spec sets its own. The
//! placement's mounts go in a second put, at `/`, each at its absolute path, and its `outputs`
//! are read back with the command line's, through the redaction, into `Outcome::outputs`.
//!
//! A run from a snapshot (`ProviderPlacement::from_snapshot`) creates its environment with the
//! snapshot's folder, [`SNAPSHOT_FOLDER`](crate::spec::SNAPSHOT_FOLDER), as its workdir, which the provider restores the
//! snapshot into; the run's own files stay where they are. The CLI starts in `work/`, or in
//! the placement's `start_in`, a folder of the snapshot, which eevee checks there just before
//! the CLI's command ([`START_CHECK`](super::scripts::START_CHECK), read by its exit code only), as it can't see the
//! snapshot from here: refused when it isn't a plain folder, a folder above it up to the
//! snapshot's is a link, the project config the CLI loads at its level is in one of them, or
//! Devin's answer file is there already.
//!
//! Before commands run before the CLI and could leave what the local checks refused in the
//! workdir, such as a clone's `.codex/config.toml`, so after them the run's own workdir, when
//! the CLI starts there, gets the same check, up to the run's folder, and must still be empty
//! for Devin at `none` and `read_only` and for Cursor; any answer file the CLI writes is
//! checked too.
//!
//! The before commands (`RunSpec::before`) run as the CLI does, without the secret's variable,
//! each in the folder the CLI starts in, with the CLI's environment ([`BEFORE`](super::scripts::BEFORE)), in a session of its own
//! whose processes are all stopped when it ends ([`BEFORE_SCRIPT`](super::scripts::BEFORE_SCRIPT)), so nothing it started
//! changes the workdir after the start check; their stdout and stderr go
//! to `before.log` in the run's folder, read back only through the redaction, and only when one
//! fails, whose error quotes its last 4 KiB, or says why it couldn't be read back, still
//! naming the command, and isn't retried; a cancel while it is read back ends the run as
//! cancelled. The services (`RunSpec::services`) run after them the same way ([`SERVICE`](super::scripts::SERVICE)), each
//! as a command eevee keeps running until the run ends, waited for until its own command has
//! returned, their output to `services.log`, read back as the before commands' is; the start
//! check runs after them, and again just before the CLI's command. The after commands
//! (`RunSpec::after`) run as the before commands do ([`BEFORE`](super::scripts::BEFORE), output to `after.log`), once
//! the CLI has exited, not after a timeout or a cancel, within what is left of the CLI's
//! timeout, past which they fail the run as a timeout; one that fails fails the run at
//! `Stage::Readback`, naming it and quoting the end of their output, and isn't retried, as the
//! CLI has acted. The socket bridges are
//! `super::bridge`'s; a relay that ended before the CLI's command starts fails the run, never
//! retried, rather than run the CLI without its bridges.
//!
//! A run that carries its session (`ProviderPlacement::session`) puts its files at
//! `/tmp/eevee-run-session` (`SESSION_ROOT`) in every run, so the paths a session records
//! are the same in the next (a product moving a local session there names its workdir with
//! `crate::archive::RunsIn::Provider`, never the path); the restored archive's files, read and checked here before
//! anything is created (`super::session`), go in the run's home after the run's other files and
//! mounts: as a tar of their own, put in parts of at most 64 MiB at `session-parts/` in the
//! run's folder ([`eevee_sandbox::parts`]), which one of eevee's steps joins and unpacks
//! ([`UNPACK_PARTS`](super::scripts::UNPACK_PARTS)), so a session isn't bound by one put's 64 MiB. The mounts go the same way,
//! at `mount-parts/`, unpacked at `/`, up to `MOUNT_LIMIT` (256 MiB). Once the CLI has exited, after the after commands, the redaction reads
//! the CLI's session paths (`Cli::session_paths`) whole, with the output files: a session
//! holding a value it would replace fails the run, as one the next run couldn't restore does
//! (`session::SESSION_LIMIT`), and the archive is written before the answer is checked. That
//! redaction's output comes back compressed, in chunks, each read again when the provider loses
//! or damages it ([`super::staged`]).
//!
//! eevee's own steps (the login, the session's unpacking, the CLI's wrapper, the redaction)
//! run from `/` with paths relative to it, so a provider that runs commands outside the
//! environment's own `/`, as the fake does, still keeps them inside the environment; only the
//! CLI gets absolute paths.
//!
//! Codex and Devin read their login from the file the login step wrote, so their CLI runs with
//! the secret's variable unset, at every level (Devin's `none` through `sh -c 'unset "$1" &&
//! shift && exec "$@"' sh <secret> <cli> …`; the wrapper below unsets it otherwise), and the login
//! isn't in its own environment. Claude and Cursor read theirs, so they keep it.
//!
//! Claude's, Cursor's, and Devin's stdout and stderr at level `none` stream back as the CLI
//! prints them, unredacted, and their events go out as they come. That is safe only because none
//! of them can run a command there: Claude has no tools (`--tools ""`), Cursor's permissions deny
//! every tool, and Devin's config denies every tool and its hook rejects any other call. It
//! assumes eevee's own flags are the only ones given, so a run with `extra_args_unchecked`, which
//! could turn tools back on, goes through the files and the redaction at every level.
//!
//! Codex's sandboxed shell tool still runs commands at `none`, and a command can find the login
//! where unsetting the variable doesn't reach, such as `/proc/<pid>/environ` of the provider's
//! process that started it. So Codex's output, at every level, and every CLI's at the levels with
//! tools, goes to files in the environment and comes back only through the redaction, once the
//! CLI has ended ([`through_files`]); a Codex run on a provider sends no events until then.
//! Whatever the provider sends back on that command itself (an agent with tools could write into
//! the pipes of a daemon that runs commands there) is dropped unread, and only its size noted in
//! the stderr transcript. Every output file comes back only through the redaction; a redaction
//! that fails fails the run, saying why and never what. eevee never `get`s anything.
//!
//! A provider's `no_response` and `quota` on a step before the CLI's command starts (create,
//! the login step, put, the bridges' relay, a before command) are retried, up to 3 times, each in a new environment, after 1, 2, then 4
//! seconds or the provider's `retry_after_seconds`, whichever is longer (a wait over 10 minutes
//! fails the run instead). Before each retry the run sends a [`Event::Status`] saying
//! `retrying: <kind>: …, before it started; …`; the events the failed attempt sent stay, in the
//! events file and on the channel, and the new attempt's follow, while the raw and stderr
//! transcripts start again. Once the CLI's command has been started, a provider error (on it, or
//! on the redaction after it) fails the run with that error's kind and is never retried: the CLI
//! may have acted, and after a `no_response` may still be running, so a second environment
//! would run it twice. The environment is still deleted, and nothing is read back but through
//! the redaction. Other kinds fail the run; `command_timeout` is a timeout.
//!
//! The placement's setup timeout (`ProviderPlacement::setup_timeout`) covers the steps before
//! the CLI's command in all its attempts, but not the waits between them: create, login, put,
//! the bridges' relay, the before commands, the services, and the start checks. A setup that
//! runs past it ends the run as a timeout at `Stage::Setup`, saying so, and one with none left for a retry ends as a timeout rather than retry,
//! its message naming the provider's error. The run's own timeout covers only the CLI's command,
//! from its start, so the CLI's command ends by the setup timeout plus the run's timeout plus
//! the waits; the redaction and the delete after it take their own time, the redaction at most
//! its minute (a session's save, its staging step and each chunk's read a minute each). Create, the login step (at most its minute), each put, the wait for the bridges'
//! relay to listen (at most its minute), each before command, each service's start, and each
//! start check stop at the setup's bound and
//! the run's cancel, not the client's
//! 10-minute deadlines: a create given up on goes on in a thread of its own, which deletes the
//! environment once its id comes (`Setup::create`). The CLI's stdin is written on a thread of
//! its own, so a provider that stops reading it holds off neither the timeout nor the cancel
//! ([`run_command`](super::exec::run_command)); one still going out once the CLI has ended leaves its output unread, as
//! the redaction would wait behind it. No attempt is retried once the provider's connection has
//! closed.
//!
//! An environment is deleted when its run ends, on every path. A provider that can't answer the
//! delete, as one whose process died mid-run, leaves the environment to its lifetime, the setup
//! timeout plus the run's timeout plus 5 minutes, after which the provider ends it; the run sends an [`Event::Status`]
//! saying `couldn't delete environment <id>: <kind>`, and products sweep such environments by
//! their labels with `list` and `delete`. A delete answered with `no_response` or `quota` is
//! retried as the steps before the CLI are (`delete`). A run that its cancel or its timeout
//! ends, before or during the delete, waits at most [`delete_wait`](super::environment::delete_wait) (5 s) from then for it, and the
//! delete goes on after the run. A `create` the provider answered with `no_response` may
//! still have made an environment, whose id eevee never learns; a retry, which sends the same
//! idempotency key, gets it back and deletes it, but when no retry follows, only its lifetime and
//! a product's sweep end it.
//!
//! A run whose setup timeout plus its timeout plus 5 minutes is over the provider's longest
//! lifetime is refused, as is
//! one whose files, a restored session's and the mounts aside, are over the contract's 64 MiB
//! for one `put`, or whose mounts are over `MOUNT_LIMIT`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use eevee_sandbox::client::StdinBehind;
use eevee_sandbox::types::{CreateRequest, EnvironmentId, ExecRequest, Stream};

use super::environment::{Notes, OpenEnvironment};
use super::exec::{Command, exit_status};
use super::prepare::{Prepared, lifetime_seconds, prepare, reads_stdin, refuse};
use super::retry::{GaveUp, Retries};
use super::scripts;
use super::session::{self, SessionFile};
use super::steps::{Commands, Failure, Ops, Setup, Stop};
use super::{now_seconds, path_text, refused, relative, whole_seconds};
use crate::error::{Error, Kind, Stage};
use crate::events::{EndReason, Event};
use crate::once::{
    CommandLine, Ended, Outcome, Ran, Shared, codex, cursor, devin, finish, run_folder, stream,
    transcript,
};
use crate::registry::Cli;
use crate::spec::{Agent, Level, ProviderPlacement, RunSpec};

/// The files the CLI's output goes to ([`through_files`]), in the run's folder.
const STDOUT_FILE: &str = "stdout.log";
const STDERR_FILE: &str = "stderr.log";

/// [`crate::once::run_once`] on `placement`, once the spec is checked; `claude_line` is Claude's
/// command line, built before anything else.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_once(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
    cli: Cli,
    claude_line: Option<CommandLine>,
    validator: Option<&jsonschema::Validator>,
) -> Result<Outcome, Error> {
    let stage = Cell::new(None);
    run_staged(
        spec,
        placement,
        prompt,
        cancel,
        events,
        cli,
        claude_line,
        validator,
        &stage,
    )
    .map_err(|error| error.or_stage(stage.get()))
}

/// [`run_once`], keeping in `stage` the part of the run going on.
#[allow(clippy::too_many_arguments)]
fn run_staged(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
    cli: Cli,
    claude_line: Option<CommandLine>,
    validator: Option<&jsonschema::Validator>,
    stage: &Cell<Option<Stage>>,
) -> Result<Outcome, Error> {
    let provider = &placement.provider;
    refuse(spec, placement, cli)?;
    if placement
        .session
        .as_ref()
        .is_some_and(|s| s.outputs.is_some())
    {
        return Err(refused(format!(
            "{}: SessionCarry::outputs is a session's: a run's outputs come back in \
             Outcome::outputs",
            cli.binary()
        )));
    }
    let lifetime = lifetime_seconds(spec, placement.setup_timeout);
    let prepared = prepare(spec, placement, cli, lifetime, |layout, start| {
        match (&spec.agent, claude_line) {
            (_, Some(line)) => Ok(line),
            (Agent::Codex { model, options }, None) => {
                codex::command_line(spec, model.as_deref(), options, &layout.folder(), start)
            }
            (Agent::Devin { model, options }, None) => devin::command_line(
                spec,
                model.as_deref(),
                options,
                prompt,
                &layout.folder(),
                &layout.home(cli),
                start,
                // Never read: `settings: user` was refused above, as the user's home stays here.
                &layout.home(cli),
            ),
            // The user's own Cursor settings stay on this machine too.
            (Agent::Cursor { model, options }, None) => cursor::command_line(
                model.as_deref(),
                options,
                &layout.home(cli),
                &serde_json::Value::Null,
            ),
            _ => unreachable!("every other agent was refused before"),
        }
    })?;
    let Prepared {
        layout,
        start,
        line,
        tar,
        session,
        mounts,
        request,
        env,
    } = prepared;
    let folder = run_folder(spec, cli.binary())?;
    let transcript = transcript(cli, &folder);

    let (first_stdin, first_stream) = stream(spec, cli, prompt, &folder, &line);
    let (shared, stderr_file) = Shared::create(first_stream, &transcript, events.cloned())?;
    let mut next = Some((first_stdin, stderr_file));
    let notes: Notes = {
        let shared = Arc::clone(&shared);
        Arc::new(move |text| lock(&shared).send(Event::Status { text }))
    };
    let run = Run {
        setup: Setup {
            ops: Ops {
                spec,
                provider,
                cli,
                layout: &layout,
                env,
                start,
                cancel,
                notes: Arc::clone(&notes),
                lifetime,
                after_as_agent: false,
            },
            line: &line,
            tar,
            session,
            mounts,
            outputs: (placement.outputs.iter())
                .filter(|output| !line.outputs.contains(output))
                .cloned()
                .collect(),
            folder: &folder,
            setup_timeout: placement.setup_timeout,
            check_start: placement.start_in.is_some(),
            existing: placement.environment.clone().map(EnvironmentId),
            agent_session: false,
        },
        carry: placement.session.is_some(),
        stage,
    };
    let mut retries = Retries::new(provider, cli, placement.setup_timeout, request);
    let attempted = loop {
        // Each attempt reads its stream afresh, and its raw and stderr transcripts start again;
        // the events already sent stay, followed by the retry's status.
        let (stdin, stderr_file) = match next.take() {
            Some(first) => first,
            None => {
                let (stdin, stream) = stream(spec, cli, prompt, &folder, &line);
                lock(&shared).restart(stream, &transcript)?;
                let stderr_file = File::create(&transcript.stderr).map_err(|e| {
                    Error::new(
                        Kind::Failed,
                        format!("can't write {}: {e}", transcript.stderr.display()),
                    )
                })?;
                (stdin, stderr_file)
            }
        };
        run.clear_outputs();
        stage.set(Some(Stage::Setup));
        let mut created = false;
        let attempt = run.attempt(
            retries.request(),
            &stdin,
            &shared,
            stderr_file,
            retries.deadline(),
            &mut created,
        );
        let error = match attempt {
            Ok(attempted) => break attempted,
            Err(Failure::Final(error)) => error,
            // Once the CLI's command started, the CLI may have acted (pushed, paid for its
            // model), and a `no_response` may leave it running: never again elsewhere. In the
            // product's own environment the next attempt is in the same one, after the
            // attempt's drop removed its folder.
            Err(Failure::Provider {
                doing,
                error,
                exited,
                cli_started,
            }) => match retries.again(&doing, error, cli_started, created, &*notes, cancel) {
                Ok(()) => continue,
                Err(GaveUp::Failed(error)) => {
                    lock(&shared).ended(EndReason::Failed, Some(error.message.clone()));
                    return Err(error
                        .with_transcript(&transcript)
                        .with_status(exited.as_ref()));
                }
                // No setup time is left for another attempt: a timeout, saying what it couldn't
                // retry.
                Err(GaveUp::OutOfTime(reason)) => {
                    lock(&shared).ended(EndReason::Interrupted, Some(reason.clone()));
                    return Err(Error::new(
                        Kind::Timeout,
                        format!(
                            "{} {reason} (transcript in {})",
                            cli.binary(),
                            folder.display()
                        ),
                    )
                    .with_transcript(&transcript));
                }
                Err(GaveUp::Cancelled) => {
                    return Err(cancelled(cli, &shared, &folder, &transcript));
                }
            },
        };
        // Its own kind, such as `Unreadable` for output the redaction couldn't read back, or a
        // setup that ran out of its time.
        let end = match error.kind {
            Kind::Timeout => EndReason::Interrupted,
            _ => EndReason::Failed,
        };
        lock(&shared).ended(end, Some(error.message.clone()));
        return Err(error.with_transcript(&transcript));
    };
    let Attempted {
        ran,
        outputs,
        bridges_failed,
        session: carried,
    } = attempted;
    // The session, read back whole, replaces the archive, as the CLI's own store would keep the
    // turn, whatever the run's outcome. One that can't be written keeps the CLI's answer: the
    // run says why, and its outcome names no archive.
    let archive = match (&placement.session, carried) {
        (Some(carry), Some(files)) => match session::save(&carry.save, &files, now_seconds()) {
            Ok(()) => Some(carry.save.clone()),
            Err(error) => {
                lock(&shared).send(Event::Status {
                    text: format!("{}; the session wasn't saved", error.message),
                });
                None
            }
        },
        _ => None,
    };
    let answer_file = line.answer_file.clone();
    let mut outcome = finish(
        spec,
        cli,
        &folder,
        transcript,
        validator,
        ran,
        &|| {
            answer_file
                .as_ref()
                .and_then(|file| outputs.get(file).cloned().flatten())
                .and_then(|bytes| String::from_utf8(bytes).ok())
        },
        None::<fn()>,
    )?;
    // The placement's own outputs, each as the redaction printed it; a missing one is absent.
    outcome.outputs = placement
        .outputs
        .iter()
        .filter_map(|path| Some((path.clone(), outputs.get(path).cloned().flatten()?)))
        .collect();
    outcome.bridges_failed = bridges_failed;
    outcome.session_archive = archive;
    Ok(outcome)
}

/// Whether the CLI's stdout and stderr go to files there, read back only through the redaction:
/// at every level with tools; for Codex at `none` too, whose sandboxed shell tool still runs
/// commands that could find the login outside its own environment; and for any run with
/// `extra_args_unchecked`, which could turn a CLI's tools back on. Claude, Cursor, and Devin
/// have no working tools at `none` with only eevee's own flags, so their output streams back.
fn through_files(cli: Cli, spec: &RunSpec) -> bool {
    let unchecked = match &spec.agent {
        Agent::Claude { options, .. } => &options.extra_args_unchecked,
        Agent::Codex { options, .. } => &options.extra_args_unchecked,
        Agent::Devin { options, .. } => &options.extra_args_unchecked,
        Agent::Cursor { options, .. } => &options.extra_args_unchecked,
        _ => return true,
    };
    spec.profile.level != Level::None || cli == Cli::Codex || !unchecked.is_empty()
}

/// An attempt that ran to an end.
struct Attempted {
    ran: Ran,
    /// Each output file the redaction read, by its path in the environment: its redacted
    /// contents, or `None` when it was missing.
    outputs: BTreeMap<PathBuf, Option<Vec<u8>>>,
    /// The `env_path` of each socket bridge that broke before the CLI ended.
    bridges_failed: Vec<String>,
    /// For a run that carries its session and whose CLI exited, the session's files, read back
    /// whole.
    session: Option<Vec<SessionFile>>,
}

/// What every attempt of one run shares.
struct Run<'a> {
    setup: Setup<'a, 'a>,
    /// Whether the run carries its CLI's session ([`ProviderPlacement::session`]), read back
    /// whole once the CLI has exited.
    carry: bool,
    /// The part of the run going on, for the stage of an error ([`Error::stage`]): `None` until
    /// the first attempt starts.
    stage: &'a Cell<Option<Stage>>,
}

impl Run<'_> {
    /// One attempt: create, login, put, run, redact; the environment is deleted when it returns.
    /// The steps before the CLI's command get until `deadline`, when the run's setup time is up,
    /// and the CLI's command the run's timeout from its start. `created` says whether an
    /// environment was made.
    fn attempt(
        &self,
        request: &CreateRequest,
        stdin: &str,
        shared: &Arc<Mutex<Shared>>,
        stderr_file: File,
        deadline: Option<Instant>,
        created: &mut bool,
    ) -> Result<Attempted, Failure> {
        let ops = &self.setup.ops;
        if ops.cancelled() {
            return Ok(self.ended(shared, Ended::Cancelled));
        }
        let opened = match self.setup.open(request, deadline, created) {
            Ok(opened) => opened,
            // The setup ran out of its time before the CLI started.
            Err(Stop::Ended(Ended::TimedOut)) => {
                return Err(Failure::Final(self.setup.setup_timed_out()));
            }
            Err(Stop::Ended(how)) => return Ok(self.ended(shared, how)),
            Err(Stop::Failed(failure)) => return Err(failure),
        };
        // Bound in this order, so an early return drops the services, the bridges, then the
        // environment, as the open environment does.
        let OpenEnvironment {
            environment,
            bridges,
            services,
        } = opened;
        let id = &environment.id;

        // The CLI, its output written to files there ([`through_files`]), else streamed back.
        // A CLI whose login is the file the login step wrote runs with the secret's variable
        // unset, so no command it runs finds the login in its own environment.
        let to_files = through_files(ops.cli, ops.spec);
        let folder = ops.layout.folder();
        let (stdout_path, stderr_path) = (folder.join(STDOUT_FILE), folder.join(STDERR_FILE));
        let mut argv = scripts::cli_command(
            to_files.then(|| {
                [
                    relative(&stdout_path),
                    relative(&stderr_path),
                    relative(&ops.start),
                ]
            }),
            (ops.cli.login_script().is_some()).then(|| ops.cli.secret()),
        );
        argv.push(ops.cli.binary().to_string());
        argv.extend(self.setup.line.args.iter().cloned());
        let cwd = match to_files {
            false => path_text(&ops.start),
            true => "/".to_string(),
        };
        // The CLI's command has the run's whole timeout, from now: the setup had its own.
        self.stage.set(Some(Stage::Cli));
        environment
            .deadline
            .set(Instant::now().checked_add(ops.spec.timeout));
        let run = ExecRequest {
            argv,
            cwd: Some(cwd),
            env: ops.env.clone(),
            // No longer than the environment lives, which bounds a run with no deadline.
            timeout_seconds: whole_seconds(ops.spec.timeout).clamp(1, ops.lifetime),
            stdin: reads_stdin(ops.cli),
        };
        let sink = Arc::new(Mutex::new(Sink {
            shared: Arc::clone(shared),
            pending: Vec::new(),
            stderr_file,
            stderr: Vec::new(),
            dropped: 0,
            ended: false,
        }));
        // Whether the CLI's prompt is still going out once the CLI has ended.
        let mut behind = None;
        let command = {
            let sink = Arc::clone(&sink);
            ops.command(
                id,
                &run,
                stdin.as_bytes().to_vec(),
                None,
                &mut behind,
                move |stream, data| {
                    let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
                    match (to_files, stream) {
                        // Then the CLI's output goes to its files, read only through the redaction: anything that comes back on the command itself, such as what an
                        // agent wrote into a daemon's pipes, is never read, only counted.
                        (true, _) => sink.dropped += data.len(),
                        (false, Stream::Stdout) => sink.stdout(&data),
                        (false, Stream::Stderr) => sink.stderr(&data),
                    }
                },
            )
        };
        // A relay that ended early, or broke the protocol, ended every bridge.
        let mut bridges_failed = Vec::new();
        if let Some(bridges) = bridges
            && let Some(why) = bridges.stop()
        {
            bridges_failed = (ops.spec.additions.sockets.iter())
                .map(|socket| socket.env_path.clone())
                .collect();
            lock(shared).send(Event::Status {
                text: format!(
                    "the socket bridges ended before {} did: {why}; connections through them \
                     failed from then on",
                    ops.cli.binary()
                ),
            });
        }
        let mut ended = match command {
            Ok(Command::Exited(code)) => Ended::Exited(exit_status(code)),
            Ok(Command::TimedOut) => Ended::TimedOut,
            Ok(Command::Cancelled) => Ended::Cancelled,
            Err((step, error)) => {
                return Err(Failure::Provider {
                    doing: format!("{step} the CLI"),
                    error,
                    exited: None,
                    // A start that failed never reached the provider whole: no command ran.
                    cli_started: step != "start",
                });
            }
        };
        // The after commands, once the CLI has exited, within what is left of its time; what
        // they write is read back with its output below.
        if matches!(ended, Ended::Exited(_)) && !ops.spec.after.is_empty() {
            self.stage.set(Some(Stage::Readback));
            match ops.commands(Commands::After, id, environment.deadline.get()) {
                Ok(()) => {}
                // The CLI ended in time: the after commands are what ran out of it.
                Err(Stop::Ended(Ended::TimedOut)) => {
                    return Err(Failure::Final(Error::new(
                        Kind::Timeout,
                        format!(
                            "{}'s after commands ran past the run's timeout of {}s, which they \
                             share with it",
                            ops.cli.binary(),
                            ops.spec.timeout.as_secs_f64()
                        ),
                    )));
                }
                Err(Stop::Ended(how)) => ended = how,
                Err(Stop::Failed(failure)) => return Err(failure),
            }
        }

        // Everything the CLI left comes back through the redaction, after any end but a cancel.
        let mut files: Vec<PathBuf> = Vec::new();
        if to_files {
            files.extend([stdout_path.clone(), stderr_path.clone()]);
        }
        files.extend(self.setup.line.outputs.iter().cloned());
        files.extend(self.setup.outputs.iter().cloned());
        // The CLI's session, once it exited, after the after commands.
        let trees = match (self.carry, &ended) {
            (true, Ended::Exited(_)) => ops.layout.session_paths(ops.cli),
            _ => Vec::new(),
        };
        let mut outputs = BTreeMap::new();
        let mut carried = None;
        let exited = match &ended {
            Ended::Exited(status) => Some(*status),
            Ended::TimedOut | Ended::Cancelled => None,
        };
        // A prompt the provider stopped reading partway is still going out, and the redaction
        // would wait behind it: the output can't be read back, and the environment is deleted
        // without waiting long, as the provider isn't reading.
        let stuck = behind.as_ref().is_some_and(StdinBehind::going_out);
        if stuck {
            environment.hurry.set(true);
        }
        if !(files.is_empty() && trees.is_empty()) && !matches!(ended, Ended::Cancelled) {
            self.stage.set(Some(Stage::Readback));
            let read = match stuck {
                true => Err(Failure::Final(Error::new(
                    Kind::Unreadable,
                    format!(
                        "{}'s output couldn't be read back: the provider stopped reading its \
                         prompt partway, and the rest is still going out",
                        ops.cli.binary()
                    ),
                ))),
                false => ops.redact(id, &files, &trees),
            };
            match read {
                Ok((read, read_trees)) => {
                    outputs = files.into_iter().zip(read).collect();
                    if !trees.is_empty() {
                        carried = Some(ops.session_files(read_trees)?);
                    }
                }
                // A run that already timed out keeps its timeout.
                Err(_) if matches!(ended, Ended::TimedOut) => {}
                Err(_) if ops.cancelled() => {
                    return Ok(Attempted {
                        bridges_failed,
                        ..self.ended(shared, Ended::Cancelled)
                    });
                }
                // The CLI's own failure comes first, with why its output is missing.
                Err(Failure::Final(mut error)) => {
                    if let Ended::Exited(status) = &ended
                        && !status.success()
                    {
                        error.message =
                            format!("{} exited ({status}); {}", ops.cli.binary(), error.message);
                    }
                    return Err(Failure::Final(error.with_status(exited.as_ref())));
                }
                Err(Failure::Provider { doing, error, .. }) => {
                    return Err(Failure::Provider {
                        doing,
                        error,
                        exited,
                        cli_started: true,
                    });
                }
            }
        }
        // What the run says from here on is the CLI's: its timeout, its exit, its answer.
        self.stage.set(Some(Stage::Cli));
        let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(stdout)) = outputs.remove(&stdout_path) {
            sink.stdout(&stdout);
        }
        if let Some(Some(stderr)) = outputs.remove(&stderr_path) {
            sink.stderr(&stderr);
        }
        if sink.dropped > 0 {
            let note = format!(
                "eevee: dropped {} bytes the provider sent back on {}'s command, outside its \
                 output files\n",
                sink.dropped,
                ops.cli.binary()
            );
            sink.stderr(note.as_bytes());
        }
        sink.end();
        self.keep_outputs(&outputs)?;
        let stderr = std::mem::take(&mut sink.stderr);
        // The services' commands are cancelled before the environment's delete goes out, as on
        // every early return, where `services`, declared after `environment`, drops first.
        drop(services);
        drop(environment);
        Ok(Attempted {
            ran: Ran {
                ended,
                shared: Arc::clone(shared),
                stderr,
            },
            outputs,
            bridges_failed,
            session: carried,
        })
    }

    /// Writes each output in the run's folder there to the same place in the run's folder here,
    /// such as Devin's export, which its stream reads.
    fn keep_outputs(&self, outputs: &BTreeMap<PathBuf, Option<Vec<u8>>>) -> Result<(), Failure> {
        for (path, contents) in outputs {
            let (Some(here), Some(contents)) = (self.here(path), contents) else {
                continue;
            };
            std::fs::write(&here, contents).map_err(|e| {
                Failure::Final(Error::new(
                    Kind::Failed,
                    format!("can't write {}: {e}", here.display()),
                ))
            })?;
        }
        Ok(())
    }

    /// Removes the outputs an earlier attempt kept in the run's folder.
    fn clear_outputs(&self) {
        for path in &self.setup.line.outputs {
            if let Some(here) = self.here(path) {
                let _ = std::fs::remove_file(here);
            }
        }
    }

    /// Where a file of the run's folder there is in the run's folder here; `None` for a file
    /// elsewhere, or in a folder of the run's folder.
    fn here(&self, path: &Path) -> Option<PathBuf> {
        let name = path.strip_prefix(self.setup.ops.layout.folder()).ok()?;
        (name.components().count() == 1).then(|| self.setup.folder.join(name))
    }

    /// An attempt that ended, `ended`, before its CLI's output was read.
    fn ended(&self, shared: &Arc<Mutex<Shared>>, ended: Ended) -> Attempted {
        Attempted {
            ran: Ran {
                ended,
                shared: Arc::clone(shared),
                stderr: Vec::new(),
            },
            outputs: BTreeMap::new(),
            bridges_failed: Vec::new(),
            session: None,
        }
    }
}

/// Where the CLI's output goes as it comes: the stream's lines to the run's transcript and
/// events, its stderr to the stderr file and the end kept for messages.
struct Sink {
    shared: Arc<Mutex<Shared>>,
    /// The stream's last line, until its newline comes.
    pending: Vec<u8>,
    stderr_file: File,
    /// The last 64 KiB of stderr.
    stderr: Vec<u8>,
    /// How many bytes came back on a command whose output goes to its files: dropped unread.
    dropped: usize,
    /// Set by [`Sink::end`]: what a reader eevee stopped waiting for still hands over, after a
    /// cancel the provider never answered, goes nowhere, though the run hasn't ended yet.
    ended: bool,
}

impl Sink {
    fn stdout(&mut self, data: &[u8]) {
        if self.ended {
            return;
        }
        self.pending.extend_from_slice(data);
        while let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=at).collect();
            lock(&self.shared).line(&line);
        }
    }

    fn stderr(&mut self, data: &[u8]) {
        if self.ended {
            return;
        }
        let _ = self.stderr_file.write_all(data);
        self.stderr.extend_from_slice(data);
        let excess = self.stderr.len().saturating_sub(64 * 1024);
        self.stderr.drain(..excess);
    }

    /// The stream's last line, which has no newline; nothing goes out after it.
    fn end(&mut self) {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            lock(&self.shared).line(&line);
        }
        self.ended = true;
    }
}

/// The run's error when it was cancelled between attempts.
fn cancelled(
    cli: Cli,
    shared: &Arc<Mutex<Shared>>,
    folder: &Path,
    transcript: &crate::once::Transcript,
) -> Error {
    lock(shared).ended(EndReason::Interrupted, Some("cancelled".into()));
    Error::new(
        Kind::Cancelled,
        format!(
            "{} was cancelled (transcript in {})",
            cli.binary(),
            folder.display()
        ),
    )
    .with_transcript(transcript)
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::once::Transcript;
    use crate::streams::claude::ClaudeStream;

    #[test]
    fn nothing_reaches_the_run_after_the_sinks_end() {
        // A reader eevee stopped waiting for, after a cancel the provider never answered, may
        // still hand over output while the environment is deleted, before the run has ended:
        // once its sink has ended it goes nowhere.
        let folder = std::env::temp_dir().join(format!("eevee-sink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let transcript = Transcript {
            raw: folder.join("raw"),
            events: folder.join("events"),
            stderr: folder.join("stderr"),
            export: None,
        };
        let (sender, receiver) = mpsc::channel();
        let (shared, stderr_file) =
            Shared::create(Box::new(ClaudeStream::new()), &transcript, Some(sender)).unwrap();
        let mut sink = Sink {
            shared,
            pending: Vec::new(),
            stderr_file,
            stderr: Vec::new(),
            dropped: 0,
            ended: false,
        };
        sink.stdout(br#"{"type":"system","subtype":"init","session_id":"s1","model":"m"}"#);
        sink.stderr(b"before\n");
        sink.end();
        sink.stdout(b"\n{\"type\":\"late\"}\n");
        sink.stderr(b"after\n");
        let sent: Vec<Event> = receiver.try_iter().collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let raw = std::fs::read_to_string(&transcript.raw).unwrap();
        assert!(!raw.contains("late"), "{raw}");
        assert_eq!(std::fs::read(&transcript.stderr).unwrap(), b"before\n");
        assert_eq!(sink.stderr, b"before\n");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
