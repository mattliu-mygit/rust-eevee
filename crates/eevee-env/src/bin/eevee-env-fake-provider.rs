//! `eevee-env-fake-provider serve`: the fake provider, with its state in `$FAKE_PROVIDER_STATE`, for
//! the runner's tests. Built only with the `fake` feature.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args != ["serve"] {
        eprintln!("usage: eevee-env-fake-provider serve");
        return ExitCode::from(2);
    }
    let Some(state) = std::env::var_os("FAKE_PROVIDER_STATE") else {
        eprintln!("eevee-env-fake-provider: set FAKE_PROVIDER_STATE to the folder for its state");
        return ExitCode::from(2);
    };
    match eevee_sandbox::fake::serve(Path::new(&state)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eevee-env-fake-provider: {e}");
            ExitCode::FAILURE
        }
    }
}
