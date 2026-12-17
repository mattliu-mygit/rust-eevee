//! The fake provider, for tests: it serves the contract with each environment as a folder on the
//! Mac, and runs commands there. `docs/contract.md` says what it does and doesn't do.

mod commands;
mod environments;
mod server;

pub use server::serve;

use crate::error::{Error, ErrorKind};

fn error(kind: ErrorKind, message: impl Into<String>) -> Error {
    Error {
        kind,
        message: message.into(),
        retry_after_seconds: None,
    }
}

fn invalid(message: impl Into<String>) -> Error {
    error(ErrorKind::Invalid, message)
}

fn unsupported(message: impl Into<String>) -> Error {
    error(ErrorKind::Unsupported, message)
}

/// Any failure of the Mac's own files or processes, which the contract calls `provider`.
fn provider(message: impl Into<String>) -> Error {
    error(ErrorKind::Provider, message)
}
