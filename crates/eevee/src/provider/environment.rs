//! An environment a run or a session holds on a provider: deleted when dropped, on every path, a
//! panic included, or in the product's own environment (`ProviderPlacement::environment`) left
//! without the run's folder and outputs; and what runs in it until then, the services' commands
//! and the socket bridges.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, Running};
use eevee_sandbox::error::{Error as SandboxError, ErrorKind};
use eevee_sandbox::types::{EnvironmentId, ExecRequest};

use super::bridge::Bridges;
use super::exec::{POLL, UNSENT_CANCEL_GRACE};
use super::retry::retry_wait;
use super::steps::step_env;

/// How long a run its cancel or its timeout ended, before or during the delete, waits for its
/// environment's delete from then, which then goes on after it: 5 s (`Timing::delete_wait`,
/// which a test process may shorten).
pub(super) fn delete_wait() -> Duration {
    crate::timing::get().delete_wait
}

/// How long removing the run's folder from the product's own environment may take.
const CLEAR_WAIT: Duration = Duration::from_secs(60);

/// The run's services' commands ([`SERVICE`](super::scripts::SERVICE)), cancelled when dropped,
/// just before the environment's delete, which ends whatever is left. A cancel goes out on a
/// thread of its own, so the drop waits until each has gone out, for at most
/// [`UNSENT_CANCEL_GRACE`], so that the delete goes out after them.
pub(super) struct Services(pub(super) Vec<Arc<Running>>);

impl Drop for Services {
    fn drop(&mut self) {
        for service in &self.0 {
            let _ = service.cancel();
        }
        let since = Instant::now();
        while !self.0.iter().all(|service| service.cancel_sent())
            && since.elapsed() < UNSENT_CANCEL_GRACE
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Where an environment's notes go, each the text of an [`Event::Status`](crate::events::Event):
/// the run's events, or a session's.
pub(crate) type Notes = Arc<dyn Fn(String) + Send + Sync>;

/// An environment set up for its CLI ([`Setup::open`](super::steps::Setup::open)): dropping it
/// cancels the services' commands, stops the socket bridges, then deletes the environment.
pub(crate) struct OpenEnvironment<'a> {
    pub(super) services: Services,
    pub(super) bridges: Option<Bridges>,
    pub(super) environment: Environment<'a>,
}

/// An environment, deleted when dropped, on every path, a panic included. A provider that can't
/// delete it, such as one that died, leaves it until its lifetime ends; the run says so in an
/// [`Event::Status`](crate::events::Event), and its labels let a product find it with `list`. A
/// run that its cancel or its timeout ended, or whose prompt the provider stopped reading
/// (`hurry`), waits at most [`delete_wait`] for the delete, which then goes on after the run, as
/// when the provider's stdin is still taking a message it paused reading; a cancel or a timeout
/// that comes while the drop waits for the delete does the same, [`delete_wait`] from when it
/// came, as does a delete the provider answers with a passing error, whose retries go on after
/// the run.
pub(super) struct Environment<'a> {
    provider: Arc<Provider>,
    pub(super) id: EnvironmentId,
    notes: Notes,
    cancel: &'a AtomicBool,
    /// When the run's time is up: its setup's, then, once the CLI's command starts, the CLI's.
    pub(super) deadline: Cell<Option<Instant>>,
    /// Set when the provider stopped reading the run's messages: the delete waits as after a
    /// cancel.
    pub(super) hurry: Cell<bool>,
    /// For the product's own environment ([`ProviderPlacement::environment`]), what goes in place
    /// of the delete, relative to `/`: the run's folder and the run's outputs outside it.
    ///
    /// [`ProviderPlacement::environment`]: crate::spec::ProviderPlacement::environment
    kept: Option<Vec<String>>,
}

impl Drop for Environment<'_> {
    fn drop(&mut self) {
        if let Some(kept) = &self.kept {
            self.clear(kept);
            return;
        }
        let (send, deleted) = mpsc::channel();
        // Set once the provider asked for the delete to be tried again.
        let retrying = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let (provider, id) = (Arc::clone(&self.provider), self.id.clone());
            let retrying = Arc::clone(&retrying);
            move || {
                let _ = send.send(delete(&provider, &id, &retrying));
            }
        });
        // Until the run is stopped, the client's deadline for the delete bounds the wait; once
        // its cancel or its timeout comes, even mid-delete, or the provider asks for the delete
        // to be tried again, which may be minutes off, it waits at most delete_wait() more.
        let deleted = self.wait(&deleted, None, &|| retrying.load(Ordering::SeqCst));
        let id = &self.id.0;
        let text = match deleted {
            Ok(Ok(())) => return,
            Ok(Err(error)) => format!("couldn't delete environment {id}: {}", error.kind),
            Err(mpsc::RecvTimeoutError::Timeout) => format!(
                "still deleting environment {id} after {}s; the delete goes on after the run",
                delete_wait().as_secs_f64()
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                format!("couldn't delete environment {id}: {}", ErrorKind::Provider)
            }
        };
        (self.notes)(text);
    }
}

impl<'a> Environment<'a> {
    /// The environment `id` on `provider`, its notes going to `notes`, whose run's cancel is
    /// `cancel` and whose time is up at `deadline`; `kept` says what goes in place of the delete
    /// in the product's own environment.
    pub(super) fn new(
        provider: Arc<Provider>,
        id: EnvironmentId,
        notes: Notes,
        cancel: &'a AtomicBool,
        deadline: Option<Instant>,
        kept: Option<Vec<String>>,
    ) -> Environment<'a> {
        Environment {
            provider,
            id,
            notes,
            cancel,
            deadline: Cell::new(deadline),
            hurry: Cell::new(false),
            kept,
        }
    }

    /// Waits for `answer` until `limit` (none: until it comes), and at most [`delete_wait`] more
    /// once the run is stopped: cancelled, out of its time, its messages unread by the provider
    /// (`hurry`), or `also` says so.
    fn wait<T>(
        &self,
        answer: &mpsc::Receiver<T>,
        mut limit: Option<Instant>,
        also: &dyn Fn() -> bool,
    ) -> Result<T, mpsc::RecvTimeoutError> {
        let stopped = || {
            self.hurry.get()
                || also()
                || self.cancel.load(Ordering::SeqCst)
                || super::steps::late(self.deadline.get())
        };
        let mut hurried = false;
        loop {
            let now = Instant::now();
            if !hurried && stopped() {
                hurried = true;
                let soon = now + delete_wait();
                limit = Some(limit.map_or(soon, |limit| limit.min(soon)));
            }
            let wait = limit.map_or(POLL, |limit| limit.saturating_duration_since(now).min(POLL));
            match answer.recv_timeout(wait) {
                Err(mpsc::RecvTimeoutError::Timeout)
                    if limit.is_some_and(|limit| Instant::now() >= limit) =>
                {
                    return Err(mpsc::RecvTimeoutError::Timeout);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                answered => return answered,
            }
        }
    }

    /// In the product's own environment, which stays, removes `paths` (relative to `/`), the
    /// run's folder, the login's file with it, and its outputs, on a thread of its own, waiting
    /// as the delete does: within [`CLEAR_WAIT`], and at most [`delete_wait`] more once the run is
    /// stopped or the provider stopped reading its messages; a failure, or a wait given up on, is
    /// noted.
    fn clear(&self, paths: &[String]) {
        let mut argv = ["rm", "-rf", "--"].map(String::from).to_vec();
        argv.extend(paths.iter().cloned());
        let request = ExecRequest {
            argv,
            cwd: Some("/".into()),
            env: step_env("clear", BTreeMap::new()),
            timeout_seconds: CLEAR_WAIT.as_secs(),
            stdin: false,
        };
        let (send, cleared) = mpsc::channel();
        let given_up = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let (provider, id) = (Arc::clone(&self.provider), self.id.clone());
            let given_up = Arc::clone(&given_up);
            move || {
                // Passing errors are retried, as the delete's are.
                let mut attempt = 0;
                let ran = loop {
                    let ran = provider.exec(&id, &request, &mut |_, _| {}, &|| {
                        given_up.load(Ordering::SeqCst)
                    });
                    let wait = match &ran {
                        Err(error) => retry_wait(&provider, error, attempt),
                        Ok(_) => None,
                    };
                    match wait {
                        Some(wait) if !given_up.load(Ordering::SeqCst) => {
                            std::thread::sleep(wait);
                            attempt += 1;
                        }
                        _ => break ran,
                    }
                };
                let _ = send.send(ran);
            }
        });
        let ran = self.wait(&cleared, Some(Instant::now() + CLEAR_WAIT), &|| false);
        let id = &self.id.0;
        let text = match ran {
            Ok(Ok(0)) => return,
            Ok(Ok(code)) => {
                format!("couldn't remove the run's folder in environment {id}: rm exited {code}")
            }
            Ok(Err(error)) => {
                format!(
                    "couldn't remove the run's folder in environment {id}: {}",
                    error.kind
                )
            }
            Err(_) => {
                given_up.store(true, Ordering::SeqCst);
                format!(
                    "gave up removing the run's folder and outputs in environment {id}; they \
                     go with the environment, and a later run there refuses an output left \
                     outside the snapshot's folder"
                )
            }
        };
        (self.notes)(text);
    }
}

/// Deletes the environment `id`, retrying a passing error (`no_response`, `quota`) as the steps
/// before the CLI are, as long as [`retry_wait`] says to. A retry's `not_found` means an earlier
/// delete the provider didn't answer went through. `retrying` is set before the first retry's
/// wait.
fn delete(
    provider: &Provider,
    id: &EnvironmentId,
    retrying: &AtomicBool,
) -> Result<(), SandboxError> {
    let mut attempt = 0;
    loop {
        let error = match provider.delete(id) {
            Ok(()) => return Ok(()),
            Err(error) if attempt > 0 && error.kind == ErrorKind::NotFound => return Ok(()),
            Err(error) => error,
        };
        let Some(wait) = retry_wait(provider, &error, attempt) else {
            return Err(error);
        };
        retrying.store(true, Ordering::SeqCst);
        std::thread::sleep(wait);
        attempt += 1;
    }
}
