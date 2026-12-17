//! The conformance suite against the fake provider, which must pass every case it can run.

use conformance::{Outcome, Settings};

#[test]
fn the_fake_passes_every_case_it_can_run() {
    let state = std::env::temp_dir().join(format!("conformance-fake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    // `env` sets the fake's state folder and the secret's value in the fake's environment only.
    let args = [
        "--secret",
        "CONFORMANCE_SECRET=s3cret",
        "--skip",
        "the_network_allowlist_reaches_only_allowed_hosts",
        "env",
        &format!("FAKE_PROVIDER_STATE={}", state.display()),
        "FAKE_PROVIDER_SECRET_CONFORMANCE_SECRET=s3cret",
        env!("CARGO_BIN_EXE_conformance-fake-provider"),
    ]
    .map(String::from);
    let settings = Settings::from_args(&args).unwrap();

    let report = conformance::run(&settings);
    let _ = std::fs::remove_dir_all(&state);

    println!("{report}");
    let failed: Vec<_> = report
        .cases
        .iter()
        .filter(|case| matches!(case.outcome, Outcome::Failed(_)))
        .collect();
    assert!(failed.is_empty(), "cases failed:\n{report}");
    assert!(report.cleanup.is_empty(), "cleanup failed:\n{report}");
    let skipped: Vec<_> = report
        .cases
        .iter()
        .filter(|case| matches!(case.outcome, Outcome::Skipped(_)))
        .map(|case| case.name)
        .collect();
    assert_eq!(
        skipped,
        ["the_network_allowlist_reaches_only_allowed_hosts"]
    );
    assert_eq!(report.cases.len(), 17);
}
