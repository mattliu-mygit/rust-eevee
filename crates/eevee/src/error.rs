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
}

impl Error {
    /// An error of `kind` saying `message`, without a transcript.
    pub fn new(kind: Kind, message: String) -> Error {
        Error {
            kind,
            message,
            transcript: None,
        }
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
    /// Reserved, never returned yet: the installed CLI isn't a version eevee supports. eevee
    /// doesn't check versions yet.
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
