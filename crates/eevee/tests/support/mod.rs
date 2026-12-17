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

/// Writes a stand-in named `name` into `bin` that records its argv, environment, and stdin into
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
        }
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
