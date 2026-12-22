//! The CLI version policy: a run or a session reads its CLI's version before it starts it, refuses
//! one older than [`Cli::minimum_version`] or one it can't read, and warns about one newer than
//! [`Cli::last_tested_version`]. A product checks a CLI on its own with [`check`], such as before
//! it says a CLI is ready to use, and gets the same answer a run would.
//!
//! The version is what `<binary> --version` prints, run with the run's environment from `/`, with
//! no stdin, in a process group of its own, for at most [`TIMEOUT`] or the run's own timeout,
//! whichever is shorter, and stopped by the run's cancel. Each CLI prints it its own way
//! (`2.1.314 (Claude Code)`, `codex-cli 0.162.1`, `devin 3000.11.234 (<hash>)`,
//! `2026.12.04-<hash>` for Cursor's `agent`); the version is the first word of its first lines
//! that is 2 to 4 numbers joined by dots, possibly followed by a suffix. A `+` suffix is build
//! metadata, which comparing ignores, as is Cursor's `-<hash>`; any other CLI's `-` suffix is a
//! pre-release, which sorts before its release, as in semantic versioning. Versions compare
//! number by number, a missing number counting as 0, so Cursor's date compares as a date.
//!
//! What was read is kept for the process's life, keyed by the CLI, the binary's path as found on
//! `PATH`, the file it resolves to, and that file's modification time, so an update is read again
//! and no CLI's version is ever another's. A binary that resolves to a file that isn't the CLI's
//! own, such as a version manager's shim several CLIs share, whose modification
//! time doesn't change when the package behind it does, is read every time. A version that
//! couldn't be read isn't kept.

use std::cmp::Ordering as Order;
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Kind};
use crate::process::{POLL, exited, kill_tree};
use crate::registry::Cli;
use eevee_sandbox::spawn::Spawn;

/// The longest `--version` may run.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// How much of `--version`'s output is read.
const OUTPUT_LIMIT: u64 = 64 * 1024;

/// A CLI's version, once checked: the version as the CLI printed it, and the warning a run sends
/// when it is newer than [`Cli::last_tested_version`], which never refuses it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Checked {
    pub version: String,
    pub warning: Option<String>,
}

/// Checks `cli`'s version as a run on this machine would, with the same `--version`, cache, and
/// policy, for a product that checks a CLI on its own: `binary` is the CLI as found on `PATH`
/// (such as by [`Cli::check`]), and `env` the environment `--version` runs with, such as the
/// one the product's runs get. `--version` runs for at most [`TIMEOUT`]. Fails with
/// [`Kind::CliVersion`], its message naming the version found and the minimum or saying what it
/// read, when the CLI is older than [`Cli::minimum_version`], when its version can't be read, or
/// when `--version` fails or runs past [`TIMEOUT`].
pub fn check(cli: Cli, binary: &Path, env: &BTreeMap<String, String>) -> Result<Checked, Error> {
    check_run(cli, binary, env, Duration::MAX, &AtomicBool::new(false))
}

/// Reads `cli`'s version from its binary `binary`, run with `env` for at most `timeout` (capped
/// at [`TIMEOUT`]) or until `cancel` is set, and checks it against the policy: `CliVersion` when
/// it is older than the minimum or can't be read; `Timeout` when `--version` runs past a
/// `timeout` shorter than [`TIMEOUT`], the run's own; `Cancelled` on a cancel.
pub(crate) fn check_run(
    cli: Cli,
    binary: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Checked, Error> {
    let version = read(cli, binary, env, timeout, cancel)?;
    let found = Version::parse(cli, &version).expect("a version read was parsed");
    let name = cli.binary();
    let minimum = cli.minimum_version();
    if found < Version::own(cli, minimum) {
        return Err(Error::new(
            Kind::CliVersion,
            format!(
                "`{name}` is version {version}, older than {minimum}, the oldest eevee runs: \
                 update {name}"
            ),
        ));
    }
    let tested = cli.last_tested_version();
    let warning = (found > Version::own(cli, tested)).then(|| {
        format!(
            "{name} {version} is newer than {tested}, the newest version eevee was tested \
             with; running it anyway"
        )
    });
    Ok(Checked { version, warning })
}

/// Whether `version`, as `cli` printed it, is at least `from` and at most `to`, both versions of
/// eevee's own; `false` when it isn't a version.
pub(crate) fn within(cli: Cli, version: &str, from: &str, to: &str) -> bool {
    Version::parse(cli, version)
        .is_some_and(|found| found >= Version::own(cli, from) && found <= Version::own(cli, to))
}

/// What a cached version is kept by: the CLI, the binary's path as found on `PATH`, the file it
/// resolves to, and that file's modification time.
type Key = (Cli, PathBuf, PathBuf, SystemTime);

fn cache() -> &'static Mutex<HashMap<Key, String>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<Key, String>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// Whether `resolved`, the file `cli`'s binary resolves to, is the CLI's own rather than a shim
/// that may stand for several CLIs and doesn't change when the package behind it updates: a file
/// named after the CLI's binary (`codex.js` for npm's Codex), Cursor's `cursor-agent`, or one of
/// Claude's `claude/versions/<version>`, which its installer links `claude` to.
pub(crate) fn own_target(cli: Cli, resolved: &Path) -> bool {
    let name = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string()
    };
    let stem = resolved
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let parent = resolved.parent();
    stem == cli.binary()
        || (cli == Cli::Cursor && name(Some(resolved)) == "cursor-agent")
        || (cli == Cli::Claude
            && name(parent) == "versions"
            && name(parent.and_then(Path::parent)) == "claude")
}

/// `cli`'s version, as printed: from the cache when this binary was read before, else from
/// `--version`.
fn read(
    cli: Cli,
    binary: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, Error> {
    let resolved = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let modified = std::fs::metadata(&resolved)
        .and_then(|meta| meta.modified())
        .ok();
    let key = modified
        .filter(|_| own_target(cli, &resolved))
        .map(|modified| (cli, binary.to_path_buf(), resolved, modified));
    if let Some(key) = &key
        && let Some(version) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(key)
    {
        return Ok(version.clone());
    }
    let printed = run(cli, binary, env, timeout, cancel)?;
    let version = parse(cli, &printed).ok_or_else(|| {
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
/// exits non-zero, or runs past [`TIMEOUT`]; `Timeout` when it runs past a shorter `timeout`, the
/// run's own; `Cancelled` once `cancel` is set.
fn run(
    cli: Cli,
    binary: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, Error> {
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
        .spawn_locked()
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
    // `TIMEOUT`, unless a test process shortened it (`crate::timing`).
    let most = crate::timing::get().version_check;
    let limit = timeout.min(most);
    let deadline = Instant::now() + limit;
    let stopped = loop {
        if exited(pid) {
            break None;
        }
        if cancel.load(Ordering::SeqCst) {
            break Some(Kind::Cancelled);
        }
        if Instant::now() >= deadline {
            break Some(if limit < most {
                Kind::Timeout
            } else {
                Kind::CliVersion
            });
        }
        std::thread::sleep(POLL);
    };
    // Whatever it left running in its group, and below it, goes with it.
    kill_tree(pid);
    let status = child.wait();
    match stopped {
        None => {}
        Some(Kind::Cancelled) => {
            return Err(Error::new(
                Kind::Cancelled,
                format!("{name} was cancelled before it started, reading its version"),
            ));
        }
        Some(Kind::Timeout) => {
            return Err(Error::new(
                Kind::Timeout,
                format!(
                    "{name} timed out after {}s: `{name} --version` ran past the run's timeout",
                    limit.as_secs_f64()
                ),
            ));
        }
        Some(_) => {
            return Err(refused(format!("ran past {} seconds", most.as_secs_f64())));
        }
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

/// The version in what `cli --version` printed: the first word of its first 5 lines that is a
/// version ([`Version::parse`]), without the brackets or comma around it or a leading `v`.
pub(crate) fn parse(cli: Cli, printed: &str) -> Option<String> {
    printed
        .lines()
        .take(5)
        .flat_map(str::split_whitespace)
        .map(|word| word.trim_matches(|c| matches!(c, '(' | ')' | ',' | '[' | ']')))
        .map(|word| word.strip_prefix('v').unwrap_or(word))
        .find(|word| Version::parse(cli, word).is_some())
        .map(str::to_string)
}

/// A version as eevee compares it: its numbers and, for a pre-release, its pre-release part.
#[derive(Debug, PartialEq, Eq)]
struct Version {
    numbers: Vec<u64>,
    pre: Option<String>,
}

impl Version {
    /// `word` as `cli` prints a version: 2 to 4 numbers joined by dots, then optionally a `-`
    /// and a pre-release (for Cursor, a `-` and its build's hash, ignored), then optionally a
    /// `+` and build metadata, ignored.
    fn parse(cli: Cli, word: &str) -> Option<Version> {
        let word = word.split('+').next()?;
        let (core, pre) = match word.split_once('-') {
            Some((core, _)) if cli == Cli::Cursor => (core, None),
            Some((_, "")) => return None,
            Some((core, pre)) => (core, Some(pre.to_string())),
            None => (word, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if !(2..=4).contains(&parts.len()) {
            return None;
        }
        let numbers = parts
            .iter()
            .map(|part| {
                if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                part.parse().ok()
            })
            .collect::<Option<Vec<u64>>>()?;
        Some(Version { numbers, pre })
    }

    /// One of eevee's own versions of `cli`.
    fn own(cli: Cli, version: &str) -> Version {
        Version::parse(cli, version).expect("eevee's own versions parse")
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Order> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    /// Number by number, a missing number counting as 0; then a pre-release before its
    /// release, and pre-releases by their dot-separated parts, numbers numerically and before
    /// words, as semantic versioning orders them.
    fn cmp(&self, other: &Version) -> Order {
        let length = self.numbers.len().max(other.numbers.len());
        let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
        let numbers = (0..length)
            .map(|i| at(&self.numbers, i).cmp(&at(&other.numbers, i)))
            .find(|order| order.is_ne())
            .unwrap_or(Order::Equal);
        numbers.then_with(|| match (&self.pre, &other.pre) {
            (None, None) => Order::Equal,
            (None, Some(_)) => Order::Greater,
            (Some(_), None) => Order::Less,
            (Some(a), Some(b)) => pre_release(a, b),
        })
    }
}

/// Two pre-releases in semantic versioning's order.
fn pre_release(a: &str, b: &str) -> Order {
    let (mut a, mut b) = (a.split('.'), b.split('.'));
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Order::Equal,
            (None, Some(_)) => return Order::Less,
            (Some(_), None) => return Order::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Order::Less,
                    (Err(_), Ok(_)) => Order::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order.is_ne() {
                    return order;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_clis_version_output_parses() {
        let cases = [
            (Cli::Claude, "2.1.314 (Claude Code)\n", "2.1.314"),
            (Cli::Codex, "codex-cli 0.162.1\n", "0.162.1"),
            (
                Cli::Devin,
                "devin 3000.11.234 (92c83011d113)\n",
                "3000.11.234",
            ),
            (Cli::Cursor, "2026.12.04-3564be9\n", "2026.12.04-3564be9"),
            (Cli::Codex, "codex-cli 0.163.0-alpha.2", "0.163.0-alpha.2"),
            (Cli::Codex, "v1.2.3", "1.2.3"),
            (Cli::Codex, "tool, version (1.2)", "1.2"),
        ];
        for (cli, printed, version) in cases {
            assert_eq!(parse(cli, printed).as_deref(), Some(version), "{printed:?}");
        }
        for printed in [
            "",
            "codex-cli unknown",
            "Claude Code",
            "nightly-3564be9",
            "7",
            "1.2.3.4.5",
            "1.2-",
        ] {
            assert_eq!(parse(Cli::Codex, printed), None, "{printed:?}");
        }
    }

    #[test]
    fn versions_compare_by_number_and_pre_releases_come_first() {
        let order = |cli: Cli, a: &str, b: &str| {
            Version::parse(cli, a)
                .unwrap()
                .cmp(&Version::parse(cli, b).unwrap())
        };
        use Order::*;
        let codex = Cli::Codex;
        assert_eq!(order(codex, "0.162.1", "0.99.9"), Greater);
        assert_eq!(order(codex, "2.1", "2.1.0"), Equal);
        assert_eq!(order(Cli::Devin, "3000.11.234", "3000.11.1"), Greater);
        // Cursor's `-<hash>` is its build, not a pre-release.
        assert_eq!(
            order(Cli::Cursor, "2026.12.04-3564be9", "2026.12.04"),
            Equal
        );
        assert_eq!(order(Cli::Cursor, "2026.12.04", "2027.01.02"), Less);
        // Pre-releases sort before their release, and among themselves as semver orders them.
        assert_eq!(order(codex, "0.162.1-alpha.1", "0.162.1"), Less);
        assert_eq!(order(codex, "0.162.1-alpha.1", "0.162.0"), Greater);
        assert_eq!(order(codex, "0.162.1-alpha.2", "0.162.1-alpha.10"), Less);
        assert_eq!(order(codex, "0.162.1-alpha", "0.162.1-alpha.1"), Less);
        assert_eq!(order(codex, "0.162.1-1", "0.162.1-alpha"), Less);
        assert_eq!(order(codex, "0.162.1-beta", "0.162.1-alpha"), Greater);
        // Build metadata is ignored.
        assert_eq!(order(codex, "0.162.1+abc", "0.162.1"), Equal);
    }

    #[test]
    fn a_shim_isnt_the_clis_own() {
        assert!(own_target(
            Cli::Codex,
            Path::new("/lib/node_modules/@openai/codex/bin/codex.js")
        ));
        assert!(own_target(
            Cli::Devin,
            Path::new("/opt/devin-cli/3000.11.234/bin/devin")
        ));
        assert!(own_target(
            Cli::Cursor,
            Path::new(
                "/home/user/.local/share/cursor-agent/versions/2026.12.04-3564be9/cursor-agent"
            )
        ));
        assert!(own_target(
            Cli::Claude,
            Path::new("/home/user/.local/share/claude/versions/2.1.314")
        ));
        assert!(!own_target(
            Cli::Codex,
            Path::new("/home/user/.volta/bin/volta-shim")
        ));
        assert!(!own_target(
            Cli::Claude,
            Path::new("/home/user/.local/bin/mise")
        ));
        assert!(!own_target(Cli::Devin, Path::new("/home/user/bin/codex")));
    }
}
