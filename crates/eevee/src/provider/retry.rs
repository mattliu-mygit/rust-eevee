//! Retrying a provider's passing errors (`no_response`, `quota`): a run's or a session's setup
//! in a new environment ([`Retries`]), and one of eevee's requests that is safe to send again,
//! such as a delete, as long as [`retry_wait`] says to.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eevee_sandbox::client::Provider;
use eevee_sandbox::error::{Error as SandboxError, ErrorKind};
use eevee_sandbox::types::CreateRequest;

use super::exec::POLL;
use super::prepare::idempotency_key;
use super::steps::{late, provider_message};
use crate::error::{Error, Kind};
use crate::registry::Cli;

/// How many times a provider's passing error is retried.
pub(super) const RETRIES: u32 = 3;

/// The first retry's wait; each later one doubles it.
pub(super) const BACKOFF: Duration = Duration::from_secs(1);

/// The longest wait a provider's `retry_after_seconds` may ask for before the run fails instead.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10 * 60);

/// How long to wait before attempt `attempt + 1` (counting from 0) after the provider's
/// `error` on a request safe to send again (a setup's step before the CLI's command, a delete,
/// the removal of a run's folder, a save's staged chunk): 1, 2, then 4 seconds, or the provider's
/// `retry_after_seconds` when longer. `None` when it isn't retried: an error that isn't passing
/// (`no_response`, `quota`), after [`RETRIES`] retries, a wait over [`MAX_RETRY_WAIT`], or a
/// provider whose connection closed, as when its process exited, which fails every later call
/// before sending it.
pub(super) fn retry_wait(
    provider: &Provider,
    error: &SandboxError,
    attempt: u32,
) -> Option<Duration> {
    let wait = (BACKOFF * 2u32.pow(attempt))
        .max(Duration::from_secs(error.retry_after_seconds.unwrap_or(0)));
    let passing = matches!(error.kind, ErrorKind::NoResponse | ErrorKind::Quota);
    let closed = provider.is_closed();
    (passing && !closed && attempt < RETRIES && wait <= MAX_RETRY_WAIT).then_some(wait)
}

/// A run's or a session's setup, tried again in a new environment after a provider's passing
/// error on a step before the CLI's command: create, the login step, a put, the bridges' relay,
/// a before command, a service, or a start check.
pub(super) struct Retries<'a> {
    provider: &'a Provider,
    cli: Cli,
    setup_timeout: Duration,
    /// When the setup's time is up: its setup timeout from the first attempt, moved on by each
    /// wait between attempts, so every attempt's steps count and the waits don't. `None` when
    /// the timeout is too far off to add to the clock: no deadline.
    deadline: Option<Instant>,
    /// The attempt going on, counting from 0.
    attempt: u32,
    /// The create request, with a new idempotency key after an attempt that had an
    /// environment.
    request: CreateRequest,
}

/// Why a setup isn't tried again.
pub(super) enum GaveUp {
    /// The provider's error isn't retried, as [`retry_wait`] decides, or the CLI's command had
    /// started: the error, saying the provider's.
    Failed(Error),
    /// No setup time is left for another attempt: why, as `setup timed out after <seconds>s
    /// (its setup_timeout), with no time left to retry: <the provider's error>`.
    OutOfTime(String),
    /// The run was cancelled while it waited.
    Cancelled,
}

impl<'a> Retries<'a> {
    /// The first attempt's, its setup time starting now.
    pub(super) fn new(
        provider: &'a Provider,
        cli: Cli,
        setup_timeout: Duration,
        request: CreateRequest,
    ) -> Retries<'a> {
        Retries {
            provider,
            cli,
            setup_timeout,
            deadline: Instant::now().checked_add(setup_timeout),
            attempt: 0,
            request,
        }
    }

    /// The create request this attempt sends.
    pub(super) fn request(&self) -> &CreateRequest {
        &self.request
    }

    /// When this attempt's setup time is up.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Readies the next attempt after the provider's `error` while eevee tried `doing` in this
    /// one, `created` saying whether this one had an environment: notes `retrying: <kind>: <CLI>
    /// couldn't <doing> on the provider, before it started; attempt <n> of 4 in <wait>s` in
    /// `notes`, then waits as [`retry_wait`] says, unless `cancel` is set meanwhile. Never after
    /// the CLI's command started (`cli_started`), as the CLI may have acted, or with no setup
    /// time left.
    pub(super) fn again(
        &mut self,
        doing: &str,
        error: SandboxError,
        cli_started: bool,
        created: bool,
        notes: &dyn Fn(String),
        cancel: &AtomicBool,
    ) -> Result<(), GaveUp> {
        let message = provider_message(self.cli, doing, &error);
        let wait = retry_wait(self.provider, &error, self.attempt).filter(|_| !cli_started);
        let Some(wait) = wait else {
            return Err(GaveUp::Failed(Error::new(
                Kind::Sandbox(error.kind),
                message,
            )));
        };
        if late(self.deadline) {
            return Err(GaveUp::OutOfTime(format!(
                "setup timed out after {}s (its setup_timeout), with no time left to retry: \
                 {message}",
                self.setup_timeout.as_secs_f64()
            )));
        }
        notes(format!(
            "retrying: {}: {} couldn't {doing} on the provider, before it started; attempt {} of \
             {} in {}s",
            error.kind,
            self.cli.binary(),
            self.attempt + 2,
            RETRIES + 1,
            wait.as_secs_f64()
        ));
        if !sleep(wait, cancel) {
            return Err(GaveUp::Cancelled);
        }
        self.deadline = self
            .deadline
            .and_then(|deadline| deadline.checked_add(wait));
        self.attempt += 1;
        // A create that failed may still have made an environment with this key, which the
        // retry then gets; one that had an environment needs a new one.
        if created {
            self.request.idempotency_key = idempotency_key();
        }
        Ok(())
    }
}

/// Waits `wait`, or until `cancel` is set; whether it waited it all.
pub(super) fn sleep(wait: Duration, cancel: &AtomicBool) -> bool {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
    }
    !cancel.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider stand-in that answers `initialize` and then, when `open`, reads its stdin
    /// until the client closes it, or else exits, which closes its connection. It runs nothing:
    /// [`retry_wait`] only asks whether the connection closed.
    fn stand_in_provider(open: bool) -> Provider {
        let script = r#"IFS= read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
printf '{"jsonrpc":"2.0","id":%s,"result":{"contract_versions":[1],"capabilities":{"snapshots":false,"network_allowlist":false,"services":false,"stdin":true,"max_lifetime_seconds":3600,"max_cpu":null,"max_memory":null}}}\n' "$id"
[ "$0" = open ] && exec cat >/dev/null"#;
        let command = [
            "/bin/sh",
            "-c",
            script,
            if open { "open" } else { "closed" },
        ];
        let command: Vec<String> = command.map(String::from).to_vec();
        Provider::spawn(&command, &serde_json::json!({}), &[]).unwrap()
    }

    fn sandbox_error(kind: ErrorKind, retry_after_seconds: Option<u64>) -> SandboxError {
        SandboxError {
            kind,
            message: "injected".into(),
            retry_after_seconds,
        }
    }

    #[test]
    fn a_passing_error_is_retried_three_times_with_doubling_waits() {
        let provider = stand_in_provider(true);
        for kind in [ErrorKind::NoResponse, ErrorKind::Quota] {
            let error = sandbox_error(kind, None);
            let waits: Vec<Option<Duration>> = (0..=RETRIES)
                .map(|attempt| retry_wait(&provider, &error, attempt))
                .collect();
            let seconds = |s| Some(Duration::from_secs(s));
            assert_eq!(waits, [seconds(1), seconds(2), seconds(4), None], "{kind}");
        }
    }

    #[test]
    fn the_providers_retry_after_lengthens_a_wait_up_to_the_ceiling() {
        let provider = stand_in_provider(true);
        let wait = |after: u64, attempt: u32| {
            retry_wait(
                &provider,
                &sandbox_error(ErrorKind::Quota, Some(after)),
                attempt,
            )
        };
        // Longer than the backoff, it is the wait; shorter, the backoff is.
        assert_eq!(wait(30, 0), Some(Duration::from_secs(30)));
        assert_eq!(wait(1, 2), Some(Duration::from_secs(4)));
        // At the ceiling, waited; past it, the run fails instead.
        let ceiling = MAX_RETRY_WAIT.as_secs();
        assert_eq!(wait(ceiling, 0), Some(MAX_RETRY_WAIT));
        assert_eq!(wait(ceiling + 1, 0), None);
        // Past the retries, however short the wait.
        assert_eq!(wait(1, RETRIES), None);
    }

    #[test]
    fn an_error_that_isnt_passing_is_never_retried() {
        let provider = stand_in_provider(true);
        for kind in [
            ErrorKind::CommandTimeout,
            ErrorKind::Auth,
            ErrorKind::NotFound,
            ErrorKind::Unsupported,
            ErrorKind::Invalid,
            ErrorKind::Provider,
        ] {
            let error = sandbox_error(kind, Some(1));
            assert_eq!(retry_wait(&provider, &error, 0), None, "{kind}");
        }
    }

    #[test]
    fn a_provider_whose_connection_closed_is_never_retried() {
        let provider = stand_in_provider(false);
        let until = Instant::now() + Duration::from_secs(10);
        while !provider.is_closed() {
            assert!(
                Instant::now() < until,
                "the provider's connection never closed"
            );
            std::thread::sleep(POLL);
        }
        let error = sandbox_error(ErrorKind::NoResponse, None);
        assert_eq!(retry_wait(&provider, &error, 0), None);
    }
}
