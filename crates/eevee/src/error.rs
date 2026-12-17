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
    /// status the provider reported for the CLI's command, the CLI's own. A signal ends the two
    /// differently: on this machine a CLI a signal ended has `None`; on a provider it has
    /// `Some(128 + N)` for signal `N`, since the contract reports only that, as a shell does.
    /// `None` too for a timeout, a cancel, a refusal, a provider's error before the CLI exited,
    /// and every session error.
    pub exit_code: Option<i32>,
}

impl Error {
    /// An error of `kind` saying `message`, without a transcript.
    pub fn new(kind: Kind, message: String) -> Error {
        Error {
            kind,
            message,
            transcript: None,
            exit_code: None,
        }
    }

    /// This error with the CLI's exit status `exit_code`.
    pub fn with_exit_code(mut self, exit_code: Option<i32>) -> Error {
        self.exit_code = exit_code;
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
