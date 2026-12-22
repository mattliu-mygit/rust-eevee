//! A provider spoken to in raw JSON-RPC lines, for the cases that check what the client hides:
//! the versions `initialize` lists, `cancel`'s own answer, and every byte the provider writes.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee_sandbox::error::Error;
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};

/// How much of the provider's stderr an error message quotes.
const STDERR_QUOTE: usize = 2048;
/// How long a provider may take to exit after its stdin closes before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// How long [`Raw::finish`] waits for the rest of the provider's stdout and stderr once it has
/// exited. A process started at the same moment can inherit the pipes on macOS and hold them open,
/// so their end can't be waited for without a limit.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// A provider process started as `<command> serve`, with everything it has written so far.
pub(crate) struct Raw {
    child: Child,
    /// `None` once closed.
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Closes when the provider's stderr has ended and all of it is read.
    stderr_ended: Receiver<()>,
    /// Every line the provider wrote to stdout, in order.
    pub(crate) stdout: Vec<String>,
    /// The lines that are JSON-RPC 2.0 messages, decoded.
    messages: Vec<Value>,
    /// The lines that aren't.
    pub(crate) bad_lines: Vec<String>,
    next_id: u64,
}

impl Raw {
    pub(crate) fn spawn(command: &[String]) -> Result<Raw, String> {
        let (program, args) = command
            .split_first()
            .ok_or("the provider's command is empty")?;
        let mut child = Command::new(program)
            .args(args)
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()
            .map_err(|e| format!("can't start {program}: {e}"))?;
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            while let Ok(1..) = stdout.read_until(b'\n', &mut line) {
                let text = String::from_utf8_lossy(&line).trim_end().to_string();
                if sender.send(text).is_err() {
                    return;
                }
                line.clear();
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let mut pipe = child.stderr.take().expect("stderr is piped");
        let (ended, stderr_ended) = channel::<()>();
        std::thread::spawn({
            let stderr = stderr.clone();
            move || {
                let _ended = ended;
                let mut buffer = [0; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut buffer) {
                    stderr.lock().unwrap().extend_from_slice(&buffer[..n]);
                }
            }
        });
        Ok(Raw {
            stdin: child.stdin.take(),
            child,
            lines,
            stderr,
            stderr_ended,
            stdout: Vec::new(),
            messages: Vec::new(),
            bad_lines: Vec::new(),
            next_id: 0,
        })
    }

    /// Sends a request and returns its id.
    pub(crate) fn send(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let stdin = self
            .stdin
            .as_mut()
            .ok_or("the provider's stdin is closed")?;
        let written = writeln!(stdin, "{message}").and_then(|()| stdin.flush());
        written.map_err(|e| format!("can't write to the provider: {e}{}", self.stderr_tail()))?;
        Ok(id)
    }

    /// Sends a notification, which has no id and gets no answer.
    pub(crate) fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let stdin = self
            .stdin
            .as_mut()
            .ok_or("the provider's stdin is closed")?;
        let written = writeln!(stdin, "{message}").and_then(|()| stdin.flush());
        written.map_err(|e| format!("can't write to the provider: {e}{}", self.stderr_tail()))
    }

    /// Sends a request and waits up to `timeout` for its answer.
    pub(crate) fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Result<Value, Error>, String> {
        let id = self.send(method, params)?;
        self.answer(id, timeout)
    }

    /// Waits up to `timeout` for request `id`'s answer: its result, or its error.
    pub(crate) fn answer(
        &mut self,
        id: u64,
        timeout: Duration,
    ) -> Result<Result<Value, Error>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(answer) = self.find_answer(id) {
                return answer;
            }
            self.read(deadline, || {
                format!(
                    "no answer to request {id} within {} seconds",
                    timeout.as_secs()
                )
            })?;
        }
    }

    pub(crate) fn answered(&self, id: u64) -> bool {
        self.find_answer(id).is_some()
    }

    /// Reads what the provider writes until `done` holds, for up to `timeout`.
    pub(crate) fn wait_until(
        &mut self,
        timeout: Duration,
        what: &str,
        done: impl Fn(&Raw) -> bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while !done(self) {
            self.read(deadline, || {
                format!("{what} didn't happen within {} seconds", timeout.as_secs())
            })?;
        }
        Ok(())
    }

    /// What an `exec` request's command wrote to `stream` (`stdout` or `stderr`) so far.
    pub(crate) fn output(&self, request_id: u64, stream: &str) -> Vec<u8> {
        self.messages
            .iter()
            .filter(|m| m["method"] == "exec/output")
            .map(|m| &m["params"])
            .filter(|p| p["request_id"] == request_id && p["stream"] == stream)
            .filter_map(|p| BASE64.decode(p["data_base64"].as_str()?).ok())
            .flatten()
            .collect()
    }

    /// Closes the provider's stdin, waits for it to exit (killing it after 5 seconds), and reads
    /// the rest of its stdout and stderr, so a scan of what it wrote sees its last lines.
    pub(crate) fn finish(&mut self) {
        self.close();
        let until = Instant::now() + DRAIN_GRACE;
        while let Ok(line) = self
            .lines
            .recv_timeout(until.saturating_duration_since(Instant::now()))
        {
            self.keep(line);
        }
        let _ = self
            .stderr_ended
            .recv_timeout(until.saturating_duration_since(Instant::now()));
    }

    /// Everything the provider wrote, each with where it was: every stdout line as written,
    /// every string in its messages unescaped, each command's output per stream, and its stderr.
    pub(crate) fn everything_written(&self) -> Vec<(String, Vec<u8>)> {
        let mut written: Vec<_> = self
            .stdout
            .iter()
            .map(|line| {
                (
                    "a line on its stdout".to_string(),
                    line.clone().into_bytes(),
                )
            })
            .collect();
        let mut strings = Vec::new();
        for message in &self.messages {
            collect_strings(message, &mut strings);
        }
        written.extend(
            strings
                .into_iter()
                .map(|text| ("a string in a message".to_string(), text.into_bytes())),
        );
        let mut outputs = std::collections::BTreeSet::new();
        for message in self
            .messages
            .iter()
            .filter(|m| m["method"] == "exec/output")
        {
            let params = &message["params"];
            if let (Some(id), Some(stream)) =
                (params["request_id"].as_u64(), params["stream"].as_str())
            {
                outputs.insert((id, stream.to_string()));
            }
        }
        for (id, stream) in outputs {
            let place = format!("the {stream} of the command of request {id}");
            written.push((place, self.output(id, &stream)));
        }
        written.push(("its stderr".to_string(), self.stderr()));
        written
    }

    /// Everything the provider wrote to stderr so far.
    pub(crate) fn stderr(&self) -> Vec<u8> {
        self.stderr.lock().unwrap().clone()
    }

    fn find_answer(&self, id: u64) -> Option<Result<Result<Value, Error>, String>> {
        let message = self
            .messages
            .iter()
            .find(|m| m["id"] == id && m.get("method").is_none())?;
        if let Some(result) = message.get("result") {
            return Some(Ok(Ok(result.clone())));
        }
        let error = message.get("error").cloned().unwrap_or_default();
        Some(serde_json::from_value(error.clone()).map(Err).map_err(|e| {
            format!("the answer to request {id} isn't the contract's error object: {error}: {e}")
        }))
    }

    /// Reads one line the provider wrote, waiting until `deadline`.
    fn read(
        &mut self,
        deadline: Instant,
        timed_out: impl FnOnce() -> String,
    ) -> Result<(), String> {
        match self
            .lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(line) => {
                self.keep(line);
                Ok(())
            }
            Err(RecvTimeoutError::Timeout) => Err(timed_out()),
            Err(RecvTimeoutError::Disconnected) => {
                // Its last stderr, such as why it exited, may still be on its way.
                let _ = self.stderr_ended.recv_timeout(DRAIN_GRACE);
                Err(format!(
                    "the provider closed its stdout{}",
                    self.stderr_tail()
                ))
            }
        }
    }

    fn keep(&mut self, line: String) {
        match serde_json::from_str::<Value>(&line) {
            Ok(message) if message["jsonrpc"] == "2.0" => self.messages.push(message),
            _ => self.bad_lines.push(line.clone()),
        }
        self.stdout.push(line);
    }

    /// Closes the provider's stdin, waits up to 5 seconds for it to exit, and kills it if it
    /// hasn't.
    fn close(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + EXIT_GRACE;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Ok(Some(_)) | Err(_) => return,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn stderr_tail(&self) -> String {
        let stderr = self.stderr();
        let tail = String::from_utf8_lossy(&stderr[stderr.len().saturating_sub(STDERR_QUOTE)..]);
        match tail.trim() {
            "" => String::new(),
            tail => format!("; its stderr ends:\n{tail}"),
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        self.close();
    }
}

/// Every string in `value`, object keys included.
fn collect_strings(value: &Value, strings: &mut Vec<String>) {
    match value {
        Value::String(text) => strings.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, strings)),
        Value::Object(fields) => {
            for (key, field) in fields {
                strings.push(key.clone());
                collect_strings(field, strings);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_that_closes_its_stdout_is_quoted_with_its_last_stderr() {
        // It closes its stdout at once and says why on stderr a moment later.
        let command = [
            "/bin/sh",
            "-c",
            "exec 1>&-; sleep 0.3; echo 'why it exited' >&2",
            "provider",
        ]
        .map(String::from);
        let mut raw = Raw::spawn(&command).unwrap();
        let error = raw.answer(0, Duration::from_secs(5)).unwrap_err();
        assert!(
            error.starts_with("the provider closed its stdout"),
            "{error}"
        );
        assert!(error.contains("why it exited"), "{error}");
    }
}
