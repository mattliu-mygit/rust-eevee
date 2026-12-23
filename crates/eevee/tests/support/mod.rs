//! Stand-in CLIs for tests: shell scripts written into a temporary `bin/`, which record what they
//! were started with (argv, environment, stdin) into files the test reads back. No test runs a
//! real CLI or signs in.

#![allow(dead_code)]

pub mod kill;
pub mod session;
pub mod spec;
#[allow(unused_imports)]
pub use spec::{path_env, spec};

use eevee::registry::Cli;
use eevee_os::spawn::Spawn;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The waits these tests run eevee with (`eevee::timing`): the production ones, but a provider
/// run's step timeout of 30 s (a minute; the redaction of a 64 MiB archive takes several seconds
/// on a loaded machine), a provider run's cancel grace of 5 s and a session's of
/// 15 s (30 s each), and a delete wait of 2 s (5 s), so a test of a provider or an agent that stops answering waits seconds, not a minute;
/// and a carried session's lifetime margin 55 s past the 5 minutes eevee adds to an environment's
/// lifetime, so a session on a provider whose longest lifetime is just what it needs pauses 55 s
/// before its setup timeout would have run out. `--version` keeps its 10 s.
pub fn test_timing() -> eevee::timing::Timing {
    let mut timing = eevee::timing::Timing::PRODUCTION;
    timing.step_timeout = std::time::Duration::from_secs(30);
    timing.run_cancel_grace = std::time::Duration::from_secs(5);
    timing.delete_wait = std::time::Duration::from_secs(2);
    timing.session_cancel_grace = std::time::Duration::from_secs(15);
    timing.lifetime_margin = std::time::Duration::from_secs(5 * 60 + 55);
    timing
}

/// The waits [`with_timing`] chose for the child test process it started, if this is one.
static CHOSEN: std::sync::OnceLock<eevee::timing::Timing> = std::sync::OnceLock::new();

/// Sets [`test_timing`] for this process, or the waits [`with_timing`] chose, which every test
/// does through [`Folder::new`] before it runs eevee; fails when eevee read its waits before.
pub fn use_test_timing() {
    let wanted = CHOSEN.get().copied().unwrap_or_else(test_timing);
    if let Err(in_force) = eevee::timing::set(wanted) {
        assert_eq!(
            in_force, wanted,
            "eevee read its waits before the test set them: make the first thing a test does \
             create its folder"
        );
    }
}

/// The variable naming the test a [`with_timing`] child runs.
const TIMING_CHILD_VAR: &str = "EEVEE_TIMING_TEST";

/// Whether this process runs the test `name`'s body, with `timing` as eevee's waits: in a child
/// test process started for it, yes, once it has set them; otherwise it starts that child with
/// this process's environment, asserts it passed, and says no. For a test that waits one of
/// eevee's waits out, so it waits a length of its own rather than [`test_timing`]'s. Call it
/// first, before anything creates a folder.
pub fn with_timing(name: &str, timing: eevee::timing::Timing) -> bool {
    if std::env::var(TIMING_CHILD_VAR).as_deref() == Ok(name) {
        let _ = CHOSEN.set(timing);
        use_test_timing();
        return true;
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads", "1"])
        .env(TIMING_CHILD_VAR, name)
        .output_locked()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );
    assert!(child.status.success(), "{name}: {stdout}{stderr}");
    // A name that matches no test would pass running nothing.
    assert!(stdout.contains("1 passed"), "{name} didn't run: {stdout}");
    false
}

/// A temporary folder, removed when dropped.
pub struct Folder(pub PathBuf);

impl Folder {
    /// A temporary folder; first sets the tests' waits ([`use_test_timing`]).
    pub fn new(name: &str) -> Folder {
        use_test_timing();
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

    /// A temporary folder with a short path, in `/tmp` whatever `TMPDIR` says, for sockets: a
    /// socket's path is at most about 104 bytes.
    pub fn short() -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(format!(
            "/tmp/eevee-t{}-{}",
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

/// What each CLI's stand-in prints for `--version`: the CLI's own format, at the version eevee
/// was last tested with, so a run neither refuses nor warns.
pub fn version_line(name: &str) -> Option<String> {
    let cli = match name {
        "claude" => Cli::Claude,
        "codex" => Cli::Codex,
        "devin" => Cli::Devin,
        "agent" => Cli::Cursor,
        _ => return None,
    };
    Some(eevee::fake::version_line(cli))
}

/// eevee's stand-in CLIs (`eevee::fake`), written once per test process into a folder of its own
/// under Cargo's folder for tests' files.
pub fn stand_ins() -> &'static eevee::fake::StandIns {
    static STAND_INS: std::sync::OnceLock<eevee::fake::StandIns> = std::sync::OnceLock::new();
    STAND_INS.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("stand-ins-{}", std::process::id()));
        eevee::fake::stand_ins(&dir).unwrap()
    })
}

/// The stand-in script `name` ([`stand_ins`]): `acp-agent`, `claude-session`, or
/// `codex-app-server`.
pub fn stand_in_script(name: &str) -> PathBuf {
    let stand_ins = stand_ins();
    match name {
        "acp-agent" => stand_ins.acp_agent.clone(),
        "claude-session" => stand_ins.claude_session.clone(),
        "codex-app-server" => stand_ins.codex_app_server.clone(),
        _ => panic!("no stand-in {name}"),
    }
}

/// Writes an executable `/bin/sh` script named `name` into `bin`, running `body`. A stand-in
/// named after a CLI eevee checks the version of first answers `--version` as that CLI does
/// ([`version_line`]), recording nothing, since eevee reads the version before every run.
pub fn stand_in(bin: &Path, name: &str, body: &str) -> PathBuf {
    match version_line(name) {
        Some(line) => bare_stand_in(
            bin,
            name,
            &format!("[ \"$1\" = --version ] && {{ echo '{line}'; exit 0; }}\n{body}"),
        ),
        None => bare_stand_in(bin, name, body),
    }
}

/// Writes an executable `/bin/sh` script named `name` into `bin`, running `body`, which also
/// answers `--version` itself.
pub fn bare_stand_in(bin: &Path, name: &str, body: &str) -> PathBuf {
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
            // `--flag=value` is `--flag value`.
            if let Some((flag, value)) = arg.split_once('=').filter(|_| arg.starts_with("--")) {
                flags
                    .entry(flag.to_string())
                    .or_default()
                    .push(value.to_string());
                current = Some(flag.to_string());
                continue;
            }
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

/// Runs `spec` once on `prompt` with an events channel, and returns `run_once`'s result, the
/// events the channel got, and the events the run's events file holds.
pub fn run_with_events(
    spec: &eevee::spec::RunSpec,
    prompt: &str,
) -> (
    Result<eevee::once::Outcome, eevee::error::Error>,
    Vec<eevee::events::Event>,
    Vec<eevee::events::Event>,
) {
    let folders = |dir: &Path| -> BTreeSet<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    };
    let before = folders(&spec.transcript_dir);
    let (sender, receiver) = std::sync::mpsc::channel();
    let result = eevee::once::run_once(
        spec,
        prompt,
        &std::sync::atomic::AtomicBool::new(false),
        Some(&sender),
    );
    drop(sender);
    let sent = receiver.iter().collect();
    let new: Vec<PathBuf> = folders(&spec.transcript_dir)
        .difference(&before)
        .cloned()
        .collect();
    assert_eq!(new.len(), 1, "{new:?}");
    let written = std::fs::read_to_string(new[0].join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (result, sent, written)
}

/// Asserts the events, as both the channel and the events file have them, end with one
/// `TurnEnded`, the only one, saying `reason` and `error`.
#[track_caller]
pub fn assert_ends(
    sent: &[eevee::events::Event],
    written: &[eevee::events::Event],
    reason: eevee::events::EndReason,
    error: Option<&str>,
) {
    assert_eq!(sent, written, "the channel and the events file");
    let ends: Vec<&eevee::events::Event> = sent
        .iter()
        .filter(|e| matches!(e, eevee::events::Event::TurnEnded { .. }))
        .collect();
    assert_eq!(ends.len(), 1, "{sent:?}");
    assert_eq!(
        sent.last(),
        Some(&eevee::events::Event::TurnEnded {
            reason,
            error: error.map(str::to_string),
        })
    );
}

/// Shell that starts a sleeper in a session of its own, as an agent's detached command (a
/// `setsid` dev server) runs, and waits until it has written its pid to `pid_file`. With
/// `lingering`, the sleeper's parent is a process that stays in the CLI's process group, as a
/// tool's shell does, so it can be found after the CLI exits; without, its parent is the shell
/// running this. Its input and output are `/dev/null`, so it holds none of the CLI's pipes.
pub fn detached_sleeper(pid_file: &Path, lingering: bool) -> String {
    let start = "POSIX::setsid() or die \"setsid: $!\"; \
                 open(my $f, \">\", \"$ARGV[0].tmp\") or die; print $f $$; close $f; \
                 rename(\"$ARGV[0].tmp\", $ARGV[0]) or die; exec \"/bin/sleep\", \"300\";";
    let script = if lingering {
        format!("my $p = fork() // die; if ($p) {{ sleep 300; exit 0; }} {start}")
    } else {
        start.to_string()
    };
    let file = shell_quote(&pid_file.display().to_string());
    format!(
        "/usr/bin/perl -MPOSIX -e {} {file} </dev/null >/dev/null 2>&1 &\n\
         while [ ! -f {file} ]; do /bin/sleep 0.05; done\n",
        shell_quote(&script)
    )
}

/// Rewrites the stand-in `bin/name` so that, before its last `exec`, the first one to run
/// detaches a sleeper into a session of its own that keeps the stand-in's stdout and stderr
/// open, and writes its pid to `pid_file` ([`kill::sleeper_pid`]): a pipe that outlives the agent.
#[allow(dead_code)]
pub fn holding_stdout(bin: &Path, name: &str, pid_file: &Path) {
    let path = bin.join(name);
    let script = std::fs::read_to_string(&path).unwrap();
    let at = script.rfind("\nexec ").expect("the stand-in ends in exec") + 1;
    let file = shell_quote(&pid_file.display().to_string());
    let start = "POSIX::setsid() or die \"setsid: $!\"; \
                 open(my $f, \">\", \"$ARGV[0].tmp\") or die; print $f $$; close $f; \
                 rename(\"$ARGV[0].tmp\", $ARGV[0]) or die; exec \"/bin/sleep\", \"120\";";
    let detach = format!(
        "[ -f {file} ] || {{\n/usr/bin/perl -MPOSIX -e {} {file} </dev/null &\n\
         while [ ! -f {file} ]; do /bin/sleep 0.05; done\n}}\n",
        shell_quote(start)
    );
    std::fs::write(&path, format!("{}{detach}{}", &script[..at], &script[at..])).unwrap();
}

/// Reads `spec`'s CLI's version into eevee's cache, as a run would, so a run with a short
/// timeout spends none of it on `--version`, however slow a loaded machine starts it.
#[allow(dead_code)]
pub fn warm_version(spec: &eevee::spec::RunSpec) {
    use eevee::registry::Cli;
    use eevee::spec::Agent;
    let cli = match &spec.agent {
        Agent::Claude { .. } => Cli::Claude,
        Agent::Codex { .. } => Cli::Codex,
        Agent::Devin { .. } => Cli::Devin,
        Agent::Cursor { .. } => Cli::Cursor,
        Agent::Acp { .. } => return,
    };
    let path = spec.additions.env.get("PATH").cloned().unwrap_or_default();
    let binary = cli.check(path.as_ref()).unwrap();
    eevee::version::check(cli, &binary, &spec.additions.env).unwrap();
}

/// Runs `round` for rounds `0..rounds` side by side, each on a thread of its own, and returns
/// what each gave, in order; a round that panics fails the test with its message. A race test's
/// rounds are independent sessions, so running them at once costs one round's time, and the
/// load of the others varies each round's timing as a long serial loop did. Write every round's
/// stand-ins before calling it: on Linux, a script one round writes while another forks can't
/// be run until that child execs (`Text file busy`).
pub fn side_by_side<T: Send>(rounds: usize, round: impl Fn(usize) -> T + Sync) -> Vec<T> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..rounds)
            .map(|n| {
                let round = &round;
                scope.spawn(move || round(n))
            })
            .collect();
        (handles.into_iter())
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e))
            })
            .collect()
    })
}
