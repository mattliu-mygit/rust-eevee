//! The CLI version policy: a run or a session reads its CLI's version before it starts it, refuses
//! one older than [`Cli::minimum_version`] or one it can't read, and warns about one newer than
//! [`Cli::last_tested_version`].
//!
//! The version is what `<binary> --version` prints, run with the run's environment from `/`, with
//! no stdin, in a process group of its own, for at most [`TIMEOUT`]. Each CLI prints it its own
//! way (`2.1.314 (Claude Code)`, `codex-cli 0.162.1`, `devin 3000.11.234 (<hash>)`,
//! `2026.12.04-<hash>` for Cursor's `agent`); the version is the first word of its first lines
//! that is numbers joined by dots, possibly followed by `-` or `+` and a suffix, which comparing
//! ignores. Versions compare number by number, a missing number counting as 0, so Cursor's date
//! compares as a date. What was read is kept for the process's life per binary, by its resolved
//! path and modification time, so an update is read again; a version that couldn't be read isn't
//! kept.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Kind};
use crate::process::{POLL, exited, signal_group};
use crate::registry::Cli;

/// How long `--version` may run.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);
/// How much of `--version`'s output is read.
const OUTPUT_LIMIT: u64 = 64 * 1024;

/// A CLI's version, once checked: the version as the CLI printed it, and the warning to send when
/// it is newer than eevee last tested.
#[derive(Clone, Debug)]
pub(crate) struct Checked {
    pub version: String,
    pub warning: Option<String>,
}

/// Reads `cli`'s version from its binary `binary`, run with `env`, and checks it against the
/// policy: `CliVersion` when it is older than the minimum or can't be read.
pub(crate) fn check(
    cli: Cli,
    binary: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Checked, Error> {
    let version = read(cli, binary, env)?;
    let numbers = numbers(&version).expect("a version read was parsed");
    let name = cli.binary();
    let minimum = cli.minimum_version();
    if compare(&numbers, &numbers_of(minimum)) == std::cmp::Ordering::Less {
        return Err(Error::new(
            Kind::CliVersion,
            format!(
                "`{name}` is version {version}, older than {minimum}, the oldest eevee runs: \
                 update {name}"
            ),
        ));
    }
    let tested = cli.last_tested_version();
    let warning =
        (compare(&numbers, &numbers_of(tested)) == std::cmp::Ordering::Greater).then(|| {
            format!(
                "{name} {version} is newer than {tested}, the newest version eevee was tested \
                 with; running it anyway"
            )
        });
    Ok(Checked { version, warning })
}

/// The cache: each binary's resolved path and modification time, and the version it printed.
type Cache = Mutex<HashMap<(PathBuf, SystemTime), String>>;

fn cache() -> &'static Cache {
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Cache::default)
}

/// `cli`'s version, as printed: from the cache when this binary was read before, else from
/// `--version`.
fn read(cli: Cli, binary: &Path, env: &BTreeMap<String, String>) -> Result<String, Error> {
    let resolved = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let modified = std::fs::metadata(&resolved)
        .and_then(|meta| meta.modified())
        .ok();
    let key = modified.map(|modified| (resolved, modified));
    if let Some(key) = &key
        && let Some(version) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(key)
    {
        return Ok(version.clone());
    }
    let printed = run(cli, binary, env)?;
    let version = parse(&printed).ok_or_else(|| {
        Error::new(
            Kind::CliVersion,
            format!(
                "can't read {}'s version from `{} --version`, which printed {:?}",
                cli.binary(),
                cli.binary(),
                excerpt(&printed)
            ),
        )
    })?;
    if let Some(key) = key {
        cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, version.clone());
    }
    Ok(version)
}

/// Runs `binary --version` with `env` and returns its stdout; `CliVersion` when it can't start,
/// exits non-zero, or runs past [`TIMEOUT`].
fn run(cli: Cli, binary: &Path, env: &BTreeMap<String, String>) -> Result<String, Error> {
    let name = cli.binary();
    let refused = |why: String| {
        Error::new(
            Kind::CliVersion,
            format!("can't read {name}'s version: `{name} --version` {why}"),
        )
    };
    let mut child = Command::new(binary)
        .arg("--version")
        .env_clear()
        .envs(env)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| refused(format!("couldn't start: {e}")))?;
    let pid = child.id();
    let (out_tx, out_rx) = mpsc::channel();
    let stdout = child.stdout.take().expect("stdout is piped");
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.take(OUTPUT_LIMIT).read_to_end(&mut bytes);
        let _ = out_tx.send(bytes);
    });
    let (err_tx, err_rx) = mpsc::channel();
    let stderr = child.stderr.take().expect("stderr is piped");
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.take(OUTPUT_LIMIT).read_to_end(&mut bytes);
        let _ = err_tx.send(bytes);
    });
    let deadline = Instant::now() + TIMEOUT;
    let timed_out = loop {
        if exited(pid) {
            break false;
        }
        if Instant::now() >= deadline {
            break true;
        }
        std::thread::sleep(POLL);
    };
    // Whatever it left running in its group goes with it.
    signal_group(pid, libc::SIGKILL);
    let status = child.wait();
    if timed_out {
        return Err(refused(format!("ran past {} seconds", TIMEOUT.as_secs())));
    }
    let grace = Duration::from_secs(1);
    let stdout = out_rx.recv_timeout(grace).unwrap_or_default();
    let stderr = err_rx.recv_timeout(grace).unwrap_or_default();
    match status {
        Ok(status) if status.success() => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        Ok(status) => Err(refused(format!(
            "failed ({status}): {:?}",
            excerpt(&String::from_utf8_lossy(&stderr))
        ))),
        Err(e) => Err(refused(format!("couldn't be waited for: {e}"))),
    }
}

/// The start of `text`, trimmed, for a message.
fn excerpt(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// The version in what `--version` printed: the first word of its first 5 lines that is a
/// version ([`numbers`]), without the brackets or comma around it.
pub(crate) fn parse(printed: &str) -> Option<String> {
    printed
        .lines()
        .take(5)
        .flat_map(str::split_whitespace)
        .map(|word| word.trim_matches(|c| matches!(c, '(' | ')' | ',' | '[' | ']')))
        .map(|word| word.strip_prefix('v').unwrap_or(word))
        .find(|word| numbers(word).is_some())
        .map(str::to_string)
}

/// A version's numbers: `word` up to a `-` or `+` must be 2 to 4 numbers joined by dots.
fn numbers(word: &str) -> Option<Vec<u64>> {
    let core = word.split(['-', '+']).next()?;
    let parts: Vec<&str> = core.split('.').collect();
    if !(2..=4).contains(&parts.len()) {
        return None;
    }
    parts
        .iter()
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        })
        .collect()
}

/// The numbers of one of eevee's own versions.
fn numbers_of(version: &str) -> Vec<u64> {
    numbers(version).expect("eevee's own versions parse")
}

/// Compares two versions number by number, a missing number counting as 0.
fn compare(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let length = a.len().max(b.len());
    let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    (0..length)
        .map(|i| at(a, i).cmp(&at(b, i)))
        .find(|order| order.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_clis_version_output_parses() {
        let cases = [
            ("2.1.314 (Claude Code)\n", "2.1.314"),
            ("codex-cli 0.162.1\n", "0.162.1"),
            ("devin 3000.11.234 (92c83011d113)\n", "3000.11.234"),
            ("2026.12.04-3564be9\n", "2026.12.04-3564be9"),
            ("v1.2.3", "1.2.3"),
            ("tool, version (1.2)", "1.2"),
        ];
        for (printed, version) in cases {
            assert_eq!(parse(printed).as_deref(), Some(version), "{printed:?}");
        }
        for printed in [
            "",
            "codex-cli unknown",
            "Claude Code",
            "nightly-3564be9",
            "7",
            "1.2.3.4.5",
        ] {
            assert_eq!(parse(printed), None, "{printed:?}");
        }
    }

    #[test]
    fn versions_compare_by_number() {
        let order = |a: &str, b: &str| compare(&numbers(a).unwrap(), &numbers(b).unwrap());
        use std::cmp::Ordering::*;
        assert_eq!(order("0.162.1", "0.99.9"), Greater);
        assert_eq!(order("2.1", "2.1.0"), Equal);
        assert_eq!(order("2026.12.04-3564be9", "2026.12.04"), Equal);
        assert_eq!(order("2026.12.04", "2027.01.02"), Less);
        assert_eq!(order("3000.11.234", "3000.11.1"), Greater);
    }
}
