//! Makes setup secrets from stand-in commands, a stand-in Keychain program, a variables map, and
//! files in a temporary folder. Nothing here reads the real Keychain or the process's variables.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eevee_env::secrets::MintFailure;
use eevee_env::{EnvironmentFile, Format, Minter};
use eevee_os::spawn::Spawn;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "eevee-test-secrets-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file_with_mode(path: &Path, text: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A minter whose Keychain is a stand-in that knows one item, service `example-registry` and
/// account `ci`, and says what security says for any other (exit 44); `~/` is the folder.
fn minter(dir: &Path) -> Minter {
    let keychain = dir.join("security");
    file_with_mode(
        &keychain,
        "#!/bin/sh\n\
         [ \"$1 $2 $3 $4 $5 $6\" = 'find-generic-password -s example-registry -a ci -w' ] && { echo keychain-value-1; exit 0; }\n\
         echo 'security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.' >&2\n\
         exit 44\n",
        0o755,
    );
    Minter {
        limit: Duration::from_secs(2),
        keychain,
        variables: Some(BTreeMap::from([(
            "EXAMPLE_TOKEN".to_string(),
            "  env-value-1\n".to_string(),
        )])),
        home: Some(dir.to_path_buf()),
    }
}

fn file(secrets: &str) -> EnvironmentFile {
    EnvironmentFile::parse(
        &format!(r#"{{"image": "i", "setup_secrets": {secrets}}}"#),
        &Format::default(),
    )
    .unwrap()
}

#[test]
fn each_source_makes_its_value_and_the_providers_are_left_to_it() {
    let dir = Folder::new("sources");
    file_with_mode(&dir.0.join("token"), "file-value-1\n", 0o600);
    let env = file(
        r#"["PROVIDED",
            {"name": "OLD", "command": ["/bin/echo", "command-value-1"]},
            {"name": "JSON", "from": "command", "command": ["/bin/sh", "-c", "echo '{\"a\": {\"token\": \"json-value-1\"}}'"], "json_field": "a.token"},
            {"name": "KEY", "from": "keychain", "service": "example-registry", "account": "ci"},
            {"name": "VAR", "from": "env", "variable": "EXAMPLE_TOKEN"},
            {"name": "FILE", "from": "file", "path": "~/token"}]"#,
    );
    let minting = minter(&dir.0).mint(&env.setup_secrets);
    assert_eq!(minting.failures, []);
    let made: Vec<(&str, &str)> = minting
        .minted
        .0
        .iter()
        .map(|(n, v)| (n.as_str(), v.expose()))
        .collect();
    assert_eq!(
        made,
        [
            ("OLD", "command-value-1"),
            ("JSON", "json-value-1"),
            ("KEY", "keychain-value-1"),
            ("VAR", "env-value-1"),
            ("FILE", "file-value-1"),
        ]
    );
    let shown = format!("{:?}", minting.minted);
    assert!(!shown.contains("value-1"), "{shown}");
}

#[test]
fn a_source_that_fails_says_why_and_how_to_mend_it_never_what_it_printed() {
    let dir = Folder::new("failures");
    file_with_mode(&dir.0.join("open"), "file-value-1\n", 0o644);
    file_with_mode(&dir.0.join("short"), "abc\n", 0o600);
    file_with_mode(&dir.0.join("lines"), "line-one-1\nline-two-2\n", 0o400);
    let env = file(
        r#"[{"name": "FAILS", "command": ["/bin/sh", "-c", "echo printed-value-1; echo 'not signed in' >&2; exit 2"], "fix": "sign in with example-cli login"},
            {"name": "ECHOES", "command": ["/bin/sh", "-c", "echo printed-value-1; echo 'bad printed-value-1' >&2; exit 2"]},
            {"name": "MISSING", "command": ["/nonexistent/example-cli"]},
            {"name": "NOTJSON", "from": "command", "command": ["/bin/echo", "printed-value-1"], "json_field": "token"},
            {"name": "NOKEY", "from": "keychain", "service": "other", "account": "ci"},
            {"name": "UNSET", "from": "env", "variable": "NOT_SET"},
            {"name": "OPEN", "from": "file", "path": "~/open"},
            {"name": "SHORT", "from": "file", "path": "~/short"},
            {"name": "LINES", "from": "file", "path": "~/lines"},
            {"name": "ABSENT", "from": "file", "path": "/nonexistent/token"}]"#,
    );
    let minting = minter(&dir.0).mint(&env.setup_secrets);
    assert_eq!(minting.minted.0, []);
    let said: Vec<String> = minting
        .failures
        .iter()
        .map(MintFailure::to_string)
        .collect();
    let home = dir.0.display();
    assert_eq!(
        said[0],
        "couldn't make setup secret FAILS from command /bin/sh: it exited 2: not signed in; sign in with example-cli login"
    );
    assert_eq!(
        said[1],
        "couldn't make setup secret ECHOES from command /bin/sh: it exited 2"
    );
    assert!(said[2].starts_with("couldn't make setup secret MISSING from command /nonexistent/example-cli: couldn't start it: "), "{}", said[2]);
    assert_eq!(
        said[3],
        "couldn't make setup secret NOTJSON from command /bin/echo: its output isn't JSON"
    );
    assert_eq!(
        said[4],
        "couldn't make setup secret NOKEY from the Keychain item with service other and account ci: the Keychain holds no such item"
    );
    assert_eq!(
        said[5],
        "couldn't make setup secret UNSET from variable NOT_SET: it isn't set"
    );
    assert_eq!(
        said[6],
        format!(
            "couldn't make setup secret OPEN from file ~/open: {home}/open has mode 0644, which lets other users read or change it; run chmod 600 on it"
        )
    );
    assert_eq!(
        said[7],
        "couldn't make setup secret SHORT from file ~/short: it is shorter than 8 characters"
    );
    assert_eq!(
        said[8],
        "couldn't make setup secret LINES from file ~/lines: it is more than one line"
    );
    assert!(said[9].starts_with("couldn't make setup secret ABSENT from file /nonexistent/token: can't read /nonexistent/token: "), "{}", said[9]);
    for line in &said {
        assert!(!line.contains("printed-value-1"), "{line}");
    }
}

#[test]
fn a_command_past_its_limit_is_killed_with_what_it_started() {
    let dir = Folder::new("limit");
    let pid_file = dir.0.join("pid");
    let env = file(&format!(
        r#"[{{"name": "SLOW", "command": ["/bin/sh", "-c", "sleep 30 & echo $! > {}; wait"]}}]"#,
        pid_file.display()
    ));
    let mut minter = minter(&dir.0);
    minter.limit = Duration::from_millis(1500);
    let started = Instant::now();
    let minting = minter.mint(&env.setup_secrets);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(minting.failures[0].why, "it didn't end within 1.5 seconds");
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let pid: i32 = pid.trim().parse().unwrap();
    // The background sleep went with its group.
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "sleep {pid} still runs");
}

/// A command's value never touches the disk: with `$TMPDIR` a folder that doesn't exist, where no
/// temporary file can be made, a command source still makes its value. Run in a child test
/// process, since `$TMPDIR` is the whole process's.
#[test]
fn a_commands_value_never_touches_the_disk() {
    const NAME: &str = "a_commands_value_never_touches_the_disk";
    const CHILD: &str = "EEVEE_ENV_TEST";
    if std::env::var(CHILD).as_deref() != Ok(NAME) {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads", "1"])
            .env_clear()
            .env("TMPDIR", "/nonexistent/eevee-env-test")
            .env(CHILD, NAME)
            .output_locked()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains(" 1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let env = file(r#"[{"name": "CMD", "command": ["/bin/echo", "command-value-1"]}]"#);
    let minter = Minter {
        limit: Duration::from_secs(2),
        variables: Some(BTreeMap::new()),
        ..Minter::default()
    };
    let minting = minter.mint(&env.setup_secrets);
    assert_eq!(minting.failures, []);
    assert_eq!(minting.minted.0[0].1.expose(), "command-value-1");
}
