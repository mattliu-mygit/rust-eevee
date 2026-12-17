//! eevee's errors: the provider contract's kinds when a provider caused them, plus the agent
//! layer's own.

use std::fmt;

use eevee_sandbox::error::ErrorKind;

/// A failed run: its kind and a message for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The CLI isn't installed.
    CliMissing,
    /// The installed CLI isn't the pinned version.
    CliVersion,
    /// The CLI has no stored login.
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
