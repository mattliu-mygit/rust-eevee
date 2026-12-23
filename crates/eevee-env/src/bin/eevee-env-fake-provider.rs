//! `eevee-env-fake-provider serve`: the fake provider, for the runner's tests. Built only with
//! the `fake` feature.

fn main() -> std::process::ExitCode {
    eevee_sandbox::fake::serve_main("eevee-env-fake-provider")
}
