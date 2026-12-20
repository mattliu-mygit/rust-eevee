//! A `--version` that never answers is refused once the check's own limit has passed. The limit
//! is 10 s; this test process shortens it to 1 s (`eevee::timing`) before anything reads it,
//! which is why the test has a process of its own.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::registry::Cli;

#[test]
fn a_version_check_past_its_limit_is_refused() {
    let mut timing = eevee::timing::Timing::PRODUCTION;
    timing.version_check = Duration::from_secs(1);
    eevee::timing::set(timing).unwrap();

    let folder =
        std::env::temp_dir().join(format!("eevee-test-version-limit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let binary = folder.join("codex");
    std::fs::write(&binary, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);

    let started = Instant::now();
    let result = eevee::version::check(Cli::Codex, &binary, &env);
    let took = started.elapsed();
    let _ = std::fs::remove_dir_all(&folder);
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
    assert!(error.message.contains("ran past 1 seconds"), "{error}");
    // Well short of the production 10 s: the check kept to the shortened limit.
    assert!(took < Duration::from_secs(6), "after {took:?}");
}
