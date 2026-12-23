//! How a session's agent starts: on this machine, in its workdir, in a process group of its own
//! with the run's environment ([`local_start`]); or on a provider, in the session's environment
//! ([`remote_start`]); and the transcript files it writes ([`transcript_files`]).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::conn::Cleanup;
use super::process::{AgentProcess, LocalProcess};
use super::remote::{ProviderProcess, Remote};
use super::{claude, codex};
use crate::env::{acp_env_from, parent_of, run_env_from};
use crate::error::{Error, Kind};
use crate::home::{RunHome, user_home_in};
use crate::once::{CommandLine, Transcript, devin, run_folder};
use crate::registry::{Cli, which};
use crate::spec::{Agent, RunSpec, Settings};

/// An agent just started, with what its session needs of it.
pub(super) struct Started {
    pub(super) process: Box<dyn AgentProcess>,
    /// The agent's name in messages.
    pub(super) name: String,
    /// The folder it started in, where it is.
    pub(super) cwd: PathBuf,
    pub(super) cleanup: Option<Cleanup>,
    /// Its home on this machine.
    pub(super) home: Option<RunHome>,
    /// Its version, as eevee read it before starting it.
    pub(super) checked: Option<crate::version::Checked>,
}

/// A session's transcript files, open to write.
pub(super) struct TranscriptFiles {
    pub(super) raw: File,
    pub(super) events: File,
    pub(super) stderr: File,
}

/// The transcript in `folder`, its files created, or appended to when `resumed`.
pub(super) fn transcript_files(
    folder: &Path,
    resumed: bool,
) -> Result<(Transcript, TranscriptFiles), Error> {
    let transcript = transcript_in(folder);
    let create = |path: &Path| {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(resumed)
            .truncate(!resumed)
            .open(path)
            .map_err(|e| Error::failed(format!("can't write {}: {e}", path.display())))
    };
    let files = TranscriptFiles {
        raw: create(&transcript.raw)?,
        events: create(&transcript.events)?,
        stderr: create(&transcript.stderr)?,
    };
    Ok((transcript, files))
}

/// Starts `cli` on the spec's provider: Devin's `--config <file> acp [--model=M]`, its config
/// the one a run on a provider gets at a level with tools, in the environment's home
/// ([`devin::tools_home_file`]), or Codex's `app-server` ([`codex::command_line`]), each in an
/// environment of its own ([`Remote::open`]); or a Claude turn's process opening `claude`'s
/// session in the session's environment, which outlives it.
pub(super) fn remote_start(
    spec: &RunSpec,
    placement: &crate::spec::ProviderPlacement,
    cli: Cli,
    claude: Option<(&claude::Opening, &Arc<Remote>)>,
    resumed: Option<&Transcript>,
) -> Result<(Started, Transcript, TranscriptFiles), Error> {
    let name = cli.binary().to_string();
    let folder = match resumed.and_then(|t| t.raw.parent()) {
        Some(folder) => folder.to_path_buf(),
        None => run_folder(spec, &name)?,
    };
    let (transcript, files) = transcript_files(&folder, resumed.is_some())?;
    let with_transcript = |error: Error| error.with_transcript(&transcript);
    let (remote, line) = match claude {
        Some((opening, remote)) => {
            let Agent::Claude { model, options } = &spec.agent else {
                unreachable!("a Claude spec");
            };
            let line = claude::command_line(spec, model.as_deref(), options, opening)
                .map_err(with_transcript)?;
            (Arc::clone(remote), line)
        }
        None => Remote::open(
            spec,
            placement,
            cli,
            |home| remote_line(spec, home),
            &folder,
        )
        .map_err(with_transcript)?,
    };
    let process =
        ProviderProcess::start(&remote, cli, &line, claude.is_some()).map_err(with_transcript)?;
    let started = Started {
        process: Box::new(process),
        name,
        cwd: remote.start_folder().to_path_buf(),
        cleanup: None,
        home: None,
        checked: None,
    };
    Ok((started, transcript, files))
}

/// The command line of a session's own agent on a provider, for its `home` there: Devin's or
/// Codex's.
fn remote_line(spec: &RunSpec, home: &Path) -> Result<CommandLine, Error> {
    let mut line = CommandLine::default();
    match &spec.agent {
        Agent::Devin { model, options } => {
            let (config, text) = devin::tools_home_file(home, spec, options)?;
            line.files.push((config.clone(), text.into_bytes()));
            if let Some((hook, text)) = devin::reject_file(&config, &options.reject) {
                line.files.push((hook, text.into_bytes()));
            }
            line.args = crate::cli::devin::acp_args(Some(&config), model.as_deref(), options);
            line.env = crate::cli::devin::env(options);
        }
        Agent::Codex { model, options } => {
            line.args = codex::command_line(spec, model.as_deref(), options);
        }
        _ => unreachable!("refused before"),
    }
    Ok(line)
}

/// Starts the agent on this machine, in its workdir, in a process group of its own.
pub(super) fn local_start(
    spec: &RunSpec,
    claude: Option<&claude::Opening>,
    resumed: Option<&Transcript>,
) -> Result<(Started, Transcript, TranscriptFiles), Error> {
    let preset = spec.agent.cli();
    // Claude always runs in the user's home, its settings turned off by flags. The user's
    // home is the one the parent environment names.
    let parent = parent_of(spec);
    let user_home = user_home_in(&parent);
    let home = match (preset, spec.profile.settings) {
        (Some(Cli::Claude), _) => RunHome::user_at(&user_home),
        (Some(cli), Settings::None) => RunHome::isolated(&parent, cli, Some(&spec.workdir))?,
        _ => RunHome::user_at(&user_home),
    };
    let mut env = match (&spec.agent, preset) {
        (Agent::Acp { env, .. }, _) => acp_env_from(&home, env, &spec.additions, &parent),
        (_, Some(cli)) => run_env_from(&home, cli, &spec.additions, &parent),
        _ => unreachable!("refused before"),
    };
    let path = env.get("PATH").cloned().unwrap_or_default();
    let (binary, name) = match (&spec.agent, preset) {
        (Agent::Acp { command, .. }, _) => {
            let program = &command[0];
            let binary = if program.contains('/') {
                PathBuf::from(program)
            } else {
                which(program, path.as_ref()).ok_or_else(|| {
                    Error::new(Kind::CliMissing, format!("`{program}` isn't on PATH"))
                })?
            };
            let name = Path::new(program)
                .file_name()
                .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned());
            (binary, name)
        }
        (_, Some(cli)) => (cli.check(path.as_ref())?, cli.binary().to_string()),
        _ => unreachable!("refused before"),
    };
    // A custom ACP command's version isn't checked: eevee doesn't know its versions.
    // Starting a session isn't a turn, which `timeout` bounds: its version check has its own.
    let checked = match preset {
        Some(cli) => Some(crate::version::check_run(
            cli,
            &binary,
            &env,
            crate::version::TIMEOUT,
            &AtomicBool::new(false),
        )?),
        None => None,
    };
    let folder = match resumed.and_then(|t| t.raw.parent()) {
        Some(folder) => folder.to_path_buf(),
        None => run_folder(spec, if preset.is_some() { &name } else { "acp" })?,
    };
    let mut args: Vec<String> = Vec::new();
    let mut cleanup = None;
    match &spec.agent {
        Agent::Devin { model, options } => {
            // The run's rules and compaction threshold go in a copy of the user's config, which
            // Devin may rewrite.
            let rules = !options.allow.is_empty()
                || !options.deny.is_empty()
                || !options.reject.is_empty()
                || options.context_budget.is_some();
            let config = if rules {
                let user_home = PathBuf::from(env.get("HOME").cloned().unwrap_or_default());
                let (file, text) = devin::user_config_file(&user_home, &folder, spec, options)?;
                let hook = devin::reject_file(&file, &options.reject);
                let files: Vec<_> = (std::iter::once((file.clone(), text)).chain(hook))
                    .map(|(path, text)| (path, text.into_bytes()))
                    .collect();
                crate::once::write_files(&files)?;
                Some(file)
            } else {
                None
            };
            args = crate::cli::devin::acp_args(config.as_deref(), model.as_deref(), options);
            env.extend(crate::cli::devin::env(options));
            if !spec.profile.keep_session {
                cleanup = Some(Cleanup {
                    binary: binary.clone(),
                    env: env.clone(),
                    folder: folder.clone(),
                });
            }
        }
        Agent::Cursor { model, options } => {
            if let Some(model) = model {
                args.push(format!("--model={model}"));
            }
            args.push("acp".into());
            args.extend(options.extra_args_unchecked.iter().cloned());
        }
        Agent::Acp { command, .. } => args.extend(command[1..].iter().cloned()),
        Agent::Claude { model, options } => {
            let opening = claude.expect("Claude opens a session");
            let line = claude::command_line(spec, model.as_deref(), options, opening)?;
            args = line.args;
            env.extend(line.env);
        }
        Agent::Codex { model, options } => {
            args = codex::command_line(spec, model.as_deref(), options);
        }
    }
    let (transcript, files) = transcript_files(&folder, resumed.is_some())?;
    let process = LocalProcess::spawn(&binary, &args, &env, &spec.workdir).map_err(|e| {
        Error::failed(format!(
            "can't start {name} in {}: {e}",
            spec.workdir.display()
        ))
        .with_transcript(&transcript)
    })?;
    let started = Started {
        process: Box::new(process),
        name,
        cwd: spec.workdir.clone(),
        cleanup,
        home: Some(home),
        checked,
    };
    Ok((started, transcript, files))
}

/// A session's transcript files in `folder`.
fn transcript_in(folder: &Path) -> Transcript {
    Transcript {
        raw: folder.join("stream.jsonl"),
        events: folder.join("events.jsonl"),
        stderr: folder.join("stderr.log"),
        export: None,
    }
}
