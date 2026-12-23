//! One command in a provider's environment, run to its end, its timeout, or a cancel
//! ([`run_command`]), and its exit code read as a process's on this machine ([`exit_status`]).

use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, StdinBehind};
use eevee_sandbox::error::{Error as SandboxError, ErrorKind};
use eevee_sandbox::types::{EnvironmentId, ExecRequest, Stream};

/// How long past a command's timeout the provider may take to stop it before eevee cancels it
/// itself: the contract's 20 seconds, with room to spare.
const STOP_GRACE: Duration = Duration::from_secs(60);

/// How long a cancelled command's answer may take before eevee stops waiting for it: 30 s
/// (`Timing::run_cancel_grace`, which a test process may shorten).
fn cancel_grace() -> Duration {
    crate::timing::get().run_cancel_grace
}

/// How long a cancel may wait to go out, behind a message the provider paused reading, before
/// eevee stops waiting for the command: the provider can't hear it then.
pub(super) const UNSENT_CANCEL_GRACE: Duration = Duration::from_secs(1);

/// How often a running command checks for a cancel.
pub(super) const POLL: Duration = Duration::from_millis(50);

/// How a command on a provider ended.
#[derive(Debug)]
pub(super) enum Command {
    Exited(i32),
    /// It reached its timeout and was stopped.
    TimedOut,
    Cancelled,
}

/// Runs `request` in environment `id` to its end, its timeout, or a cancel, which `cancelled`
/// reports and is polled every 50 ms; `stdin` is written and closed, when the request asks for
/// stdin, on a thread of its own, so a provider that stops reading it holds off neither the
/// timeout nor the cancel; `output` gets each chunk of output as it comes. If the provider
/// overruns the timeout by a minute, eevee cancels the command itself; if a cancel goes
/// unanswered for 30 seconds, or can't go out within a second, eevee stops waiting. For eevee's
/// own steps, which give `until`, eevee cancels the command and stops waiting at once at a
/// cancel or at `until`. The request itself, waiting for the provider's stdin behind another
/// message, stops at the cancel, ending `Cancelled`, and at `until` or the command's timeout,
/// ending `TimedOut`; one that fails before then, as when the provider took none of it, is the
/// provider's error at step `start`, the command not started. Once the command ends, or eevee stops it, eevee stops waiting for the
/// stdin's write (a message the provider read part of goes on out in the client: its docs say
/// why), and `behind` says whether it still is. An error says which step failed (`start`,
/// `send stdin to`, or `run`) and the provider's error.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_command(
    provider: &Provider,
    id: &EnvironmentId,
    request: &ExecRequest,
    stdin: Vec<u8>,
    cancelled: &dyn Fn() -> bool,
    until: Option<Instant>,
    behind: &mut Option<StdinBehind>,
    mut output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
) -> Result<Command, (&'static str, SandboxError)> {
    // The request may wait for the provider's stdin behind another message: no longer than
    // the step's bound, or the command's own timeout, and not past a cancel.
    let wait = match until {
        Some(until) => until.saturating_duration_since(Instant::now()),
        None => Duration::from_secs(request.timeout_seconds),
    };
    let bound = Instant::now().checked_add(wait);
    let running = match provider.start_within(id, request, wait, cancelled) {
        Ok(running) => Arc::new(running),
        Err(_) if cancelled() => return Ok(Command::Cancelled),
        // Only the bound running out is a timeout. A request the provider took none of before
        // then, as when it stopped reading or closed its stdin, is the provider's error: the
        // command never started.
        Err(_) if bound.is_some_and(|bound| Instant::now() >= bound) => {
            return Ok(Command::TimedOut);
        }
        Err(e) => return Err(("start", e)),
    };
    *behind = Some(running.stdin_behind());
    // Set when the command ends or eevee stops it: the stdin's write then gives up.
    let stop_writing = Arc::new(AtomicBool::new(false));
    let writer = request.stdin.then(|| {
        let running = Arc::clone(&running);
        let stop = Arc::clone(&stop_writing);
        std::thread::spawn(move || {
            running.write_stdin(&stdin, true, &|| stop.load(Ordering::SeqCst))
        })
    });
    let reader = std::thread::spawn({
        let running = Arc::clone(&running);
        move || {
            while let Some((stream, data)) = running.next() {
                output(stream, data);
            }
        }
    });
    // `None`, never overdue, when the timeout is too far off to add to the clock.
    let overdue = Duration::from_secs(request.timeout_seconds)
        .checked_add(STOP_GRACE)
        .and_then(|wait| Instant::now().checked_add(wait));
    // When eevee asked the provider to stop it, and whether for a cancel.
    let mut stopped: Option<(Instant, bool)> = None;
    // The cancel returns at once, and goes out once the provider's stdin takes it, which a
    // message the provider paused reading may still hold.
    let stop = |by_cancel: bool| {
        stop_writing.store(true, Ordering::SeqCst);
        let _ = running.cancel();
        Some((Instant::now(), by_cancel))
    };
    while !reader.is_finished() {
        match stopped {
            // Eevee's own step stops waiting at once at a cancel, or at its bound, without the
            // provider's grace: nothing of it matters to the run then.
            None if cancelled() && until.is_some() => {
                stop(true);
                return Ok(Command::Cancelled);
            }
            None if cancelled() => stopped = stop(true),
            None if until.is_some_and(|until| Instant::now() >= until) => {
                stop(false);
                return Ok(Command::TimedOut);
            }
            None if overdue.is_some_and(|overdue| Instant::now() > overdue) => {
                stopped = stop(false);
            }
            // The provider doesn't answer, or, with the cancel not out after a second, isn't
            // reading its stdin; its reader ends when the provider does.
            Some((at, by_cancel))
                if at.elapsed() > cancel_grace()
                    || (at.elapsed() > UNSENT_CANCEL_GRACE && !running.cancel_sent()) =>
            {
                return Ok(match by_cancel {
                    true => Command::Cancelled,
                    false => Command::TimedOut,
                });
            }
            _ => {}
        }
        std::thread::sleep(POLL);
    }
    let _ = reader.join();
    // The command has ended: what it didn't read of its stdin needn't be written.
    stop_writing.store(true, Ordering::SeqCst);
    let wrote = writer.map(|writer| writer.join().unwrap_or(Ok(())));
    match stopped {
        Some((_, true)) => return Ok(Command::Cancelled),
        Some((_, false)) => return Ok(Command::TimedOut),
        None => {}
    }
    let ended = match Arc::try_unwrap(running) {
        Ok(running) => running.wait(),
        Err(_) => unreachable!("the reader and the writer, which held the others, have ended"),
    };
    match (ended, wrote) {
        (Ok(code), _) => Ok(Command::Exited(code)),
        (Err(e), _) if e.kind == ErrorKind::CommandTimeout => Ok(Command::TimedOut),
        // The provider's error that kept the stdin from being written says more.
        (Err(_), Some(Err(e))) => Err(("send stdin to", e)),
        (Err(e), _) => Err(("run", e)),
    }
}

/// A provider's exit code as the exit status a process on this machine would have had, so a
/// run's messages and its `exit_code` and `signal` read the same in both places: `128 + N` for
/// `N` from 1 to 64 is how a shell, and the contract, report a process signal `N` ended, so it
/// becomes that signal; any other code from 0 to 255 is an exit with it, and one outside that,
/// which no process exits with, a failure, read as 255.
pub(super) fn exit_status(code: i32) -> ExitStatus {
    match (code, code.saturating_sub(128)) {
        (_, signal @ 1..=64) => ExitStatus::from_raw(signal),
        (0..=255, _) => ExitStatus::from_raw(code << 8),
        // No process exits so: a failure, as 255, never a success its low bits would make.
        _ => ExitStatus::from_raw(255 << 8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exit_code_outside_0_to_255_isnt_success() {
        for code in [256, 512, -256, -1, 1000] {
            let status = exit_status(code);
            assert!(!status.success(), "{code} reads as success");
        }
        assert!(exit_status(0).success());
        assert_eq!(exit_status(3).code(), Some(3));
        assert_eq!(exit_status(137).signal(), Some(9));
    }
}
