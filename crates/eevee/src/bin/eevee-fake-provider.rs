//! `eevee-fake-provider serve`: the fake provider, for tests of provider runs. Built only with
//! the `fake` feature.

fn main() -> std::process::ExitCode {
    eevee_sandbox::fake::serve_main("eevee-fake-provider")
}
