//! Stand-in CLIs for tests: shell scripts written into a temporary `bin/`, which record what they
//! were started with (argv, environment, stdin) into files the test reads back. No test runs a
//! real CLI or signs in.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary folder, removed when dropped.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "eevee-test-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The folder's `bin/`, created on first use: put it on a run's `PATH`.
    pub fn bin(&self) -> PathBuf {
        let bin = self.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        bin
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes an executable `/bin/sh` script named `name` into `bin`, running `body`.
pub fn stand_in(bin: &Path, name: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(bin).unwrap();
    let path = bin.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Writes a stand-in named `name` into `bin` that records its argv, environment, working folder
/// (with links resolved), and stdin into
/// `record` (a folder), then runs `then` (shell, may be empty).
pub fn recording_stand_in(bin: &Path, name: &str, record: &Path, then: &str) -> PathBuf {
    std::fs::create_dir_all(record).unwrap();
    let record = shell_quote(&record.display().to_string());
    stand_in(
        bin,
        name,
        &format!(
            "printf '%s\\0' \"$@\" > {record}/argv\n\
             /usr/bin/env > {record}/env\n\
             /bin/pwd -P > {record}/cwd\n\
             /bin/cat > {record}/stdin\n\
             {then}"
        ),
    )
}

/// What a recording stand-in was started with.
#[derive(Debug)]
pub struct Recorded {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stdin: String,
    pub cwd: PathBuf,
}

impl Recorded {
    /// Reads what a recording stand-in wrote into `record`.
    pub fn read(record: &Path) -> Recorded {
        let argv = std::fs::read_to_string(record.join("argv")).unwrap();
        let mut env = BTreeMap::new();
        let mut last: Option<String> = None;
        for line in std::fs::read_to_string(record.join("env")).unwrap().lines() {
            match line.split_once('=') {
                Some((key, value)) if !key.is_empty() && !key.contains(' ') => {
                    env.insert(key.to_string(), value.to_string());
                    last = Some(key.to_string());
                }
                // A value holding a newline continues on the next line.
                _ => {
                    if let Some(value) = last.as_ref().and_then(|key| env.get_mut(key)) {
                        value.push('\n');
                        value.push_str(line);
                    }
                }
            }
        }
        Recorded {
            argv: argv.split_terminator('\0').map(str::to_string).collect(),
            env,
            stdin: std::fs::read_to_string(record.join("stdin")).unwrap(),
            cwd: PathBuf::from(
                std::fs::read_to_string(record.join("cwd"))
                    .unwrap()
                    .trim_end_matches('\n'),
            ),
        }
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// A command line read by flag: the arguments before the first flag, by position, and each flag
/// with its values, the arguments after it up to the next flag. A repeated flag's values join in
/// order, so `--add-dir a --add-dir b` and `--add-dir a b` read the same, as the CLIs take them.
#[derive(Debug, PartialEq, Eq)]
pub struct CommandLine {
    pub positional: Vec<String>,
    pub flags: BTreeMap<String, Vec<String>>,
}

impl CommandLine {
    pub fn read<S: AsRef<str>>(argv: &[S]) -> CommandLine {
        let mut positional = Vec::new();
        let mut flags: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut current: Option<String> = None;
        for arg in argv.iter().map(AsRef::as_ref) {
            if arg.len() > 1 && arg.starts_with('-') {
                flags.entry(arg.to_string()).or_default();
                current = Some(arg.to_string());
            } else if let Some(flag) = &current {
                flags.get_mut(flag).unwrap().push(arg.to_string());
            } else {
                positional.push(arg.to_string());
            }
        }
        CommandLine { positional, flags }
    }
}

/// Asserts `actual` and `expected` are the same command line by flag and value
/// ([`CommandLine`]), whatever order the flags come in.
#[track_caller]
pub fn assert_same_command_line<A: AsRef<str>, E: AsRef<str>>(actual: &[A], expected: &[E]) {
    let (actual, expected) = (CommandLine::read(actual), CommandLine::read(expected));
    assert_eq!(
        actual.positional, expected.positional,
        "positional arguments"
    );
    let flags = |line: &CommandLine| line.flags.keys().cloned().collect::<Vec<_>>();
    assert_eq!(flags(&actual), flags(&expected), "flags");
    for (flag, values) in &expected.flags {
        assert_eq!(&actual.flags[flag], values, "the values of {flag}");
    }
}
