//! eevee's errors: the provider contract's kinds when a provider caused them, plus the agent
//! layer's own.

use std::fmt;

use eevee_sandbox::error::ErrorKind;

use crate::once::Transcript;

/// A failed run: its kind, a message for people, and the run's transcript when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    /// The transcript of the run or session the error is about, once its files exist, so a
    /// product can keep a failed run's stderr: `run_once`'s failures from starting the CLI on (a
    /// CLI that can't start, a timeout, a cancel, an answer that doesn't fit `answer_schema`, a
    /// run that ends without a result), a session's failures once its agent has started, and
    /// every error `Session::turn`, `Turn::steer`, and `Turn::wait` return. `None` for a refusal
    /// or a failure before then. Boxed, so a `Result` carrying an `Error` stays small.
    pub transcript: Option<Box<Transcript>>,
    /// The CLI's exit status, when the CLI exited before the run failed: a `run_once` that
    /// ended without a result, with an answer that doesn't fit `answer_schema`, or, on a
    /// provider, whose output couldn't be read back (`Unreadable`). On a provider it is the
    /// status the provider reported for the CLI's command, the CLI's own. `None` when a signal
    /// ended the CLI ([`Error::signal`]), and for a timeout, a cancel, a refusal, a provider's
    /// error before the CLI exited, and every session error.
    pub exit_code: Option<i32>,
    /// The signal that ended the CLI, in the same cases as [`Error::exit_code`]: on this machine
    /// from its process's status; on a provider from the status `128 + N` the provider reported
    /// for its command, as a shell reports a signal `N` (1 to 64), since the contract reports only
    /// that. So on a provider a CLI that itself exits with 129 to 192 reads as a signal too.
    pub signal: Option<i32>,
    /// Which part of a `run_once` the error came from, so a product can tell a setup that ran
    /// out of [`crate::spec::ProviderPlacement::setup_timeout`] from a CLI that ran out of the
    /// run's `timeout` (both [`Kind::Timeout`]), or a provider's failure before the CLI started
    /// from one after. `None` for an error before the run started anything: a refusal of the
    /// spec, a provider that can't run it, or a cancel before it started; and for every session
    /// error.
    pub stage: Option<Stage>,
}

/// Which part of a `run_once` an [`Error`] came from ([`Error::stage`]). New stages may come, so
/// a `match` on it needs a `_` arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Before the CLI's command started. On a provider: creating the environment, the login
    /// step, putting the run's files, the socket bridges, the before commands, the services,
    /// and the start checks; a timeout here is the setup's (`setup_timeout`), which a product
    /// may retry, as the agent hasn't acted. On this machine: finding the CLI, reading its
    /// version, and making its home.
    Setup,
    /// The CLI's command, from its start: its timeout, its cancel, its exit without a result,
    /// a provider's failure while it ran, and an answer that doesn't fit `answer_schema`. The
    /// agent may have acted.
    Cli,
    /// On a provider, once the CLI ended: its after commands (`RunSpec::after`), and reading
    /// its output back through the redaction, such as [`Kind::Unreadable`], or a cancel or a
    /// provider's failure then.
    Readback,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Stage::Setup => "setup",
            Stage::Cli => "cli",
            Stage::Readback => "readback",
        })
    }
}

impl Error {
    /// An error of `kind` saying `message`, without a transcript.
    pub fn new(kind: Kind, message: String) -> Error {
        Error {
            kind,
            message,
            transcript: None,
            exit_code: None,
            signal: None,
            stage: None,
        }
    }

    /// A [`Kind::Refused`] error saying `message`: the spec, or a call, asks for what eevee
    /// won't do.
    pub(crate) fn refused(message: impl Into<String>) -> Error {
        Error::new(Kind::Refused, message.into())
    }

    /// A [`Kind::Failed`] error saying `message`.
    pub(crate) fn failed(message: impl Into<String>) -> Error {
        Error::new(Kind::Failed, message.into())
    }

    /// This error with the signal `signal` that ended the CLI.
    pub fn with_signal(mut self, signal: Option<i32>) -> Error {
        self.signal = signal;
        self
    }

    /// This error with the CLI's exit status `status`, when it had exited: its exit code, or the
    /// signal that ended it.
    pub(crate) fn with_status(self, status: Option<&std::process::ExitStatus>) -> Error {
        use std::os::unix::process::ExitStatusExt;
        self.with_exit_code(status.and_then(|status| status.code()))
            .with_signal(status.and_then(|status| status.signal()))
    }

    /// This error with the CLI's exit status `exit_code`.
    pub fn with_exit_code(mut self, exit_code: Option<i32>) -> Error {
        self.exit_code = exit_code;
        self
    }

    /// This error from `stage` of the run.
    pub fn with_stage(mut self, stage: Stage) -> Error {
        self.stage = Some(stage);
        self
    }

    /// This error from `stage`, unless it says a stage already.
    pub(crate) fn or_stage(mut self, stage: Option<Stage>) -> Error {
        self.stage = self.stage.or(stage);
        self
    }

    /// This error with `transcript`, unless it names one already.
    pub fn with_transcript(mut self, transcript: &Transcript) -> Error {
        self.transcript
            .get_or_insert_with(|| Box::new(transcript.clone()));
        self
    }
}

/// What kind of failure an [`Error`] is. New kinds may come, so a `match` on it needs a `_` arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// The CLI isn't installed.
    CliMissing,
    /// The installed CLI is older than [`crate::registry::Cli::minimum_version`], or eevee
    /// couldn't read its version from `--version`; the message names the version found and the
    /// minimum, or says what it read. Returned before the CLI runs, on this machine only.
    CliVersion,
    /// Reserved, never returned yet: the CLI has no stored login. Today a missing login shows as
    /// `Failed`, with the CLI's own stderr.
    LoginMissing,
    /// The CLI said something its adapter can't read.
    Protocol,
    /// The spec asks for something its placement doesn't allow, such as level `Full` locally.
    Refused,
    /// The structured answer doesn't fit the spec's `answer_schema`.
    AnswerInvalid,
    Timeout,
    Cancelled,
    /// On a provider, the CLI exited but its output couldn't be read back through the redaction,
    /// such as a link or a folder where an output file should be, or a file over 64 MiB; the
    /// message says why, never what, and [`Error::exit_code`] is the CLI's status. A product can
    /// tell it from a CLI that exited without a result (`Failed`): the CLI may have answered.
    Unreadable,
    /// The CLI or the run failed for another reason; the message says why.
    Failed,
    /// The provider failed, with the contract's kind.
    Sandbox(ErrorKind),
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::CliMissing => "cli_missing",
            Kind::CliVersion => "cli_version",
            Kind::LoginMissing => "login_missing",
            Kind::Protocol => "protocol",
            Kind::Refused => "refused",
            Kind::AnswerInvalid => "answer_invalid",
            Kind::Timeout => "timeout",
            Kind::Cancelled => "cancelled",
            Kind::Unreadable => "unreadable",
            Kind::Failed => "failed",
            Kind::Sandbox(kind) => kind.as_str(),
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for Error {}

/// The last part of a CLI's stderr, for an error message.
pub(crate) fn tail(stderr: &[u8]) -> String {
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
