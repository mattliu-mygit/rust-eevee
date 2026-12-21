//! The conformance suite every eevee provider must pass: [`run`] calls a provider through the
//! client the products use, and through raw JSON-RPC lines where the client hides what a case
//! checks, and reports each case as passed, failed with a reason, or skipped with a reason.
//!
//! Each case starts a provider process of its own, so a case that crashes the provider fails
//! alone, and runs on a thread of its own with a 15-minute deadline, so a provider that stops
//! answering still gets a report. The slow cases, which wait 30 to 90 seconds for a stopped
//! command's background job, `list`, `list_snapshots`, or a lifetime, run beside the others.
//! Every environment the suite creates, and every snapshot it labels, carries the label
//! `conformance=<random>`; at the end, pass or fail, the suite deletes the snapshots it made or
//! `list_snapshots` finds with that label, and every environment it created or `list` finds with
//! it.
//!
//! The commands use `sh`, `cat`, `sleep`, `test`, `printf`, `wc`, and `cksum`, which the image
//! must have, and paths relative to their folder, so they mean the same on the fake provider, whose
//! commands see the Mac's paths, and in a real sandbox.

mod raw;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eevee_sandbox::client::Provider;
use eevee_sandbox::error::{Error, ErrorKind};
use eevee_sandbox::types::*;
use serde_json::{Value, json};

use raw::Raw;

pub const USAGE: &str = "\
usage: conformance [flags] [--] <provider command...>

Runs the conformance suite against `<provider command...> serve` and exits 1 when any case fails.

  --image IMAGE           the image environments run (default python:3.12-slim); it needs sh,
                          cat, sleep, test, printf, wc, and cksum, python3 for the network
                          case, and sha256sum, shasum, or python3 for --secret without VALUE
  --image-path PATH       the PATH in the image's config (its Env), which commands must get;
                          known for the default image, and the PATH case is skipped without it
                          for another
  --options JSON          the provider's options for initialize (default {})
  --secret NAME[=VALUE]   a secret the provider can resolve; the suite checks commands get it
                          (and VALUE, when given) and that its value never appears in what the
                          provider writes
  --allowed-host HOST     a host the network case's allowlist names, which it must reach
  --blocked-host HOST     a host outside that allowlist, which it must not reach
  --skip CASE             skip a case, such as the slow a_lifetime_ends_the_environment; repeatable";

const DEFAULT_IMAGE: &str = "python:3.12-slim";
/// The PATH in `DEFAULT_IMAGE`'s config, which puts `/usr/local/bin` before the Debian default
/// that a login shell's `/etc/profile` sets.
const DEFAULT_IMAGE_PATH: &str =
    "/usr/local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The lifetime of the environments the cases create, so one the suite fails to delete costs at
/// most 10 minutes.
const LIFETIME_SECONDS: u64 = 600;
/// How long the suite waits for `initialize` and `create` on the raw connection, which an image
/// pull can make slow.
const CREATE_WAIT: Duration = Duration::from_secs(600);
/// The timeout of the cases' short commands, and how long the raw connection waits for them.
const COMMAND_TIMEOUT: u64 = 60;
const COMMAND_WAIT: Duration = Duration::from_secs(120);
/// How long one case, or cleanup, may take before the suite reports it and goes on without it.
const DEADLINE: Duration = Duration::from_secs(15 * 60);
const LIST_POLL: Duration = Duration::from_secs(1);
/// The waits the timing cases use, which come from the contract's limits.
///
/// [`Timing::CONTRACT`], what every run of the binary uses, holds the contract's numbers. A test
/// of the suite against a provider whose limits are known to be tighter, such as the fake
/// provider's in this crate's tests, may shorten them so its cases don't wait out a real
/// provider's minutes; a provider's own conformance run never does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// The `lifetime_seconds` of the lifetime case's environment: 60.
    pub lifetime_seconds: u64,
    /// How long after its lifetime the contract gives a provider to end an environment: 30
    /// seconds.
    pub lifetime_grace: Duration,
    /// How long after its deadline, or a cancel, the contract gives a provider to answer a
    /// stopped command: 20 seconds.
    pub stop_delay: Duration,
    /// When the timeout and cancel cases' commands write `late.txt` from a background job, in
    /// whole seconds: 30, 10 past the 20 the contract gives a provider to stop a command and
    /// everything it started, so a provider that uses all 20 still stops the job first. Keep it
    /// past 1 second plus `stop_delay`.
    pub late_write: Duration,
    /// How long after the job would have written `late.txt` the cases look for it: 2 seconds.
    pub late_margin: Duration,
    /// How long the contract gives `list` to reflect a create or a delete: 60 seconds. The cases
    /// that check nothing shows up watch `list` this long.
    pub list_delay: Duration,
}

impl Timing {
    pub const CONTRACT: Timing = Timing {
        lifetime_seconds: 60,
        lifetime_grace: Duration::from_secs(30),
        stop_delay: Duration::from_secs(20),
        late_write: Duration::from_secs(30),
        late_margin: Duration::from_secs(2),
        list_delay: Duration::from_secs(60),
    };
}

/// The contract's limit on one message's decoded tar. The 64 MiB case puts a file this size,
/// whose tar's headers take it over.
const TAR_LIMIT: usize = 64 * 1024 * 1024;

/// What to run the suite against, from the binary's flags.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The provider's command, which the suite runs with `serve` appended.
    pub command: Vec<String>,
    /// The provider's options for `initialize`.
    pub options: Value,
    pub image: String,
    /// The PATH in the image's config, when the suite knows it: from `--image-path`, or for the
    /// default image.
    pub image_path: Option<String>,
    /// A secret's name the provider can resolve, and its value when the suite may know it.
    pub secret: Option<(String, Option<String>)>,
    pub allowed_host: Option<String>,
    pub blocked_host: Option<String>,
    /// The names of cases to skip.
    pub skip: Vec<String>,
    /// How long each case, and cleanup, may take: 15 minutes. One past it is reported as failed
    /// and left running on its own thread.
    pub deadline: Duration,
    /// The timing cases' waits: the contract's, [`Timing::CONTRACT`].
    pub timing: Timing,
}

impl Settings {
    /// Reads the flags `USAGE` describes. Flags come first; the first other argument, or
    /// everything after `--`, is the provider's command.
    pub fn from_args(args: &[String]) -> Result<Settings, String> {
        let mut settings = Settings {
            command: Vec::new(),
            options: json!({}),
            image: DEFAULT_IMAGE.to_string(),
            image_path: None,
            secret: None,
            allowed_host: None,
            blocked_host: None,
            skip: Vec::new(),
            deadline: DEADLINE,
            timing: Timing::CONTRACT,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--image" => settings.image = value(&mut args, arg)?,
                "--image-path" => settings.image_path = Some(value(&mut args, arg)?),
                "--options" => {
                    let text = value(&mut args, arg)?;
                    settings.options = serde_json::from_str(&text)
                        .ok()
                        .filter(Value::is_object)
                        .ok_or_else(|| format!("--options {text} isn't a JSON object"))?;
                }
                "--secret" => {
                    let text = value(&mut args, arg)?;
                    let (name, secret) = match text.split_once('=') {
                        Some((name, secret)) => (name.to_string(), Some(secret.to_string())),
                        None => (text, None),
                    };
                    let shell_name = name.starts_with(|c: char| !c.is_ascii_digit())
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    if !shell_name {
                        return Err(format!(
                            "--secret {name}: a name has only letters, digits, and _"
                        ));
                    }
                    settings.secret = Some((name, secret));
                }
                "--allowed-host" => settings.allowed_host = Some(value(&mut args, arg)?),
                "--blocked-host" => settings.blocked_host = Some(value(&mut args, arg)?),
                "--skip" => {
                    let name = value(&mut args, arg)?;
                    if !CASES.iter().any(|case| case.name == name) {
                        let names: Vec<_> = CASES.iter().map(|case| case.name).collect();
                        return Err(format!(
                            "--skip {name}: no such case; the cases are {}",
                            names.join(", ")
                        ));
                    }
                    settings.skip.push(name);
                }
                "--" => {
                    settings.command = args.cloned().collect();
                    break;
                }
                flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
                _ => {
                    settings.command = std::iter::once(arg).chain(args).cloned().collect();
                    break;
                }
            }
        }
        if settings.command.is_empty() {
            return Err("name the provider's command, such as `conformance fake-provider`".into());
        }
        if settings.image_path.is_none() && settings.image == DEFAULT_IMAGE {
            settings.image_path = Some(DEFAULT_IMAGE_PATH.to_string());
        }
        Ok(settings)
    }
}

fn value<'a>(args: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String, String> {
    args.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// Each case's outcome, in the suite's order, and what cleaning up failed to delete.
#[derive(Debug)]
pub struct Report {
    pub cases: Vec<CaseReport>,
    /// Each failure to delete what the suite created; empty when cleanup succeeded.
    pub cleanup: Vec<String>,
}

#[derive(Debug)]
pub struct CaseReport {
    pub name: &'static str,
    pub outcome: Outcome,
    pub duration: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed(String),
    Skipped(String),
}

impl Report {
    /// No case failed and cleanup deleted everything.
    pub fn passed(&self) -> bool {
        self.cleanup.is_empty()
            && !self
                .cases
                .iter()
                .any(|case| matches!(case.outcome, Outcome::Failed(_)))
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut passed, mut failed, mut skipped) = (0, 0, 0);
        for case in &self.cases {
            let seconds = case.duration.as_secs_f64();
            match &case.outcome {
                Outcome::Passed => {
                    passed += 1;
                    writeln!(f, "passed   {} ({seconds:.1} s)", case.name)?;
                }
                Outcome::Failed(reason) => {
                    failed += 1;
                    writeln!(f, "FAILED   {} ({seconds:.1} s): {reason}", case.name)?;
                }
                Outcome::Skipped(reason) => {
                    skipped += 1;
                    writeln!(f, "skipped  {}: {reason}", case.name)?;
                }
            }
        }
        for error in &self.cleanup {
            writeln!(f, "CLEANUP  {error}")?;
        }
        write!(f, "{passed} passed, {failed} failed, {skipped} skipped")
    }
}

/// The names of the cases, in the suite's order.
pub fn case_names() -> Vec<&'static str> {
    CASES.iter().map(|case| case.name).collect()
}

/// Runs every case not skipped against the provider, then deletes what they created.
///
/// Each case runs on a thread of its own, and the slow ones start first and run beside the
/// others. A case, or cleanup, that hasn't finished by `settings.deadline` is reported as failed
/// and its thread is left running, so a provider that stops answering still gets a report.
pub fn run(settings: &Settings) -> Report {
    let run = Arc::new(Run {
        settings: settings.clone(),
        label: random_label(),
        snapshots: Mutex::new(Vec::new()),
        environments: Mutex::new(Vec::new()),
        keys: AtomicU64::new(0),
    });
    let deadline = settings.deadline;
    let slow: Vec<_> = CASES
        .iter()
        .enumerate()
        .filter(|(_, case)| case.slow)
        .map(|(i, case)| (i, Instant::now() + deadline, start_case(&run, case)))
        .collect();
    let mut reports: Vec<Option<CaseReport>> = CASES.iter().map(|_| None).collect();
    for (i, case) in CASES.iter().enumerate().filter(|(_, case)| !case.slow) {
        reports[i] = Some(finish_case(
            case,
            start_case(&run, case),
            deadline,
            deadline,
        ));
    }
    for (i, until, report) in slow {
        let remaining = until.saturating_duration_since(Instant::now());
        reports[i] = Some(finish_case(&CASES[i], report, remaining, deadline));
    }

    let (sender, cleanup) = channel();
    std::thread::spawn({
        let run = run.clone();
        move || sender.send(run.clean_up())
    });
    let cleanup = cleanup
        .recv_timeout(deadline)
        .unwrap_or_else(|_| vec![format!("cleanup: no answer within {}", describe(deadline))]);
    Report {
        cases: reports.into_iter().map(Option::unwrap).collect(),
        cleanup,
    }
}

/// Starts a case on a thread of its own; its report comes on the channel.
fn start_case(run: &Arc<Run>, case: &'static Case) -> std::sync::mpsc::Receiver<CaseReport> {
    let (sender, report) = channel();
    let run = run.clone();
    std::thread::spawn(move || sender.send(run.case(case)));
    report
}

/// The case's report, or a failure when none comes within `wait`, the rest of its `deadline`.
fn finish_case(
    case: &Case,
    report: std::sync::mpsc::Receiver<CaseReport>,
    wait: Duration,
    deadline: Duration,
) -> CaseReport {
    let reason = match report.recv_timeout(wait) {
        Ok(report) => return report,
        Err(RecvTimeoutError::Timeout) => format!("no answer within {}", describe(deadline)),
        Err(RecvTimeoutError::Disconnected) => "the case's thread ended without a report".into(),
    };
    eprintln!("conformance: {}: FAILED: {reason}", case.name);
    CaseReport {
        name: case.name,
        outcome: Outcome::Failed(reason),
        duration: deadline,
    }
}

/// A duration as people say it: "15 minutes", or "2 seconds".
fn describe(duration: Duration) -> String {
    match duration.as_secs() {
        seconds if seconds > 0 && seconds % 60 == 0 => format!("{} minutes", seconds / 60),
        seconds => format!("{seconds} seconds"),
    }
}

/// What every case of one run shares.
struct Run {
    settings: Settings,
    /// The value of the label `conformance` on every environment this run creates.
    label: String,
    /// Every snapshot this run made, deleted at the end.
    snapshots: Mutex<Vec<SnapshotId>>,
    /// Every environment a create answered, deleted at the end even if `list` doesn't show it yet.
    environments: Mutex<Vec<EnvironmentId>>,
    /// For idempotency keys no other create in this run uses.
    keys: AtomicU64,
}

impl Run {
    fn case(&self, case: &Case) -> CaseReport {
        let started = Instant::now();
        let outcome = if self.settings.skip.iter().any(|name| name == case.name) {
            Outcome::Skipped("--skip".to_string())
        } else {
            eprintln!("conformance: {} ...", case.name);
            let context = Context {
                run: self,
                name: case.name,
            };
            match catch_unwind(AssertUnwindSafe(|| (case.run)(&context))) {
                Ok(Ok(())) => Outcome::Passed,
                Ok(Err(Fail::Failed(reason))) => Outcome::Failed(reason),
                Ok(Err(Fail::Skipped(reason))) => Outcome::Skipped(reason),
                Err(panic) => {
                    let message = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("no message");
                    Outcome::Failed(format!("the case panicked: {message}"))
                }
            }
        };
        let report = CaseReport {
            name: case.name,
            outcome,
            duration: started.elapsed(),
        };
        let status = match &report.outcome {
            Outcome::Passed => "passed".to_string(),
            Outcome::Failed(reason) => format!("FAILED: {reason}"),
            Outcome::Skipped(reason) => format!("skipped: {reason}"),
        };
        eprintln!("conformance: {}: {status}", report.name);
        report
    }

    /// Deletes this run's snapshots and those `list_snapshots` finds with its label (on a provider
    /// with `snapshot_labels`), every environment a create answered, and every environment `list`
    /// finds with its label, and returns what failed. It lists environments until nothing is
    /// left, for up to `list_delay` (60 seconds) after its last delete, the time the contract
    /// gives `list` to reflect one. An environment whose create answer was lost, and that `list`
    /// doesn't show yet, is missed; its 10-minute lifetime ends it.
    fn clean_up(&self) -> Vec<String> {
        let settings = &self.settings;
        let provider = match Provider::spawn(&settings.command, &settings.options, &[]) {
            Ok(provider) => provider,
            Err(e) => {
                return vec![format!(
                    "can't start the provider to delete the environments labelled conformance={}: {e}",
                    self.label
                )];
            }
        };
        let mut errors = Vec::new();
        let labels = BTreeMap::from([("conformance".to_string(), self.label.clone())]);
        let mut snapshots = self.snapshots.lock().unwrap().clone();
        // A labeled snapshot whose answer was lost is found by its label.
        if provider.capabilities().snapshot_labels {
            match provider.list_snapshots(&labels) {
                Ok(listed) => snapshots.extend(listed.into_iter().map(|found| found.snapshot_id)),
                Err(e) => errors.push(format!(
                    "listing snapshots labelled conformance={} failed: {e}",
                    self.label
                )),
            }
        }
        snapshots.sort();
        snapshots.dedup();
        for snapshot in &snapshots {
            if let Err(e) = provider.delete_snapshot(snapshot) {
                errors.push(format!("deleting snapshot {} failed: {e}", snapshot.0));
            }
        }
        let mut deleted = BTreeSet::new();
        // Deletes `id` unless it was deleted already, and says whether it was new.
        let mut delete = |id: &EnvironmentId, errors: &mut Vec<String>| {
            let new = deleted.insert(id.clone());
            if new && let Err(e) = provider.delete(id) {
                errors.push(format!("deleting {} failed: {e}", id.0));
            }
            new
        };
        let known = self.environments.lock().unwrap().clone();
        for id in &known {
            delete(id, &mut errors);
        }
        let list_delay = settings.timing.list_delay;
        let mut until = Instant::now() + list_delay;
        loop {
            let listed = match provider.list(&labels) {
                Ok(listed) => listed,
                Err(e) => {
                    errors.push(format!("listing conformance={} failed: {e}", self.label));
                    break;
                }
            };
            if listed.is_empty() {
                break;
            }
            for environment in &listed {
                if delete(&environment.id, &mut errors) {
                    until = Instant::now() + list_delay;
                }
            }
            if Instant::now() >= until {
                errors.push(format!(
                    "{} after deleting them, list still finds {:?}",
                    describe(list_delay),
                    ids(&listed)
                ));
                break;
            }
            std::thread::sleep(LIST_POLL);
        }
        errors
    }
}

/// A random hex string for this run's label, from the standard library's randomly seeded hasher.
fn random_label() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    hasher.write_u128(now.as_nanos());
    hasher.write_u32(std::process::id());
    format!("{:016x}", hasher.finish())
}

/// Why a case didn't pass.
enum Fail {
    Failed(String),
    Skipped(String),
}

impl From<String> for Fail {
    fn from(reason: String) -> Fail {
        Fail::Failed(reason)
    }
}

type CaseResult = Result<(), Fail>;

/// Fails the case with the formatted reason unless `condition` holds.
macro_rules! ensure {
    ($condition:expr, $($reason:tt)+) => {
        if !$condition {
            return Err(Fail::Failed(format!($($reason)+)));
        }
    };
}

/// A call that must succeed; its error fails the case, saying what the call was.
trait Must<T> {
    fn must(self, what: &str) -> Result<T, Fail>;
}

impl<T> Must<T> for Result<T, Error> {
    fn must(self, what: &str) -> Result<T, Fail> {
        self.map_err(|e| Fail::Failed(format!("{what} failed: {e}")))
    }
}

/// A call that must fail with `kind`; returns its error.
fn must_fail<T: fmt::Debug>(
    result: Result<T, Error>,
    kind: ErrorKind,
    what: &str,
) -> Result<Error, Fail> {
    match result {
        Ok(value) => Err(Fail::Failed(format!(
            "{what} succeeded with {value:?}; want {kind}"
        ))),
        Err(e) if e.kind != kind => {
            Err(Fail::Failed(format!("{what} failed with {e}; want {kind}")))
        }
        Err(e) => Ok(e),
    }
}

/// One case: its name, as in `--skip`, and its function.
struct Case {
    name: &'static str,
    run: fn(&Context) -> CaseResult,
    /// Runs on its own thread beside the others.
    slow: bool,
}

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            run: $name,
            slow: false,
        }
    };
    ($name:ident, slow) => {
        Case {
            name: stringify!($name),
            run: $name,
            slow: true,
        }
    };
}

const CASES: &[Case] = &[
    case!(initialize_speaks_contract_1),
    case!(check_succeeds),
    case!(exec_returns_the_exit_code_and_both_streams),
    case!(a_command_gets_the_images_path),
    case!(a_command_past_its_timeout_is_command_timeout, slow),
    case!(stdin_round_trips),
    case!(stdin_bytes_reach_only_the_command),
    case!(cancel_stops_a_command, slow),
    case!(put_then_get_round_trips_modes),
    case!(put_past_64_mib_is_invalid_naming_the_limit),
    case!(a_snapshot_restores_only_the_workdir),
    case!(list_snapshots_finds_by_labels_and_forgets_deleted, slow),
    case!(unreported_snapshot_labels_are_unsupported),
    case!(list_finds_by_labels_and_forgets_after_delete),
    case!(a_label_outside_the_rule_is_invalid),
    case!(deleting_twice_or_a_never_created_id_succeeds),
    case!(an_unknown_id_is_not_found),
    case!(a_secret_reaches_commands_and_never_the_messages),
    case!(an_unknown_secret_is_invalid_and_creates_nothing, slow),
    case!(the_same_idempotency_key_returns_the_same_environment, slow),
    case!(the_network_allowlist_reaches_only_allowed_hosts),
    case!(a_lifetime_ends_the_environment, slow),
];

/// What a case runs with.
struct Context<'a> {
    run: &'a Run,
    name: &'static str,
}

impl Context<'_> {
    fn settings(&self) -> &Settings {
        &self.run.settings
    }

    /// Starts a provider process for this case.
    fn provider(&self) -> Result<Provider, Fail> {
        let settings = self.settings();
        Provider::spawn(&settings.command, &settings.options, &[])
            .map_err(|e| Fail::Failed(format!("can't start the provider: {e}")))
    }

    /// Starts a provider process for this case to speak raw JSON-RPC to, and initializes it.
    fn raw(&self) -> Result<Raw, Fail> {
        let mut raw = Raw::spawn(&self.settings().command)?;
        let params = json!({"contract_versions": [1], "options": self.settings().options});
        raw.call("initialize", params, CREATE_WAIT)?
            .map_err(|e| format!("initialize failed: {e}"))?;
        Ok(raw)
    }

    /// The labels of this case's environments.
    fn labels(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("conformance".to_string(), self.run.label.clone()),
            ("case".to_string(), self.name.to_string()),
        ])
    }

    /// A create for a plain environment: workdir `/workspace`, no network, no secrets, a 10-minute
    /// lifetime, this case's labels, and a new idempotency key.
    fn request(&self) -> CreateRequest {
        let key = self.run.keys.fetch_add(1, Ordering::Relaxed);
        CreateRequest {
            definition: EnvironmentDefinition {
                image: self.settings().image.clone(),
                install: None,
                workdir: "/workspace".to_string(),
                resources: Resources {
                    cpu: "1".to_string(),
                    memory: "1Gi".to_string(),
                },
                lifetime_seconds: LIFETIME_SECONDS,
                network: Network::Off,
                secrets: Vec::new(),
                services: None,
            },
            labels: self.labels(),
            idempotency_key: format!("conformance-{}-{key}", self.run.label),
            from_snapshot: None,
        }
    }

    fn create(&self, provider: &Provider) -> Result<EnvironmentId, Fail> {
        self.create_from(provider, &self.request()).must("create")
    }

    /// Creates an environment, noting it for cleanup.
    fn create_from(
        &self,
        provider: &Provider,
        request: &CreateRequest,
    ) -> Result<EnvironmentId, Error> {
        let id = provider.create(request)?;
        self.run.environments.lock().unwrap().push(id.clone());
        Ok(id)
    }

    /// Creates an environment over the raw connection.
    fn raw_create(&self, raw: &mut Raw, request: &CreateRequest) -> Result<EnvironmentId, Fail> {
        let params = serde_json::to_value(request).expect("contract types encode to JSON");
        let result = raw
            .call("create", params, CREATE_WAIT)?
            .map_err(|e| format!("create failed: {e}"))?;
        let CreateResult { id } = serde_json::from_value(result)
            .map_err(|e| format!("create's answer doesn't fit the contract: {e}"))?;
        self.run.environments.lock().unwrap().push(id.clone());
        Ok(id)
    }

    /// Takes a snapshot, noting it for cleanup.
    fn snapshot(&self, provider: &Provider, id: &EnvironmentId) -> Result<SnapshotId, Fail> {
        self.snapshot_labeled(provider, id, &BTreeMap::new())
    }

    /// Takes a snapshot carrying `labels`, noting it for cleanup.
    fn snapshot_labeled(
        &self,
        provider: &Provider,
        id: &EnvironmentId,
        labels: &BTreeMap<String, String>,
    ) -> Result<SnapshotId, Fail> {
        let snapshot = provider
            .snapshot_labeled(id, labels)
            .must(&format!("snapshot with labels {labels:?}"))?;
        self.run.snapshots.lock().unwrap().push(snapshot.clone());
        Ok(snapshot)
    }

    /// An id this provider never made.
    fn never_created(&self) -> String {
        format!("conformance-never-created-{}", self.run.label)
    }
}

/// What a command did.
struct Ran {
    exit_code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl fmt::Debug for Ran {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

impl Ran {
    fn describe(&self) -> String {
        format!(
            "exit code {}, stdout {:?}, stderr {:?}",
            self.exit_code,
            String::from_utf8_lossy(&self.stdout),
            String::from_utf8_lossy(&self.stderr)
        )
    }
}

/// Runs `argv` in the workdir, with `env`, and collects its output.
fn exec(
    provider: &Provider,
    id: &EnvironmentId,
    argv: &[&str],
    env: &[(&str, &str)],
    timeout_seconds: u64,
) -> Result<Ran, Error> {
    let request = ExecRequest {
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        cwd: None,
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        timeout_seconds,
        stdin: false,
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let exit_code = provider.exec(
        id,
        &request,
        &mut |stream, data| match stream {
            Stream::Stdout => stdout.extend_from_slice(data),
            Stream::Stderr => stderr.extend_from_slice(data),
        },
        &|| false,
    )?;
    Ok(Ran {
        exit_code,
        stdout,
        stderr,
    })
}

/// Runs a shell script in the workdir, which must exit 0.
fn sh(provider: &Provider, id: &EnvironmentId, script: &str, why: &str) -> CaseResult {
    let ran = exec(provider, id, &["sh", "-c", script], &[], COMMAND_TIMEOUT)
        .must(&format!("exec of sh -c {script:?}"))?;
    ensure!(
        ran.exit_code == 0,
        "sh -c {script:?}: {why}: {}",
        ran.describe()
    );
    Ok(())
}

/// The params of an `exec` in the workdir with no stdin.
fn exec_params(id: &EnvironmentId, argv: &[&str], env: Value, timeout_seconds: u64) -> Value {
    json!({
        "id": id,
        "argv": argv,
        "cwd": null,
        "env": env,
        "timeout_seconds": timeout_seconds,
        "stdin": false,
    })
}

/// The exit code in an `exec` answer, or the case's failure.
fn exit_code(answer: Result<Value, Error>, what: &str) -> Result<i64, Fail> {
    let result = answer.must(what)?;
    result["exit_code"].as_i64().ok_or_else(|| {
        Fail::Failed(format!(
            "{what}: the answer {result} has no integer exit_code"
        ))
    })
}

fn ids(environments: &[Listed]) -> Vec<&str> {
    environments.iter().map(|e| e.id.0.as_str()).collect()
}

/// Lists `labels` until `done` holds for the list, for up to `list_delay` (60 seconds), the time
/// the contract gives `list` to reflect a create or a delete, and returns the last list.
fn list_until(
    context: &Context,
    provider: &Provider,
    labels: &BTreeMap<String, String>,
    done: impl Fn(&[Listed]) -> bool,
) -> Result<Vec<Listed>, Fail> {
    let until = Instant::now() + context.settings().timing.list_delay;
    loop {
        let listed = provider.list(labels).must("list")?;
        if done(&listed) || Instant::now() >= until {
            return Ok(listed);
        }
        std::thread::sleep(LIST_POLL);
    }
}

/// Lists `labels` for `list_delay` (60 seconds), the time the contract gives `list` to reflect a
/// create, and returns the first list `wrong` holds for, if any.
fn list_never(
    context: &Context,
    provider: &Provider,
    labels: &BTreeMap<String, String>,
    wrong: impl Fn(&[Listed]) -> bool,
) -> Result<Option<Vec<Listed>>, Fail> {
    let until = Instant::now() + context.settings().timing.list_delay;
    loop {
        let listed = provider.list(labels).must("list")?;
        if wrong(&listed) {
            return Ok(Some(listed));
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(LIST_POLL);
    }
}

/// A tar of regular files: each name, mode, and contents.
fn tar(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, mode, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(*mode);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(&mut header, name, *data)
            .expect("a tar in memory can't fail to write");
    }
    builder
        .into_inner()
        .expect("a tar in memory can't fail to write")
}

/// The regular files in a tar, by name without a leading `./`: each one's permission bits and
/// contents.
fn untar(tar: &[u8]) -> Result<BTreeMap<String, (u32, Vec<u8>)>, Fail> {
    let unreadable = |e: std::io::Error| Fail::Failed(format!("can't read get's tar: {e}"));
    let mut files = BTreeMap::new();
    let mut archive = tar::Archive::new(tar);
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(unreadable)?;
        let name = path.to_string_lossy();
        let name = name.strip_prefix("./").unwrap_or(&name).to_string();
        let mode = entry.header().mode().map_err(unreadable)? & 0o777;
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(unreadable)?;
        files.insert(name, (mode, data));
    }
    Ok(files)
}

/// The CRC and length POSIX `cksum` prints for `data`, so a command can compare a secret's value
/// with the one the suite knows without either value appearing in a message.
fn cksum(data: &[u8]) -> (u32, usize) {
    fn feed(crc: &mut u32, byte: u8) {
        *crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            *crc = if *crc & 0x8000_0000 != 0 {
                (*crc << 1) ^ 0x04C1_1DB7
            } else {
                *crc << 1
            };
        }
    }
    let mut crc = 0;
    for &byte in data {
        feed(&mut crc, byte);
    }
    let mut length = data.len();
    while length > 0 {
        feed(&mut crc, (length & 0xff) as u8);
        length >>= 8;
    }
    (!crc, data.len())
}

// The cases, in the suite's order.

fn initialize_speaks_contract_1(context: &Context) -> CaseResult {
    let mut raw = Raw::spawn(&context.settings().command)?;
    let params = json!({"contract_versions": [1], "options": context.settings().options});
    let result = raw
        .call("initialize", params, CREATE_WAIT)?
        .map_err(|e| format!("initialize failed: {e}"))?;
    let result: InitializeResult = serde_json::from_value(result.clone())
        .map_err(|e| format!("initialize's answer {result} doesn't fit the contract: {e}"))?;
    ensure!(
        result.contract_versions.contains(&1),
        "initialize lists contract versions {:?}, without 1",
        result.contract_versions
    );
    ensure!(
        result.capabilities.max_lifetime_seconds >= 1,
        "max_lifetime_seconds is 0"
    );
    ensure!(
        raw.bad_lines.is_empty(),
        "the provider wrote lines to stdout that aren't JSON-RPC 2.0 messages: {:?}",
        raw.bad_lines
    );
    Ok(())
}

fn check_succeeds(context: &Context) -> CaseResult {
    context.provider()?.check().must("check")
}

fn exec_returns_the_exit_code_and_both_streams(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let id = context.create(&provider)?;
    let script = r#"echo "$CONFORMANCE_OUT"; echo err >&2; exit 3"#;
    let ran = exec(
        &provider,
        &id,
        &["sh", "-c", script],
        &[("CONFORMANCE_OUT", "out")],
        COMMAND_TIMEOUT,
    )
    .must("exec")?;
    ensure!(
        (ran.exit_code, &ran.stdout[..], &ran.stderr[..]) == (3, b"out\n", b"err\n"),
        "sh -c {script:?} with CONFORMANCE_OUT=out gave {}; want exit code 3, stdout \"out\\n\", \
         stderr \"err\\n\"",
        ran.describe()
    );
    provider.delete(&id).must("delete")
}

/// A command gets the PATH in the image's config, which a platform that starts commands through a
/// login shell loses to `/etc/profile`, and a PATH in the request's `env` wins over it.
fn a_command_gets_the_images_path(context: &Context) -> CaseResult {
    let Some(image_path) = &context.settings().image_path else {
        return Err(Fail::Skipped(format!(
            "pass --image-path with the PATH in {}'s config",
            context.settings().image
        )));
    };
    let provider = context.provider()?;
    let id = context.create(&provider)?;
    let script = r#"printf %s "$PATH""#;
    let ran = exec(&provider, &id, &["sh", "-c", script], &[], COMMAND_TIMEOUT).must("exec")?;
    ensure!(
        (ran.exit_code, &ran.stdout[..]) == (0, image_path.as_bytes()),
        "sh -c {script:?} gave {}; want exit code 0 and the image's PATH {image_path:?}",
        ran.describe()
    );
    let mine = format!("/conformance:{image_path}");
    let ran = exec(
        &provider,
        &id,
        &["sh", "-c", script],
        &[("PATH", &mine)],
        COMMAND_TIMEOUT,
    )
    .must("exec")?;
    ensure!(
        (ran.exit_code, &ran.stdout[..]) == (0, mine.as_bytes()),
        "sh -c {script:?} with PATH={mine} gave {}; want exit code 0 and the request's PATH",
        ran.describe()
    );
    provider.delete(&id).must("delete")
}

/// The script of the timeout and cancel cases: it prints `started`, starts a background job that
/// writes `late.txt` `late_write` (30 seconds) later, and runs for 60 seconds.
fn late_script(timing: &Timing) -> String {
    format!(
        "echo started; (sleep {}; echo late > late.txt) & sleep 60",
        timing.late_write.as_secs()
    )
}

// Both cases time the job from when `started` arrives, which is after the command started, so a
// job a provider didn't stop has written `late.txt` by then plus `late_write` (30 seconds). A
// provider that stops the command within `stop_delay` (20 seconds) of its 1-second timeout stops
// the job by 21 seconds after it started, before it writes. After a cancel the margin is 10
// seconds less the time `started` takes to arrive and the cancel to follow it.

fn a_command_past_its_timeout_is_command_timeout(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let id = context.create(&provider)?;
    let timing = context.settings().timing;
    let script = late_script(&timing);
    let request = ExecRequest {
        argv: vec!["sh".to_string(), "-c".to_string(), script.clone()],
        cwd: None,
        env: BTreeMap::new(),
        timeout_seconds: 1,
        stdin: false,
    };
    let mut started = None;
    let result = provider.exec(
        &id,
        &request,
        &mut |stream, _| {
            if stream == Stream::Stdout {
                started.get_or_insert_with(Instant::now);
            }
        },
        &|| false,
    );
    let answered = Instant::now();
    must_fail(
        result,
        ErrorKind::CommandTimeout,
        &format!("sh -c {script:?} with timeout_seconds 1"),
    )?;
    let Some(started) = started else {
        return Err(Fail::Failed(format!(
            "sh -c {script:?} printed nothing before its 1-second timeout"
        )));
    };
    let took = answered - started;
    ensure!(
        took < Duration::from_secs(1) + timing.stop_delay,
        "the command's answer came {took:?} after its output; the contract allows {} after its \
         1-second timeout",
        describe(timing.stop_delay)
    );
    std::thread::sleep(
        (started + timing.late_write + timing.late_margin)
            .saturating_duration_since(Instant::now()),
    );
    sh(
        &provider,
        &id,
        "test ! -e late.txt",
        "a process the timed-out command started kept running and wrote late.txt",
    )?;
    provider.delete(&id).must("delete")
}

fn stdin_round_trips(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    if !provider.capabilities().stdin {
        return Err(Fail::Skipped("the provider reports stdin: false".into()));
    }
    let id = context.create(&provider)?;
    let request = ExecRequest {
        argv: vec!["cat".to_string()],
        cwd: None,
        env: BTreeMap::new(),
        timeout_seconds: COMMAND_TIMEOUT,
        stdin: true,
    };
    let running = provider.start(&id, &request).must("exec of cat")?;
    let every_byte: Vec<u8> = (0..=255).collect();
    running.write(b"hello\n").must("exec/stdin")?;
    running.write(&every_byte).must("exec/stdin")?;
    running.close_stdin().must("exec/stdin with close")?;
    let mut stdout = Vec::new();
    while let Some((stream, data)) = running.next() {
        if stream == Stream::Stdout {
            stdout.extend(data);
        }
    }
    let exit_code = running.wait().must("exec of cat")?;
    let want = [&b"hello\n"[..], &every_byte].concat();
    ensure!(
        exit_code == 0 && stdout == want,
        "cat answered exit code {exit_code} with stdout {stdout:?}; want exit code 0 and {want:?}"
    );
    provider.delete(&id).must("delete")
}

/// A product's own value, such as a token it minted, goes on a command's stdin; the provider
/// passes it to the command and writes it nowhere else (the contract's Secrets).
fn stdin_bytes_reach_only_the_command(context: &Context) -> CaseResult {
    if !context.provider()?.capabilities().stdin {
        return Err(Fail::Skipped("the provider reports stdin: false".into()));
    }
    let mut raw = context.raw()?;
    let id = context.raw_create(&mut raw, &context.request())?;
    let value = format!("stdin-value-{}", random_label());
    let mut params = exec_params(
        &id,
        &[
            "sh",
            "-c",
            &format!("test \"$(cat)\" = '{value}' && echo read"),
        ],
        json!({}),
        COMMAND_TIMEOUT,
    );
    params["stdin"] = json!(true);
    let exec = raw.send("exec", params)?;
    let data = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        format!("{value}\n"),
    );
    raw.notify(
        "exec/stdin",
        json!({"request_id": exec, "data_base64": &data, "close": true}),
    )?;
    let answer = raw.answer(exec, COMMAND_WAIT)?;
    let code = exit_code(answer, "exec of a command reading its stdin")?;
    let stdout = raw.output(exec, "stdout");
    ensure!(
        code == 0 && stdout == b"read\n",
        "the command reading its stdin answered exit code {code} with stdout {:?}; want exit \
         code 0 and \"read\\n\", having read the bytes sent",
        String::from_utf8_lossy(&stdout)
    );
    raw.call("delete", json!({"id": id}), COMMAND_WAIT)?
        .must("delete")?;
    raw.finish();
    // A provider that logs the notification it got logs the base64, not the bytes.
    let needles = [
        Needle::Known(value.into_bytes()),
        Needle::Known(data.into_bytes()),
    ];
    for (place, written) in raw.everything_written() {
        ensure!(
            !needles.iter().any(|needle| needle.found_in(&written)),
            "the bytes sent to a command's stdin appear in {place}"
        );
    }
    Ok(())
}

fn cancel_stops_a_command(context: &Context) -> CaseResult {
    let mut raw = context.raw()?;
    let id = context.raw_create(&mut raw, &context.request())?;
    let timing = context.settings().timing;
    let script = late_script(&timing);
    let exec = raw.send(
        "exec",
        exec_params(&id, &["sh", "-c", &script], json!({}), 2 * COMMAND_TIMEOUT),
    )?;
    raw.wait_until(COMMAND_WAIT, "the command printing started", |raw| {
        raw.output(exec, "stdout").starts_with(b"started") || raw.answered(exec)
    })?;
    ensure!(
        !raw.answered(exec),
        "sh -c {script:?} ended before it was cancelled: {:?}",
        raw.answer(exec, COMMAND_WAIT)?
    );
    let started = Instant::now();
    let cancel = raw.send("cancel", json!({"request_id": exec}))?;
    let cancelled = Instant::now();
    match raw.answer(exec, COMMAND_WAIT)? {
        Err(e) if e.kind == ErrorKind::Provider && e.message == "cancelled" => {}
        answer => {
            return Err(Fail::Failed(format!(
                "the cancelled exec answered {answer:?}; want kind provider, message cancelled"
            )));
        }
    }
    let answer = raw.answer(cancel, COMMAND_WAIT)?;
    ensure!(
        answer == Ok(json!({})),
        "cancel answered {answer:?}; want {{}}"
    );
    let took = cancelled.elapsed();
    ensure!(
        took < timing.stop_delay,
        "the cancelled command's answer came {took:?} after the cancel; the contract allows {}",
        describe(timing.stop_delay)
    );

    let answer = raw.call("cancel", json!({"request_id": 999_999_999}), COMMAND_WAIT)?;
    ensure!(
        answer == Ok(json!({})),
        "cancel of a request id the provider doesn't know answered {answer:?}; want {{}}"
    );

    std::thread::sleep(
        (started + timing.late_write + timing.late_margin)
            .saturating_duration_since(Instant::now()),
    );
    let argv = ["sh", "-c", "test ! -e late.txt"];
    let answer = raw.call(
        "exec",
        exec_params(&id, &argv, json!({}), COMMAND_TIMEOUT),
        COMMAND_WAIT,
    )?;
    let code = exit_code(answer, "exec of test ! -e late.txt")?;
    ensure!(
        code == 0,
        "a process the cancelled command started kept running and wrote late.txt"
    );
    raw.call("delete", json!({"id": id}), COMMAND_WAIT)?
        .must("delete")?;
    Ok(())
}

fn put_then_get_round_trips_modes(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let id = context.create(&provider)?;
    let files: [(&str, u32, &[u8]); 3] = [
        ("run.sh", 0o755, b"#!/bin/sh\necho ran\n"),
        ("data.txt", 0o644, b"data\n"),
        ("sub/private.txt", 0o600, b"private\n"),
    ];
    provider
        .put(&id, "/workspace/in", &tar(&files))
        .must("put into /workspace/in, which doesn't exist yet")?;

    let got = untar(
        &provider
            .get(&id, "/workspace/in")
            .must("get of /workspace/in")?,
    )?;
    let want: BTreeMap<String, (u32, Vec<u8>)> = files
        .iter()
        .map(|(name, mode, data)| (name.to_string(), (*mode, data.to_vec())))
        .collect();
    ensure!(
        got == want,
        "get of /workspace/in gave the files {got:?}; want {want:?}"
    );

    let got = untar(
        &provider
            .get(&id, "/workspace/in/data.txt")
            .must("get of /workspace/in/data.txt")?,
    )?;
    let want = BTreeMap::from([("data.txt".to_string(), (0o644, b"data\n".to_vec()))]);
    ensure!(
        got == want,
        "get of the file /workspace/in/data.txt gave {got:?}; want one entry {want:?}"
    );

    // The workdir is the default `cwd`, and `cwd` names a folder in the environment.
    let ran = exec(
        &provider,
        &id,
        &["sh", "-c", "cat in/data.txt"],
        &[],
        COMMAND_TIMEOUT,
    )
    .must("exec of cat in/data.txt")?;
    ensure!(
        ran.exit_code == 0 && ran.stdout == b"data\n",
        "cat in/data.txt in the workdir gave {}",
        ran.describe()
    );
    let request = ExecRequest {
        argv: vec!["./run.sh".to_string()],
        cwd: Some("/workspace/in".to_string()),
        env: BTreeMap::new(),
        timeout_seconds: COMMAND_TIMEOUT,
        stdin: false,
    };
    let mut stdout = Vec::new();
    let code = provider
        .exec(
            &id,
            &request,
            &mut |stream, data| {
                if stream == Stream::Stdout {
                    stdout.extend_from_slice(data);
                }
            },
            &|| false,
        )
        .must("exec of ./run.sh in /workspace/in, put with mode 755")?;
    ensure!(
        code == 0 && stdout == b"ran\n",
        "./run.sh in /workspace/in gave exit code {code} and stdout {:?}",
        String::from_utf8_lossy(&stdout)
    );

    must_fail(
        provider.get(&id, "/workspace/missing"),
        ErrorKind::NotFound,
        "get of /workspace/missing",
    )?;
    provider.delete(&id).must("delete")
}

fn put_past_64_mib_is_invalid_naming_the_limit(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let id = context.create(&provider)?;
    let big = vec![0; TAR_LIMIT];
    let tar = tar(&[("big.bin", 0o644, &big)]);
    let error = must_fail(
        provider.put(&id, "/workspace/big", &tar),
        ErrorKind::Invalid,
        &format!("put of a {}-byte tar", tar.len()),
    )?;
    let names_limit = ["64 MiB", "67108864"]
        .iter()
        .any(|limit| error.message.contains(limit));
    ensure!(
        names_limit,
        "the error doesn't name the limit as 64 MiB or 67108864: {error}"
    );
    provider.delete(&id).must("delete")
}

fn a_snapshot_restores_only_the_workdir(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    if !provider.capabilities().snapshots {
        return Err(Fail::Skipped(
            "the provider reports snapshots: false".into(),
        ));
    }
    let first = context.create(&provider)?;
    provider
        .put(
            &first,
            "/workspace",
            &tar(&[("kept.txt", 0o644, b"kept\n")]),
        )
        .must("put into /workspace")?;
    let outside = "/tmp/conformance-outside";
    provider
        .put(
            &first,
            outside,
            &tar(&[("outside.txt", 0o644, b"outside\n")]),
        )
        .must(&format!("put into {outside}"))?;
    let snapshot = context.snapshot(&provider, &first)?;
    provider.delete(&first).must("delete")?;

    // The snapshot outlives the environment it came from.
    let mut request = context.request();
    request.from_snapshot = Some(snapshot.clone());
    let second = context
        .create_from(&provider, &request)
        .must("create from the snapshot of a deleted environment")?;
    let got = untar(
        &provider
            .get(&second, "/workspace/kept.txt")
            .must("get of /workspace/kept.txt in the restored environment")?,
    )?;
    let want = BTreeMap::from([("kept.txt".to_string(), (0o644, b"kept\n".to_vec()))]);
    ensure!(
        got == want,
        "the restored /workspace/kept.txt is {got:?}; want {want:?}"
    );
    must_fail(
        provider.get(&second, outside),
        ErrorKind::NotFound,
        &format!("get of {outside}, outside the workdir, in the restored environment"),
    )?;
    provider.delete(&second).must("delete")?;

    provider
        .delete_snapshot(&snapshot)
        .must("delete_snapshot")?;
    provider
        .delete_snapshot(&snapshot)
        .must("delete_snapshot of a deleted snapshot")?;
    let mut request = context.request();
    request.from_snapshot = Some(snapshot);
    must_fail(
        context.create_from(&provider, &request),
        ErrorKind::NotFound,
        "create from a deleted snapshot",
    )?;
    Ok(())
}

fn snapshot_ids(snapshots: &[ListedSnapshot]) -> Vec<&str> {
    snapshots.iter().map(|s| s.snapshot_id.0.as_str()).collect()
}

/// Lists snapshots by `labels` until `done` holds for the list, for up to `list_delay` (60
/// seconds), the time the contract gives `list_snapshots` to reflect a snapshot or a delete, and
/// returns the last list.
fn list_snapshots_until(
    context: &Context,
    provider: &Provider,
    labels: &BTreeMap<String, String>,
    done: impl Fn(&[ListedSnapshot]) -> bool,
) -> Result<Vec<ListedSnapshot>, Fail> {
    let until = Instant::now() + context.settings().timing.list_delay;
    loop {
        let listed = provider.list_snapshots(labels).must("list_snapshots")?;
        if done(&listed) || Instant::now() >= until {
            return Ok(listed);
        }
        std::thread::sleep(LIST_POLL);
    }
}

/// A labeled snapshot is listed by its labels, with them, a creation time, and state `ready`; one
/// without those labels never is; a label outside the rule is `invalid`; and a deleted snapshot
/// leaves the list.
fn list_snapshots_finds_by_labels_and_forgets_deleted(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let capabilities = provider.capabilities();
    if !capabilities.snapshots || !capabilities.snapshot_labels {
        return Err(Fail::Skipped(
            "the provider reports snapshots or snapshot_labels false".into(),
        ));
    }
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let environment = context.create(&provider)?;
    provider
        .put(
            &environment,
            "/workspace",
            &tar(&[("kept.txt", 0o644, b"kept\n")]),
        )
        .must("put into /workspace")?;
    let mut labels = context.labels();
    labels.insert("which".to_string(), "a".to_string());
    let labeled = context.snapshot_labeled(&provider, &environment, &labels)?;
    let unlabeled = context.snapshot(&provider, &environment)?;
    let mut others = context.labels();
    others.insert("which".to_string(), "b".to_string());
    let other = context.snapshot_labeled(&provider, &environment, &others)?;

    let ready = |l: &[ListedSnapshot]| {
        l.iter()
            .any(|s| s.snapshot_id == labeled && s.state == "ready")
    };
    let listed = list_snapshots_until(context, &provider, &context.labels(), ready)?;
    let waited = describe(context.settings().timing.list_delay);
    let Some(found) = listed.iter().find(|s| s.snapshot_id == labeled) else {
        return Err(Fail::Failed(format!(
            "{waited} after snapshot answered {}, list_snapshots of this case's labels found {:?}",
            labeled.0,
            snapshot_ids(&listed)
        )));
    };
    ensure!(
        found.state == "ready",
        "{waited} after snapshot answered, list_snapshots shows {} in state {:?}; want ready",
        labeled.0,
        found.state
    );
    ensure!(
        labels.iter().all(|(k, v)| found.labels.get(k) == Some(v)),
        "list_snapshots shows {} with labels {:?}; want at least {labels:?}",
        labeled.0,
        found.labels
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // An hour either way, for a platform whose clock is off from this machine's.
    ensure!(
        (started.saturating_sub(3600)..=now + 3600).contains(&found.created_unix_seconds),
        "list_snapshots shows {} created at {} seconds since the epoch; want about {now}",
        labeled.0,
        found.created_unix_seconds
    );
    ensure!(
        found.size_bytes != Some(0),
        "list_snapshots shows {}, which holds a file, with size_bytes 0",
        labeled.0
    );
    let only_a = provider.list_snapshots(&labels).must("list_snapshots")?;
    ensure!(
        snapshot_ids(&only_a)
            .iter()
            .all(|id| *id == labeled.0.as_str()),
        "list_snapshots of which=a found {:?}; want only {}",
        snapshot_ids(&only_a),
        labeled.0
    );

    // The unlabeled snapshot must never show under this case's labels, within the time a list
    // may lag.
    let until = Instant::now() + context.settings().timing.list_delay;
    loop {
        let listed = provider
            .list_snapshots(&context.labels())
            .must("list_snapshots")?;
        ensure!(
            !listed.iter().any(|s| s.snapshot_id == unlabeled),
            "list_snapshots of this case's labels found {}, a snapshot taken without labels",
            unlabeled.0
        );
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(LIST_POLL);
    }

    let long = "v".repeat(55);
    for (key, value) in [("bad.key", "v"), ("key", "ends_"), ("long", long.as_str())] {
        // With this case's labels too, so cleanup finds a snapshot a provider wrongly takes.
        let mut bad = context.labels();
        bad.insert(key.to_string(), value.to_string());
        let what = format!("snapshot with the label {key:?} = {value:?}");
        let taken = provider.snapshot_labeled(&environment, &bad);
        if let Ok(snapshot) = &taken {
            note_snapshot(context, snapshot.clone());
        }
        let e = must_fail(taken, ErrorKind::Invalid, &what)?;
        ensure!(
            e.message.contains(key),
            "{what} failed with {e:?}, whose message doesn't name {key:?}"
        );
        let bad = BTreeMap::from([(key.to_string(), value.to_string())]);
        must_fail(
            provider.list_snapshots(&bad),
            ErrorKind::Invalid,
            &format!("list_snapshots of the label {key:?} = {value:?}"),
        )?;
    }
    provider.delete(&environment).must("delete")?;

    provider.delete_snapshot(&labeled).must("delete_snapshot")?;
    let gone = |l: &[ListedSnapshot]| !l.iter().any(|s| s.snapshot_id == labeled);
    let left = list_snapshots_until(context, &provider, &context.labels(), gone)?;
    ensure!(
        gone(&left),
        "{waited} after delete_snapshot of {}, list_snapshots still finds it",
        labeled.0
    );
    ensure!(
        left.iter().any(|s| s.snapshot_id == other),
        "after delete_snapshot of {}, list_snapshots lost {}, which is still there: {:?}",
        labeled.0,
        other.0,
        snapshot_ids(&left)
    );
    provider.delete_snapshot(&other).must("delete_snapshot")?;
    provider
        .delete_snapshot(&unlabeled)
        .must("delete_snapshot")?;
    let left = list_snapshots_until(context, &provider, &context.labels(), <[_]>::is_empty)?;
    ensure!(
        left.is_empty(),
        "{waited} after deleting every snapshot, list_snapshots found {:?}",
        snapshot_ids(&left)
    );
    Ok(())
}

/// A provider that doesn't report `snapshot_labels` refuses a labeled snapshot and
/// `list_snapshots` with `unsupported`, rather than taking a snapshot without the labels; an
/// unlabeled one, `labels` `{}`, still works. Sent raw, since the client refuses both itself.
fn unreported_snapshot_labels_are_unsupported(context: &Context) -> CaseResult {
    let capabilities = context.provider()?.capabilities().clone();
    if capabilities.snapshot_labels || !capabilities.snapshots {
        return Err(Fail::Skipped(
            "the provider reports snapshot_labels true or snapshots false".into(),
        ));
    }
    let mut raw = context.raw()?;
    let id = context.raw_create(&mut raw, &context.request())?;
    let answer = raw.call(
        "snapshot",
        json!({"id": id, "labels": context.labels()}),
        CREATE_WAIT,
    )?;
    if let Ok(result) = &answer
        && let Ok(SnapshotResult { snapshot_id }) = serde_json::from_value(result.clone())
    {
        note_snapshot(context, snapshot_id);
    }
    must_fail(answer, ErrorKind::Unsupported, "snapshot with labels")?;
    must_fail(
        raw.call("list_snapshots", json!({"labels": {}}), COMMAND_WAIT)?,
        ErrorKind::Unsupported,
        "list_snapshots",
    )?;
    let result = raw
        .call("snapshot", json!({"id": id, "labels": {}}), CREATE_WAIT)?
        .must("snapshot with labels {}")?;
    let SnapshotResult { snapshot_id } = serde_json::from_value(result)
        .map_err(|e| format!("snapshot's answer doesn't fit the contract: {e}"))?;
    note_snapshot(context, snapshot_id.clone());
    raw.call(
        "delete_snapshot",
        json!({"snapshot_id": snapshot_id}),
        COMMAND_WAIT,
    )?
    .must("delete_snapshot")?;
    raw.call("delete", json!({"id": id}), COMMAND_WAIT)?
        .must("delete")?;
    Ok(())
}

/// Notes a snapshot taken over a raw connection for cleanup.
fn note_snapshot(context: &Context, snapshot: SnapshotId) {
    context.run.snapshots.lock().unwrap().push(snapshot);
}

fn list_finds_by_labels_and_forgets_after_delete(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let labelled = |which: &str| {
        let mut request = context.request();
        request
            .labels
            .insert("which".to_string(), which.to_string());
        request
    };
    let (request_a, request_b) = (labelled("a"), labelled("b"));
    let a = context.create_from(&provider, &request_a).must("create")?;
    let b = context.create_from(&provider, &request_b).must("create")?;
    let both = BTreeSet::from([a.clone(), b.clone()]);
    let found = |listed: &[Listed]| listed.iter().map(|e| e.id.clone()).collect::<BTreeSet<_>>();

    let listed = list_until(context, &provider, &context.labels(), |l| found(l) == both)?;
    ensure!(
        found(&listed) == both,
        "list of this case's labels found {:?}; want {} and {}",
        ids(&listed),
        a.0,
        b.0
    );
    for (environment, request) in [(&a, &request_a), (&b, &request_b)] {
        let listed = listed.iter().find(|e| &e.id == environment).unwrap();
        let carried = request
            .labels
            .iter()
            .all(|(k, v)| listed.labels.get(k) == Some(v));
        ensure!(
            carried,
            "list shows {} with labels {:?}; want at least {:?}",
            environment.0,
            listed.labels,
            request.labels
        );
    }

    let only_a = list_until(context, &provider, &request_a.labels, |l| {
        ids(l) == [a.0.as_str()]
    })?;
    ensure!(
        ids(&only_a) == [a.0.as_str()],
        "list of which=a found {:?}; want only {}",
        ids(&only_a),
        a.0
    );

    // A deleted environment may stay listed for up to `list_delay` (60 seconds).
    let waited = describe(context.settings().timing.list_delay);
    provider.delete(&a).must("delete")?;
    let left = list_until(context, &provider, &context.labels(), |l| {
        ids(l) == [b.0.as_str()]
    })?;
    ensure!(
        ids(&left) == [b.0.as_str()],
        "{waited} after deleting {}, list found {:?}; want only {}",
        a.0,
        ids(&left),
        b.0
    );
    provider.delete(&b).must("delete")?;
    let left = list_until(context, &provider, &context.labels(), <[Listed]>::is_empty)?;
    ensure!(
        left.is_empty(),
        "{waited} after deleting both, list found {:?}",
        ids(&left)
    );
    Ok(())
}

/// A label must be letters, digits, `_`, and `-`, with a value that ends in a letter or digit, and
/// key and value at most 58 characters together; `create` and `list` refuse any other, naming it.
fn a_label_outside_the_rule_is_invalid(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let long = "v".repeat(55);
    let bad = [
        ("bad=key", "v"),
        ("bad.key", "v"),
        ("key", "a=b"),
        ("key", "a.b"),
        ("key", "a b"),
        ("key", "ends_"),
        ("key", ""),
        ("long", long.as_str()),
    ];
    for (key, value) in bad {
        let mut request = context.request();
        request.labels.insert(key.to_string(), value.to_string());
        let what = format!("create with the label {key:?} = {value:?}");
        let e = must_fail(
            context.create_from(&provider, &request),
            ErrorKind::Invalid,
            &what,
        )?;
        ensure!(
            e.message.contains(key),
            "{what} failed with {e:?}, whose message doesn't name {key:?}"
        );
        let labels = BTreeMap::from([(key.to_string(), value.to_string())]);
        must_fail(
            provider.list(&labels),
            ErrorKind::Invalid,
            &format!("list of the label {key:?} = {value:?}"),
        )?;
    }
    Ok(())
}

fn deleting_twice_or_a_never_created_id_succeeds(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let id = context.create(&provider)?;
    provider.delete(&id).must("delete")?;
    provider.delete(&id).must("a second delete")?;
    let never = EnvironmentId(context.never_created());
    provider
        .delete(&never)
        .must(&format!("delete of {}, which was never created", never.0))?;
    if provider.capabilities().snapshots {
        let never = SnapshotId(context.never_created());
        provider
            .delete_snapshot(&never)
            .must(&format!("delete_snapshot of {}, never made", never.0))?;
    }
    Ok(())
}

fn an_unknown_id_is_not_found(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let never = EnvironmentId(context.never_created());
    let what = |method: &str| format!("{method} in {}, which was never created", never.0);
    must_fail(
        exec(&provider, &never, &["true"], &[], COMMAND_TIMEOUT),
        ErrorKind::NotFound,
        &what("exec"),
    )?;
    let empty = tar(&[]);
    must_fail(
        provider.put(&never, "/workspace", &empty),
        ErrorKind::NotFound,
        &what("put"),
    )?;
    must_fail(
        provider.get(&never, "/workspace"),
        ErrorKind::NotFound,
        &what("get"),
    )?;
    if provider.capabilities().snapshots {
        must_fail(
            provider.snapshot(&never),
            ErrorKind::NotFound,
            &what("snapshot"),
        )?;
        let mut request = context.request();
        request.from_snapshot = Some(SnapshotId(context.never_created()));
        must_fail(
            context.create_from(&provider, &request),
            ErrorKind::NotFound,
            "create from a snapshot never made",
        )?;
    }

    let id = context.create(&provider)?;
    provider.delete(&id).must("delete")?;
    must_fail(
        exec(&provider, &id, &["true"], &[], COMMAND_TIMEOUT),
        ErrorKind::NotFound,
        "exec in a deleted environment",
    )?;
    Ok(())
}

fn a_secret_reaches_commands_and_never_the_messages(context: &Context) -> CaseResult {
    let Some((name, value)) = &context.settings().secret else {
        return Err(Fail::Skipped(
            "pass --secret NAME[=VALUE] naming a secret the provider can resolve".into(),
        ));
    };
    let mut raw = context.raw()?;
    let mut request = context.request();
    request.definition.secrets = vec![name.clone()];
    let id = context.raw_create(&mut raw, &request)?;

    // Runs a script in the workdir and returns its exit code and stdout.
    let run = |raw: &mut Raw, script: &str| -> Result<(i64, Vec<u8>), Fail> {
        let params = exec_params(&id, &["sh", "-c", script], json!({}), COMMAND_TIMEOUT);
        let exec = raw.send("exec", params)?;
        let answer = raw.answer(exec, COMMAND_WAIT)?;
        let code = exit_code(answer, &format!("exec of sh -c {script:?}"))?;
        Ok((code, raw.output(exec, "stdout")))
    };
    let (code, _) = run(&mut raw, &format!("test -n \"${name}\""))?;
    ensure!(code == 0, "commands don't receive {name}");
    let needle = match value {
        Some(value) => {
            let (crc, length) = cksum(value.as_bytes());
            let script = format!(
                "set -- $(printf %s \"${name}\" | cksum); test \"$1 $2\" = \"{crc} {length}\""
            );
            let (code, _) = run(&mut raw, &script)?;
            ensure!(
                code == 0,
                "commands receive {name}, but not the value --secret gave (compared by cksum)"
            );
            Needle::Known(value.as_bytes().to_vec())
        }
        None => {
            let (code, stdout) = run(&mut raw, &hash_script(name))?;
            if code == 3 {
                return Err(Fail::Skipped(format!(
                    "commands receive {name}, but the image has none of sha256sum, shasum, or \
                     python3, which the case needs to look for a value it isn't given in what the \
                     provider writes"
                )));
            }
            let stdout = String::from_utf8_lossy(&stdout);
            let mut words = stdout.split_whitespace();
            let length = words.next().and_then(|n| n.parse().ok());
            let sha256 = words.next().and_then(from_hex);
            let (Some(length), Some(sha256)) = (length, sha256) else {
                return Err(Fail::Failed(format!(
                    "the script hashing {name} gave exit code {code} and stdout {stdout:?}; want \
                     its length and SHA-256"
                )));
            };
            Needle::Hashed { length, sha256 }
        }
    };

    let params = exec_params(
        &id,
        &["true"],
        json!({name: "conformance"}),
        COMMAND_TIMEOUT,
    );
    let answer = raw.call("exec", params, COMMAND_WAIT)?;
    let error = must_fail(
        answer,
        ErrorKind::Invalid,
        &format!("exec with env setting {name}, a secret's name"),
    )?;
    ensure!(
        error.message.contains(name.as_str()),
        "the error doesn't name {name}: {error}"
    );
    raw.call("delete", json!({"id": id}), COMMAND_WAIT)?
        .must("delete")?;

    raw.finish();
    if needle.length() < 4 {
        return Err(Fail::Skipped(format!(
            "commands receive {name}, but its value is under 4 bytes, too short to look for in \
             what the provider writes"
        )));
    }
    for (place, data) in raw.everything_written() {
        ensure!(
            !needle.found_in(&data),
            "the secret's value appears in {place}"
        );
    }
    Ok(())
}

/// A script printing the length of secret `name`'s value and its SHA-256 in hex, or exiting 3
/// when the image has nothing to hash with.
fn hash_script(name: &str) -> String {
    format!(
        r#"n=$(printf %s "${name}" | wc -c)
if command -v sha256sum >/dev/null 2>&1; then h=$(printf %s "${name}" | sha256sum)
elif command -v shasum >/dev/null 2>&1; then h=$(printf %s "${name}" | shasum -a 256)
elif command -v python3 >/dev/null 2>&1; then
  h=$(python3 -c 'import hashlib, os, sys; print(hashlib.sha256(os.environb[sys.argv[1].encode()]).hexdigest())' {name})
else exit 3
fi
echo $n $h"#
    )
}

/// A secret's value to look for in what the provider writes: the value itself, when the suite
/// was given it, or its length and SHA-256, when only the environment knows it.
enum Needle {
    Known(Vec<u8>),
    Hashed { length: usize, sha256: [u8; 32] },
}

impl Needle {
    fn length(&self) -> usize {
        match self {
            Needle::Known(value) => value.len(),
            Needle::Hashed { length, .. } => *length,
        }
    }

    /// Whether some run of `length` bytes in `data` is the value. Needs a length of at least 1.
    fn found_in(&self, data: &[u8]) -> bool {
        match self {
            Needle::Known(value) => data.windows(value.len()).any(|w| w == value),
            Needle::Hashed {
                length,
                sha256: want,
            } => data.windows(*length).any(|w| sha256(w) == *want),
        }
    }
}

fn from_hex(hex: &str) -> Option<[u8; 32]> {
    let mut bytes = [0; 32];
    if hex.len() != 64 {
        return None;
    }
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// SHA-256 (FIPS 180-4), to match the hash a command prints of a secret's value; the scans it
/// serves hash a few kilobytes, so this plain version is fast enough.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend((data.len() as u64 * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (word, add) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *word = word.wrapping_add(add);
        }
    }
    let mut digest = [0; 32];
    for (bytes, word) in digest.chunks_mut(4).zip(state) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn an_unknown_secret_is_invalid_and_creates_nothing(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let name = format!("CONFORMANCE_UNKNOWN_{}", context.run.label.to_uppercase());
    let mut request = context.request();
    request.definition.secrets = vec![name.clone()];
    let error = must_fail(
        context.create_from(&provider, &request),
        ErrorKind::Invalid,
        &format!("create with the secret {name}, which the provider can't resolve"),
    )?;
    ensure!(
        error.message.contains(&name),
        "the error doesn't name {name}: {error}"
    );
    // A create shows in `list` within `list_delay` (60 seconds), so the case watches that long.
    if let Some(left) = list_never(context, &provider, &context.labels(), |l| !l.is_empty())? {
        return Err(Fail::Failed(format!(
            "the refused create left environments {:?}",
            ids(&left)
        )));
    }
    Ok(())
}

fn the_same_idempotency_key_returns_the_same_environment(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let first = context.request();
    let id = context.create_from(&provider, &first).must("create")?;

    let mut changed = first.clone();
    changed.definition.lifetime_seconds = LIFETIME_SECONDS / 2;
    changed
        .labels
        .insert("attempt".to_string(), "second".to_string());
    let again = context
        .create_from(&provider, &changed)
        .must("a second create with the same key and another definition")?;
    ensure!(
        again == id,
        "a second create with the same key answered {}; want {}",
        again.0,
        id.0
    );

    let mut refusable = first.clone();
    refusable.definition.lifetime_seconds = 0;
    let again = context
        .create_from(&provider, &refusable)
        .must("a create with the same key and lifetime_seconds 0")?;
    ensure!(
        again == id,
        "a create with the same key and lifetime_seconds 0 answered {}; want {}",
        again.0,
        id.0
    );

    // A create shows in `list` within `list_delay` (60 seconds), so the case watches that long for
    // a second environment.
    let other = |l: &[Listed]| l.iter().any(|e| e.id != id);
    if let Some(listed) = list_never(context, &provider, &context.labels(), other)? {
        return Err(Fail::Failed(format!(
            "list found {:?}; want only {}",
            ids(&listed),
            id.0
        )));
    }
    let listed = list_until(context, &provider, &context.labels(), |l| {
        ids(l) == [id.0.as_str()]
    })?;
    ensure!(
        ids(&listed) == [id.0.as_str()],
        "{} after the creates, list found {:?}; want only {}",
        describe(context.settings().timing.list_delay),
        ids(&listed),
        id.0
    );
    provider.delete(&id).must("delete")
}

fn the_network_allowlist_reaches_only_allowed_hosts(context: &Context) -> CaseResult {
    let settings = context.settings();
    let (Some(allowed), Some(blocked)) = (&settings.allowed_host, &settings.blocked_host) else {
        return Err(Fail::Skipped(
            "pass --allowed-host and --blocked-host to run it".into(),
        ));
    };
    let provider = context.provider()?;
    if !provider.capabilities().network_allowlist {
        return Err(Fail::Skipped(
            "the provider reports network_allowlist: false".into(),
        ));
    }
    let mut request = context.request();
    request.definition.network = Network::Allow {
        hosts: vec![allowed.clone()],
    };
    let id = context.create_from(&provider, &request).must("create")?;
    // An HTTP error status still means the host was reached.
    let script = "import sys, urllib.request, urllib.error\n\
        try:\n    urllib.request.urlopen('https://' + sys.argv[1], timeout=20)\n\
        except urllib.error.HTTPError:\n    pass\n";
    let reach = |host: &str| {
        exec(
            &provider,
            &id,
            &["python3", "-c", script, host],
            &[],
            COMMAND_TIMEOUT,
        )
        .must(&format!(
            "exec of python3 -c <urllib fetch> {host} (the image must have python3)"
        ))
    };
    let ran = reach(allowed)?;
    ensure!(
        ran.exit_code == 0,
        "python3's urllib couldn't reach {allowed}, which the allowlist names (the image must \
         have python3): {}",
        ran.describe()
    );
    let ran = reach(blocked)?;
    ensure!(
        ran.exit_code != 0,
        "python3's urllib reached {blocked}, which the allowlist doesn't name"
    );
    provider.delete(&id).must("delete")
}

fn a_lifetime_ends_the_environment(context: &Context) -> CaseResult {
    let provider = context.provider()?;
    let timing = context.settings().timing;
    let lifetime = timing.lifetime_seconds;
    let mut request = context.request();
    request.definition.lifetime_seconds = lifetime;
    let id = context
        .create_from(&provider, &request)
        .must(&format!("create with lifetime_seconds {lifetime}"))?;
    let created = Instant::now();
    let ran = exec(&provider, &id, &["true"], &[], COMMAND_TIMEOUT).must("exec of true")?;
    ensure!(ran.exit_code == 0, "true gave {}", ran.describe());
    // The contract gives a provider `lifetime_grace` (30 seconds) after the lifetime to end the
    // environment.
    let gone = Duration::from_secs(lifetime) + timing.lifetime_grace;
    std::thread::sleep(gone.saturating_sub(created.elapsed()));
    must_fail(
        exec(&provider, &id, &["true"], &[], COMMAND_TIMEOUT),
        ErrorKind::NotFound,
        &format!(
            "exec {} into a {}-second lifetime",
            describe(gone),
            lifetime
        ),
    )?;
    provider
        .delete(&id)
        .must("delete of an environment whose lifetime has ended")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn flags_come_before_the_command() {
        let settings = Settings::from_args(&args(&[
            "--secret",
            "TOKEN=abc=d",
            "--skip",
            "a_lifetime_ends_the_environment",
            "provider",
            "--image",
        ]))
        .unwrap();
        assert_eq!(settings.command, ["provider", "--image"]);
        assert_eq!(
            settings.secret,
            Some(("TOKEN".to_string(), Some("abc=d".to_string())))
        );
        assert_eq!(settings.image, DEFAULT_IMAGE);
        assert_eq!(settings.skip, ["a_lifetime_ends_the_environment"]);
    }

    #[test]
    fn every_label_the_suite_uses_fits_the_rule() {
        use eevee_sandbox::types::label_problem;
        let run = random_label();
        assert_eq!(label_problem("conformance", &run), None, "{run}");
        for which in ["a", "b"] {
            assert_eq!(label_problem("which", which), None);
        }
        for name in case_names() {
            assert_eq!(label_problem("case", name), None, "{name}");
        }
    }

    #[test]
    fn bad_flags_are_refused() {
        for bad in [
            &["--skip", "no_such_case", "p"][..],
            &["--secret", "A B", "p"],
            &["--options", "[]", "p"],
            &["--bogus", "p"],
            &["--image"],
            &["--image", "x"],
        ] {
            assert!(Settings::from_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn sha256_matches_fips_180() {
        let hex =
            |data: &[u8]| -> String { sha256(data).iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(
            hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Two blocks, from `printf %s s3cret... | sha256sum`.
        assert_eq!(
            hex(&b"s3cret".repeat(20)),
            "f9001e59f96e03c2e5934bc7a7da9f78f633b3c4845dbcfddc4b664d71210d46"
        );
        assert_eq!(from_hex(&hex(b"abc")), Some(sha256(b"abc")));
    }

    #[test]
    fn cksum_matches_posix() {
        // From `printf %s ... | cksum` on macOS and GNU coreutils.
        assert_eq!(cksum(b""), (4_294_967_295, 0));
        assert_eq!(cksum(b"s3cret"), (2_893_911_233, 6));
    }
}
