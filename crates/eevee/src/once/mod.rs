//! One print-mode run of an agent CLI: [`run_once`], and [`run_once_on`] for a Codex run whose
//! effort a shared app-server's model list checks first.
//!
//! On this machine eevee first reads the CLI's version (`--version`), refusing one older than
//! [`Cli::minimum_version`] and warning about one newer than [`Cli::last_tested_version`]
//! (`README.md`'s "CLI versions"); a run on a provider doesn't check it. The CLI then runs as a
//! process, in a process group of its own, with the run's
//! minimal environment ([`crate::env`]) and its prompt on stdin (Devin's in a file). Codex,
//! Devin, and Cursor without the user's settings run in an isolated home ([`RunHome`]), removed
//! when the run ends, on every path. Its stream is read as it comes: each line goes to the run's
//! raw transcript, the events it says go to the events transcript and to the caller's channel;
//! Devin's events come from the session it exports, read once it exits. A timeout or a cancel
//! stops the whole group: `SIGTERM`, then `SIGKILL` after a short grace, to it and to every
//! group below it, such as a command the agent detached with `setsid`. When the CLI exits,
//! whatever it left running in its group, and below it, is killed too.
//!
//! On a provider ([`Placement::Provider`]) the same command line runs in an environment of the
//! run's own, created from the placement's image for the run and deleted when it ends, on every
//! path. The CLI signs in there from its provider secret, in a home of the environment's own, and
//! may reach only its hosts and `additions.hosts`. At level `none` its output streams back as
//! here; at any other level it goes to files there. Everything the run reads back (that output,
//! Codex's answer, Devin's export) comes only through a step there that prints it with the
//! login's secret values and tokens replaced by `[redacted]`; eevee never fetches a file, so
//! nothing the CLI leaves running changes what it gets. A provider's passing errors
//! (`no_response`, `quota`) are retried in a new environment, up to 3 times.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::env::{parent_of, run_env_from};
use crate::error::{Error, Kind, Stage, tail};
use crate::events::{AgentInfo, EndReason, Event};
use crate::home::{RunHome, user_home_in};
use crate::registry::Cli;
use crate::session::CodexServer;
use crate::spec::{Agent, Placement, RunSpec, Settings};
use crate::streams::Stream;
use crate::streams::claude::ClaudeStream;
use crate::streams::codex::CodexStream;
use crate::streams::cursor::CursorStream;
use crate::streams::devin::DevinStream;
use crate::version::Checked;
use eevee_os::process::{GRACE, POLL, exited, spawn_in_group, stop_tree};

pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod cursor;
pub(crate) mod devin;

/// A CLI's command line after the binary, the variables it sets on top of the run's
/// environment, the file it writes its answer to, when it writes one, the files it reads that the
/// run writes before it starts, and the files it writes that the run reads once it ends. A
/// builder only names the files, at the paths it was given, so a run on this machine writes them
/// in place and a provider run puts them in its environment.
#[derive(Default)]
pub(crate) struct CommandLine {
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub answer_file: Option<PathBuf>,
    /// Each file the run writes before the CLI starts: its path and contents.
    pub files: Vec<(PathBuf, Vec<u8>)>,
    /// Each file the CLI writes that the run reads afterwards, its answer file included.
    pub outputs: Vec<PathBuf>,
}

/// Writes `files` in place, with their folders.
pub(crate) fn write_files(files: &[(PathBuf, Vec<u8>)]) -> Result<(), Error> {
    for (path, contents) in files {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| failed(format!("can't create {}: {e}", parent.display())))?;
        }
        std::fs::write(path, contents)
            .map_err(|e| failed(format!("can't write {}: {e}", path.display())))?;
    }
    Ok(())
}

/// The first line of a level `none` prompt, for a CLI whose tools are off only by its settings
/// (Devin and Cursor): a denied tool request ends its turn with no answer. Public so a product can
/// count, or drop from a diagnostic, the prompt the CLI received.
pub const NO_TOOLS: &str = "You have no tools in this call. Any tool request is denied and \
ends the call with no answer. Answer from the text below alone.";

/// Writes into `home`, an isolated home for `cli`, the files a level `none` run with
/// `settings: none` puts in its home, with the same code [`run_once`] uses: Devin's config
/// (every tool denied, and `setup_complete`, which keeps its first-run banner off stdout) and
/// Cursor's `cli-config.json` (the user's own settings under `user_home`, which may hold its
/// sign-in details, with every tool denied). Claude and Codex have none. For a product's
/// sign-in check, which runs the CLI's own status command in the home its runs get. Refused for
/// the user's own home, which this would overwrite.
pub fn write_none_home(cli: Cli, home: &RunHome, user_home: &Path) -> Result<(), Error> {
    if !home.is_isolated() {
        return Err(refused(format!(
            "{}'s level none files go only in an isolated home, not the user's",
            cli.binary()
        )));
    }
    let files = match cli {
        Cli::Devin => {
            let (path, text) = devin::none_home_file(home.path())?;
            vec![(path, text.into_bytes())]
        }
        Cli::Cursor => vec![cursor::none_home_file(
            home.path(),
            &cursor::user_settings(user_home),
        )?],
        Cli::Claude | Cli::Codex => Vec::new(),
    };
    write_files(&files)
}

/// Adds [`crate::spec::DevinOptions::reject`]'s `rules` to the Devin config `config` as eevee does
/// to a run's: to its deny rules, and their hook to its `PreToolUse` hooks, and writes the file
/// the hook runs at `script` (the rules and the hook's `perl`, as eevee writes `devin-reject.pl`
/// beside a run's config). The hook's command is `exec perl '<script>'`, which Devin shows when
/// the hook rejects a call. For a product that starts Devin with a config it writes itself, such
/// as an ACP client of its own; `script` must stay until Devin is done with the config. No rules
/// change nothing and write nothing. Rules `reject` refuses are refused, and so is a config that
/// isn't a JSON object, or whose `permissions`, `permissions.deny`, `hooks`, or
/// `hooks.PreToolUse` isn't the kind Devin reads, with nothing written; `config` may then hold
/// some of the rules.
pub fn add_devin_reject(
    config: &mut serde_json::Value,
    rules: &[String],
    script: &Path,
) -> Result<(), Error> {
    crate::spec::check_reject(rules)?;
    devin::add_reject(config, rules, script, &|why| {
        Error::new(
            Kind::Refused,
            format!("devin: the config can't take options.reject: it {why}"),
        )
    })?;
    if rules.is_empty() {
        return Ok(());
    }
    write_files(&[(script.to_path_buf(), devin::reject_script(rules).into())])
}

/// The home and environment a product's sign-in check for `cli` runs the CLI's own status
/// command with: those its level `none` runs with `settings: none` get, from the parent
/// environment `parent_env` (such as [`crate::env::process_env`]), whose `HOME` is the user's.
/// For Codex, Devin, and Cursor that is a fresh isolated home linking only the CLI's stored
/// login, with [`write_none_home`]'s files written, removed when the returned [`RunHome`] is
/// dropped; for Claude, which always runs in the user's home, that home. The environment is the
/// run's ([`crate::env::run_env_from`] with no additions): platform essentials, `HOME` the
/// returned home, and the CLI's login variables.
pub fn status_env(
    cli: Cli,
    parent_env: &BTreeMap<String, String>,
) -> Result<(RunHome, BTreeMap<String, String>), Error> {
    let user_home = user_home_in(parent_env);
    let home = match cli {
        Cli::Claude => RunHome::user_at(&user_home),
        Cli::Codex | Cli::Devin | Cli::Cursor => {
            let home = RunHome::isolated_for(parent_env, cli, None)?;
            write_none_home(cli, &home, &user_home)?;
            home
        }
    };
    let env = run_env_from(&home, cli, &crate::spec::Additions::default(), parent_env);
    Ok((home, env))
}

/// The JSON in `text`'s one code fence, as Devin and Cursor often write their answer: tagged
/// `json` in any case or not at all, holding one object or array, with any text before or after
/// the fence. `text` as it is when it is JSON itself (starts with `{` or `[`), or holds no such
/// fence, or more than one.
pub(crate) fn unfenced(text: &str) -> &str {
    let trimmed = text.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return text;
    }
    let fenced = || {
        let (_, rest) = trimmed.split_once("```")?;
        let (tag, rest) = rest.split_once('\n')?;
        let tag = tag.trim();
        if !(tag.is_empty() || tag.eq_ignore_ascii_case("json")) {
            return None;
        }
        let (inner, after) = rest.split_once("```")?;
        if after.contains("```") {
            return None;
        }
        let inner = inner.trim();
        let object = inner.starts_with('{') && inner.ends_with('}');
        let array = inner.starts_with('[') && inner.ends_with(']');
        (object || array).then_some(inner)
    };
    fenced().unwrap_or(text)
}

/// How a run went.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// The CLI's answer text.
    pub answer: String,
    /// The structured answer, when the spec gave an `answer_schema`; it fits the schema.
    pub structured: Option<serde_json::Value>,
    /// The CLI's session id, which a later run can resume.
    pub session_id: Option<String>,
    pub transcript: Transcript,
    pub usage: Option<Usage>,
    /// How the run ended, as the CLI reported it.
    pub end: EndReason,
    /// Why the run failed: the CLI's own error when it reported one, else the end of its
    /// stderr; `None` when it didn't fail.
    pub error: Option<String>,
    /// The CLI's exit status: on this machine its process's, on a provider the status the
    /// provider reported for its command, the CLI's own. `None` when a signal ended the CLI
    /// ([`Outcome::signal`]).
    pub exit_code: Option<i32>,
    /// The signal that ended the CLI, when one did: on this machine from its process's status;
    /// on a provider from the status `128 + N` the provider reported for its command (`N` from 1
    /// to 64), as a shell reports a signal, since the contract reports only that. So on a
    /// provider a CLI that itself exits with 129 to 192 reads as a signal too.
    pub signal: Option<i32>,
    /// On a provider, each of [`crate::spec::ProviderPlacement::outputs`] the CLI left, by its
    /// path there: its contents as the redaction printed them, the login replaced. A file the
    /// CLI didn't write is absent. Empty on this machine.
    pub outputs: BTreeMap<PathBuf, Vec<u8>>,
    /// On a provider, the `env_path` of each socket bridge ([`crate::spec::SocketBridge`]) that
    /// broke before the CLI ended, in the spec's order: a relay that ended early, or that broke
    /// the bridges' protocol, ends every bridge at once, so each is listed then. A connection
    /// refused here isn't a broken bridge. Empty on this machine and when none broke. Bridges
    /// that broke before the CLI started fail the run ([`crate::error::Kind::Failed`]) instead:
    /// the CLI never runs without them.
    pub bridges_failed: Vec<String>,
    /// On a provider with session carry ([`crate::spec::ProviderPlacement::session`]), the
    /// archive this run wrote its CLI's session to: the placement's `session.save`, written
    /// once the CLI had exited and its session was read back whole. `None` on this machine,
    /// without session carry, and when the archive couldn't be written, which an
    /// [`crate::events::Event::Status`] then says.
    pub session_archive: Option<PathBuf>,
}

/// A run's transcript files, written as the run goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript {
    /// The CLI's output stream as it printed it.
    pub raw: PathBuf,
    /// The run's events, one JSON object per line.
    pub events: PathBuf,
    /// What the CLI wrote to stderr.
    pub stderr: PathBuf,
    /// Devin's export of the session (ATIF), as Devin wrote it; `None` for the other CLIs.
    pub export: Option<PathBuf>,
}

/// A new folder for one run's or session's transcript, named after `name` (the CLI), only this
/// user can read, inside the spec's `transcript_dir` (the workdir's parent when that is empty).
pub(crate) fn run_folder(spec: &RunSpec, name: &str) -> Result<PathBuf, Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = if spec.transcript_dir.as_os_str().is_empty() {
        spec.workdir.parent().unwrap_or(&spec.workdir).to_path_buf()
    } else {
        spec.transcript_dir.clone()
    };
    std::fs::create_dir_all(&base)
        .map_err(|e| failed(format!("can't create {}: {e}", base.display())))?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for _ in 0..16 {
        let path = base.join(format!(
            "{name}-{seconds}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(failed(format!("can't create {}: {e}", path.display()))),
        }
    }
    Err(failed(format!(
        "can't create a run folder in {}: every name was taken",
        base.display()
    )))
}

/// Tokens a run used, and their cost when the CLI reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    /// Input tokens, not counting those read from the cache, on every CLI.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: Option<f64>,
}

/// The create request of the environment a [`run_once`] of `spec` would make, which a product
/// makes itself and names in [`crate::spec::ProviderPlacement::environment`] to share one
/// environment between runs and its own commands: from the placement's snapshot, image, and
/// resources, reaching the CLI's hosts and the spec's, with the CLI's login secret, the
/// placement's other secrets, and its labels, living `lifetime`. Refused for a spec
/// [`RunSpec::check`] refuses, one not on a provider, one without `from_snapshot`, and secrets
/// a run would refuse.
pub fn environment_request(
    spec: &RunSpec,
    lifetime: std::time::Duration,
) -> Result<eevee_sandbox::types::CreateRequest, Error> {
    let Placement::Provider(placement) = &spec.placement else {
        return Err(refused(
            "environment_request is for a run on a provider".into(),
        ));
    };
    if placement.from_snapshot.is_none() {
        return Err(refused(
            "environment_request needs placement.from_snapshot, the snapshot the environment is \
             made from"
                .into(),
        ));
    }
    let mut checked = spec.clone();
    if let Placement::Provider(p) = &mut checked.placement {
        p.environment = None;
    }
    checked.check()?;
    let cli = match &spec.agent {
        Agent::Claude { .. } => Cli::Claude,
        Agent::Codex { .. } => Cli::Codex,
        Agent::Devin { .. } => Cli::Devin,
        Agent::Cursor { .. } => Cli::Cursor,
        Agent::Acp { .. } => {
            return Err(refused(
                "environment_request is for run_once's CLIs; an ACP agent runs as a session".into(),
            ));
        }
    };
    crate::provider::prepare::environment_request(spec, placement, cli, lifetime.as_secs())
}

/// Runs `spec`'s agent once on `prompt`, until it ends, `spec.timeout` passes, or `cancel` is
/// set, on this machine or in a provider's environment, as `spec.placement` says. Events go to
/// `events` as they are read. Checks the spec first ([`RunSpec::check`]), and refuses what this
/// run can't do: on a provider, `settings: user`, `keep_session`, `resume`, and an
/// `additions.env` setting the CLI's login secret. A structured answer that doesn't fit
/// `answer_schema` is `AnswerInvalid`. A run whose CLI exits non-zero, or that completes with no
/// answer, ends `Failed`, with the reason in [`Outcome::error`]. A provider's error is
/// [`Kind::Sandbox`] with its kind, once its passing errors (`no_response`, `quota`) have been
/// retried.
pub fn run_once(
    spec: &RunSpec,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
) -> Result<Outcome, Error> {
    spec.check()?;
    if !spec.additions.files.is_empty() || !spec.additions.mcp_servers.is_empty() {
        return Err(refused(
            "run_once doesn't write additions.files or start additions.mcp_servers yet".into(),
        ));
    }
    let validator = match &spec.answer_schema {
        Some(schema) => Some(jsonschema::validator_for(schema).map_err(|e| {
            refused(format!(
                "answer_schema isn't a JSON Schema eevee can check: {e}"
            ))
        })?),
        None => None,
    };
    // Claude's command line is whole before the run's folder exists; Codex's and Devin's name
    // files in it, and Cursor's writes its settings into its home.
    let (cli, claude_line): (Cli, Option<CommandLine>) = match &spec.agent {
        Agent::Claude { model, options } => (
            Cli::Claude,
            Some(claude::command_line(spec, model.as_deref(), options)?),
        ),
        Agent::Codex { .. } => {
            codex::refuse(spec)?;
            (Cli::Codex, None)
        }
        Agent::Devin { .. } => {
            devin::refuse(spec)?;
            (Cli::Devin, None)
        }
        Agent::Cursor { .. } => {
            cursor::refuse(spec)?;
            (Cli::Cursor, None)
        }
        Agent::Acp { .. } => {
            return Err(refused(
                "run_once runs Claude, Codex, Devin, and Cursor; an ACP agent runs as a session"
                    .into(),
            ));
        }
    };
    if cancel.load(Ordering::SeqCst) {
        return Err(Error::new(
            Kind::Cancelled,
            format!("{} was cancelled before it started", cli.binary()),
        ));
    }

    match &spec.placement {
        Placement::Local => {
            let stage = std::cell::Cell::new(Stage::Setup);
            run_here(
                spec,
                prompt,
                cancel,
                events,
                cli,
                claude_line,
                validator,
                &stage,
            )
            .map_err(|error| error.or_stage(Some(stage.get())))
        }
        Placement::Provider(placement) => crate::provider::run::run_once(
            spec,
            placement,
            prompt,
            cancel,
            events,
            cli,
            claude_line,
            validator.as_ref(),
        ),
    }
}

/// [`run_once`] for Codex on this machine, with its effort checked first against the models the
/// shared app-server `server` offers ([`CodexServer::models`]), since `codex exec` takes an
/// effort its model doesn't list without an error and has no model list to ask. The check is a
/// session's ([`crate::session::TurnOptions`]): an effort `model/list` doesn't list for the
/// spec's model is refused, as is any effort when the list doesn't hold that model or the spec
/// names none; a list that can't be had fails with its own kind (`Failed` when Codex refuses it,
/// `Protocol` when it doesn't read), saying the effort couldn't be checked. Nothing runs then. A
/// spec naming no effort runs as with [`run_once`], asking for no list. `server` should run with
/// the run's login, whose account the list is for; eevee checks nothing else about it.
///
/// Refused for another agent and on a provider, where the run's Codex is the image's: a check
/// there would start an app-server in the environment, sign it in, and read its list back
/// through the redaction before every run naming an effort, so [`run_once`] there sends the
/// effort unchecked.
pub fn run_once_on(
    server: &CodexServer,
    spec: &RunSpec,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
) -> Result<Outcome, Error> {
    spec.check()?;
    let Agent::Codex { model, .. } = &spec.agent else {
        return Err(refused(
            "run_once_on checks a Codex run's effort on a shared app-server; this spec runs \
             another agent"
                .into(),
        ));
    };
    if !matches!(spec.placement, Placement::Local) {
        return Err(refused(
            "codex: run_once_on runs only on this machine; on a provider run_once sends the \
             effort unchecked"
                .into(),
        ));
    }
    codex::refuse(spec)?;
    if let Some(effort) = spec.profile.effort {
        let effort = crate::session::codex_effort(effort);
        let Some(model) = model else {
            return Err(refused(format!(
                "codex: the effort {effort} is checked against the run's model, and the spec \
                 names none; name the model, or run without an effort"
            )));
        };
        let models = server
            .models()
            .map_err(|error| crate::session::codex_unchecked(effort, error))?;
        crate::session::codex_check_listed(&models, model, effort, "the run's", "run without one")?;
    }
    run_once(spec, prompt, cancel, events)
}

/// [`run_once`] on this machine, once the spec is checked: `claude_line` is Claude's command
/// line, built before anything else.
#[allow(clippy::too_many_arguments)]
fn run_here(
    spec: &RunSpec,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
    cli: Cli,
    claude_line: Option<CommandLine>,
    validator: Option<jsonschema::Validator>,
    stage: &std::cell::Cell<Stage>,
) -> Result<Outcome, Error> {
    // The run's timeout covers its version check too: what that takes, the CLI doesn't get.
    let started = Instant::now();
    // Claude always runs in the user's home; Codex, Devin, and Cursor without the user's settings
    // in an isolated one, removed when the run ends, on every path. The user's home is the one
    // the parent environment names.
    let parent = parent_of(spec);
    let user_home = user_home_in(&parent);
    let home = match (cli, spec.profile.settings) {
        (Cli::Codex | Cli::Devin | Cli::Cursor, Settings::None) => {
            RunHome::isolated_from(&parent, cli, &spec.workdir)?
        }
        _ => RunHome::user_at(&user_home),
    };
    let mut env = run_env_from(&home, cli, &spec.additions, &parent);
    let binary = cli.check(env.get("PATH").map(String::as_str).unwrap_or("").as_ref())?;
    let checked = crate::version::check_run(cli, &binary, &env, spec.timeout, cancel)?;
    let folder = run_folder(spec, cli.binary())?;
    let line = match (&spec.agent, claude_line) {
        (_, Some(line)) => line,
        (Agent::Codex { model, options }, None) => {
            codex::command_line(spec, model.as_deref(), options, &folder, &spec.workdir)?
        }
        (Agent::Devin { model, options }, None) => {
            // The user's config is the one in the home the run gets.
            let user_home = PathBuf::from(env.get("HOME").cloned().unwrap_or_default());
            devin::command_line(
                spec,
                model.as_deref(),
                options,
                prompt,
                &folder,
                home.path(),
                &spec.workdir,
                &user_home,
            )?
        }
        // Its settings are the user's, from the home its login is linked from.
        (Agent::Cursor { model, options }, None) => cursor::command_line(
            model.as_deref(),
            options,
            home.path(),
            &cursor::user_settings(&user_home),
        )?,
        _ => unreachable!("every other agent was refused above"),
    };
    write_files(&line.files)?;
    let (stdin, stream) = stream(spec, cli, prompt, &folder, &line);
    env.extend(line.env);
    let transcript = transcript(cli, &folder);
    // Devin keeps every session: a run that doesn't keep its own deletes it once it ends, on
    // every path, while its home is still there.
    let forget = (cli == Cli::Devin && !spec.profile.keep_session).then(|| {
        let (binary, env) = (binary.clone(), env.clone());
        let (folder, workdir) = (folder.clone(), spec.workdir.clone());
        let listed = home.is_isolated();
        move || devin::forget_session(&binary, &env, &folder, &workdir, listed)
    });
    let process = Process {
        binary,
        args: line.args,
        env,
        cwd: spec.workdir.clone(),
        stdin,
        checked,
    };
    stage.set(Stage::Cli);
    let ran = process.run(
        cli,
        stream,
        &transcript,
        spec.timeout.saturating_sub(started.elapsed()),
        cancel,
        events.cloned(),
    );
    let ran = match ran {
        Ok(ran) => ran,
        Err(e) => {
            if let Some(forget) = forget {
                forget();
            }
            return Err(e);
        }
    };
    let answer_file = line.answer_file;
    finish(
        spec,
        cli,
        &folder,
        transcript,
        validator.as_ref(),
        ran,
        &|| {
            answer_file
                .as_ref()
                .and_then(|file| std::fs::read_to_string(file).ok())
        },
        forget,
    )
}

/// Builds the run's [`Outcome`] once its CLI has ended, the same for every placement: the end of
/// the stream once the CLI exited, `forget` (Devin's session deletion) next, then how the run
/// ended, its answer (`answer` reads the CLI's answer file, when it has one), and its checks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish(
    spec: &RunSpec,
    cli: Cli,
    folder: &Path,
    transcript: Transcript,
    validator: Option<&jsonschema::Validator>,
    ran: Ran,
    answer: &dyn Fn() -> Option<String>,
    forget: Option<impl FnOnce()>,
) -> Result<Outcome, Error> {
    let Ran {
        ended,
        shared,
        stderr,
    } = ran;
    let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
    if let Ended::Exited(status) = &ended {
        let said = shared.stream.exited(status.success());
        shared.forward(said);
    }
    if let Some(forget) = forget {
        forget();
    }
    let name = cli.binary();
    let place = format!("transcript in {}", folder.display());
    let exited = match &ended {
        Ended::Exited(status) => Some(*status),
        Ended::TimedOut | Ended::Cancelled => None,
    };
    let status = match ended {
        Ended::Cancelled => {
            shared.ended(EndReason::Interrupted, Some("cancelled".into()));
            return Err(
                Error::new(Kind::Cancelled, format!("{name} was cancelled ({place})"))
                    .with_transcript(&transcript),
            );
        }
        Ended::TimedOut => {
            let reason = format!("timed out after {}s", spec.timeout.as_secs_f64());
            shared.ended(EndReason::Interrupted, Some(reason.clone()));
            return Err(
                Error::new(Kind::Timeout, format!("{name} {reason} ({place})"))
                    .with_transcript(&transcript),
            );
        }
        Ended::Exited(status) => status,
    };
    let session_id = shared.stream.session_id();
    let Some(mut finished) = shared.stream.result().cloned() else {
        let message = format!(
            "{name} exited ({status}) without a result: {} ({place})",
            tail(&stderr)
        );
        shared.ended(EndReason::Failed, Some(message.clone()));
        return Err(Error::new(Kind::Failed, message)
            .with_transcript(&transcript)
            .with_status(exited.as_ref()));
    };
    // A non-zero exit fails a run even after its stream said the turn completed.
    if finished.end == EndReason::Completed && !status.success() {
        finished.end = EndReason::Failed;
        finished.error = Some(if stderr.iter().all(u8::is_ascii_whitespace) {
            format!("{name} exited ({status})")
        } else {
            tail(&stderr)
        });
    }
    if finished.end == EndReason::Completed {
        // The answer file, when the CLI wrote one, is the answer.
        if let Some(text) = answer().filter(|text| !text.trim().is_empty()) {
            finished.answer = text;
        }
        // Codex's structured answer is its answer's JSON, less the nulls its strict schema let
        // it give for optional fields.
        if let (Cli::Codex, Some(schema)) = (cli, &spec.answer_schema) {
            finished.structured = serde_json::from_str(&finished.answer).ok().map(|answer| {
                codex::without_optional_nulls(answer, schema, &|answer| {
                    validator.is_none_or(|validator| validator.is_valid(answer))
                })
            });
        }
        // Devin's and Cursor's is their answer's JSON, which they often fence.
        if let (Cli::Devin | Cli::Cursor, Some(_)) = (cli, &spec.answer_schema) {
            finished.structured = serde_json::from_str(unfenced(&finished.answer)).ok();
        }
    }
    // Without a schema, whose own check says what's missing, a run must answer something.
    if finished.end == EndReason::Completed
        && spec.answer_schema.is_none()
        && finished.answer.trim().is_empty()
    {
        finished.end = EndReason::Failed;
        finished.error = Some(format!("{name} gave no answer"));
    }
    if let (Some(validator), EndReason::Completed) = (validator, finished.end) {
        let Some(structured) = &finished.structured else {
            let message = format!("{name} gave no structured answer ({place})");
            shared.ended(EndReason::Failed, Some(message.clone()));
            return Err(Error::new(Kind::AnswerInvalid, message)
                .with_transcript(&transcript)
                .with_status(exited.as_ref()));
        };
        let problems: Vec<String> = validator
            .iter_errors(structured)
            .take(3)
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect();
        if !problems.is_empty() {
            let message = format!(
                "{name}'s structured answer doesn't fit answer_schema: {} ({place})",
                problems.join("; ")
            );
            shared.ended(EndReason::Failed, Some(message.clone()));
            return Err(Error::new(Kind::AnswerInvalid, message)
                .with_transcript(&transcript)
                .with_status(exited.as_ref()));
        }
    }
    let error = match finished.end {
        EndReason::Completed => None,
        EndReason::Failed | EndReason::Interrupted => {
            Some(finished.error.clone().unwrap_or_else(|| tail(&stderr)))
        }
    };
    shared.ended(finished.end, error.clone());
    Ok(Outcome {
        error,
        answer: finished.answer,
        structured: finished.structured,
        session_id,
        transcript,
        usage: finished.usage,
        end: finished.end,
        exit_code: status.code(),
        signal: status.signal(),
        outputs: BTreeMap::new(),
        bridges_failed: Vec::new(),
        session_archive: None,
    })
}

/// What the CLI reads on stdin, and the reader of its stream, for a run with its files in
/// `folder` (on this machine).
pub(crate) fn stream(
    spec: &RunSpec,
    cli: Cli,
    prompt: &str,
    folder: &Path,
    line: &CommandLine,
) -> (String, Box<dyn Stream>) {
    match cli {
        Cli::Claude => (prompt.to_string(), Box::new(ClaudeStream::new())),
        Cli::Codex => (codex::stdin(spec, prompt), Box::new(CodexStream::new())),
        // Devin's prompt is a file; it prints only its answer, the answer unless the prompt
        // names a file for it.
        Cli::Devin => (
            String::new(),
            Box::new(DevinStream::new(
                folder.join(devin::EXPORT_FILE),
                line.answer_file.is_none(),
            )),
        ),
        Cli::Cursor => (cursor::stdin(spec, prompt), Box::new(CursorStream::new())),
    }
}

/// The transcript files of a run whose folder is `folder`.
pub(crate) fn transcript(cli: Cli, folder: &Path) -> Transcript {
    Transcript {
        raw: folder.join(if cli == Cli::Devin {
            "stdout.log"
        } else {
            "stream.jsonl"
        }),
        events: folder.join("events.jsonl"),
        stderr: folder.join("stderr.log"),
        export: (cli == Cli::Devin).then(|| folder.join(devin::EXPORT_FILE)),
    }
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

fn failed(message: String) -> Error {
    Error::new(Kind::Failed, message)
}

/// A CLI to start.
struct Process {
    binary: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    stdin: String,
    /// The CLI's version, as eevee read it before the run.
    checked: Checked,
}

/// How a run's CLI ended.
pub(crate) enum Ended {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

/// A run whose CLI has ended: how, the stream's state and transcript, and the end of its stderr.
pub(crate) struct Ran {
    pub ended: Ended,
    pub shared: Arc<Mutex<Shared>>,
    pub stderr: Vec<u8>,
}

/// What the stream's reader and the runner share: the stream's state and the transcript files.
pub(crate) struct Shared {
    stream: Box<dyn Stream>,
    raw: File,
    events: File,
    sender: Option<mpsc::Sender<Event>>,
    /// Whether the run's last event, its [`Event::TurnEnded`], went out.
    ended: bool,
    /// The CLI's name and its version as eevee read it, for a [`Event::TurnStarted`] whose CLI
    /// doesn't say its own.
    checked: Option<AgentInfo>,
}

impl Shared {
    /// The run's shared state for `stream`, creating the raw and events transcript files; and
    /// the stderr transcript file.
    pub(crate) fn create(
        stream: Box<dyn Stream>,
        transcript: &Transcript,
        sender: Option<mpsc::Sender<Event>>,
    ) -> Result<(Arc<Mutex<Shared>>, File), Error> {
        let create = |path: &Path| {
            File::create(path).map_err(|e| failed(format!("can't write {}: {e}", path.display())))
        };
        let shared = Arc::new(Mutex::new(Shared {
            stream,
            raw: create(&transcript.raw)?,
            events: create(&transcript.events)?,
            sender,
            ended: false,
            checked: None,
        }));
        Ok((shared, create(&transcript.stderr)?))
    }

    /// Starts again with `stream` for another attempt at the run: the raw transcript starts
    /// again, and the events file keeps the events already sent.
    pub(crate) fn restart(
        &mut self,
        stream: Box<dyn Stream>,
        transcript: &Transcript,
    ) -> Result<(), Error> {
        self.stream = stream;
        self.raw = File::create(&transcript.raw)
            .map_err(|e| failed(format!("can't write {}: {e}", transcript.raw.display())))?;
        Ok(())
    }

    /// Reads one line of the CLI's stream, `bytes` with its newline when it has one; nothing once
    /// the run has ended, as a reader eevee stopped waiting for may still hand one over.
    pub(crate) fn line(&mut self, bytes: &[u8]) {
        if self.ended {
            return;
        }
        let _ = self.raw.write_all(bytes);
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        let said = self.stream.line(text);
        self.forward(said);
    }

    /// Sends what the stream said, but for how the turn ended: the run's end is known only once
    /// `run_once` has checked the exit and the answer ([`Shared::ended`]).
    fn forward(&mut self, events: Vec<Event>) {
        for event in events {
            if !matches!(event, Event::TurnEnded { .. }) {
                self.send(event);
            }
        }
    }

    /// Records the CLI's version as eevee read it, and sends its warning when it has one.
    pub(crate) fn checked(&mut self, cli: Cli, checked: &Checked) {
        self.checked = Some(AgentInfo {
            name: cli.binary().into(),
            version: Some(checked.version.clone()),
        });
        if let Some(warning) = &checked.warning {
            self.send(Event::Status {
                text: warning.clone(),
            });
        }
    }

    /// Sends `event`, to the events file and the channel; nothing once the run has ended. A
    /// [`Event::TurnStarted`] whose CLI didn't say its version gets the one eevee read.
    pub(crate) fn send(&mut self, mut event: Event) {
        if self.ended {
            return;
        }
        if let (Event::TurnStarted { agent, .. }, Some(checked)) = (&mut event, &self.checked) {
            match agent {
                Some(agent) if agent.version.is_none() => {
                    agent.version.clone_from(&checked.version)
                }
                Some(_) => {}
                None => *agent = Some(checked.clone()),
            }
        }
        if let Ok(mut json) = serde_json::to_vec(&event) {
            json.push(b'\n');
            let _ = self.events.write_all(&json);
        }
        if let Some(sender) = &self.sender {
            let _ = sender.send(event);
        }
    }

    /// Sends the run's last event, how it ended, once: what `run_once` returns, with its error.
    pub(crate) fn ended(&mut self, reason: EndReason, error: Option<String>) {
        if !self.ended {
            self.send(Event::TurnEnded { reason, error });
            self.ended = true;
            // The channel closes with the run, though a reader eevee stopped waiting for still
            // holds this.
            self.sender = None;
        }
    }
}

impl Process {
    fn run(
        self,
        cli: Cli,
        stream: Box<dyn Stream>,
        transcript: &Transcript,
        timeout: Duration,
        cancel: &AtomicBool,
        sender: Option<mpsc::Sender<Event>>,
    ) -> Result<Ran, Error> {
        let (shared, mut stderr_file) = Shared::create(stream, transcript, sender)?;
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .checked(cli, &self.checked);
        let name = cli.binary();
        let child = spawn_in_group(
            Command::new(&self.binary)
                .args(&self.args)
                .env_clear()
                .envs(&self.env)
                .current_dir(&self.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                // The run's last event says it failed, as on every other path.
                let message = format!("can't start {name} in {}: {e}", self.cwd.display());
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ended(EndReason::Failed, Some(message.clone()));
                return Err(failed(message).with_transcript(transcript));
            }
        };
        let pid = child.id();

        // The prompt goes on stdin; a CLI that never reads it ends the write when it exits.
        let mut input = child.stdin.take().expect("stdin is piped");
        let prompt = self.stdin;
        std::thread::spawn(move || {
            let _ = input.write_all(prompt.as_bytes());
        });
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let reader = Arc::clone(&shared);
        let out_done = done_tx.clone();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                match stdout.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => reader.lock().unwrap_or_else(|e| e.into_inner()).line(&line),
                }
            }
            let _ = out_done.send(());
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let mut errors = child.stderr.take().expect("stderr is piped");
        let collected = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(read @ 1..) = errors.read(&mut chunk) {
                let _ = stderr_file.write_all(&chunk[..read]);
                let mut all = collected.lock().unwrap_or_else(|e| e.into_inner());
                all.extend_from_slice(&chunk[..read]);
                // Keep the last 64 KiB.
                let excess = all.len().saturating_sub(64 * 1024);
                all.drain(..excess);
            }
            let _ = done_tx.send(());
        });

        // A timeout too far off to add to the clock is no deadline, as a session's turn has none.
        let deadline = Instant::now().checked_add(timeout);
        let ended = loop {
            if exited(pid) {
                // Whatever the CLI left running in its group, and below it, goes with it.
                stop_tree(pid, Duration::ZERO);
                break Ended::Exited(child.wait().map_err(|e| {
                    failed(format!("can't wait for {name}: {e}")).with_transcript(transcript)
                })?);
            }
            if cancel.load(Ordering::SeqCst) {
                stop_tree(pid, GRACE);
                let _ = child.wait();
                break Ended::Cancelled;
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                stop_tree(pid, GRACE);
                let _ = child.wait();
                break Ended::TimedOut;
            }
            std::thread::sleep(POLL);
        };
        // The stream's last lines; a process that left the group and holds the pipes open
        // doesn't hold the run up past the grace.
        let waited = Instant::now();
        for _ in 0..2 {
            let left = GRACE.saturating_sub(waited.elapsed());
            if done_rx.recv_timeout(left).is_err() {
                break;
            }
        }
        let stderr = stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(Ran {
            ended,
            shared,
            stderr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fenced_json_answer_is_unfenced() {
        let parsed = |text: &str| serde_json::from_str::<serde_json::Value>(unfenced(text)).ok();
        let object = serde_json::json!({"a": 1});
        for text in [
            "{\"a\": 1}",
            "```json\n{\"a\": 1}\n```",
            "```JSON\n{\"a\": 1}\n```",
            "```Json\n{\"a\": 1}\n```",
            "```\n{\"a\": 1}\n```",
            "Here it is:\n```json\n{\"a\": 1}\n```",
            "Here it is:\n```json\n{\"a\": 1}\n```\nThat's all.",
            "  ```json\n  {\"a\": 1}\n  ```  ",
        ] {
            assert_eq!(parsed(text), Some(object.clone()), "{text:?}");
        }
        assert_eq!(
            parsed("```json\n[1, 2]\n```"),
            Some(serde_json::json!([1, 2]))
        );
        // A fence the JSON itself holds stays; two answers, or another language, aren't one.
        let inside = "{\"code\": \"```json\\n{}\\n```\"}";
        assert_eq!(unfenced(inside), inside);
        for text in [
            "```json\n{\"a\": 1}\n```\n```json\n{\"a\": 2}\n```",
            "```python\n{\"a\": 1}\n```",
            "```json\n{\"a\": 1}",
        ] {
            assert_eq!(parsed(text), None, "{text:?}");
        }
    }

    #[test]
    fn nothing_goes_out_after_the_runs_end() {
        // A reader eevee stopped waiting for, after a cancel the provider never answered, may
        // still hand over lines: once the run has ended they go nowhere.
        let folder = std::env::temp_dir().join(format!("eevee-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let transcript = Transcript {
            raw: folder.join("raw"),
            events: folder.join("events"),
            stderr: folder.join("stderr"),
            export: None,
        };
        let (sender, receiver) = mpsc::channel();
        let (shared, _) =
            Shared::create(Box::new(ClaudeStream::new()), &transcript, Some(sender)).unwrap();
        let line = br#"{"type":"system","subtype":"init","session_id":"s1","model":"m"}"#;
        let mut shared = shared.lock().unwrap();
        shared.send(Event::Status {
            text: "before".into(),
        });
        shared.ended(EndReason::Interrupted, Some("cancelled".into()));
        shared.line(line);
        shared.send(Event::Status {
            text: "after".into(),
        });
        drop(shared);
        let sent: Vec<Event> = receiver.try_iter().collect();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(matches!(sent[1], Event::TurnEnded { .. }), "{sent:?}");
        assert_eq!(
            std::fs::read_to_string(&transcript.events)
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert_eq!(std::fs::read(&transcript.raw).unwrap(), b"");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
