//! `fake-provider serve`: the fake provider, for tests.

fn main() -> std::process::ExitCode {
    eevee_sandbox::fake::serve_main("fake-provider")
}
