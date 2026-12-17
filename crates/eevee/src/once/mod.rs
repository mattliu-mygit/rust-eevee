//! One print-mode run of an agent CLI: [`run_once`].
//!
//! The CLI runs as a process on this machine, in a process group of its own, with the run's
//! minimal environment ([`crate::env`]) and its prompt on stdin (Devin's in a file). Codex,
//! Devin, and Cursor without the user's settings run in an isolated home ([`RunHome`]), removed
//! when the run ends, on every path. Its stream
//! is read as it comes: each line goes to the run's raw transcript, the events it says go to the
//! events transcript and to the caller's channel; Devin's events come from the session it
//! exports, read once it exits. A timeout or a cancel stops the whole group: `SIGTERM`, then
//! `SIGKILL` after a short grace. When the CLI exits, whatever it left running in its group is
//! killed too.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::env::run_env;
use crate::error::{Error, Kind};
use crate::events::{EndReason, Event};
use crate::home::{RunHome, user_home};
use crate::registry::Cli;
use crate::spec::{Agent, RunSpec, Settings};
use crate::streams::Stream;
use crate::streams::claude::ClaudeStream;
use crate::streams::codex::CodexStream;
use crate::streams::cursor::CursorStream;
use crate::streams::devin::DevinStream;

mod claude;
mod codex;
mod cursor;
mod devin;

/// A CLI's command line after the binary, the variables it sets on top of the run's
/// environment, and the file it writes its answer to, when it writes one.
pub(crate) struct CommandLine {
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub answer_file: Option<PathBuf>,
}

/// The first line of a level `none` prompt, for a CLI whose tools are off only by its settings:
/// a denied tool request ends its turn with no answer.
pub(crate) const NO_TOOLS: &str = "You have no tools in this call. Any tool request is denied and \
ends the call with no answer. Answer from the text below alone.";

/// `text` with a code fence around the whole of it dropped, when what it holds is one JSON
/// object, as Devin and Cursor often write one.
pub(crate) fn unfenced(text: &str) -> &str {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .map(|rest| rest.strip_prefix("json").unwrap_or(rest).trim());
    match inner {
        Some(inner) if inner.starts_with('{') && inner.ends_with('}') => inner,
        _ => text,
    }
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

/// How long a stopped CLI gets between `SIGTERM` and `SIGKILL`, and how long the stream's last
/// lines get to arrive after the CLI exits.
const GRACE: Duration = Duration::from_secs(2);
/// How often the runner looks at the CLI, the clock, and `cancel`.
const POLL: Duration = Duration::from_millis(20);

/// Runs `spec`'s agent once on `prompt`, until it ends, `spec.timeout` passes, or `cancel` is
/// set. Events go to `events` as they are read. Checks the spec first ([`RunSpec::check`]), and
/// refuses what this run can't do. A structured answer that doesn't fit `answer_schema` is
/// `AnswerInvalid`. A run whose CLI exits non-zero, or that completes with no answer, ends
/// `Failed`, with the reason in [`Outcome::error`].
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
        Agent::Cursor { .. } => (Cli::Cursor, None),
        Agent::Acp { .. } => {
            return Err(refused(
                "run_once runs Claude, Codex, Devin, and Cursor; an ACP agent runs as a session"
                    .into(),
            ));
        }
    };
    if cancel.load(Ordering::SeqCst) {
        return Err(Error {
            kind: Kind::Cancelled,
            message: format!("{} was cancelled before it started", cli.binary()),
        });
    }

    // Claude always runs in the user's home; Codex, Devin, and Cursor without the user's settings
    // in an isolated one, removed when the run ends, on every path.
    let home = match (cli, spec.profile.settings) {
        (Cli::Codex | Cli::Devin | Cli::Cursor, Settings::None) => {
            RunHome::isolated(cli, &spec.workdir)?
        }
        _ => RunHome::user(),
    };
    let mut env = run_env(&home, cli, &spec.additions);
    let binary = cli.check(env.get("PATH").map(String::as_str).unwrap_or("").as_ref())?;
    let folder = run_folder(spec, cli)?;
    let line = match (&spec.agent, claude_line) {
        (_, Some(line)) => line,
        (Agent::Codex { model, options }, None) => {
            let line = codex::command_line(spec, model.as_deref(), options, &folder)?;
            if let Some(schema) = &spec.answer_schema {
                let path = folder.join(codex::SCHEMA_FILE);
                let text = serde_json::to_string(&codex::strict_schema(schema))
                    .map_err(|e| refused(format!("answer_schema can't be written as JSON: {e}")))?;
                std::fs::write(&path, text)
                    .map_err(|e| failed(format!("can't write {}: {e}", path.display())))?;
            }
            line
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
                &home,
                &user_home,
            )?
        }
        // Its settings are the user's, from the home its login is linked from.
        (Agent::Cursor { model, options }, None) => {
            cursor::command_line(model.as_deref(), options, &home, &user_home())?
        }
        _ => unreachable!("every other agent was refused above"),
    };
    env.extend(line.env);
    let (stdin, stream): (String, Box<dyn Stream>) = match cli {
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
    };
    let transcript = Transcript {
        raw: folder.join(if cli == Cli::Devin {
            "stdout.log"
        } else {
            "stream.jsonl"
        }),
        events: folder.join("events.jsonl"),
        stderr: folder.join("stderr.log"),
        export: (cli == Cli::Devin).then(|| folder.join(devin::EXPORT_FILE)),
    };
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
    };
    let ran = process.run(
        cli,
        stream,
        &transcript,
        spec.timeout,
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
    let status = match ended {
        Ended::Cancelled => {
            shared.ended(EndReason::Interrupted, Some("cancelled".into()));
            return Err(Error {
                kind: Kind::Cancelled,
                message: format!("{name} was cancelled ({place})"),
            });
        }
        Ended::TimedOut => {
            let reason = format!("timed out after {}s", spec.timeout.as_secs_f64());
            shared.ended(EndReason::Interrupted, Some(reason.clone()));
            return Err(Error {
                kind: Kind::Timeout,
                message: format!("{name} {reason} ({place})"),
            });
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
        return Err(Error {
            kind: Kind::Failed,
            message,
        });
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
        if let Some(text) = line
            .answer_file
            .as_ref()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .filter(|text| !text.trim().is_empty())
        {
            finished.answer = text;
        }
        // Codex's structured answer is its answer's JSON, less the nulls its strict schema let
        // it give for optional fields.
        if let (Cli::Codex, Some(schema)) = (cli, &spec.answer_schema) {
            finished.structured =
                serde_json::from_str(&finished.answer)
                    .ok()
                    .map(|mut answer: serde_json::Value| {
                        codex::drop_optional_nulls(&mut answer, schema);
                        answer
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
    if let (Some(validator), EndReason::Completed) = (&validator, finished.end) {
        let Some(structured) = &finished.structured else {
            let message = format!("{name} gave no structured answer ({place})");
            shared.ended(EndReason::Failed, Some(message.clone()));
            return Err(Error {
                kind: Kind::AnswerInvalid,
                message,
            });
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
            return Err(Error {
                kind: Kind::AnswerInvalid,
                message,
            });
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
    })
}

/// The events a CLI's printed stream says, read line by line as [`run_once`] reads them, such as
/// a run's raw transcript read again. Devin prints only its answer and its events come from its
/// export, so Devin is refused.
pub fn replay(cli: Cli, raw: &str) -> Result<Vec<Event>, Error> {
    let mut stream: Box<dyn Stream> = match cli {
        Cli::Claude => Box::new(ClaudeStream::new()),
        Cli::Codex => Box::new(CodexStream::new()),
        Cli::Cursor => Box::new(CursorStream::new()),
        Cli::Devin => {
            return Err(refused(
                "Devin's events come from its export, not what it prints".into(),
            ));
        }
    };
    let mut events: Vec<Event> = raw.lines().flat_map(|line| stream.line(line)).collect();
    events.extend(stream.exited(true));
    Ok(events)
}

fn refused(message: String) -> Error {
    Error {
        kind: Kind::Refused,
        message,
    }
}

fn failed(message: String) -> Error {
    Error {
        kind: Kind::Failed,
        message,
    }
}

/// The last part of the CLI's stderr, for an error message.
fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let start = text
        .char_indices()
        .rev()
        .nth(999)
        .map_or(0, |(index, _)| index);
    if text.is_empty() {
        "no stderr".into()
    } else {
        text[start..].to_string()
    }
}

/// A new folder for one run's transcript, only this user can read, inside the spec's
/// `transcript_dir` (the workdir's parent when that is empty).
fn run_folder(spec: &RunSpec, cli: Cli) -> Result<PathBuf, Error> {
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
            "{}-{seconds}-{}-{}",
            cli.binary(),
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

/// A CLI to start.
struct Process {
    binary: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    stdin: String,
}

enum Ended {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

struct Ran {
    ended: Ended,
    shared: Arc<Mutex<Shared>>,
    stderr: Vec<u8>,
}

/// What the stream's reader and the runner share: the stream's state and the transcript files.
struct Shared {
    stream: Box<dyn Stream>,
    raw: File,
    events: File,
    sender: Option<mpsc::Sender<Event>>,
    /// Whether the run's last event, its [`Event::TurnEnded`], went out.
    ended: bool,
}

impl Shared {
    fn line(&mut self, bytes: &[u8]) {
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

    fn send(&mut self, event: Event) {
        if let Ok(mut json) = serde_json::to_vec(&event) {
            json.push(b'\n');
            let _ = self.events.write_all(&json);
        }
        if let Some(sender) = &self.sender {
            let _ = sender.send(event);
        }
    }

    /// Sends the run's last event, how it ended, once: what `run_once` returns, with its error.
    fn ended(&mut self, reason: EndReason, error: Option<String>) {
        if !self.ended {
            self.ended = true;
            self.send(Event::TurnEnded { reason, error });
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
        let create = |path: &Path| {
            File::create(path).map_err(|e| failed(format!("can't write {}: {e}", path.display())))
        };
        let shared = Arc::new(Mutex::new(Shared {
            stream,
            raw: create(&transcript.raw)?,
            events: create(&transcript.events)?,
            sender,
            ended: false,
        }));
        let mut stderr_file = create(&transcript.stderr)?;
        let name = cli.binary();
        let mut child = Command::new(&self.binary)
            .args(&self.args)
            .env_clear()
            .envs(&self.env)
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| failed(format!("can't start {name} in {}: {e}", self.cwd.display())))?;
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

        let deadline = Instant::now() + timeout;
        let ended = loop {
            if exited(pid) {
                // Whatever the CLI left running in its group goes with it.
                signal_group(pid, libc::SIGKILL);
                break Ended::Exited(
                    child
                        .wait()
                        .map_err(|e| failed(format!("can't wait for {name}: {e}")))?,
                );
            }
            if cancel.load(Ordering::SeqCst) {
                stop(pid, &mut child);
                break Ended::Cancelled;
            }
            if Instant::now() >= deadline {
                stop(pid, &mut child);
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

/// Stops a CLI's process group: `SIGTERM`, then `SIGKILL` once the CLI exits or the grace
/// passes, and reaps the CLI.
fn stop(pid: u32, child: &mut std::process::Child) {
    signal_group(pid, libc::SIGTERM);
    let since = Instant::now();
    while !exited(pid) && since.elapsed() < GRACE {
        std::thread::sleep(POLL);
    }
    signal_group(pid, libc::SIGKILL);
    let _ = child.wait();
}

fn signal_group(pid: u32, signal: i32) {
    // The CLI leads its own process group, whose id is its pid. Until the CLI is reaped its pid
    // can't be reused, so the signal can't reach another process.
    unsafe {
        libc::killpg(pid as libc::pid_t, signal);
    }
}

/// Whether the CLI has exited, without reaping it (see [`signal_group`]).
fn exited(pid: u32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == -1 {
        // Already reaped, or not our child: either way it isn't running.
        return true;
    }
    info.si_signo != 0
}
