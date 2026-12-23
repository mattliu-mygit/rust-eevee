//! The agent process a session talks to: the lines it reads on stdin, the lines it writes on
//! stdout, its stderr, and how it is stopped. The session's protocol code (`session/mod.rs`
//! and the protocols' modules) sees only [`AgentProcess`], so the same code drives an agent on
//! this machine ([`LocalProcess`]) or one elsewhere.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::{Mutex, MutexGuard, mpsc};

use crate::process;
use eevee_sandbox::spawn::Spawn;

/// A running agent, as a session uses it.
pub(crate) trait AgentProcess: Send + Sync {
    /// Queues `line`, which ends in a newline, for the agent's stdin; dropped once its stdin
    /// is closed. A writer of its own writes it, so nobody waits on a full pipe.
    fn write_line(&self, line: String);
    /// Closes the agent's stdin once what is queued has gone.
    fn close_stdin(&self);
    /// The agent's stdout; taken once, before the process is shared.
    fn take_stdout(&mut self) -> Box<dyn BufRead + Send>;
    /// The agent's stderr; taken once, before the process is shared.
    fn take_stderr(&mut self) -> Box<dyn Read + Send>;
    /// Whether the agent has exited; true once it was stopped.
    fn exited(&self) -> bool;
    /// Kills the agent and everything it started, at once; nothing once it was stopped.
    fn kill(&self);
    /// Ends the agent and everything it started, its own exit given a grace first, and keeps
    /// it for [`AgentProcess::stop`]; nothing once it was stopped.
    fn end(&self);
    /// Stops the agent and everything it started, once: what it started is found before its
    /// stdin closes, which can end it, then it is ended as [`AgentProcess::end`] does and
    /// released.
    fn stop(&self);
    /// The provider's error, when the provider rather than the agent ended the agent's command;
    /// none for an agent on this machine.
    fn lost(&self) -> Option<crate::error::Error> {
        None
    }
    /// What its environment noted since the last call, each the text of an
    /// [`crate::events::Event::Status`]; none for an agent on this machine.
    fn notes(&self) -> Vec<String> {
        Vec::new()
    }
    /// Whether it is a shared app-server's, which runs on once the session stops
    /// (`session/codex_server.rs`).
    fn shared(&self) -> bool {
        false
    }
    /// The environment it runs in, on a provider, until it is stopped.
    fn remote(&self) -> Option<std::sync::Arc<super::remote::Remote>> {
        None
    }
}

/// An agent on this machine: a child process in a process group of its own, which it leads,
/// reaped only by [`AgentProcess::stop`], so its group stays its own until then
/// (`crate::process`).
pub(crate) struct LocalProcess {
    pid: u32,
    /// `None` once stopped and reaped.
    child: Mutex<Option<Child>>,
    /// Lines for the writer, which owns the agent's stdin; `None` once closed.
    outgoing: Mutex<Option<mpsc::Sender<String>>>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

impl LocalProcess {
    /// Starts `binary` with `args`, only the environment `env`, in `workdir`, in a process
    /// group of its own, its stdin, stdout, and stderr piped.
    pub(crate) fn spawn(
        binary: &Path,
        args: &[String],
        env: &BTreeMap<String, String>,
        workdir: &Path,
    ) -> std::io::Result<LocalProcess> {
        let mut child = Command::new(binary)
            .args(args)
            .env_clear()
            .envs(env)
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn_locked()?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (outgoing, lines) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in lines {
                if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
                    break;
                }
            }
        });
        Ok(LocalProcess {
            pid: child.id(),
            child: Mutex::new(Some(child)),
            outgoing: Mutex::new(Some(outgoing)),
            stdout,
            stderr,
        })
    }

    fn child(&self) -> MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl AgentProcess for LocalProcess {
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
        Box::new(BufReader::new(
            self.stdout.take().expect("stdout is taken once"),
        ))
    }

    fn take_stderr(&mut self) -> Box<dyn Read + Send> {
        Box::new(self.stderr.take().expect("stderr is taken once"))
    }

    fn exited(&self) -> bool {
        // Held across the look: a stop reaps the child only once it has it.
        let child = self.child();
        child.is_none() || process::exited(self.pid)
    }

    fn kill(&self) {
        let child = self.child();
        if child.is_some() {
            process::kill_tree(self.pid);
        }
    }

    fn end(&self) {
        let child = self.child();
        if child.is_some() {
            process::end(self.pid, process::tree(self.pid));
        }
    }

    fn stop(&self) {
        let child = self.child().take();
        // What the agent started itself is found before closing its stdin can end it.
        let groups = child.as_ref().map(|_| process::tree(self.pid));
        self.close_stdin();
        if let (Some(mut child), Some(groups)) = (child, groups) {
            process::stop(self.pid, &mut child, groups);
        }
    }
}
