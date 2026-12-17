//! `conformance-fake-provider serve`: the fake provider, with its state in `$FAKE_PROVIDER_STATE`,
//! for the suite's own test.

fn main() -> std::io::Result<()> {
    let state = std::env::var_os("FAKE_PROVIDER_STATE").expect("set FAKE_PROVIDER_STATE");
    eevee_sandbox::fake::serve(std::path::Path::new(&state))
}
