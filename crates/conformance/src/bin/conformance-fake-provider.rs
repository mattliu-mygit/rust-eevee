//! `conformance-fake-provider serve`: the fake provider, for the suite's own test.

fn main() -> std::process::ExitCode {
    eevee_sandbox::fake::serve_main("conformance-fake-provider")
}
