//! A session's agent on a provider ([`ProviderProcess`]): one long-running command in an
//! environment of the session's own (`provider::run::start_agent`), its stdin held open for the
//! session's messages, its stdout and stderr each coming back through the redactor there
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
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use eevee_sandbox::client::Running;
use eevee_sandbox::error::ErrorKind;
use eevee_sandbox::types::Stream;

use super::process::AgentProcess;
use crate::error::{Error, Kind};
use crate::once::CommandLine;
use crate::process::{GRACE, POLL, tail};
use crate::provider::redact::{STREAM_FAILED, STREAM_LINE_CAP, STREAM_OVER_CAP};
use crate::provider::run::{Notes, OpenEnvironment, start_agent};
use crate::registry::Cli;
use crate::spec::{ProviderPlacement, RunSpec};

/// A session's agent running in an environment on a provider.
pub(crate) struct ProviderProcess {
    running: Arc<Running>,
    /// The environment, deleted by [`AgentProcess::stop`]; `None` once it has been.
    environment: Mutex<Option<OpenEnvironment<'static>>>,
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
    /// The environment's notes not yet taken ([`AgentProcess::notes`]).
    notes: Arc<Mutex<Vec<String>>>,
}

impl ProviderProcess {
    /// Starts `cli` with the arguments `line` gives for the environment's home on `placement`
    /// (`start_agent`, which names `folder`, the session's transcript folder, in its errors),
    /// and the threads that write its stdin and read its output; also the folder it started in,
    /// in the environment.
    pub(crate) fn start(
        spec: &RunSpec,
        placement: &ProviderPlacement,
        cli: Cli,
        line: impl FnOnce(&Path) -> Result<CommandLine, Error>,
        folder: &Path,
    ) -> Result<(ProviderProcess, std::path::PathBuf), Error> {
        let notes = Arc::new(Mutex::new(Vec::new()));
        let note: Notes = {
            let notes = Arc::clone(&notes);
            Arc::new(move |text| {
                notes.lock().unwrap_or_else(|e| e.into_inner()).push(text);
            })
        };
        let started = start_agent(spec, placement, cli, line, folder, note)?;
        let running = Arc::new(started.running);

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
        std::thread::spawn({
            let running = Arc::clone(&running);
            let (ended, cancelled, lost) = (
                Arc::clone(&ended),
                Arc::clone(&cancelled),
                Arc::clone(&lost),
            );
            let name = cli.binary().to_string();
            move || {
                read_output(&running, &name, &cancelled, &lost, stdout_tx, stderr_tx);
                ended.store(true, Ordering::SeqCst);
            }
        });
        let process = ProviderProcess {
            running,
            environment: Mutex::new(Some(started.environment)),
            outgoing: Mutex::new(Some(outgoing)),
            stop_writing,
            ended,
            cancelled,
            lost,
            stopped: AtomicBool::new(false),
            stdout: Mutex::new(Some(stdout)),
            stderr: Mutex::new(Some(stderr)),
            notes,
        };
        Ok((process, started.start))
    }

    /// Cancels the agent's command, as eevee's own doing.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let _ = self.running.cancel();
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
        let environment = self
            .environment
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(environment);
    }

    fn lost(&self) -> Option<Error> {
        self.lost.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.notes.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for ProviderProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
