//! eevee's fixed waits, which a test process may shorten. Hidden from the docs: a product's runs
//! keep [`Timing::PRODUCTION`].
//!
//! eevee waits fixed times for a CLI or a provider that stops answering: 10 s for `--version`,
//! 15 s for a sign-in check's status command, a minute for a login step or the redaction, 30 s for
//! a cancelled command's or turn's end. A test of each such case would wait it out, so a test
//! process may set other waits once, with [`set`], before anything reads them. eevee's own tests
//! do (`tests/support/mod.rs`), and a product's tests may, such as to shorten `version_check` for
//! a stand-in that never answers `--version`.
//! Only code in the process can set them: no variable, file, or argument does, so nothing outside
//! a product changes how long its runs wait.

use std::sync::OnceLock;
use std::time::Duration;

/// The waits [`set`] can change. Each field's docs say what waits it, and its production value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Timing {
    /// How long a CLI's `--version` may run ([`crate::version::TIMEOUT`], 10 s).
    pub version_check: Duration,
    /// How long a CLI's status command may run in a sign-in check
    /// ([`crate::once::signed_in`], 15 s).
    pub login_check: Duration,
    /// How long a provider run's login step, its redaction, and its relay's start may each take
    /// (60 s), sent to the provider in whole seconds.
    pub step_timeout: Duration,
    /// How long a provider run waits for a cancelled command's answer (30 s).
    pub run_cancel_grace: Duration,
    /// How long a provider run that a cancel or its timeout ended waits for its environment's
    /// delete (5 s).
    pub delete_wait: Duration,
    /// How long a session's agent may take to end its turn after a cancel before eevee stops it
    /// (30 s).
    pub session_cancel_grace: Duration,
    /// How much of its environment's lifetime a carried session keeps in hand beyond a turn's
    /// timeout before it pauses (5 minutes).
    pub lifetime_margin: Duration,
}

impl Timing {
    pub const PRODUCTION: Timing = Timing {
        version_check: crate::version::TIMEOUT,
        login_check: Duration::from_secs(15),
        step_timeout: Duration::from_secs(60),
        run_cancel_grace: Duration::from_secs(30),
        delete_wait: Duration::from_secs(5),
        session_cancel_grace: Duration::from_secs(30),
        lifetime_margin: Duration::from_secs(5 * 60),
    };
}

static TIMING: OnceLock<Timing> = OnceLock::new();

/// Sets this process's waits. Only the first call before anything reads them takes effect; a
/// later one, or one after a read, returns the waits in force, so a test can tell it raced.
pub fn set(timing: Timing) -> Result<(), Timing> {
    TIMING.set(timing).map_err(|_| get())
}

/// This process's waits: [`Timing::PRODUCTION`] unless [`set`] said otherwise first.
pub fn get() -> Timing {
    *TIMING.get_or_init(|| Timing::PRODUCTION)
}
