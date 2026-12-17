//! The contract's errors. On the wire an [`Error`] is a JSON-RPC error object with code `-32000`
//! and `data` holding its kind and retry hint.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The JSON-RPC error code of every error a provider returns.
const ERROR_CODE: i64 = -32000;

/// What went wrong, in terms a client can act on. `docs/contract.md` says when each applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    CommandTimeout,
    NoResponse,
    Quota,
    Auth,
    NotFound,
    Unsupported,
    Invalid,
    Provider,
}

impl ErrorKind {
    /// The kind as it appears on the wire, such as `command_timeout`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::CommandTimeout => "command_timeout",
            ErrorKind::NoResponse => "no_response",
            ErrorKind::Quota => "quota",
            ErrorKind::Auth => "auth",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Invalid => "invalid",
            ErrorKind::Provider => "provider",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failed call: its kind, a message for people, and, for `quota`, how long to wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "ErrorObject", try_from = "ErrorObject")]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after_seconds: Option<u64>,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for Error {}

/// [`Error`] as a JSON-RPC error object.
#[derive(Serialize, Deserialize)]
struct ErrorObject {
    code: i64,
    message: String,
    data: ErrorData,
}

#[derive(Serialize, Deserialize)]
struct ErrorData {
    kind: ErrorKind,
    retry_after_seconds: Option<u64>,
}

impl From<Error> for ErrorObject {
    fn from(error: Error) -> Self {
        ErrorObject {
            code: ERROR_CODE,
            message: error.message,
            data: ErrorData {
                kind: error.kind,
                retry_after_seconds: error.retry_after_seconds,
            },
        }
    }
}

impl TryFrom<ErrorObject> for Error {
    type Error = String;

    fn try_from(object: ErrorObject) -> Result<Self, Self::Error> {
        if object.code != ERROR_CODE {
            return Err(format!(
                "error code {} is not the contract's {ERROR_CODE}: {}",
                object.code, object.message
            ));
        }
        Ok(Error {
            kind: object.data.kind,
            message: object.message,
            retry_after_seconds: object.data.retry_after_seconds,
        })
    }
}
