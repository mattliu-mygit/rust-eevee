//! The conformance suite against the fake provider, which must pass every case it can run.

use std::time::Duration;

use conformance::{Outcome, Settings, Timing};

/// The timing cases' waits for the fake, which stops a command at its timeout or cancel, ends an
/// environment at its lifetime, and lists what exists, with nothing between: a second or two
/// where the contract allows 20 to 60, so the same cases take seconds instead of minutes.
const FAKE_TIMING: Timing = Timing {
    lifetime_seconds: 2,
    lifetime_grace: Duration::from_secs(2),
    stop_delay: Duration::from_secs(2),
    late_write: Duration::from_secs(4),
    late_margin: Duration::from_secs(1),
    list_delay: Duration::from_secs(2),
};

#[test]
fn the_fake_passes_every_case_it_can_run() {
    let state = std::env::temp_dir().join(format!("conformance-fake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    // `env` sets the fake's state folder and the secret's value in the fake's environment only.
    // The fake runs no image and gives commands its own PATH, this process's, which stands in for
    // the image's.
    let path = std::env::var("PATH").unwrap();
    let args = [
        "--image-path",
        &path,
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
    let mut settings = Settings::from_args(&args).unwrap();
    settings.timing = FAKE_TIMING;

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
        [
            "unreported_snapshot_labels_are_unsupported",
            "the_network_allowlist_reaches_only_allowed_hosts"
        ]
    );
    assert_eq!(report.cases.len(), 22);
}

#[test]
fn a_fake_without_snapshot_labels_refuses_them_and_passes() {
    let state = std::env::temp_dir().join(format!("conformance-nolabels-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    let cases = [
        "a_snapshot_restores_only_the_workdir",
        "list_snapshots_finds_by_labels_and_forgets_deleted",
        "unreported_snapshot_labels_are_unsupported",
    ];
    let mut args = skip_all_but(&cases);
    args.extend(
        [
            "env",
            &format!("FAKE_PROVIDER_STATE={}", state.display()),
            r#"FAKE_PROVIDER_CAPABILITIES={"snapshot_labels": false}"#,
            env!("CARGO_BIN_EXE_conformance-fake-provider"),
        ]
        .map(String::from),
    );
    let mut settings = Settings::from_args(&args).unwrap();
    settings.timing = FAKE_TIMING;
    let report = conformance::run(&settings);
    let leftovers: Vec<_> = std::fs::read_dir(state.join("snapshots"))
        .map(|entries| entries.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    let _ = std::fs::remove_dir_all(&state);

    println!("{report}");
    let outcome = |name: &str| {
        &report
            .cases
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .outcome
    };
    assert_eq!(*outcome(cases[0]), Outcome::Passed, "{report}");
    assert!(matches!(outcome(cases[1]), Outcome::Skipped(_)), "{report}");
    assert_eq!(*outcome(cases[2]), Outcome::Passed, "{report}");
    assert!(report.passed(), "{report}");
    assert!(leftovers.is_empty(), "left snapshots {leftovers:?}");
}

/// `--skip` flags for every case but `keep`.
fn skip_all_but(keep: &[&str]) -> Vec<String> {
    conformance::case_names()
        .into_iter()
        .filter(|name| !keep.contains(name))
        .flat_map(|name| ["--skip".to_string(), name.to_string()])
        .collect()
}

#[test]
fn the_secret_case_looks_for_a_value_it_isnt_given() {
    let state = std::env::temp_dir().join(format!("conformance-secret-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    let case = "a_secret_reaches_commands_and_never_the_messages";
    let mut args = skip_all_but(&[case]);
    // A value JSON escapes: a quote, a backslash, and a non-ASCII letter.
    args.extend(
        [
            "--secret",
            "CONFORMANCE_SECRET",
            "env",
            &format!("FAKE_PROVIDER_STATE={}", state.display()),
            "FAKE_PROVIDER_SECRET_CONFORMANCE_SECRET=s3\"cr\\et-é",
            env!("CARGO_BIN_EXE_conformance-fake-provider"),
        ]
        .map(String::from),
    );
    let report = conformance::run(&Settings::from_args(&args).unwrap());
    let _ = std::fs::remove_dir_all(&state);

    let outcome = &report
        .cases
        .iter()
        .find(|c| c.name == case)
        .unwrap()
        .outcome;
    assert_eq!(*outcome, Outcome::Passed, "{report}");
    assert!(report.passed(), "{report}");
}

#[test]
fn a_provider_that_stops_answering_still_gets_a_report() {
    // Answers initialize, then reads its stdin and never answers again.
    let script = r#"read line; echo '{"jsonrpc":"2.0","id":0,"result":{"contract_versions":[1],"capabilities":{"snapshots":true,"network_allowlist":true,"services":true,"stdin":true,"max_lifetime_seconds":2592000,"max_cpu":null,"max_memory":null}}}'; cat >/dev/null"#;
    let mut args = skip_all_but(&[
        "initialize_speaks_contract_1",
        "check_succeeds",
        "a_lifetime_ends_the_environment",
    ]);
    args.extend(["sh", "-c", script].map(String::from));
    let mut settings = Settings::from_args(&args).unwrap();
    settings.deadline = Duration::from_secs(2);

    let started = std::time::Instant::now();
    let report = conformance::run(&settings);

    println!("{report}");
    assert!(started.elapsed() < Duration::from_secs(30));
    let outcome = |name: &str| {
        &report
            .cases
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .outcome
    };
    assert_eq!(*outcome("initialize_speaks_contract_1"), Outcome::Passed);
    let hung = Outcome::Failed("no answer within 2 seconds".to_string());
    assert_eq!(*outcome("check_succeeds"), hung);
    assert_eq!(*outcome("a_lifetime_ends_the_environment"), hung);
    assert_eq!(report.cleanup, ["cleanup: no answer within 2 seconds"]);
    assert!(!report.passed());
}
