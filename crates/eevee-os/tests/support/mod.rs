//! What the tests share.

use std::process::Command;

use eevee_os::spawn::Spawn;

/// The variable naming the test a child test process runs ([`in_child`]).
const CHILD_VAR: &str = "EEVEE_OS_TEST";

/// Whether this process should run the test `name`'s body: in the child test process started for
/// it, yes; otherwise it starts that child with `vars` as its whole environment, asserts that it
/// ran the test and the test passed, and says no. For a test of something every thread of a
/// process shares, such as its variables or its umask, which tests running beside it would see.
pub fn in_child(name: &str, vars: &[(&str, &str)]) -> bool {
    in_child_under(&[], name, vars)
}

/// [`in_child`], starting the child test process as the last argument of `wrapper`'s command,
/// such as `sandbox-exec -p <profile>`, when it names one.
pub fn in_child_under(wrapper: &[&str], name: &str, vars: &[(&str, &str)]) -> bool {
    if std::env::var(CHILD_VAR).as_deref() == Ok(name) {
        return true;
    }
    let exe = std::env::current_exe().unwrap();
    let mut command = match wrapper.split_first() {
        Some((program, args)) => {
            let mut command = Command::new(program);
            command.args(args).arg(exe);
            command
        }
        None => Command::new(exe),
    };
    let child = command
        .args(["--exact", name, "--nocapture", "--test-threads", "1"])
        .env_clear()
        .envs(vars.iter().copied())
        .env(CHILD_VAR, name)
        .output_locked()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains(" 1 passed"),
        "{name}: {stdout}{}",
        String::from_utf8_lossy(&child.stderr)
    );
    false
}
