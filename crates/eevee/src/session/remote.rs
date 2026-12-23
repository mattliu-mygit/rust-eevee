//! A session's agent on a provider ([`ProviderProcess`]): a long-running command in the
//! session's environment ([`Remote`], `provider::session_env::SessionEnvironment`), one for the
//! session's life or, for Claude, one per turn, its stdin held open for the session's
//! messages, its stdout and stderr each coming back through the redactor there
//! (`provider::redact::REDACT_STREAM`), a line at a time, with the login replaced. The agent
//! runs as a user of its own and the redactors as root (`provider::user`), so it can't write
//! past them.
//!
//! The provider sends output in chunks of any size; they are put back together into lines here.
//! A line the redactor ([`STREAM_OVER_CAP`]) or this side refused for passing the 16 MiB cap, or
//! the redactor's failure ([`STREAM_FAILED`]), ends the session: the agent's stdout ends, the
//! agent's command is cancelled, and its stderr says why, naming only the cap, never what the
//! line held. Nothing of the provider's output is read but these lines.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use eevee_os::process::{GRACE, POLL};
use eevee_sandbox::client::Running;
use eevee_sandbox::error::ErrorKind;
use eevee_sandbox::types::Stream;

use super::process::AgentProcess;
use crate::error::{Error, Kind, tail};
use crate::once::CommandLine;
use crate::provider::environment::Notes;
use crate::provider::redact::{STREAM_FAILED, STREAM_LINE_CAP, STREAM_OVER_CAP};
use crate::provider::session_env::SessionEnvironment;
use crate::registry::Cli;
use crate::spec::{ProviderPlacement, RunSpec};

/// A session's environment on a provider ([`SessionEnvironment`]) and the notes it left for the
/// session: shared by the session's agent commands, deleted once the last holder lets it go.
pub(crate) struct Remote {
    /// In a mutex only so it is `Sync`: an environment's delete-on-drop state is in cells.
    environment: Mutex<SessionEnvironment>,
    /// Where the agent starts, there.
    start: PathBuf,
    notes: Arc<Mutex<Vec<String>>>,
    /// Why no next agent command may start there: what one left running couldn't be stopped.
    broken: Mutex<Option<String>>,
}

impl Remote {
    /// Opens a session's environment for `cli` on `placement` ([`SessionEnvironment::open`]),
    /// with the files of the command line `line` gives for its home; returns it with that line.
    /// Errors name `folder`, the session's transcript folder.
    pub(crate) fn open(
        spec: &RunSpec,
        placement: &ProviderPlacement,
        cli: Cli,
        line: impl FnOnce(&Path) -> Result<CommandLine, Error>,
        folder: &Path,
    ) -> Result<(Arc<Remote>, CommandLine), Error> {
        let notes = Arc::new(Mutex::new(Vec::new()));
        let note: Notes = {
            let notes = Arc::clone(&notes);
            Arc::new(move |text| {
                notes.lock().unwrap_or_else(|e| e.into_inner()).push(text);
            })
        };
        let (environment, line) =
            SessionEnvironment::open(spec, placement, cli, line, folder, note)?;
        let remote = Remote {
            start: environment.start_folder().to_path_buf(),
            environment: Mutex::new(environment),
            notes,
            broken: Mutex::new(None),
        };
        Ok((Arc::new(remote), line))
    }

    /// The folder the agent starts in, there.
    pub(crate) fn start_folder(&self) -> &Path {
        &self.start
    }

    /// Saves the session to the placement's carry archive
    /// ([`SessionEnvironment::save_session`]); `None` without carry.
    pub(crate) fn save(&self) -> Result<Option<PathBuf>, Error> {
        self.environment().save_session()
    }

    /// Ends the session's use of the environment once its agent was stopped
    /// ([`SessionEnvironment::finish`]): in the product's own, its after commands and outputs.
    pub(crate) fn finish(&self) -> Result<super::Finished, Error> {
        self.environment().finish()
    }

    /// When the environment's lifetime ends; `None` when it doesn't.
    pub(crate) fn ends(&self) -> Option<Instant> {
        self.environment().ends()
    }

    fn environment(&self) -> std::sync::MutexGuard<'_, SessionEnvironment> {
        self.environment.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note(&self, text: String) {
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text);
    }

    /// Why no next agent command may start there, once what one left running couldn't be
    /// stopped.
    pub(crate) fn broken(&self) -> Option<String> {
        self.broken
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Where its notes go, which outlives it: its delete notes when it can't delete.
    pub(crate) fn notes(&self) -> Notebook {
        Notebook(Arc::clone(&self.notes))
    }
}

/// A session environment's notes, each the text of an [`crate::events::Event::Status`], read
/// after the environment is gone too.
#[derive(Clone)]
pub(crate) struct Notebook(Arc<Mutex<Vec<String>>>);

impl Notebook {
    /// The notes not yet taken.
    pub(crate) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// A session's agent running in an environment on a provider.
pub(crate) struct ProviderProcess {
    running: Arc<Running>,
    name: String,
    /// The environment, let go by [`AgentProcess::stop`]; `None` once it has been.
    remote: Mutex<Option<Arc<Remote>>>,
    /// Whether [`AgentProcess::stop`] stops what the agent left running, as the environment
    /// goes on for a next agent command (Claude's next turn).
    sweep: bool,
    /// Set once it has swept.
    swept: AtomicBool,
    /// Lines for the writer, which writes them to the agent's stdin; `None` once closed.
    outgoing: Mutex<Option<mpsc::Sender<String>>>,
    /// Set once the writer should give up a message the provider isn't reading.
    stop_writing: Arc<AtomicBool>,
    /// Set once the agent's command has ended.
    ended: Arc<AtomicBool>,
    /// Set once eevee cancelled the agent's command.
    cancelled: Arc<AtomicBool>,
    /// The provider's error, when the provider ended the agent's command.
    lost: Arc<Mutex<Option<Error>>>,
    stopped: AtomicBool,
    /// The agent's output's lines, until taken; in a mutex only so the process is `Sync`.
    stdout: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    stderr: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// Its environment's notes, which a delete after its stop still reaches.
    notes: Notebook,
}

impl ProviderProcess {
    /// Starts `cli` in `remote` with `line`'s arguments and variables
    /// ([`SessionEnvironment::start`]), and the threads that write its stdin and read its
    /// output. With `sweep`, stopping it also stops what it left running there.
    pub(crate) fn start(
        remote: &Arc<Remote>,
        cli: Cli,
        line: &CommandLine,
        sweep: bool,
    ) -> Result<ProviderProcess, Error> {
        let running = Arc::new(remote.environment().start(line)?);

        let stop_writing = Arc::new(AtomicBool::new(false));
        let (outgoing, lines) = mpsc::channel::<String>();
        std::thread::spawn({
            let running = Arc::clone(&running);
            let stop = Arc::clone(&stop_writing);
            move || {
                let stop = || stop.load(Ordering::SeqCst);
                for line in lines {
                    if running.write_stdin(line.as_bytes(), false, &stop).is_err() {
                        return;
                    }
                }
                let _ = running.write_stdin(&[], true, &stop);
            }
        });

        let ended = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(Mutex::new(None));
        let (stdout_tx, stdout) = mpsc::channel();
        let (stderr_tx, stderr) = mpsc::channel();
        let name = cli.binary().to_string();
        std::thread::spawn({
            let running = Arc::clone(&running);
            let (ended, cancelled, lost) = (
                Arc::clone(&ended),
                Arc::clone(&cancelled),
                Arc::clone(&lost),
            );
            let name = name.clone();
            move || {
                read_output(&running, &name, &cancelled, &lost, stdout_tx, stderr_tx);
                ended.store(true, Ordering::SeqCst);
            }
        });
        Ok(ProviderProcess {
            running,
            name,
            remote: Mutex::new(Some(Arc::clone(remote))),
            sweep,
            swept: AtomicBool::new(false),
            outgoing: Mutex::new(Some(outgoing)),
            stop_writing,
            ended,
            cancelled,
            lost,
            stopped: AtomicBool::new(false),
            stdout: Mutex::new(Some(stdout)),
            stderr: Mutex::new(Some(stderr)),
            notes: remote.notes(),
        })
    }

    /// Cancels the agent's command, as eevee's own doing.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let _ = self.running.cancel();
    }

    /// With `sweep`, once: stops every process of the agent's user in `remote`, as the
    /// environment goes on without this agent; a failure is noted.
    fn sweep(&self, remote: &Remote) {
        if !self.sweep || self.swept.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(error) = remote.environment().stop_agent_processes() {
            remote.note(format!("{}: {}", self.name, error.message));
            *remote.broken.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.message);
        }
    }

    /// Waits up to [`GRACE`] for the agent's command to end.
    fn wait_ended(&self) {
        let since = Instant::now();
        while !self.ended.load(Ordering::SeqCst) && since.elapsed() < GRACE {
            std::thread::sleep(POLL);
        }
    }
}

/// The longest line this side takes from the redactor: twice its cap, as replacing a value can
/// lengthen a line under the cap, so only output that didn't come through the redactor passes
/// it.
const LINE_LIMIT: usize = 2 * STREAM_LINE_CAP;

/// Reads the agent's command's output to its end, putting each stream's chunks back together
/// into lines: stdout's go to `stdout`, stderr's to `stderr`, a last line without its newline
/// at the end. A redactor's own line, or a line past [`LINE_LIMIT`], ends the stream it came on
/// and the command (setting `cancelled`), saying why on `stderr`; what comes after is dropped.
/// Then it keeps in `lost` the provider's error, when the provider, not the agent or eevee,
/// ended the command, before the streams end, which tells the session the agent exited.
fn read_output(
    running: &Running,
    name: &str,
    cancelled: &AtomicBool,
    lost: &Mutex<Option<Error>>,
    stdout: mpsc::Sender<Vec<u8>>,
    stderr: mpsc::Sender<Vec<u8>>,
) {
    let mut stdout = Some(stdout);
    let mut pending: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    // How much of each stream's pending bytes holds no newline.
    let mut scanned = [0; 2];
    let mut broke = false;
    while let Some((stream, data)) = running.next() {
        if broke {
            continue;
        }
        let at = match stream {
            Stream::Stdout => 0,
            Stream::Stderr => 1,
        };
        pending[at].extend_from_slice(&data);
        let mut lines = Vec::new();
        let mut from = 0;
        while let Some(end) = pending[at][scanned[at]..].iter().position(|b| *b == b'\n') {
            let end = scanned[at] + end + 1;
            lines.push(pending[at][from..end].to_vec());
            from = end;
            scanned[at] = end;
        }
        pending[at].drain(..from);
        scanned[at] = pending[at].len();
        let mut why = None;
        for line in lines {
            let text = line.strip_suffix(b"\n").unwrap_or(&line);
            if text == STREAM_OVER_CAP.as_bytes() || line.len() > LINE_LIMIT + 1 {
                why = Some(over_cap(name, stream));
                break;
            }
            if text == STREAM_FAILED.as_bytes() {
                why = Some(format!(
                    "eevee: the redaction of {name}'s {} failed, so the session ended",
                    stream_name(stream)
                ));
                break;
            }
            let to = match stream {
                Stream::Stdout => stdout.as_ref(),
                Stream::Stderr => Some(&stderr),
            };
            if let Some(to) = to {
                let _ = to.send(line);
            }
        }
        if why.is_none() && pending[at].len() > LINE_LIMIT {
            why = Some(over_cap(name, stream));
        }
        if let Some(why) = why {
            // The note goes before stdout ends, so the session's error quotes it.
            let _ = stderr.send(format!("\n{why}\n").into_bytes());
            stdout = None;
            broke = true;
            cancelled.store(true, Ordering::SeqCst);
            let _ = running.cancel();
        }
    }
    if !broke {
        if let Some(stdout) = &stdout
            && !pending[0].is_empty()
        {
            let _ = stdout.send(std::mem::take(&mut pending[0]));
        }
        if !pending[1].is_empty() {
            let _ = stderr.send(std::mem::take(&mut pending[1]));
        }
    }
    let error = match running.ended() {
        // A command eevee cancelled ends with the provider's `cancelled`.
        Err(error) if !cancelled.load(Ordering::SeqCst) || error.kind == ErrorKind::NoResponse => {
            Some(Error::new(
                Kind::Sandbox(error.kind),
                format!(
                    "the provider ended {name}'s command: {}: {}",
                    error.kind,
                    tail(error.message.as_bytes())
                ),
            ))
        }
        _ => None,
    };
    *lost.lock().unwrap_or_else(|e| e.into_inner()) = error;
    drop((stdout, stderr));
}

fn over_cap(name: &str, stream: Stream) -> String {
    format!(
        "eevee: a line of {name}'s {} was over the {} MiB cap, so the session ended",
        stream_name(stream),
        STREAM_LINE_CAP / (1024 * 1024)
    )
}

fn stream_name(stream: Stream) -> &'static str {
    match stream {
        Stream::Stdout => "output",
        Stream::Stderr => "stderr",
    }
}

/// Reads the chunks a channel hands over, in order, until its sender is gone.
struct ChannelReader {
    chunks: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl ChannelReader {
    fn new(chunks: mpsc::Receiver<Vec<u8>>) -> ChannelReader {
        ChannelReader {
            chunks,
            chunk: Vec::new(),
            at: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.chunks.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let count = buffer.len().min(self.chunk.len() - self.at);
        buffer[..count].copy_from_slice(&self.chunk[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

impl AgentProcess for ProviderProcess {
    fn write_line(&self, line: String) {
        if let Some(outgoing) = self
            .outgoing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = outgoing.send(line);
        }
    }

    fn close_stdin(&self) {
        self.outgoing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    fn take_stdout(&mut self) -> Box<dyn BufRead + Send> {
        let chunks = (self.stdout.get_mut().unwrap_or_else(|e| e.into_inner()))
            .take()
            .expect("stdout is taken once");
        Box::new(BufReader::new(ChannelReader::new(chunks)))
    }

    fn take_stderr(&mut self) -> Box<dyn Read + Send> {
        let chunks = (self.stderr.get_mut().unwrap_or_else(|e| e.into_inner()))
            .take()
            .expect("stderr is taken once");
        Box::new(ChannelReader::new(chunks))
    }

    fn exited(&self) -> bool {
        self.ended.load(Ordering::SeqCst) || self.stopped.load(Ordering::SeqCst)
    }

    fn kill(&self) {
        if !self.stopped.load(Ordering::SeqCst) {
            self.cancel();
        }
    }

    fn end(&self) {
        if !self.stopped.load(Ordering::SeqCst) {
            self.cancel();
            self.wait_ended();
            let remote = self
                .remote
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(remote) = remote {
                self.sweep(&remote);
            }
        }
    }

    fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        // Its stdin closing ends an agent that reads it to its end; the delete ends the rest.
        self.close_stdin();
        self.wait_ended();
        self.stop_writing.store(true, Ordering::SeqCst);
        self.cancel();
        self.wait_ended();
        let remote = self.remote.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(remote) = remote {
            self.sweep(&remote);
        }
    }

    fn lost(&self) -> Option<Error> {
        self.lost.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn remote(&self) -> Option<Arc<Remote>> {
        self.remote
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn notes(&self) -> Vec<String> {
        self.notes.take()
    }
}

impl Drop for ProviderProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
