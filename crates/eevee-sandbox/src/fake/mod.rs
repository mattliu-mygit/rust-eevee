//! The fake provider, for tests: it serves the contract with each environment as a folder on the
//! Mac, and runs commands there. `docs/contract.md` says what it does and doesn't do.

mod commands;
mod environments;
mod server;

pub use server::serve;

use std::path::Path;
use std::process::ExitCode;

use crate::error::{Error, ErrorKind};

/// The `main` of a fake-provider binary named `name`: `<name> serve` serves the contract
/// ([`serve`]) with its state in the folder `$FAKE_PROVIDER_STATE`; anything else is a usage
/// error, exit 2.
pub fn serve_main(name: &str) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args != ["serve"] {
        eprintln!("usage: {name} serve");
        return ExitCode::from(2);
    }
    let Some(state) = std::env::var_os("FAKE_PROVIDER_STATE") else {
        eprintln!("{name}: set FAKE_PROVIDER_STATE to the folder for its state");
        return ExitCode::from(2);
    };
    match serve(Path::new(&state)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{name}: {e}");
            ExitCode::FAILURE
        }
    }
}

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
