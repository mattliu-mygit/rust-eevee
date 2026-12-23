//! `run_once` on a provider: the same print-mode command line a run on this machine uses, run in
//! an environment of its own.
//!
//! ```text
//! each attempt: create an environment from the placement's image, reaching only the CLI's
//!               hosts and the spec's, with the CLI's login secret and the caller's labels (and
//!               `job`), living its setup timeout and the run's timeout plus 5 minutes;
//!               write the login from the secret; put the run's files at
//!               /tmp/eevee-run-<random>, then the placement's mounts at their absolute
//!               paths; start the socket bridges' relay and wait until it listens; run the
//!               before commands, in order (all of that within the setup timeout); run the
//!               CLI (Codex's and Devin's with the secret's variable unset), within the run's
//!               timeout, then stop the bridges; once it exited, run the after commands, in
//!               order, within what is left of its timeout; read its output files there
//!               through the redaction, which prints them without the login; delete the
//!               environment, on every path, a panic included
//! ```
//!
//! The run's files sit in the environment as `work/` (the local workdir's contents, which the
//! CLI starts in), `run/` (the files the CLI's builder names for the run's folder, such as
//! Devin's prompt and Codex's schema, and the outputs it writes there), and `home/` (a fresh home
//! of the run's own, Claude's included; Codex's `CODEX_HOME`, with its `HOME` inside, as on this
//! machine). Nothing of this machine's home is put: `settings: user` is refused. The CLI, its
//! before and after commands, and its services get proxy variables that fail a request to a host the
//! network doesn't allow at once ([`Network::dead_proxy`]), unless the spec sets its own. The
//! placement's mounts go in a second put, at `/`, each at its absolute path, and its `outputs`
//! are read back with the command line's, through the redaction, into `Outcome::outputs`.
//!
//! A run from a snapshot (`ProviderPlacement::from_snapshot`) creates its environment with the
//! snapshot's folder, [`SNAPSHOT_FOLDER`], as its workdir, which the provider restores the
//! snapshot into; the run's own files stay where they are. The CLI starts in `work/`, or in
//! the placement's `start_in`, a folder of the snapshot, which eevee checks there just before
//! the CLI's command ([`START_CHECK`], read by its exit code only), as it can't see the
//! snapshot from here: refused when it isn't a plain folder, a folder above it up to the
//! snapshot's is a link, the project config the CLI loads at its level is in one of them, or
//! Devin's answer file is there already.
//!
//! Before commands run before the CLI and could leave what the local checks refused in the
//! workdir, such as a clone's `.codex/config.toml`, so after them the run's own workdir, when
//! the CLI starts there, gets the same check, up to the run's folder, and must still be empty
//! for Devin at `none` and `read_only` and for Cursor; any answer file the CLI writes is
//! checked too.
//!
//! The before commands (`RunSpec::before`) run as the CLI does, without the secret's variable,
//! each in the folder the CLI starts in, with the CLI's environment ([`BEFORE`]), in a session of its own
//! whose processes are all stopped when it ends ([`BEFORE_SCRIPT`]), so nothing it started
//! changes the workdir after the start check; their stdout and stderr go
//! to `before.log` in the run's folder, read back only through the redaction, and only when one
//! fails, whose error quotes its last 4 KiB, or says why it couldn't be read back, still
//! naming the command, and isn't retried; a cancel while it is read back ends the run as
//! cancelled. The services (`RunSpec::services`) run after them the same way ([`SERVICE`]), each
//! as a command eevee keeps running until the run ends, waited for until its own command has
//! returned, their output to `services.log`, read back as the before commands' is; the start
//! check runs after them, and again just before the CLI's command. The after commands
//! (`RunSpec::after`) run as the before commands do ([`BEFORE`], output to `after.log`), once
//! the CLI has exited, not after a timeout or a cancel, within what is left of the CLI's
//! timeout, past which they fail the run as a timeout; one that fails fails the run at
//! `Stage::Readback`, naming it and quoting the end of their output, and isn't retried, as the
//! CLI has acted. The socket bridges are
//! `super::bridge`'s; a relay that ended before the CLI's command starts fails the run, never
//! retried, rather than run the CLI without its bridges.
//!
//! A run that carries its session (`ProviderPlacement::session`) puts its files at
//! `/tmp/eevee-run-session` ([`SESSION_ROOT`]) in every run, so the paths a session records
//! are the same in the next (a product moving a local session there names its workdir with
//! `crate::archive::RunsIn::Provider`, never the path); the restored archive's files, read and checked here before
//! anything is created (`super::session`), go in the run's home after the run's other files and
//! mounts: as a tar of their own, put in parts of at most 64 MiB at `session-parts/` in the
//! run's folder ([`eevee_sandbox::parts`]), which one of eevee's steps joins and unpacks
//! ([`UNPACK_PARTS`]), so a session isn't bound by one put's 64 MiB. The mounts go the same way,
//! at `mount-parts/`, unpacked at `/`, up to [`MOUNT_LIMIT`] (256 MiB). Once the CLI has exited, after the after commands, the redaction reads
//! the CLI's session paths (`Cli::session_paths`) whole, with the output files: a session
//! holding a value it would replace fails the run, as one the next run couldn't restore does
//! (`session::SESSION_LIMIT`), and the archive is written before the answer is checked. That
//! redaction's output comes back compressed, in chunks, each read again when the provider loses
//! or damages it ([`super::staged`]).
//!
//! eevee's own steps (the login, the session's unpacking, the CLI's wrapper, the redaction)
//! run from `/` with paths relative to it, so a provider that runs commands outside the
//! environment's own `/`, as the fake does, still keeps them inside the environment; only the
//! CLI gets absolute paths.
//!
//! Codex and Devin read their login from the file the login step wrote, so their CLI runs with
//! the secret's variable unset, at every level (Devin's `none` through `sh -c 'unset "$1" &&
//! shift && exec "$@"' sh <secret> <cli> …`; the wrapper below unsets it otherwise), and the login
//! isn't in its own environment. Claude and Cursor read theirs, so they keep it.
//!
//! Claude's, Cursor's, and Devin's stdout and stderr at level `none` stream back as the CLI
//! prints them, unredacted, and their events go out as they come. That is safe only because none
//! of them can run a command there: Claude has no tools (`--tools ""`), Cursor's permissions deny
//! every tool, and Devin's config denies every tool and its hook rejects any other call. It
//! assumes eevee's own flags are the only ones given, so a run with `extra_args_unchecked`, which
//! could turn tools back on, goes through the files and the redaction at every level.
//!
//! Codex's sandboxed shell tool still runs commands at `none`, and a command can find the login
//! where unsetting the variable doesn't reach, such as `/proc/<pid>/environ` of the provider's
//! process that started it. So Codex's output, at every level, and every CLI's at the levels with
//! tools, goes to files in the environment and comes back only through the redaction, once the
//! CLI has ended ([`through_files`]); a Codex run on a provider sends no events until then.
//! Whatever the provider sends back on that command itself (an agent with tools could write into
//! the pipes of a daemon that runs commands there) is dropped unread, and only its size noted in
//! the stderr transcript. Every output file comes back only through the redaction; a redaction
//! that fails fails the run, saying why and never what. eevee never `get`s anything.
//!
//! A provider's `no_response` and `quota` on a step before the CLI's command starts (create,
//! the login step, put, the bridges' relay, a before command) are retried, up to 3 times, each in a new environment, after 1, 2, then 4
//! seconds or the provider's `retry_after_seconds`, whichever is longer (a wait over 10 minutes
//! fails the run instead). Before each retry the run sends a [`Event::Status`] saying
//! `retrying: <kind>: …, before it started; …`; the events the failed attempt sent stay, in the
//! events file and on the channel, and the new attempt's follow, while the raw and stderr
//! transcripts start again. Once the CLI's command has been started, a provider error (on it, or
//! on the redaction after it) fails the run with that error's kind and is never retried: the CLI
//! may have acted, and after a `no_response` may still be running, so a second environment
//! would run it twice. The environment is still deleted, and nothing is read back but through
//! the redaction. Other kinds fail the run; `command_timeout` is a timeout.
//!
//! The placement's setup timeout (`ProviderPlacement::setup_timeout`) covers the steps before
//! the CLI's command in all its attempts, but not the waits between them: create, login, put,
//! the bridges' relay, the before commands, the services, and the start checks. A setup that
//! runs past it ends the run as a timeout at `Stage::Setup`, saying so, and one with none left for a retry ends as a timeout rather than retry,
//! its message naming the provider's error. The run's own timeout covers only the CLI's command,
//! from its start, so the CLI's command ends by the setup timeout plus the run's timeout plus
//! the waits; the redaction and the delete after it take their own time, the redaction at most
//! its minute (a session's save, its staging step and each chunk's read a minute each). Create, the login step (at most its minute), each put, the wait for the bridges'
//! relay to listen (at most its minute), each before command, each service's start, and each
//! start check stop at the setup's bound and
//! the run's cancel, not the client's
//! 10-minute deadlines: a create given up on goes on in a thread of its own, which deletes the
//! environment once its id comes ([`Job::create`]). The CLI's stdin is written on a thread of
//! its own, so a provider that stops reading it holds off neither the timeout nor the cancel
//! ([`run_command`]); one still going out once the CLI has ended leaves its output unread, as
//! the redaction would wait behind it. No attempt is retried once the provider's connection has
//! closed.
//!
//! An environment is deleted when its run ends, on every path. A provider that can't answer the
//! delete, as one whose process died mid-run, leaves the environment to its lifetime, the setup
//! timeout plus the run's timeout plus 5 minutes, after which the provider ends it; the run sends an [`Event::Status`]
//! saying `couldn't delete environment <id>: <kind>`, and products sweep such environments by
//! their labels with `list` and `delete`. A delete answered with `no_response` or `quota` is
//! retried as the steps before the CLI are ([`delete`]). A run that its cancel or its timeout
//! ends, before or during the delete, waits at most [`delete_wait`] (5 s) from then for it, and the
//! delete goes on after the run. A `create` the provider answered with `no_response` may
//! still have made an environment, whose id eevee never learns; a retry, which sends the same
//! idempotency key, gets it back and deletes it, but when no retry follows, only its lifetime and
//! a product's sweep end it.
//!
//! A run whose setup timeout plus its timeout plus 5 minutes is over the provider's longest
//! lifetime is refused, as is
//! one whose files, a restored session's and the mounts aside, are over the contract's 64 MiB
//! for one `put`, or whose mounts are over [`MOUNT_LIMIT`].

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, Running, StdinBehind};
use eevee_sandbox::error::{Error as SandboxError, ErrorKind};
use eevee_sandbox::types::{
    CreateRequest, EnvironmentDefinition, EnvironmentId, ExecRequest, Network, Resources,
    SnapshotId, Stream,
};

use super::bridge::{self, Bridges, Unstarted};
use super::full;
use super::login;
use super::redact::{
    Form, REDACT_LIMIT, Redacted, TreeEntry, redact_command, redacted, stream_command, too_large,
};
use super::session::{self, SessionFile};
use super::staged::{self, Failed, Steps};
use super::user;
use crate::env::parent_of;
use crate::error::{Error, Kind, Stage, tail};
use crate::events::{EndReason, Event};
use crate::home::user_home_in;
use crate::once::{
    CommandLine, Ended, Outcome, Ran, Shared, codex, cursor, devin, finish, run_folder, stream,
    transcript,
};
use crate::registry::{Cli, SessionPath};
use crate::spec::{Agent, Level, Placement, ProviderPlacement, RunSpec, SNAPSHOT_FOLDER, Settings};

/// Where each run's files go in its environment, followed by a random name.
pub(crate) const ROOT_PREFIX: &str = "/tmp/eevee-run-";
/// How much longer than its run's setup timeout and timeout an environment may live, so one
/// whose run's process died ends soon after the run would have.
const LIFETIME_GRACE_SECONDS: u64 = 5 * 60;
/// How long past a command's timeout the provider may take to stop it before eevee cancels it
/// itself: the contract's 20 seconds, with room to spare.
const STOP_GRACE: Duration = Duration::from_secs(60);
/// How long a cancelled command's answer may take before eevee stops waiting for it: 30 s
/// (`Timing::run_cancel_grace`, which a test process may shorten).
fn cancel_grace() -> Duration {
    crate::timing::get().run_cancel_grace
}
/// How long a cancel may wait to go out, behind a message the provider paused reading, before
/// eevee stops waiting for the command: the provider can't hear it then.
const UNSENT_CANCEL_GRACE: Duration = Duration::from_secs(1);
/// How often a running command checks for a cancel.
const POLL: Duration = Duration::from_millis(50);
/// How long a run its cancel or its timeout ended, before or during the delete, waits for its
/// environment's delete from then, which then goes on after it: 5 s (`Timing::delete_wait`,
/// which a test process may shorten).
fn delete_wait() -> Duration {
    crate::timing::get().delete_wait
}
/// How long the login step and the redaction may each run, in whole seconds: 60
/// (`Timing::step_timeout`, which a test process may shorten).
fn step_seconds() -> u64 {
    whole_seconds(crate::timing::get().step_timeout).max(1)
}
/// The variable each of eevee's own steps in an environment runs with, naming the step, such as
/// `login` or `redact`, so a provider double fails a step by its name, however its script is
/// written. The CLI's own command and the product's commands (before, after, and services)
/// don't get it.
pub(crate) const STEP_VAR: &str = "EEVEE_STEP";

/// `env` with [`STEP_VAR`] naming `step`.
pub(crate) fn step_env(step: &str, mut env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.insert(STEP_VAR.to_string(), step.to_string());
    env
}

/// How many times a provider's passing error is retried.
const RETRIES: u32 = 3;
/// The first retry's wait; each later one doubles it.
const BACKOFF: Duration = Duration::from_secs(1);
/// The longest wait a provider's `retry_after_seconds` may ask for before the run fails instead.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10 * 60);

/// Runs the CLI wrapper's command (`$4` on) in the folder `$3`, with its stdout in the file `$1`
/// and its stderr in `$2`, all relative to `/`, where it starts.
const WRAPPER: &str = "exec >\"$1\" 2>\"$2\" && cd \"$3\" && shift 3 && exec \"$@\"";
/// [`WRAPPER`] for a CLI whose login is a file: it also unsets the variable `$4`, the login's
/// secret, and runs the command from `$5` on.
const WRAPPER_UNSET: &str =
    "unset \"$4\" && exec >\"$1\" 2>\"$2\" && cd \"$3\" && shift 4 && exec \"$@\"";
/// Runs the command `$2` on with the variable `$1`, the login's secret, unset: a CLI whose login
/// is a file, at level `none`.
pub(crate) const UNSET: &str = "unset \"$1\" && shift && exec \"$@\"";

/// The most one `put`'s tar may hold, as the contract says: 64 MiB.
const PUT_LIMIT: usize = 64 * 1024 * 1024;

/// The most the placement's mounts may take as a tar, which goes in parts of one put each: 256
/// MiB, as a carried session (`session::SESSION_LIMIT`), the other tar eevee puts in parts. The
/// whole tar is held in memory here while the run sets up, and a session packs and puts it again
/// in each environment it resumes in, so the limit bounds both; a mount larger than that, such as
/// a store's pack for a change far from the store, belongs in the snapshot instead.
const MOUNT_LIMIT: usize = 256 * 1024 * 1024;

/// Runs a before command (`$4`) in the folder `$3` with the login's variable `$1` unset, its
/// stdout and stderr added to the file `$2`, all relative to `/`, where it starts, through
/// [`BEFORE_SCRIPT`] (`$5`), which stops every process it left once it ends, and says so on
/// the step's own stdout, the only thing it prints there.
const BEFORE: &str = "unset \"$1\" && exec 3>&1 >>\"$2\" 2>&1 && cd \"$3\" && \
                      exec perl -e \"$5\" -- \"$4\"";
/// Runs the command `$ARGV[0]` as `sh -c` in a session of its own, waits for it, then stops
/// every process still in that session, such as one it left in the background, and exits as
/// the command did (`128 + n` at signal `n`), so nothing a before command started can change
/// the environment after the start check ([`START_CHECK`]). The session's processes are found
/// in `/proc` (Linux); without it (the fake provider on macOS) only the session's first
/// process group is. They are killed until none is left, for at most 2 seconds. When it stopped
/// any, it prints `stopped` on file descriptor 3, the step's stdout, which the command never
/// has. A watcher in the session, told by a pipe from this process when this process ends,
/// stops what is left the same way when the provider kills this process first, at a timeout
/// or a cancel, since the session is out of the process group a provider kills. A process that
/// leaves the session (`setsid`, such as a daemon detaching) isn't stopped.
const BEFORE_SCRIPT: &str = r#"use strict;
use POSIX qw(setsid setpgid _exit);
my ($command) = @ARGV;
sub stop {
  my ($session, $skip) = @_;
  my $stopped = 0;
  for (1 .. 100) {
    my @left;
    if (opendir(my $proc, '/proc')) {
      for my $pid (grep { /^\d+$/ && $_ != $$ && $_ != $skip } readdir $proc) {
        open(my $stat, '<', "/proc/$pid/stat") or next;
        my $line = <$stat>;
        next unless defined $line && $line =~ /^.*\) (\S+) \S+ \S+ (\d+)/;
        push @left, $pid if $2 == $session && $1 ne 'Z';
      }
      kill 'KILL', @left if @left;
    } else {
      @left = (1) if kill 'KILL', -$session;
    }
    return $stopped unless @left;
    $stopped = 1;
    select undef, undef, undef, 0.02;
  }
  return $stopped;
}
pipe(my $ended, my $alive) or exit 125;
pipe(my $told, my $tell) or exit 125;
my $child = fork;
exit 125 unless defined $child;
if (!$child) {
  POSIX::close(3);
  setsid();
  my $session = $$;
  my $watcher = fork;
  if (defined $watcher && !$watcher) {
    close $alive; close $tell;
    setpgid(0, 0);
    my $byte;
    sysread($ended, $byte, 1);
    stop($session, 0);
    _exit(0);
  }
  syswrite($tell, ($watcher || 0) . "\n");
  close $ended; close $alive; close $tell;
  exec 'sh', '-c', $command;
  _exit(127);
}
close $ended; close $tell;
my $watcher = <$told>;
$watcher = (defined $watcher && $watcher =~ /^(\d+)$/) ? $1 : 0;
waitpid($child, 0);
my $status = $?;
if (stop($child, $watcher) && open(my $out, '>&=', 3)) {
  syswrite($out, 'stopped');
}
exit(($status & 127) ? 128 + ($status & 127) : $status >> 8);
"#;
/// [`BEFORE`] for a session's after commands, which read what its agent left: it switches to the
/// agent's user `$6` through [`user::AS_AGENT`] (`$7`) first, and only then opens the log `$2`,
/// goes to the folder `$3`, and runs the command `$4` through [`BEFORE_SCRIPT`] (`$5`), so nothing
/// the agent wrote, such as a repository's config, a program it put on the way, or a link it left
/// in place of the log in the run's folder, which is the agent's, is followed or run as root, where
/// it could reach the redactors. The switch exits 126 when it can't be made, running nothing.
const AFTER_AS_AGENT: &str = "unset \"$1\" && exec perl -e \"$7\" -- \"$6\" sh -c \
                              'exec 3>&1 >>\"$1\" 2>&1 && cd \"$2\" && exec perl -e \"$3\" -- \"$4\"' \
                              sh \"$2\" \"$3\" \"$5\" \"$4\"";
/// How much of the before commands' output a failing one's error quotes.
const BEFORE_TAIL: usize = 4 * 1024;
/// The file the before commands' output goes to, in the run's folder.
const BEFORE_FILE: &str = "before.log";
/// The file the after commands' output goes to, in the run's folder.
const AFTER_FILE: &str = "after.log";

/// Which of the spec's command lists runs: `before` ([`RunSpec::before`]) or `after`
/// ([`RunSpec::after`]), each through [`BEFORE`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Commands {
    Before,
    After,
}

impl Commands {
    /// Their name in the run's messages.
    fn name(self) -> &'static str {
        match self {
            Commands::Before => "before",
            Commands::After => "after",
        }
    }

    /// The file their output goes to, in the run's folder.
    fn file(self) -> &'static str {
        match self {
            Commands::Before => BEFORE_FILE,
            Commands::After => AFTER_FILE,
        }
    }
}
/// Starts a service (`$4`) in the folder `$3` with the login's variable `$1` unset, its stdout
/// and stderr added to the file `$2`, all relative to `/`, where it starts; once its command
/// has returned, prints `ready` on the step's own stdout, the only thing it prints there, and
/// stays, so the provider keeps the service's command, and what it left running in its process
/// group, until eevee cancels it or the environment is deleted. A command that fails ends the
/// step with its exit code, before `ready`.
const SERVICE: &str = "unset \"$1\" && exec 3>&1 >>\"$2\" 2>&1 </dev/null && cd \"$3\" && \
                       sh -c \"$4\" 3>&- && printf ready >&3 && exec 3>&- && \
                       while :; do sleep 3600; done";
/// The file the services' output goes to, in the run's folder.
const SERVICES_FILE: &str = "services.log";

/// Checks, from `/`, what a CLI would load where it starts, without the login's variable `$1`:
/// from the start folder `$3` up to the folder `$2` (all relative to `/`), the snapshot's or the
/// run's own, that each folder is a plain folder, not a link (`$2` aside, which is the
/// provider's or eevee's), and that none holds any of the project config files `$6` on, nor a
/// folder on the way to one that is a link or not a folder; that the start folder is empty
/// when `$5` is `1`; then that the answer file `$4` isn't there yet. An empty `$3` or `$4`
/// skips that part. It prints nothing eevee reads: it exits 0 when all is well, 3 when a folder
/// on the way isn't one, 4 at a link, 5 when the answer file is there, 6 when the start folder
/// isn't empty, and `10 + i` at the config file `$(6 + i)`.
const START_CHECK: &str = r#"unset "$1"
top=$2 start=$3 answer=$4 empty=$5
shift 5
if [ -n "$start" ]; then
  d=$start
  while :; do
    if [ "$d" != "$top" ] && [ -L "$d" ]; then exit 4; fi
    [ -d "$d" ] || exit 3
    i=10
    for n in "$@"; do
      p=$d rest=$n
      while :; do
        part=${rest%%/*}
        p=$p/$part
        if [ "$part" = "$rest" ]; then
          if [ -e "$p" ] || [ -L "$p" ]; then exit $i; fi
          break
        fi
        rest=${rest#*/}
        if [ -L "$p" ]; then exit $i; fi
        [ -e "$p" ] || break
        [ -d "$p" ] || exit $i
      done
      i=$((i+1))
    done
    [ "$d" = "$top" ] && break
    d=${d%/*}
  done
  if [ "$empty" = 1 ]; then
    for f in "$start"/* "$start"/.*; do
      case ${f##*/} in .|..) continue ;; esac
      if [ -e "$f" ] || [ -L "$f" ]; then exit 6; fi
    done
  fi
fi
if [ -n "$answer" ] && { [ -e "$answer" ] || [ -L "$answer" ]; }; then exit 5; fi
exit 0
"#;

/// The project config a CLI at `level` would load from the folder it starts in or a folder
/// above it, and that would loosen a run with `settings: none`, as the local checks name it:
/// Claude's project settings, which `run_once` at a level with tools loads
/// (`--setting-sources project`), but neither its safe mode at `none` nor a session
/// (`session`, `--setting-sources=`, which loads no settings files); Codex's project config;
/// Devin's own folder below `full`, and at `none` the other tools' files it imports, which its
/// config at the levels with tools turns off; and Cursor's. Devin at `full` already runs every
/// call but those the run's deny rules name, which a project's allow rules don't override, so
/// its `.devin/` loads there: its hooks and MCP servers start, as the repository's own code
/// would. Codex's and Devin's sessions load what their runs do.
fn project_names(cli: Cli, level: Level, session: bool) -> Vec<&'static str> {
    match cli {
        Cli::Claude if level == Level::None || session => Vec::new(),
        Cli::Claude => vec![".claude/settings.json", ".claude/settings.local.json"],
        Cli::Codex => vec![".codex/config.toml"],
        Cli::Devin if level == Level::Full => Vec::new(),
        Cli::Devin if level == Level::None => std::iter::once(".devin")
            .chain(
                (crate::spec::DEVIN_PROJECT_FILES.iter().copied())
                    .filter(|file| !file.starts_with(".devin/")),
            )
            .collect(),
        Cli::Devin => vec![".devin"],
        Cli::Cursor => crate::spec::CURSOR_PROJECT_FILES.to_vec(),
    }
}

/// Whether the CLI at `level` needs an empty folder to start in, as it can't turn its reading
/// tools off: Devin at `none` and `read_only`, and Cursor.
fn needs_empty(cli: Cli, level: Level) -> bool {
    matches!(
        (cli, level),
        (Cli::Devin, Level::None | Level::ReadOnly) | (Cli::Cursor, _)
    )
}

/// The files the CLI's output goes to ([`through_files`]), in the run's folder.
const STDOUT_FILE: &str = "stdout.log";
const STDERR_FILE: &str = "stderr.log";

/// [`crate::once::run_once`] on `placement`, once the spec is checked; `claude_line` is Claude's
/// command line, built before anything else.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_once(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
    cli: Cli,
    claude_line: Option<CommandLine>,
    validator: Option<&jsonschema::Validator>,
) -> Result<Outcome, Error> {
    let stage = Cell::new(None);
    run_staged(
        spec,
        placement,
        prompt,
        cancel,
        events,
        cli,
        claude_line,
        validator,
        &stage,
    )
    .map_err(|error| error.or_stage(stage.get()))
}

/// [`run_once`], keeping in `stage` the part of the run going on.
#[allow(clippy::too_many_arguments)]
fn run_staged(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    prompt: &str,
    cancel: &AtomicBool,
    events: Option<&mpsc::Sender<Event>>,
    cli: Cli,
    claude_line: Option<CommandLine>,
    validator: Option<&jsonschema::Validator>,
    stage: &Cell<Option<Stage>>,
) -> Result<Outcome, Error> {
    let provider = &placement.provider;
    refuse(spec, placement, cli)?;
    if placement
        .session
        .as_ref()
        .is_some_and(|s| s.outputs.is_some())
    {
        return Err(refused(format!(
            "{}: SessionCarry::outputs is a session's: a run's outputs come back in \
             Outcome::outputs",
            cli.binary()
        )));
    }
    // The archive to restore, read and checked before anything is created.
    let restored = match placement
        .session
        .as_ref()
        .and_then(|s| s.restore.as_deref())
    {
        Some(archive) => session::restore(cli, archive)?,
        None => Vec::new(),
    };
    let layout = Layout::new(placement.session.is_some())?;
    // Where the CLI starts: the placement's folder in the snapshot, else the run's own workdir.
    let start = (placement.start_in.clone()).unwrap_or_else(|| layout.workdir());
    let line = match (&spec.agent, claude_line) {
        (_, Some(line)) => line,
        (Agent::Codex { model, options }, None) => {
            codex::command_line(spec, model.as_deref(), options, &layout.folder(), &start)?
        }
        (Agent::Devin { model, options }, None) => devin::command_line(
            spec,
            model.as_deref(),
            options,
            prompt,
            &layout.folder(),
            &layout.home(cli),
            &start,
            // Never read: `settings: user` was refused above, as the user's home stays here.
            &layout.home(cli),
        )?,
        // The user's own Cursor settings stay on this machine too.
        (Agent::Cursor { model, options }, None) => cursor::command_line(
            model.as_deref(),
            options,
            &layout.home(cli),
            &serde_json::Value::Null,
        )?,
        _ => unreachable!("every other agent was refused before"),
    };
    let tar = layout.pack(spec, placement, cli, &line)?;
    let session = layout.pack_session(&restored)?;
    drop(restored);
    let mounts = pack_mounts(placement)?;
    let lifetime = lifetime_seconds(spec, placement.setup_timeout);
    let mut request = create_request(spec, placement, cli, &layout, lifetime)?;
    let env = environment(spec, cli, &layout, &line, &request.definition.network);
    secrets_clash(&env, placement, cli)?;
    let folder = run_folder(spec, cli.binary())?;
    let transcript = transcript(cli, &folder);

    let (first_stdin, first_stream) = stream(spec, cli, prompt, &folder, &line);
    let (shared, stderr_file) = Shared::create(first_stream, &transcript, events.cloned())?;
    let mut next = Some((first_stdin, stderr_file));
    let job = Job {
        spec,
        provider,
        cli,
        layout: &layout,
        env,
        line: &line,
        tar,
        session,
        mounts,
        outputs: placement
            .outputs
            .iter()
            .filter(|output| !line.outputs.contains(output))
            .cloned()
            .collect(),
        folder: &folder,
        cancel,
        setup_timeout: placement.setup_timeout,
        start,
        check_start: placement.start_in.is_some(),
        carry: placement.session.is_some(),
        stage,
        notes: {
            let shared = Arc::clone(&shared);
            Arc::new(move |text| lock(&shared).send(Event::Status { text }))
        },
        lifetime,
        after_as_agent: false,
        existing: placement.environment.clone().map(EnvironmentId),
        agent_session: false,
    };
    let mut attempt = 0;
    // When the run's setup time is up: its setup timeout from now, moved on by each wait between
    // attempts, so create, login, put, the bridges, the before commands, and every earlier
    // attempt's count, and the waits don't. The CLI's own timeout starts with its command.
    // `None` when the timeout is too far off to add to the clock: no deadline.
    let mut deadline = Instant::now().checked_add(placement.setup_timeout);
    let (ran, outputs, bridges_failed, carried) = loop {
        // Each attempt reads its stream afresh, and its raw and stderr transcripts start again;
        // the events already sent stay, followed by the retry's status.
        let (stdin, stderr_file) = match next.take() {
            Some(first) => first,
            None => {
                let (stdin, stream) = stream(spec, cli, prompt, &folder, &line);
                lock(&shared).restart(stream, &transcript)?;
                let stderr_file = File::create(&transcript.stderr).map_err(|e| {
                    Error::new(
                        Kind::Failed,
                        format!("can't write {}: {e}", transcript.stderr.display()),
                    )
                })?;
                (stdin, stderr_file)
            }
        };
        job.clear_outputs();
        stage.set(Some(Stage::Setup));
        let mut created = false;
        let attempted = job.attempt(
            &request,
            &stdin,
            &shared,
            stderr_file,
            deadline,
            &mut created,
        );
        let failure = match attempted {
            Ok(attempted) => break attempted,
            Err(failure) => failure,
        };
        let error = match failure {
            Failure::Final(error) => error,
            Failure::Provider {
                doing,
                error,
                exited,
                cli_started,
            } => {
                let message = provider_message(cli, &doing, &error);
                // Once the CLI's command started, the CLI may have acted (pushed, paid for its
                // model), and a `no_response` may leave it running: never again elsewhere. In the
                // product's own environment the next attempt is in the same one, after the
                // attempt's drop removed its folder.
                let retry = retry_wait(provider, &error, attempt).filter(|_| !cli_started);
                let Some(wait) = retry else {
                    lock(&shared).ended(EndReason::Failed, Some(message.clone()));
                    return Err(Error::new(Kind::Sandbox(error.kind), message)
                        .with_transcript(&transcript)
                        .with_status(exited.as_ref()));
                };
                // No setup time is left for another attempt: a timeout, saying what it couldn't
                // retry.
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    let reason = format!(
                        "setup timed out after {}s (its setup_timeout), with no time left to \
                         retry: {message}",
                        placement.setup_timeout.as_secs_f64()
                    );
                    lock(&shared).ended(EndReason::Interrupted, Some(reason.clone()));
                    return Err(Error::new(
                        Kind::Timeout,
                        format!(
                            "{} {reason} (transcript in {})",
                            cli.binary(),
                            folder.display()
                        ),
                    )
                    .with_transcript(&transcript));
                }
                lock(&shared).send(Event::Status {
                    text: retrying(cli, &doing, &error, attempt, wait),
                });
                if !sleep(wait, cancel) {
                    return Err(cancelled(cli, &shared, &folder, &transcript));
                }
                deadline = deadline.and_then(|deadline| deadline.checked_add(wait));
                attempt += 1;
                // A create that failed may still have made an environment with this key, which
                // the retry then gets; one that had an environment needs a new one.
                if created {
                    request.idempotency_key = idempotency_key();
                }
                continue;
            }
        };
        // Its own kind, such as `Unreadable` for output the redaction couldn't read back, or a
        // setup that ran out of its time.
        let end = match error.kind {
            Kind::Timeout => EndReason::Interrupted,
            _ => EndReason::Failed,
        };
        lock(&shared).ended(end, Some(error.message.clone()));
        return Err(error.with_transcript(&transcript));
    };
    // The session, read back whole, replaces the archive, as the CLI's own store would keep the
    // turn, whatever the run's outcome. One that can't be written keeps the CLI's answer: the
    // run says why, and its outcome names no archive.
    let archive = match (&placement.session, carried) {
        (Some(carry), Some(files)) => match session::save(&carry.save, &files, now_seconds()) {
            Ok(()) => Some(carry.save.clone()),
            Err(error) => {
                lock(&shared).send(Event::Status {
                    text: format!("{}; the session wasn't saved", error.message),
                });
                None
            }
        },
        _ => None,
    };
    let answer_file = line.answer_file.clone();
    let mut outcome = finish(
        spec,
        cli,
        &folder,
        transcript,
        validator,
        ran,
        &|| {
            answer_file
                .as_ref()
                .and_then(|file| outputs.get(file).cloned().flatten())
                .and_then(|bytes| String::from_utf8(bytes).ok())
        },
        None::<fn()>,
    )?;
    // The placement's own outputs, each as the redaction printed it; a missing one is absent.
    outcome.outputs = placement
        .outputs
        .iter()
        .filter_map(|path| Some((path.clone(), outputs.get(path).cloned().flatten()?)))
        .collect();
    outcome.bridges_failed = bridges_failed;
    outcome.session_archive = archive;
    Ok(outcome)
}

/// A session's environment on a provider ([`SessionEnvironment::open`]): set up as a run's is,
/// with the agent's own user readied, where the session's agent commands start
/// ([`SessionEnvironment::start`]): one for an ACP agent or Codex, one per turn for Claude.
/// Dropping it deletes the environment; in the product's own (`ProviderPlacement::environment`)
/// it stops every process of the agent's user there and removes only the run's folder and the
/// outputs it made, leaving the environment to the product.
pub(crate) struct SessionEnvironment {
    provider: Arc<Provider>,
    cli: Cli,
    /// The agent's variables besides those its command line adds: its home (and Codex's own)
    /// and the spec's additions.
    env: BTreeMap<String, String>,
    layout: Layout,
    /// The folder the agent starts in, there.
    start: PathBuf,
    /// How long the environment, and each agent command, may live, in seconds.
    lifetime: u64,
    /// When its lifetime ends, give or take the create's time; `None` past what an `Instant`
    /// holds, as for a provider whose lifetimes don't end.
    ends: Option<Instant>,
    /// What saving the session ([`SessionEnvironment::save_session`]) needs: the spec, the
    /// session's transcript folder, which errors name, and where notes go.
    spec: RunSpec,
    folder: PathBuf,
    notes: Notes,
    /// Whether it is the product's own environment (`ProviderPlacement::environment`), which
    /// never pauses and brings its outputs back once, at its finish
    /// ([`SessionEnvironment::finish`]).
    product: bool,
    environment: OpenEnvironment<'static>,
}

impl Drop for SessionEnvironment {
    fn drop(&mut self) {
        // The product's environment stays: nothing the agent's user left running there goes on
        // into the product's later steps. The removal of the run's folder follows, as the open
        // environment drops.
        if self.product
            && let Err(error) = self.stop_agent_processes()
        {
            (self.notes)(error.message);
        }
    }
}

/// Never set: a session's environment has no run's cancel, and its stop deletes it.
static NO_CANCEL: AtomicBool = AtomicBool::new(false);

impl SessionEnvironment {
    /// Opens a session's environment on `placement` for `cli`: set up as a run's is
    /// ([`Job::open`], retried as a run's steps before its CLI are), with the files of the
    /// command line `line` gives for the run's home, then the agent's own user readied there
    /// ([`Job::agent_user`], refused when eevee's steps aren't root or the switch doesn't keep
    /// it out of their processes). Returns it with that command line. Notes go to `notes`,
    /// and the transcript folder named in errors is `folder`.
    ///
    /// The environment lives the provider's longest lifetime, since a session has no end eevee
    /// knows. With session carry, the run's folder is a carried run's
    /// (`/tmp/eevee-run-session`) and the carry's `restore` goes in its home, as for a run.
    /// In the product's own environment (`ProviderPlacement::environment`), which a session
    /// without carry may use, nothing is created: it is set up as a run's there is, and its
    /// outputs and after commands come back once, at [`SessionEnvironment::finish`].
    /// Refused besides what a run refuses: a provider without stdin; the product's environment
    /// with session carry, since a carried session pauses by deleting its environment; outputs
    /// and after commands without session carry outside the product's environment, as they run
    /// at each save, and outputs without a folder to come back into ([`check_saved_outputs`]);
    /// and session carry without `keep_session`; without carry, `keep_session` is Claude's
    /// alone, whose turns resume the session the turn before saved there, which ends with the
    /// environment, or with the run's folder in the product's.
    pub(crate) fn open(
        spec: &RunSpec,
        placement: &ProviderPlacement,
        cli: Cli,
        line: impl FnOnce(&Path) -> Result<CommandLine, Error>,
        folder: &Path,
        notes: Notes,
    ) -> Result<(SessionEnvironment, CommandLine), Error> {
        if placement.environment.is_some() && placement.session.is_some() {
            return Err(refused(format!(
                "{}: a session that carries its session (ProviderPlacement::session) pauses by \
                 deleting its environment, so it can't use the product's own \
                 (ProviderPlacement::environment); one without carry can, and never pauses",
                cli.binary()
            )));
        }
        if cli == Cli::Claude && spec.profile.keep_session && placement.session.is_none() {
            let mut kept = spec.clone();
            kept.profile.keep_session = false;
            refuse(&kept, placement, cli)?;
        } else {
            refuse(spec, placement, cli)?;
        }
        let name = cli.binary();
        let provider = &placement.provider;
        let capabilities = provider.capabilities();
        if !capabilities.stdin {
            return Err(refused(format!(
                "the provider can't give a command stdin, where {name}'s session reads its \
                 messages"
            )));
        }
        if placement.session.is_some() && !spec.profile.keep_session {
            return Err(refused(format!(
                "{name}: a session that carries its session (ProviderPlacement::session) must \
                 keep it (keep_session: true), or there is nothing to resume"
            )));
        }
        check_saved_outputs(spec, placement, name)?;
        // The archive to restore, read and checked before anything is created.
        let restored = match (placement.session.as_ref()).and_then(|s| s.restore.as_deref()) {
            Some(archive) => session::restore(cli, archive)?,
            None => Vec::new(),
        };
        let layout = Layout::new(placement.session.is_some())?;
        let start = (placement.start_in.clone()).unwrap_or_else(|| layout.workdir());
        let line = line(&layout.home(cli))?;
        let tar = layout.pack(spec, placement, cli, &line)?;
        let session = layout.pack_session(&restored)?;
        drop(restored);
        let mounts = pack_mounts(placement)?;
        let lifetime = capabilities.max_lifetime_seconds;
        let mut request = create_request(spec, placement, cli, &layout, lifetime)?;
        let stage = Cell::new(None);
        let env = environment(
            spec,
            cli,
            &layout,
            &CommandLine::default(),
            &request.definition.network,
        );
        let job_env = environment(spec, cli, &layout, &line, &request.definition.network);
        secrets_clash(&job_env, placement, cli)?;
        let job = Job {
            spec,
            provider,
            cli,
            layout: &layout,
            env: job_env,
            line: &line,
            tar,
            session,
            mounts,
            // In the product's environment, so the outputs it makes go at its end, and one an
            // earlier run left refuses it, as for a run there.
            outputs: match placement.environment {
                Some(_) => placement.outputs.clone(),
                None => Vec::new(),
            },
            folder,
            cancel: &NO_CANCEL,
            setup_timeout: placement.setup_timeout,
            start: start.clone(),
            check_start: placement.start_in.is_some(),
            carry: false,
            stage: &stage,
            notes: Arc::clone(&notes),
            lifetime,
            after_as_agent: false,
            existing: placement.environment.clone().map(EnvironmentId),
            agent_session: true,
        };
        let created_at = Instant::now();
        let mut attempt = 0;
        // As a run's: the setup timeout from now, moved on by each wait between attempts.
        let mut deadline = Instant::now().checked_add(placement.setup_timeout);
        let late = |deadline: Option<Instant>| deadline.is_some_and(|d| Instant::now() >= d);
        let environment = loop {
            let mut created = false;
            let opened = (job.open(&request, deadline, &mut created)).and_then(|environment| {
                job.agent_user(&environment.environment.id, placement, deadline)?;
                Ok(environment)
            });
            let failure = match opened {
                Ok(environment) => break environment,
                // Never cancelled: the setup ran out of its time.
                Err(Ok(_)) => return Err(job.setup_timed_out()),
                Err(Err(Failure::Final(error))) => return Err(error),
                Err(Err(Failure::Provider { doing, error, .. })) => (doing, error),
            };
            let (doing, error) = failure;
            let message = provider_message(cli, &doing, &error);
            let Some(wait) = retry_wait(provider, &error, attempt) else {
                return Err(Error::new(Kind::Sandbox(error.kind), message));
            };
            if late(deadline) {
                return Err(Error::new(
                    Kind::Timeout,
                    format!(
                        "{name}'s setup timed out after {}s (its setup_timeout), with no time \
                         left to retry: {message}",
                        placement.setup_timeout.as_secs_f64()
                    ),
                ));
            }
            notes(retrying(cli, &doing, &error, attempt, wait));
            std::thread::sleep(wait);
            deadline = deadline.and_then(|deadline| deadline.checked_add(wait));
            attempt += 1;
            if created {
                request.idempotency_key = idempotency_key();
            }
        };
        drop(job);
        // From here on dropping it deletes the environment, waiting as a run that ended in time
        // does.
        environment.environment.deadline.set(None);
        let opened = SessionEnvironment {
            provider: Arc::clone(provider),
            cli,
            env,
            layout,
            start,
            lifetime,
            ends: created_at.checked_add(Duration::from_secs(lifetime)),
            spec: spec.clone(),
            folder: folder.to_path_buf(),
            notes,
            product: placement.environment.is_some(),
            environment,
        };
        Ok((opened, line))
    }

    /// The folder the agent starts in, there.
    pub(crate) fn start_folder(&self) -> &Path {
        &self.start
    }

    /// Starts the CLI with `line`'s arguments and variables as the agent's user, in the folder
    /// it starts in, its stdin held open, and its stdout and stderr each through
    /// [`super::redact::REDACT_STREAM`] ([`stream_command`]), which stays root, so its output
    /// comes back as it goes, with the login replaced. A CLI whose login is a file runs without
    /// the secret's variable, as a run's does. The command lives as long as the environment. A
    /// provider's error starting it isn't retried, as the agent may have started.
    pub(crate) fn start(&self, line: &CommandLine) -> Result<Running, Error> {
        let cli = self.cli;
        let login_file =
            (self.layout.login_file(cli).as_deref()).map_or_else(String::new, path_text);
        let mut agent = vec![cli.binary().to_string()];
        agent.extend(line.args.iter().cloned());
        let mut env = self.env.clone();
        env.extend(line.env.clone());
        let command = ExecRequest {
            argv: stream_command(
                &redacted_secrets(cli, &self.spec),
                cli.login_script().is_some(),
                &login_file,
                &path_text(&self.start),
                &agent,
            ),
            cwd: Some("/".into()),
            env,
            timeout_seconds: self.lifetime,
            stdin: true,
        };
        let wait = Duration::from_secs(step_seconds());
        (self.provider)
            .start_within(&self.environment.environment.id, &command, wait, &|| false)
            .map_err(|error| {
                Error::new(
                    Kind::Sandbox(error.kind),
                    provider_message(cli, "start the session's agent", &error),
                )
            })
    }

    /// When the environment's lifetime ends; `None` when it doesn't.
    pub(crate) fn ends(&self) -> Option<Instant> {
        self.ends
    }

    /// Saves the session to the placement's carry archive (`SessionCarry::save`), as a run does
    /// once its CLI has exited, without ending anything: first the after commands run, as the
    /// agent's user ([`AFTER_AS_AGENT`]), within the session's `timeout`; then the redaction reads
    /// the placement's outputs and the CLI's session paths there, the latter whole, failing when
    /// they hold a value it would replace; each output goes into `SessionCarry::outputs` by its
    /// file name (one the environment lacked is removed there), and the archive is replaced
    /// whole. Taken while the agent runs, between its turns, it is a checkpoint, as consistent as
    /// the CLI's store is then. An after command that fails or runs out of time fails the save,
    /// which then writes nothing. Returns where the archive went; `None` without carry.
    pub(crate) fn save_session(&self) -> Result<Option<PathBuf>, Error> {
        let Placement::Provider(placement) = &self.spec.placement else {
            return Ok(None);
        };
        let Some(carry) = &placement.session else {
            return Ok(None);
        };
        let line = CommandLine::default();
        let stage = Cell::new(None);
        let job = self.after_job(&line, &stage);
        self.after_commands(&job, "before its save")?;
        let id = &self.environment.environment.id;
        let trees = self.layout.session_paths(self.cli);
        let (read, read_trees) =
            (job.redact(id, &placement.outputs, &trees)).map_err(|failure| self.failed(failure))?;
        let files = (job.session_files(read_trees)).map_err(|failure| self.failed(failure))?;
        if let Some(folder) = &carry.outputs {
            for (output, contents) in placement.outputs.iter().zip(read) {
                let Some(file) = output.file_name() else {
                    continue;
                };
                keep_output(&folder.join(file), contents.as_deref()).map_err(|e| {
                    Error::new(
                        Kind::Failed,
                        format!(
                            "couldn't write the session's output {} into {}: {e}",
                            output.display(),
                            folder.display()
                        ),
                    )
                })?;
            }
        }
        session::save(&carry.save, &files, now_seconds())?;
        Ok(Some(carry.save.clone()))
    }

    /// Ends the session's use of its environment, once its agent was stopped
    /// (`crate::session::Session::finish`). In the product's own environment
    /// (`ProviderPlacement::environment`): stops every process of the agent's user there
    /// ([`user::STOP_AGENT`]), runs the after commands as that user ([`AFTER_AS_AGENT`]),
    /// within the session's `timeout`, then reads the placement's outputs there through the
    /// redaction ([`REDACT_SCRIPT`](super::redact::REDACT_SCRIPT)), as a run's, each by its
    /// path, a missing one absent. Anywhere, the `env_path` of each socket bridge, all of them,
    /// once the bridges' relay ended before this. A sweep, an after command, or a redaction
    /// that fails fails it, saying why and never what an output held; the environment is left
    /// to the product either way, without the run's folder, once the last holder drops it.
    pub(crate) fn finish(&self) -> Result<crate::session::Finished, Error> {
        let mut finished = crate::session::Finished::default();
        if (self.environment.bridges.as_ref()).is_some_and(|bridges| bridges.ended().is_some()) {
            finished.bridges_failed = (self.spec.additions.sockets.iter())
                .map(|socket| socket.env_path.clone())
                .collect();
        }
        let Placement::Provider(placement) = &self.spec.placement else {
            return Ok(finished);
        };
        if !self.product {
            return Ok(finished);
        }
        self.stop_agent_processes()?;
        let line = CommandLine::default();
        let stage = Cell::new(None);
        let job = self.after_job(&line, &stage);
        self.after_commands(&job, "at its finish")?;
        if placement.outputs.is_empty() {
            return Ok(finished);
        }
        let id = &self.environment.environment.id;
        let (read, _) =
            (job.redact(id, &placement.outputs, &[])).map_err(|failure| self.failed(failure))?;
        finished.outputs = (placement.outputs.iter().zip(read))
            .filter_map(|(path, contents)| Some((path.clone(), contents?)))
            .collect();
        Ok(finished)
    }

    /// The job a save or a finish runs the after commands and the redaction with, there.
    fn after_job<'s>(
        &'s self,
        line: &'s CommandLine,
        stage: &'s Cell<Option<Stage>>,
    ) -> Job<'s, 'static> {
        Job {
            spec: &self.spec,
            provider: &self.provider,
            cli: self.cli,
            layout: &self.layout,
            env: self.env.clone(),
            line,
            tar: Vec::new(),
            session: None,
            mounts: None,
            outputs: Vec::new(),
            folder: &self.folder,
            cancel: &NO_CANCEL,
            setup_timeout: Duration::ZERO,
            start: self.start.clone(),
            check_start: false,
            carry: true,
            stage,
            notes: Arc::clone(&self.notes),
            lifetime: self.lifetime,
            after_as_agent: true,
            existing: None,
            agent_session: true,
        }
    }

    /// Runs the spec's after commands with `job`, as the agent's user, within the session's
    /// `timeout`; `when` says when, in a timeout's message.
    fn after_commands(&self, job: &Job<'_, '_>, when: &str) -> Result<(), Error> {
        if self.spec.after.is_empty() {
            return Ok(());
        }
        let id = &self.environment.environment.id;
        let deadline = Instant::now().checked_add(self.spec.timeout);
        match job.commands(Commands::After, id, deadline) {
            Ok(()) => Ok(()),
            Err(Ok(_)) => Err(Error::new(
                Kind::Timeout,
                format!(
                    "{}'s after commands ran past the session's timeout of {}s {when}",
                    self.cli.binary(),
                    self.spec.timeout.as_secs_f64()
                ),
            )),
            Err(Err(failure)) => Err(self.failed(failure)),
        }
    }

    /// The error a step's `failure` makes.
    fn failed(&self, failure: Failure) -> Error {
        match failure {
            Failure::Final(error) => error,
            Failure::Provider { doing, error, .. } => Error::new(
                Kind::Sandbox(error.kind),
                provider_message(self.cli, &doing, &error),
            ),
        }
    }

    /// Stops every process of the agent's user there ([`user::STOP_AGENT`]), such as what a
    /// Claude turn's process left running, so nothing it does on its own after its turn
    /// reaches the next. Only the step's exit code is read.
    pub(crate) fn stop_agent_processes(&self) -> Result<(), Error> {
        let name = self.cli.binary();
        let step = ExecRequest {
            argv: ["perl", "-e", user::STOP_AGENT, "--"]
                .into_iter()
                .map(String::from)
                .chain([user::AGENT_ID.to_string()])
                .collect(),
            cwd: Some("/".into()),
            env: step_env("stop-agent", BTreeMap::new()),
            timeout_seconds: step_seconds(),
            stdin: false,
        };
        let id = &self.environment.environment.id;
        // Bounded as eevee's own steps are: a provider that never answers fails it.
        let until = Instant::now() + Duration::from_secs(step_seconds());
        let ran = run_command(
            &self.provider,
            id,
            &step,
            Vec::new(),
            &|| false,
            Some(until),
            &mut None,
            |_, _| {},
        );
        let failed = |why: String| {
            Err(Error::new(
                Kind::Failed,
                format!("couldn't stop what {name} left running there: {why}"),
            ))
        };
        match ran {
            Ok(Command::Exited(0)) => Ok(()),
            Ok(Command::Exited(code)) => failed(format!("the step exited {code}")),
            Ok(Command::TimedOut | Command::Cancelled) => failed(format!(
                "the step didn't end within {} seconds",
                step_seconds()
            )),
            Err((step, error)) => Err(Error::new(
                Kind::Sandbox(error.kind),
                provider_message(
                    self.cli,
                    &format!("{step} the step that stops what the agent left running"),
                    &error,
                ),
            )),
        }
    }
}

/// The tar of the placement's mounts, to put in parts and unpack at `/`, or `None` without any;
/// refused over [`MOUNT_LIMIT`].
fn pack_mounts(placement: &ProviderPlacement) -> Result<Option<Vec<u8>>, Error> {
    if placement.mounts.is_empty() {
        return Ok(None);
    }
    let too_large = |size: u64| {
        refused(format!(
            "the run's mounts are at least {size} bytes as a tar, over the {MOUNT_LIMIT} bytes \
             (256 MiB) eevee puts of them"
        ))
    };
    let mut builder = tar::Builder::new(Vec::new());
    builder.follow_symlinks(false);
    for mount in &placement.mounts {
        full::append_mount(
            &mut builder,
            &mount.local,
            &mount.at,
            mount.read_only,
            MOUNT_LIMIT,
        )
        .map_err(|e| match full::too_large(&e) {
            Some(over) => too_large(over.size),
            None => Error::new(
                Kind::Failed,
                format!(
                    "can't pack the mount of {} at {} for the provider: {e}",
                    mount.local.display(),
                    mount.at.display()
                ),
            ),
        })?;
    }
    let tar = builder.into_inner().map_err(|e| {
        Error::new(
            Kind::Failed,
            format!("can't pack the mounts for the provider: {e}"),
        )
    })?;
    if tar.len() > MOUNT_LIMIT {
        return Err(too_large(tar.len() as u64));
    }
    Ok(Some(tar))
}

/// Writes `contents` to `path` whole (to a file of a random name beside it, then renamed, as the
/// session's archive is; removed when that fails), or removes `path` when there are none.
fn keep_output(path: &Path, contents: Option<&[u8]>) -> std::io::Result<()> {
    let Some(contents) = contents else {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(
        ".{}.partial",
        random_hex().map_err(std::io::Error::other)?
    ));
    let beside = PathBuf::from(beside);
    let written = std::fs::write(&beside, contents).and_then(|()| std::fs::rename(&beside, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written
}

/// Refuses a session's after commands and outputs it can't run or bring back: they run at each
/// save ([`SessionEnvironment::save_session`]), so only with session carry, or once, at its
/// finish, in the product's own environment ([`SessionEnvironment::finish`]); and the outputs need
/// a folder that exists to come back into ([`SessionCarry::outputs`]), each under a file name of
/// its own.
fn check_saved_outputs(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    name: &str,
) -> Result<(), Error> {
    let Some(carry) = &placement.session else {
        // In the product's own environment they come back once, at the session's finish.
        if placement.environment.is_some() {
            return Ok(());
        }
        if !placement.outputs.is_empty() || !spec.after.is_empty() {
            return Err(refused(format!(
                "{name}: a session on a provider runs its after commands and reads back its \
                 outputs at each save of its session, so they need session carry \
                 (ProviderPlacement::session), or the product's own environment \
                 (ProviderPlacement::environment), where they come back at Session::finish"
            )));
        }
        return Ok(());
    };
    if placement.outputs.is_empty() {
        return Ok(());
    }
    let Some(folder) = &carry.outputs else {
        return Err(refused(format!(
            "{name}: a session's outputs come back at each save into SessionCarry::outputs, \
             which names no folder"
        )));
    };
    if !folder.is_dir() {
        return Err(refused(format!(
            "{name}: the session's outputs can't come back into {}: it isn't a folder",
            folder.display()
        )));
    }
    // By name in lower case: a folder that ignores case, as macOS's do, holds Notes.md and
    // notes.md as one file.
    let mut names = std::collections::BTreeMap::new();
    for output in &placement.outputs {
        let Some(file) = output.file_name() else {
            return Err(refused(format!(
                "{name}: the session's output {} has no file name to come back under",
                output.display()
            )));
        };
        let file = file.to_string_lossy();
        if let Some(earlier) = names.insert(file.to_lowercase(), file.clone()) {
            let named = if earlier == file {
                format!("{file}, and each comes back under its file name")
            } else {
                format!(
                    "{earlier} and {file}, and each comes back under its file name, which a \
                     folder that ignores case holds as one"
                )
            };
            return Err(refused(format!(
                "{name}: two of the session's outputs are named {named}"
            )));
        }
    }
    Ok(())
}

/// Refuses what a provider run can't keep, before anything is created.
fn refuse(spec: &RunSpec, placement: &ProviderPlacement, cli: Cli) -> Result<(), Error> {
    let provider = &placement.provider;
    let name = cli.binary();
    if spec.profile.settings == Settings::User {
        return Err(refused(format!(
            "{name} can't keep settings: user on a provider: the user's settings, rules, MCP \
             servers, and plugins exist only on this machine; use settings: none"
        )));
    }
    let carried = placement.session.is_some();
    if spec.profile.keep_session && !carried {
        return Err(refused(format!(
            "{name} can't keep_session on a provider without session carry \
             (ProviderPlacement::session): its environment, and the session in it, is deleted \
             when the run ends"
        )));
    }
    if spec.resume.is_some() && !carried {
        return Err(refused(format!(
            "{name} can't resume on a provider without session carry \
             (ProviderPlacement::session): a new environment holds no session"
        )));
    }
    if carried && cli.session_paths().is_none() {
        return Err(refused(format!(
            "{name} can't carry a session on a provider: eevee doesn't know its session store"
        )));
    }
    if spec.additions.env.contains_key(cli.secret()) {
        return Err(refused(format!(
            "additions.env sets {}, which the provider sets from {name}'s login secret",
            cli.secret()
        )));
    }
    refuse_secrets(spec, placement, cli)?;
    let capabilities = provider.capabilities();
    if !capabilities.network_allowlist {
        return Err(refused(format!(
            "the provider has no network allowlist, so it can't keep {name} to its hosts"
        )));
    }
    let lifetime = lifetime_seconds(spec, placement.setup_timeout);
    if lifetime > capabilities.max_lifetime_seconds {
        return Err(refused(format!(
            "{name}'s environment would live {lifetime} seconds (its setup_timeout of {} \
             seconds and the run's timeout of {} seconds, plus {LIFETIME_GRACE_SECONDS}), over \
             the provider's longest lifetime of {} seconds",
            whole_seconds(placement.setup_timeout),
            whole_seconds(spec.timeout),
            capabilities.max_lifetime_seconds
        )));
    }
    if reads_stdin(cli) && !capabilities.stdin {
        return Err(refused(format!(
            "the provider can't give a command stdin, where {name} reads its prompt"
        )));
    }
    if !spec.additions.sockets.is_empty() && !capabilities.stdin {
        return Err(refused(
            "the provider can't give a command stdin, which a socket bridge's relay reads".into(),
        ));
    }
    if placement.from_snapshot.is_some() && !capabilities.snapshots {
        return Err(refused(
            "the provider has no snapshots, so it can't create the run's environment from one"
                .into(),
        ));
    }
    Ok(())
}

/// Refuses the placement's other secrets (`ProviderPlacement::secrets`) that the provider couldn't
/// give, or that would take a variable the run sets: a name that isn't a variable's, the CLI's
/// own login, a name given twice, and one `additions.env` sets. [`secrets_clash`] refuses those
/// eevee's own variables set, once they are known.
fn refuse_secrets(spec: &RunSpec, placement: &ProviderPlacement, cli: Cli) -> Result<(), Error> {
    let name = cli.binary();
    let mut seen = std::collections::BTreeSet::new();
    for secret in &placement.secrets {
        if !variable_name(secret) {
            return Err(refused(format!(
                "placement.secrets: {secret:?} isn't a variable name (letters, digits, and `_`, \
                 not starting with a digit), which the provider gives it as"
            )));
        }
        if secret == cli.secret() {
            return Err(refused(format!(
                "placement.secrets names {secret}, {name}'s login secret, which the run names \
                 already"
            )));
        }
        if !seen.insert(secret.as_str()) {
            return Err(refused(format!("placement.secrets names {secret} twice")));
        }
        if spec.additions.env.contains_key(secret) {
            return Err(refused(format!(
                "additions.env sets {secret}, which the provider sets from the secret \
                 placement.secrets names"
            )));
        }
    }
    Ok(())
}

/// Refuses a secret of the placement's (`ProviderPlacement::secrets`) that one of the CLI's
/// variables there, `env`, would set, such as `HOME` or the dead proxy's: the provider refuses a
/// command's variable that names a secret.
fn secrets_clash(
    env: &BTreeMap<String, String>,
    placement: &ProviderPlacement,
    cli: Cli,
) -> Result<(), Error> {
    match placement
        .secrets
        .iter()
        .find(|secret| env.contains_key(*secret))
    {
        Some(secret) => Err(refused(format!(
            "placement.secrets names {secret}, a variable eevee sets for {}'s commands there",
            cli.binary()
        ))),
        None => Ok(()),
    }
}

/// Whether `name` is a variable's name: ASCII letters, digits, and `_`, not starting with a
/// digit.
fn variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The secrets whose values the redaction replaces, as its `<secret>` argument takes them: the
/// CLI's login, then the placement's other secrets (`ProviderPlacement::secrets`), each after a
/// comma. Only names: the values stay in the environment.
fn redacted_secrets(cli: Cli, spec: &RunSpec) -> String {
    let mut names = cli.secret().to_string();
    if let Placement::Provider(placement) = &spec.placement {
        for secret in &placement.secrets {
            names.push(',');
            names.push_str(secret);
        }
    }
    names
}

/// How long the run's environment may live: its setup timeout and its timeout, each in whole
/// seconds, plus 5 minutes.
fn lifetime_seconds(spec: &RunSpec, setup_timeout: Duration) -> u64 {
    whole_seconds(setup_timeout)
        .saturating_add(whole_seconds(spec.timeout))
        .saturating_add(LIFETIME_GRACE_SECONDS)
}

/// `duration` in whole seconds, rounded up.
fn whole_seconds(duration: Duration) -> u64 {
    duration.as_secs_f64().ceil() as u64
}

/// Whether the CLI's stdout and stderr go to files there, read back only through the redaction:
/// at every level with tools; for Codex at `none` too, whose sandboxed shell tool still runs
/// commands that could find the login outside its own environment; and for any run with
/// `extra_args_unchecked`, which could turn a CLI's tools back on. Claude, Cursor, and Devin
/// have no working tools at `none` with only eevee's own flags, so their output streams back.
fn through_files(cli: Cli, spec: &RunSpec) -> bool {
    let unchecked = match &spec.agent {
        Agent::Claude { options, .. } => &options.extra_args_unchecked,
        Agent::Codex { options, .. } => &options.extra_args_unchecked,
        Agent::Devin { options, .. } => &options.extra_args_unchecked,
        Agent::Cursor { options, .. } => &options.extra_args_unchecked,
        _ => return true,
    };
    spec.profile.level != Level::None || cli == Cli::Codex || !unchecked.is_empty()
}

/// Whether the CLI reads its prompt on stdin; Devin's is a file.
fn reads_stdin(cli: Cli) -> bool {
    cli != Cli::Devin
}

/// The CLI's name in a label and the run's messages.
fn job_name(cli: Cli) -> &'static str {
    match cli {
        Cli::Claude => "claude",
        Cli::Codex => "codex",
        Cli::Devin => "devin",
        Cli::Cursor => "cursor",
    }
}

/// [`crate::once::environment_request`]: the request [`create_request`] makes for a run from a
/// snapshot, whose workdir is the snapshot's folder whatever the run's layout.
pub(crate) fn environment_request(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    cli: Cli,
    lifetime: u64,
) -> Result<CreateRequest, Error> {
    refuse_secrets(spec, placement, cli)?;
    create_request(spec, placement, cli, &Layout::new(false)?, lifetime)
}

/// The create request: the placement's image and resources, the CLI's hosts (Devin's from the
/// user's own login, which names its servers) and the spec's, the CLI's secret and the
/// placement's others, and the caller's
/// labels with `job` when they have none; living `lifetime` seconds.
fn create_request(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    cli: Cli,
    layout: &Layout,
    lifetime: u64,
) -> Result<CreateRequest, Error> {
    let mut hosts = cli.hosts(&user_home_in(&parent_of(spec)))?;
    for host in &spec.additions.hosts {
        if !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    let mut labels = placement.labels.clone();
    labels
        .entry("job".into())
        .or_insert_with(|| job_name(cli).into());
    // A snapshot is restored into the environment's workdir, so its files keep the paths they
    // had in the setup environment; the CLI starts in the run's own, or in `start_in`.
    let workdir = match placement.from_snapshot {
        Some(_) => SNAPSHOT_FOLDER.to_string(),
        None => path_text(&layout.workdir()),
    };
    Ok(CreateRequest {
        definition: EnvironmentDefinition {
            image: placement.image.clone(),
            install: None,
            workdir,
            resources: Resources {
                cpu: placement.cpu.clone(),
                memory: placement.memory.clone(),
            },
            lifetime_seconds: lifetime,
            network: Network::Allow { hosts },
            secrets: std::iter::once(cli.secret().to_string())
                .chain(placement.secrets.iter().cloned())
                .collect(),
            services: None,
        },
        labels,
        idempotency_key: idempotency_key(),
        from_snapshot: placement.from_snapshot.clone().map(SnapshotId),
    })
}

/// The CLI's environment there: its home (and Codex's own), the dead proxy for `network`
/// ([`Network::dead_proxy`]), the spec's additions, then what its command line sets. Nothing of this
/// machine's: the image's `PATH` and locale apply.
fn environment(
    spec: &RunSpec,
    cli: Cli,
    layout: &Layout,
    line: &CommandLine,
    network: &Network,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), path_text(&layout.home(cli)));
    if cli == Cli::Codex {
        env.insert("CODEX_HOME".to_string(), path_text(&layout.home_root()));
    }
    let own_proxy = (spec.additions.env.keys())
        .chain(line.env.keys())
        .any(|key| PROXY_VARIABLES.contains(&key.to_ascii_lowercase().as_str()));
    if !own_proxy {
        env.extend(network.dead_proxy());
    }
    env.extend(spec.additions.env.clone());
    env.extend(line.env.clone());
    env
}

/// The variables, lowercased, that name a proxy: one in `additions.env` or the command line's
/// means the product chose its own, and eevee sets none of [`Network::dead_proxy`]'s.
const PROXY_VARIABLES: [&str; 4] = ["https_proxy", "http_proxy", "no_proxy", "all_proxy"];

/// Where a run's files go in its environment, under `/tmp/eevee-run-<random>`, or for a run
/// that carries its session `/tmp/eevee-run-session` ([`SESSION_ROOT`]).
struct Layout {
    root: PathBuf,
}

/// The run's folder of a run that carries its session, the same in every run: a session
/// records its home and working folder by their absolute paths (Claude's project folder is
/// named after the working folder; Codex's rollout and Devin's store record it), and the next
/// run's CLI, in a new environment, looks for them there. Each environment is fresh, so no
/// other run's folder is there.
const SESSION_ROOT: &str = "session";

/// Unpacks a tar put in parts at `$1` in the folder `$2`, both relative to `/`, where it runs,
/// keeping each entry's mode but not its owner, as a provider's `put` does, then removes the
/// parts. Run as `sh -c UNPACK_PARTS sh <parts> <folder>`; exits non-zero, having unpacked what
/// it could, when the first part is missing or `tar` fails, as it does on a stream cut short.
/// The tars are eevee's own ([`Job::put_in_parts`]): the placement's mounts ([`pack_mounts`]),
/// and a restored session's files, which [`session::restore`] checked here: only folders and
/// plain files under the CLI's session paths.
const UNPACK_PARTS: &str =
    r#"[ -f "$1/part-0000" ] && cat "$1"/part-* | tar -x -p -o -f - -C "$2" && rm -rf "$1""#;

/// The workdir of a run that carries its session ([`SESSION_ROOT`]'s `work/`), the same in every
/// run: where its CLI starts unless the placement's `start_in` names a folder of the snapshot
/// (`crate::archive::RunsIn::Provider`).
pub(crate) fn carried_workdir() -> PathBuf {
    PathBuf::from(format!("{ROOT_PREFIX}{SESSION_ROOT}")).join("work")
}

impl Layout {
    /// A run's layout: at a random folder, or with `carry` at [`SESSION_ROOT`].
    fn new(carry: bool) -> Result<Layout, Error> {
        let name = match carry {
            true => SESSION_ROOT.to_string(),
            false => random_hex()?,
        };
        Ok(Layout {
            root: PathBuf::from(format!("{ROOT_PREFIX}{name}")),
        })
    }

    fn workdir(&self) -> PathBuf {
        self.root.join("work")
    }

    /// The run's folder there.
    fn folder(&self) -> PathBuf {
        self.root.join("run")
    }

    /// The run's own home: Codex's `CODEX_HOME`, holding its login, for Codex.
    fn home_root(&self) -> PathBuf {
        self.root.join("home")
    }

    /// The run's `HOME`: for Codex a folder inside its own home, as on this machine, so a command
    /// reading `$HOME` doesn't find the login there.
    fn home(&self, cli: Cli) -> PathBuf {
        match cli {
            Cli::Codex => self.home_root().join("home"),
            _ => self.home_root(),
        }
    }

    /// Where the CLI's login file is written, relative to `/`: Codex's `auth.json` in its own
    /// home, Devin's credentials in its home; `None` for Claude and Cursor, whose login is their
    /// variable.
    fn login_file(&self, cli: Cli) -> Option<PathBuf> {
        cli.login_file().map(|file| self.home_root().join(file))
    }

    /// The CLI's session paths there ([`Cli::session_paths`]), in its own home.
    fn session_paths(&self, cli: Cli) -> Vec<PathBuf> {
        (cli.session_paths().unwrap_or_default().iter())
            .map(|session| self.home_root().join(session.path))
            .collect()
    }

    /// A tar of the run's files, to put at the root: the local workdir's contents as `work/`, the
    /// placement's read-only inputs among them by their modes ([`full::append_workdir`]), the
    /// run's folder and home, and the files the CLI's command line names, each at its path
    /// relative to the root. Links are kept as links, never followed. Refused once it would
    /// pass the contract's 64 MiB for one put, before the file that would pass it is read. A
    /// restored session goes in a tar of its own ([`Layout::pack_session`]).
    fn pack(
        &self,
        spec: &RunSpec,
        placement: &ProviderPlacement,
        cli: Cli,
        line: &CommandLine,
    ) -> Result<Vec<u8>, Error> {
        let too_large = |size: u64| {
            refused(format!(
                "the run's files are at least {size} bytes as a tar, over the contract's limit \
                 of 64 MiB ({PUT_LIMIT} bytes) for one put: the workdir {} is too large to put",
                spec.workdir.display()
            ))
        };
        let failed = |e: std::io::Error| match full::too_large(&e) {
            Some(over) => too_large(over.size),
            None => Error::new(
                Kind::Failed,
                format!(
                    "can't pack the workdir {} for the provider: {e}",
                    spec.workdir.display()
                ),
            ),
        };
        let mut builder = tar::Builder::new(Vec::new());
        builder.follow_symlinks(false);
        full::append_workdir(&mut builder, &spec.workdir, &placement.read_only, PUT_LIMIT)
            .map_err(failed)?;
        let mut folders = vec![self.folder(), self.home_root(), self.home(cli)];
        let mut files = Vec::new();
        for (path, contents) in &line.files {
            let relative = path.strip_prefix(&self.root).map_err(|_| {
                Error::new(
                    Kind::Failed,
                    format!(
                        "{} isn't in the run's folder {}",
                        path.display(),
                        self.root.display()
                    ),
                )
            })?;
            for ancestor in path.ancestors().skip(1) {
                if ancestor == self.root {
                    break;
                }
                folders.push(ancestor.to_path_buf());
            }
            files.push((relative.to_path_buf(), contents));
        }
        // Each folder's own folders above it, up to the root.
        let above: Vec<PathBuf> = (folders.iter())
            .flat_map(|folder| {
                (folder.ancestors().skip(1)).take_while(|ancestor| {
                    *ancestor != self.root && ancestor.starts_with(&self.root)
                })
            })
            .map(Path::to_path_buf)
            .collect();
        folders.extend(above);
        folders.sort();
        folders.dedup();
        for folder in folders {
            let relative = folder.strip_prefix(&self.root).expect("under the root");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o700);
            header.set_size(0);
            header.set_mtime(now_seconds());
            builder
                .append_data(&mut header, relative, std::io::empty())
                .map_err(failed)?;
        }
        for (relative, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o600);
            header.set_size(contents.len() as u64);
            header.set_mtime(now_seconds());
            builder
                .append_data(&mut header, relative, contents.as_slice())
                .map_err(failed)?;
        }
        let tar = builder.into_inner().map_err(failed)?;
        if tar.len() > PUT_LIMIT {
            return Err(too_large(tar.len() as u64));
        }
        Ok(tar)
    }

    /// The tar of the `restored` session's files in the run's home, relative to the root, or
    /// `None` without any: put in parts, as it may pass one put's 64 MiB, and unpacked there
    /// ([`UNPACK_PARTS`]).
    fn pack_session(&self, restored: &[SessionFile]) -> Result<Option<Vec<u8>>, Error> {
        if restored.is_empty() {
            return Ok(None);
        }
        let home = self.home_root();
        let home = home.strip_prefix(&self.root).expect("under the root");
        let tar = session::put_tar(restored, home, now_seconds()).map_err(|e| {
            Error::new(
                Kind::Failed,
                format!("can't pack the restored session for the provider: {e}"),
            )
        })?;
        Ok(Some(tar))
    }
}

/// What every attempt of one run shares; its environment holds its cancel, `'c`, once open.
struct Job<'a, 'c> {
    spec: &'a RunSpec,
    /// Shared with a create given up on, which deletes its environment once its id comes.
    provider: &'a Arc<Provider>,
    cli: Cli,
    layout: &'a Layout,
    /// The CLI's environment.
    env: BTreeMap<String, String>,
    line: &'a CommandLine,
    tar: Vec<u8>,
    /// The tar of the restored session's files ([`session::put_tar`]), put in parts after the
    /// run's files and mounts and unpacked at the root ([`UNPACK_PARTS`]); `None` without any.
    session: Option<Vec<u8>>,
    /// The tar of the placement's mounts ([`pack_mounts`]), put in parts after the run's files
    /// and unpacked at `/` ([`UNPACK_PARTS`]); `None` without any.
    mounts: Option<Vec<u8>>,
    /// The placement's own outputs, besides the command line's.
    outputs: Vec<PathBuf>,
    /// The run's folder on this machine.
    folder: &'a Path,
    cancel: &'c AtomicBool,
    /// The placement's setup timeout, which the steps before the CLI's command share.
    setup_timeout: Duration,
    /// Where the CLI starts and the before commands and services run: the placement's
    /// `start_in`, else the run's own workdir.
    start: PathBuf,
    /// Whether the start folder is the placement's, in the snapshot, which eevee checks there
    /// before the CLI starts ([`START_CHECK`]), as it does the run's own workdir after before
    /// commands.
    check_start: bool,
    /// Whether the run carries its CLI's session ([`ProviderPlacement::session`]), read back
    /// whole once the CLI has exited.
    carry: bool,
    /// The part of the run going on, for the stage of an error ([`Error::stage`]): `None` until
    /// the first attempt starts.
    stage: &'a Cell<Option<Stage>>,
    /// Where the run's notes go.
    notes: Notes,
    /// How long its environment lives, in seconds.
    lifetime: u64,
    /// Whether the after commands run as the session's agent's user ([`AFTER_AS_AGENT`]), as a
    /// session's do at each save, rather than as eevee's steps' user.
    after_as_agent: bool,
    /// The product's environment the run uses instead of creating one
    /// ([`ProviderPlacement::environment`]).
    existing: Option<EnvironmentId>,
    /// Whether the CLI runs as a session's agent ([`SessionEnvironment::open`]) rather than as
    /// `run_once`'s, which for Claude changes what loads ([`project_names`]).
    agent_session: bool,
}

/// Why an attempt has no outcome.
enum Failure {
    /// A provider's error; `doing` says what eevee couldn't do, `exited` is the CLI's exit
    /// status when it had exited by then, and `cli_started` whether the CLI's command had been
    /// started, after which it is never retried.
    Provider {
        doing: String,
        error: SandboxError,
        exited: Option<ExitStatus>,
        cli_started: bool,
    },
    /// A failure no retry helps, such as a redaction that fails.
    Final(Error),
}

/// An attempt that ran to an end, each output file the redaction read, by its path in the
/// environment (its redacted contents, or `None` when it was missing), the `env_path` of
/// each socket bridge that broke before the CLI ended, and, for a run that carries its session
/// and whose CLI exited, the session's files, read back whole.
type Attempted = (
    Ran,
    BTreeMap<PathBuf, Option<Vec<u8>>>,
    Vec<String>,
    Option<Vec<SessionFile>>,
);

/// The run's services' commands ([`SERVICE`]), cancelled when dropped, just before the
/// environment's delete, which ends whatever is left. A cancel goes out on a thread of its own,
/// so the drop waits until each has gone out, for at most [`UNSENT_CANCEL_GRACE`], so that the
/// delete goes out after them.
struct Services(Vec<Arc<Running>>);

impl Drop for Services {
    fn drop(&mut self) {
        for service in &self.0 {
            let _ = service.cancel();
        }
        let since = Instant::now();
        while !self.0.iter().all(|service| service.cancel_sent())
            && since.elapsed() < UNSENT_CANCEL_GRACE
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Where an environment's notes go, each the text of an [`Event::Status`]: the run's events,
/// or a session's.
pub(crate) type Notes = Arc<dyn Fn(String) + Send + Sync>;

/// An environment set up for its CLI ([`Job::open`]): dropping it cancels the services'
/// commands, stops the socket bridges, then deletes the environment.
pub(crate) struct OpenEnvironment<'a> {
    services: Services,
    bridges: Option<Bridges>,
    environment: Environment<'a>,
}

/// An environment, deleted when dropped, on every path, a panic included. A provider that can't
/// delete it, such as one that died, leaves it until its lifetime ends; the run says so in an
/// [`Event::Status`], and its labels let a product find it with `list`. A run that its cancel
/// or its timeout ended, or whose prompt the provider stopped reading (`hurry`), waits at most
/// [`delete_wait`] for the delete, which then goes on after the run, as when the provider's
/// stdin is still taking a message it paused reading; a cancel or a timeout that comes while
/// the drop waits for the delete does the same, [`delete_wait`] from when it came, as does a
/// delete the provider answers with a passing error, whose retries go on after the run.
struct Environment<'a> {
    provider: Arc<Provider>,
    id: EnvironmentId,
    notes: Notes,
    cancel: &'a AtomicBool,
    /// When the run's time is up: its setup's, then, once the CLI's command starts, the CLI's.
    deadline: std::cell::Cell<Option<Instant>>,
    /// Set when the provider stopped reading the run's messages: the delete waits as after a
    /// cancel.
    hurry: std::cell::Cell<bool>,
    /// For the product's own environment ([`ProviderPlacement::environment`]), what goes in place
    /// of the delete, relative to `/`: the run's folder and the run's outputs outside it.
    kept: Option<Vec<String>>,
}

impl Drop for Environment<'_> {
    fn drop(&mut self) {
        if let Some(kept) = &self.kept {
            self.clear(kept);
            return;
        }
        let (send, deleted) = mpsc::channel();
        // Set once the provider asked for the delete to be tried again.
        let retrying = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let (provider, id) = (Arc::clone(&self.provider), self.id.clone());
            let retrying = Arc::clone(&retrying);
            move || {
                let _ = send.send(delete(&provider, &id, &retrying));
            }
        });
        let stopped = || {
            self.hurry.get()
                || retrying.load(Ordering::SeqCst)
                || self.cancel.load(Ordering::SeqCst)
                || self
                    .deadline
                    .get()
                    .is_some_and(|deadline| Instant::now() >= deadline)
        };
        // Until the run is stopped, the client's deadline for the delete bounds the wait; once
        // its cancel or its timeout comes, even mid-delete, or the provider asks for the delete
        // to be tried again, which may be minutes off, it waits at most delete_wait() more.
        let mut limit: Option<Instant> = None;
        let deleted = loop {
            let now = Instant::now();
            if limit.is_none() && stopped() {
                limit = Some(now + delete_wait());
            }
            let wait = limit.map_or(POLL, |limit| limit.saturating_duration_since(now).min(POLL));
            match deleted.recv_timeout(wait) {
                Err(mpsc::RecvTimeoutError::Timeout)
                    if limit.is_some_and(|limit| Instant::now() >= limit) =>
                {
                    break Err(mpsc::RecvTimeoutError::Timeout);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                answered => break answered,
            }
        };
        let id = &self.id.0;
        let text = match deleted {
            Ok(Ok(())) => return,
            Ok(Err(error)) => format!("couldn't delete environment {id}: {}", error.kind),
            Err(mpsc::RecvTimeoutError::Timeout) => format!(
                "still deleting environment {id} after {}s; the delete goes on after the run",
                delete_wait().as_secs_f64()
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                format!("couldn't delete environment {id}: {}", ErrorKind::Provider)
            }
        };
        (self.notes)(text);
    }
}

impl Environment<'_> {
    /// In the product's own environment, which stays, removes `paths` (relative to `/`), the run's
    /// folder, the login's file with it, and its outputs, on a thread of its own, waiting as the
    /// delete does:
    /// within [`CLEAR_WAIT`], and at most [`delete_wait`] more once the run is stopped or the
    /// provider stopped reading its messages; a failure, or a wait given up on, is noted.
    fn clear(&self, paths: &[String]) {
        let mut argv = ["rm", "-rf", "--"].map(String::from).to_vec();
        argv.extend(paths.iter().cloned());
        let request = ExecRequest {
            argv,
            cwd: Some("/".into()),
            env: step_env("clear", BTreeMap::new()),
            timeout_seconds: CLEAR_WAIT.as_secs(),
            stdin: false,
        };
        let (send, cleared) = mpsc::channel();
        let given_up = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let (provider, id) = (Arc::clone(&self.provider), self.id.clone());
            let given_up = Arc::clone(&given_up);
            move || {
                // Passing errors are retried, as the delete's are.
                let mut attempt = 0;
                let ran = loop {
                    let ran = provider.exec(&id, &request, &mut |_, _| {}, &|| {
                        given_up.load(Ordering::SeqCst)
                    });
                    let wait = match &ran {
                        Err(error) => retry_wait(&provider, error, attempt),
                        Ok(_) => None,
                    };
                    match wait {
                        Some(wait) if !given_up.load(Ordering::SeqCst) => {
                            std::thread::sleep(wait);
                            attempt += 1;
                        }
                        _ => break ran,
                    }
                };
                let _ = send.send(ran);
            }
        });
        let stopped = || {
            self.hurry.get()
                || self.cancel.load(Ordering::SeqCst)
                || self
                    .deadline
                    .get()
                    .is_some_and(|deadline| Instant::now() >= deadline)
        };
        let mut limit = Instant::now() + CLEAR_WAIT;
        let mut hurried = false;
        let ran = loop {
            let now = Instant::now();
            if !hurried && stopped() {
                hurried = true;
                limit = limit.min(now + delete_wait());
            }
            match cleared.recv_timeout(limit.saturating_duration_since(now).min(POLL)) {
                Ok(ran) => break Some(ran),
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= limit => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
            }
        };
        let id = &self.id.0;
        let text = match ran {
            Some(Ok(0)) => return,
            Some(Ok(code)) => {
                format!("couldn't remove the run's folder in environment {id}: rm exited {code}")
            }
            Some(Err(error)) => {
                format!(
                    "couldn't remove the run's folder in environment {id}: {}",
                    error.kind
                )
            }
            None => {
                given_up.store(true, Ordering::SeqCst);
                format!(
                    "gave up removing the run's folder and outputs in environment {id}; they \
                     go with the environment, and a later run there refuses an output left \
                     outside the snapshot's folder"
                )
            }
        };
        (self.notes)(text);
    }
}

/// How long removing the run's folder from the product's own environment may take.
const CLEAR_WAIT: Duration = Duration::from_secs(60);

/// Deletes the environment `id`, retrying a passing error (`no_response`, `quota`) as the steps
/// before the CLI are: up to [`RETRIES`] times, after [`BACKOFF`], doubling, or the provider's
/// `retry_after_seconds`, whichever is longer; not when that is over [`MAX_RETRY_WAIT`], nor
/// once the provider's connection has closed. A retry's `not_found` means an earlier delete the
/// provider didn't answer went through. `retrying` is set before the first retry's wait.
fn delete(
    provider: &Provider,
    id: &EnvironmentId,
    retrying: &AtomicBool,
) -> Result<(), SandboxError> {
    let mut attempt = 0;
    loop {
        let error = match provider.delete(id) {
            Ok(()) => return Ok(()),
            Err(error) if attempt > 0 && error.kind == ErrorKind::NotFound => return Ok(()),
            Err(error) => error,
        };
        let wait = (BACKOFF * 2u32.pow(attempt))
            .max(Duration::from_secs(error.retry_after_seconds.unwrap_or(0)));
        let passing = matches!(error.kind, ErrorKind::NoResponse | ErrorKind::Quota);
        if !passing || attempt >= RETRIES || wait > MAX_RETRY_WAIT || provider.is_closed() {
            return Err(error);
        }
        retrying.store(true, Ordering::SeqCst);
        std::thread::sleep(wait);
        attempt += 1;
    }
}

/// How long to wait before attempt `attempt + 1` (counting from 0) after the provider's
/// `error` on a step before the CLI's command started: 1, 2, then 4 seconds, or the provider's
/// `retry_after_seconds` when longer. `None` when it isn't retried: an error that isn't passing
/// (`no_response`, `quota`), after [`RETRIES`] retries, a wait over [`MAX_RETRY_WAIT`], or a
/// provider whose connection closed, as when its process exited, which fails every later call
/// before sending it.
fn retry_wait(provider: &Provider, error: &SandboxError, attempt: u32) -> Option<Duration> {
    let wait = (BACKOFF * 2u32.pow(attempt))
        .max(Duration::from_secs(error.retry_after_seconds.unwrap_or(0)));
    let passing = matches!(error.kind, ErrorKind::NoResponse | ErrorKind::Quota);
    let closed = provider.is_closed();
    (passing && !closed && attempt < RETRIES && wait <= MAX_RETRY_WAIT).then_some(wait)
}

/// The [`Event::Status`] text before a retry ([`retry_wait`]).
fn retrying(cli: Cli, doing: &str, error: &SandboxError, attempt: u32, wait: Duration) -> String {
    format!(
        "retrying: {}: {} couldn't {doing} on the provider, before it started; attempt {} of \
         {} in {}s",
        error.kind,
        cli.binary(),
        attempt + 2,
        RETRIES + 1,
        wait.as_secs_f64()
    )
}

impl<'c> Job<'_, 'c> {
    /// One attempt: create, login, put, run, redact; the environment is deleted when it returns.
    /// The steps before the CLI's command get until `deadline`, when the run's setup time is up,
    /// and the CLI's command the run's timeout from its start. `created` says whether an
    /// environment was made.
    fn attempt(
        &self,
        request: &CreateRequest,
        stdin: &str,
        shared: &Arc<Mutex<Shared>>,
        stderr_file: File,
        deadline: Option<Instant>,
        created: &mut bool,
    ) -> Result<Attempted, Failure> {
        let ended = |ended| Ok((self.ran(shared, ended), BTreeMap::new(), Vec::new(), None));
        // The setup ran out of its time before the CLI started.
        let late = || Err(Failure::Final(self.setup_timed_out()));
        if self.cancelled() {
            return ended(Ended::Cancelled);
        }
        let opened = match self.open(request, deadline, created) {
            Ok(opened) => opened,
            Err(Ok(Ended::TimedOut)) => return late(),
            Err(Ok(how)) => return ended(how),
            Err(Err(failure)) => return Err(failure),
        };
        // Bound in this order, so an early return drops the services, the bridges, then the
        // environment, as the open environment does.
        let OpenEnvironment {
            environment,
            bridges,
            services,
        } = opened;
        let id = &environment.id;

        // The CLI, its output written to files there ([`through_files`]), else streamed back.
        // A CLI whose login is the file the login step wrote runs with the secret's variable
        // unset, so no command it runs finds the login in its own environment.
        let to_files = through_files(self.cli, self.spec);
        let unset = self.cli.login_script().is_some();
        let folder = self.layout.folder();
        let (stdout_path, stderr_path) = (folder.join(STDOUT_FILE), folder.join(STDERR_FILE));
        let shell = |script: &str| ["sh", "-c", script, "sh"].map(String::from).to_vec();
        let mut argv: Vec<String> = match (to_files, unset) {
            (false, false) => Vec::new(),
            (false, true) => [shell(UNSET), vec![self.cli.secret().into()]].concat(),
            (true, _) => {
                let mut argv = shell(if unset { WRAPPER_UNSET } else { WRAPPER });
                argv.extend([
                    relative(&stdout_path),
                    relative(&stderr_path),
                    relative(&self.start),
                ]);
                if unset {
                    argv.push(self.cli.secret().into());
                }
                argv
            }
        };
        argv.push(self.cli.binary().to_string());
        argv.extend(self.line.args.iter().cloned());
        let cwd = match to_files {
            false => path_text(&self.start),
            true => "/".to_string(),
        };
        // The CLI's command has the run's whole timeout, from now: the setup had its own.
        self.stage.set(Some(Stage::Cli));
        environment
            .deadline
            .set(Instant::now().checked_add(self.spec.timeout));
        let run = ExecRequest {
            argv,
            cwd: Some(cwd),
            env: self.env.clone(),
            // No longer than the environment lives, which bounds a run with no deadline.
            timeout_seconds: whole_seconds(self.spec.timeout).clamp(1, self.lifetime()),
            stdin: reads_stdin(self.cli),
        };
        let sink = Arc::new(Mutex::new(Sink {
            shared: Arc::clone(shared),
            pending: Vec::new(),
            stderr_file,
            stderr: Vec::new(),
            dropped: 0,
            ended: false,
        }));
        // Whether the CLI's prompt is still going out once the CLI has ended.
        let mut behind = None;
        let command = {
            let sink = Arc::clone(&sink);
            self.command(
                id,
                &run,
                stdin.as_bytes().to_vec(),
                None,
                &mut behind,
                move |stream, data| {
                    let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
                    match (to_files, stream) {
                        // Then the CLI's output goes to its files, read only through the redaction: anything that comes back on the command itself, such as what an
                        // agent wrote into a daemon's pipes, is never read, only counted.
                        (true, _) => sink.dropped += data.len(),
                        (false, Stream::Stdout) => sink.stdout(&data),
                        (false, Stream::Stderr) => sink.stderr(&data),
                    }
                },
            )
        };
        // A relay that ended early, or broke the protocol, ended every bridge.
        let mut bridges_failed = Vec::new();
        if let Some(bridges) = bridges
            && let Some(why) = bridges.stop()
        {
            bridges_failed = (self.spec.additions.sockets.iter())
                .map(|socket| socket.env_path.clone())
                .collect();
            lock(shared).send(Event::Status {
                text: format!(
                    "the socket bridges ended before {} did: {why}; connections through them \
                     failed from then on",
                    self.cli.binary()
                ),
            });
        }
        let mut ended = match command {
            Ok(Command::Exited(code)) => Ended::Exited(exit_status(code)),
            Ok(Command::TimedOut) => Ended::TimedOut,
            Ok(Command::Cancelled) => Ended::Cancelled,
            Err((step, error)) => {
                return Err(Failure::Provider {
                    doing: format!("{step} the CLI"),
                    error,
                    exited: None,
                    // A start that failed never reached the provider whole: no command ran.
                    cli_started: step != "start",
                });
            }
        };
        // The after commands, once the CLI has exited, within what is left of its time; what
        // they write is read back with its output below.
        if matches!(ended, Ended::Exited(_)) && !self.spec.after.is_empty() {
            self.stage.set(Some(Stage::Readback));
            match self.commands(Commands::After, id, environment.deadline.get()) {
                Ok(()) => {}
                // The CLI ended in time: the after commands are what ran out of it.
                Err(Ok(Ended::TimedOut)) => {
                    return Err(Failure::Final(Error::new(
                        Kind::Timeout,
                        format!(
                            "{}'s after commands ran past the run's timeout of {}s, which they \
                             share with it",
                            self.cli.binary(),
                            self.spec.timeout.as_secs_f64()
                        ),
                    )));
                }
                Err(Ok(how)) => ended = how,
                Err(Err(failure)) => return Err(failure),
            }
        }

        // Everything the CLI left comes back through the redaction, after any end but a cancel.
        let mut files: Vec<PathBuf> = Vec::new();
        if to_files {
            files.extend([stdout_path.clone(), stderr_path.clone()]);
        }
        files.extend(self.line.outputs.iter().cloned());
        files.extend(self.outputs.iter().cloned());
        // The CLI's session, once it exited, after the after commands.
        let trees = match (self.carry, &ended) {
            (true, Ended::Exited(_)) => self.layout.session_paths(self.cli),
            _ => Vec::new(),
        };
        let mut outputs = BTreeMap::new();
        let mut carried = None;
        let exited = match &ended {
            Ended::Exited(status) => Some(*status),
            Ended::TimedOut | Ended::Cancelled => None,
        };
        // A prompt the provider stopped reading partway is still going out, and the redaction
        // would wait behind it: the output can't be read back, and the environment is deleted
        // without waiting long, as the provider isn't reading.
        let stuck = behind.as_ref().is_some_and(StdinBehind::going_out);
        if stuck {
            environment.hurry.set(true);
        }
        if !(files.is_empty() && trees.is_empty()) && !matches!(ended, Ended::Cancelled) {
            self.stage.set(Some(Stage::Readback));
            let read = match stuck {
                true => Err(Failure::Final(Error::new(
                    Kind::Unreadable,
                    format!(
                        "{}'s output couldn't be read back: the provider stopped reading its \
                         prompt partway, and the rest is still going out",
                        self.cli.binary()
                    ),
                ))),
                false => self.redact(id, &files, &trees),
            };
            match read {
                Ok((read, read_trees)) => {
                    outputs = files.into_iter().zip(read).collect();
                    if !trees.is_empty() {
                        carried = Some(self.session_files(read_trees)?);
                    }
                }
                // A run that already timed out keeps its timeout.
                Err(_) if matches!(ended, Ended::TimedOut) => {}
                Err(_) if self.cancelled() => {
                    return Ok((
                        self.ran(shared, Ended::Cancelled),
                        outputs,
                        bridges_failed,
                        None,
                    ));
                }
                // The CLI's own failure comes first, with why its output is missing.
                Err(Failure::Final(mut error)) => {
                    if let Ended::Exited(status) = &ended
                        && !status.success()
                    {
                        error.message =
                            format!("{} exited ({status}); {}", self.cli.binary(), error.message);
                    }
                    return Err(Failure::Final(error.with_status(exited.as_ref())));
                }
                Err(Failure::Provider { doing, error, .. }) => {
                    return Err(Failure::Provider {
                        doing,
                        error,
                        exited,
                        cli_started: true,
                    });
                }
            }
        }
        // What the run says from here on is the CLI's: its timeout, its exit, its answer.
        self.stage.set(Some(Stage::Cli));
        let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(stdout)) = outputs.remove(&stdout_path) {
            sink.stdout(&stdout);
        }
        if let Some(Some(stderr)) = outputs.remove(&stderr_path) {
            sink.stderr(&stderr);
        }
        if sink.dropped > 0 {
            let note = format!(
                "eevee: dropped {} bytes the provider sent back on {}'s command, outside its \
                 output files\n",
                sink.dropped,
                self.cli.binary()
            );
            sink.stderr(note.as_bytes());
        }
        sink.end();
        self.keep_outputs(&outputs)?;
        let stderr = std::mem::take(&mut sink.stderr);
        // The services' commands are cancelled before the environment's delete goes out, as on
        // every early return, where `services`, declared after `environment`, drops first.
        drop(services);
        drop(environment);
        Ok((
            Ran {
                ended,
                shared: Arc::clone(shared),
                stderr,
            },
            outputs,
            bridges_failed,
            carried,
        ))
    }

    /// The attempt's environment, ready for the CLI: created, with the login written, the
    /// run's files and mounts put, the socket bridges listening, the before commands run, the
    /// services started, and the start folder checked; the steps all within `deadline`, when
    /// the run's setup time is up. `created` says whether an environment was made.
    /// `Err(Ok(..))` is how the attempt ended meanwhile, `TimedOut` when the setup ran out of
    /// its time; the environment made is deleted then.
    fn open(
        &self,
        request: &CreateRequest,
        deadline: Option<Instant>,
        created: &mut bool,
    ) -> Result<OpenEnvironment<'c>, Result<Ended, Failure>> {
        let provider_failure = |doing: &str| {
            let doing = doing.to_string();
            move |error| Failure::Provider {
                doing,
                error,
                exited: None,
                cli_started: false,
            }
        };
        // The product's own environment is used as it is: nothing is created, and at the end
        // only the run's folder goes, with the run's outputs, the placement's and the CLI's own,
        // Devin's answer file among them, and its mounts, but those already there before it, so
        // the next run there finds what it would in a new environment.
        let (id, kept) = match &self.existing {
            Some(id) => {
                let mounts = match &self.spec.placement {
                    Placement::Provider(placement) => placement.mounts.clone(),
                    Placement::Local => Vec::new(),
                };
                let outputs: Vec<String> = (self.outputs.iter().chain(&self.line.outputs))
                    .map(|output| match output.is_absolute() {
                        true => relative(output),
                        false => relative(&self.start.join(output)),
                    })
                    .collect();
                // A mount's own path, which isn't there before it (a mount over what is there
                // is refused below), so its removal takes all the mount put.
                let mount_paths: Vec<String> =
                    mounts.iter().map(|mount| relative(&mount.at)).collect();
                let mount_count = mount_paths.len();
                let outputs: Vec<String> = outputs.into_iter().chain(mount_paths).collect();
                // Those already there, as the snapshot's own files, stay, as in a new
                // environment from it. An output already there outside the snapshot's folder
                // is an earlier run's, whose removal failed, so the run is refused rather than
                // take it for its own.
                let there = self.existing_files(id, &outputs, deadline)?;
                let snapshot = relative(Path::new(SNAPSHOT_FOLDER));
                let in_snapshot =
                    |p: &String| *p == snapshot || p.starts_with(&format!("{snapshot}/"));
                let leftover = (outputs.iter().take(outputs.len() - mount_count))
                    .find(|output| there.contains(output) && !in_snapshot(output));
                if let Some(leftover) = leftover {
                    return Err(Err(Failure::Final(Error::new(
                        Kind::Refused,
                        format!(
                            "output /{leftover} is already in the product's environment, outside \
                             the snapshot's folder: an earlier run's, whose removal failed"
                        ),
                    ))));
                }
                // A mount over what the environment has, a file or a folder, whose mode the put
                // would change, would leave its copy for the next run.
                let over = (outputs.iter().skip(outputs.len() - mount_count))
                    .find(|path| there.contains(path));
                if let Some(over) = over {
                    return Err(Err(Failure::Final(Error::new(
                        Kind::Refused,
                        format!(
                            "a mount would put /{over} over what the product's environment has \
                             there, which would then stay changed for the next run"
                        ),
                    ))));
                }
                let mut kept = vec![relative(&self.layout.root)];
                kept.extend(outputs.into_iter().filter(|output| !there.contains(output)));
                (id.clone(), Some(kept))
            }
            None => match self.create(request, deadline) {
                Ok(Some(id)) => (id, None),
                Ok(None) if self.cancelled() => return Err(Ok(Ended::Cancelled)),
                Ok(None) => return Err(Ok(Ended::TimedOut)),
                Err(error) => {
                    return Err(Err(provider_failure("create the run's environment")(error)));
                }
            },
        };
        *created = kept.is_none();
        let environment = Environment {
            provider: Arc::clone(self.provider),
            id,
            notes: Arc::clone(&self.notes),
            cancel: self.cancel,
            deadline: std::cell::Cell::new(deadline),
            hurry: std::cell::Cell::new(false),
            kept,
        };
        let id = &environment.id;

        if let Some(script) = self.cli.login_script() {
            // Where the login goes, relative to `/`, where the step runs.
            let place = match self.cli {
                Cli::Codex => ("CODEX_HOME", self.layout.home_root()),
                _ => ("HOME", self.layout.home(self.cli)),
            };
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Ok(Ended::TimedOut));
            }
            let login = self.step(
                "login",
                id,
                ["sh", "-c", script].map(String::from).to_vec(),
                BTreeMap::from([(place.0.to_string(), relative(&place.1))]),
                deadline,
                |_, _| {},
            );
            match login {
                Ok(Command::Exited(0)) => {}
                // The run's time ran out first.
                Ok(Command::TimedOut)
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) =>
                {
                    return Err(Ok(Ended::TimedOut));
                }
                Ok(Command::Exited(code))
                    if self.cli == Cli::Codex && code == login::CODEX_LOGIN_KEPT_REFRESH =>
                {
                    return Err(Err(Failure::Final(self.login_failed(
                        "its refresh token is in a form eevee can't empty, and a refresh in the \
                         environment would spend the secret's login",
                    ))));
                }
                Ok(Command::Exited(code)) => {
                    return Err(Err(Failure::Final(
                        self.login_failed(&format!("the login step exited {code}")),
                    )));
                }
                Ok(Command::TimedOut) => {
                    return Err(Err(Failure::Final(self.login_failed(&format!(
                        "the login step ran past {} seconds",
                        step_seconds()
                    )))));
                }
                Ok(Command::Cancelled) => return Err(Ok(Ended::Cancelled)),
                Err((step, error)) => {
                    return Err(Err(Failure::Provider {
                        doing: format!("{step} the login step"),
                        error,
                        exited: None,
                        cli_started: false,
                    }));
                }
            }
        }
        // Each put stops at the run's timeout or its cancel; the environment, deleted then, takes
        // whatever the provider still unpacks with it.
        if self.cancelled() {
            return Err(Ok(Ended::Cancelled));
        }
        let wait = self.provider.deadlines().transfer;
        let wait = match deadline {
            Some(deadline) => wait.min(deadline.saturating_duration_since(Instant::now())),
            None => wait,
        };
        let put =
            self.provider
                .put_within(id, &path_text(&self.layout.root), &self.tar, wait, &|| {
                    self.cancelled()
                });
        match put {
            Ok(()) => {}
            Err(_) if self.cancelled() => return Err(Ok(Ended::Cancelled)),
            Err(_) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                return Err(Ok(Ended::TimedOut));
            }
            Err(error) => return Err(Err(provider_failure("put the run's files")(error))),
        }
        if let Some(mounts) = &self.mounts {
            let parts = self.layout.root.join("mount-parts");
            self.put_in_parts(
                id,
                mounts,
                &parts,
                Path::new("/"),
                "the run's mounts",
                deadline,
            )?;
        }
        if let Some(session) = &self.session {
            let parts = self.layout.root.join("session-parts");
            let root = &self.layout.root;
            self.put_in_parts(id, session, &parts, root, "the restored session", deadline)?;
        }
        if self.cancelled() {
            return Err(Ok(Ended::Cancelled));
        }
        // The socket bridges listen before the before commands and the CLI run, and stop
        // when the CLI ends, or when this returns, before the environment is deleted.
        let bridges = self.bridges(id, deadline)?;
        self.commands(Commands::Before, id, deadline)?;
        // Kept running until the environment is deleted, just before it.
        let services = self.services(id, deadline)?;
        self.check_start(id, deadline)?;
        if self.cancelled() {
            return Err(Ok(Ended::Cancelled));
        }
        // A relay that ended during the setup ended every bridge: the CLI never starts without
        // them.
        if let Some(why) = bridges.as_ref().and_then(Bridges::ended) {
            return Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{}'s socket bridges ended before {} started: {why}",
                    self.cli.binary(),
                    self.cli.binary()
                ),
            ))));
        }
        // The services run on: the start folder is checked again just before the CLI starts.
        if !services.0.is_empty() {
            self.check_start(id, deadline)?;
        }
        Ok(OpenEnvironment {
            services,
            bridges,
            environment,
        })
    }

    /// The session's files the redaction read in `trees`, by their paths relative to the run's
    /// home, as an archive holds them: only the CLI's session paths and what their folders
    /// hold, taking at most [`session::SESSION_LIMIT`] as a tar, else the run fails, as the
    /// next run couldn't restore them.
    fn session_files(&self, trees: Vec<Vec<TreeEntry>>) -> Result<Vec<SessionFile>, Failure> {
        let name = self.cli.binary();
        let fail = |why: String| {
            Failure::Final(Error::new(
                Kind::Unreadable,
                format!("{name}'s session {why}"),
            ))
        };
        let paths = self.cli.session_paths().unwrap_or_default();
        let home = relative(&self.layout.home_root());
        let mut files = Vec::new();
        for entry in trees.into_iter().flatten() {
            let path = (entry.path.strip_prefix(home.as_bytes()))
                .and_then(|path| path.strip_prefix(b"/"))
                .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
                .ok_or_else(|| {
                    fail(
                        "couldn't be read back: the redaction named a file outside its home".into(),
                    )
                })?;
            if !SessionPath::carries(paths, &path, entry.contents.is_none()) {
                return Err(fail(format!(
                    "holds {}, a {} where eevee carries only {}",
                    path.display(),
                    if entry.contents.is_none() {
                        "folder"
                    } else {
                        "file"
                    },
                    session::listed(paths)
                )));
            }
            files.push((path, entry.contents));
        }
        let size = session::put_size(&files);
        if size > session::SESSION_LIMIT {
            return Err(fail(format!(
                "takes {size} bytes as a tar, over the {} bytes (256 MiB) its archive may hold",
                session::SESSION_LIMIT
            )));
        }
        Ok(files)
    }

    /// Starts the spec's socket bridges in environment `id`, waiting until their relay listens:
    /// `None` without any. `Err(Ok(..))` is how the run ended meanwhile.
    fn bridges(
        &self,
        id: &EnvironmentId,
        deadline: Option<Instant>,
    ) -> Result<Option<Bridges>, Result<Ended, Failure>> {
        let sockets = &self.spec.additions.sockets;
        if sockets.is_empty() {
            return Ok(None);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Ok(Ended::TimedOut));
        }
        let left = deadline.map_or(Duration::MAX, |d| {
            d.saturating_duration_since(Instant::now())
        });
        let started = bridge::start(
            self.provider,
            id,
            self.cli.secret(),
            sockets,
            // It carries the CLI's connections too: what is left of the setup, then the CLI's
            // whole timeout.
            whole_seconds(left.saturating_add(self.spec.timeout)).clamp(1, self.lifetime()),
            deadline,
            Instant::now() + Duration::from_secs(step_seconds()),
            &|| self.cancelled(),
        );
        let failed = |why: String| {
            Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{}'s socket bridges couldn't start: {why}",
                    self.cli.binary()
                ),
            ))))
        };
        match started {
            Ok(bridges) => Ok(Some(bridges)),
            Err(Unstarted::Cancelled) => Err(Ok(Ended::Cancelled)),
            Err(Unstarted::TimedOut) => Err(Ok(Ended::TimedOut)),
            Err(Unstarted::Slow) => failed(format!(
                "the relay didn't listen within {} seconds",
                step_seconds()
            )),
            Err(Unstarted::Ended(Some(code)))
                if code >= 10 && ((code - 10) as usize) < sockets.len() =>
            {
                failed(format!(
                    "the relay exited {code}: it couldn't listen at {}",
                    sockets[(code - 10) as usize].env_path
                ))
            }
            Err(Unstarted::Ended(Some(127))) => failed(
                "the relay exited 127 before it listened: perl not found, which the relay runs \
                 in; the image needs perl for socket bridges"
                    .into(),
            ),
            Err(Unstarted::Ended(code)) => failed(match code {
                Some(code) => format!("the relay exited {code} before it listened"),
                None => "the relay ended before it listened".into(),
            }),
            Err(Unstarted::Broke(why)) => failed(format!("{why}, before it listened")),
            Err(Unstarted::Provider(step, error)) => Err(Err(Failure::Provider {
                doing: format!("{step} the socket bridges' relay"),
                error,
                exited: None,
                cli_started: false,
            })),
        }
    }

    /// Runs the spec's before or after commands (`which`) in environment `id`, in order, until
    /// `deadline`: the setup's for before commands, the CLI's for after commands.
    /// `Err(Ok(..))` is how the run ended meanwhile; one that exits non-zero fails the run with
    /// the end of their output, read through the redaction. One that left processes running,
    /// which were stopped, is said in an [`Event::Status`]; for a before command it points to
    /// `services`, since a product may have meant it to start something the agent needs.
    fn commands(
        &self,
        which: Commands,
        id: &EnvironmentId,
        deadline: Option<Instant>,
    ) -> Result<(), Result<Ended, Failure>> {
        let name = which.name();
        let log = self.layout.folder().join(which.file());
        let list = match which {
            Commands::Before => &self.spec.before,
            Commands::After => &self.spec.after,
        };
        let total = list.len();
        for (index, command) in list.iter().enumerate() {
            if self.cancelled() {
                return Err(Ok(Ended::Cancelled));
            }
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::MAX,
            };
            if left.is_zero() {
                return Err(Ok(Ended::TimedOut));
            }
            let as_agent = which == Commands::After && self.after_as_agent;
            let script = if as_agent { AFTER_AS_AGENT } else { BEFORE };
            let mut argv = ["sh", "-c", script, "sh"].map(String::from).to_vec();
            argv.extend([
                self.cli.secret().to_string(),
                relative(&log),
                relative(&self.start),
                command.clone(),
                BEFORE_SCRIPT.to_string(),
            ]);
            if as_agent {
                argv.extend([user::AGENT_ID.to_string(), user::AS_AGENT.to_string()]);
            }
            let request = ExecRequest {
                argv,
                cwd: Some("/".into()),
                env: self.env.clone(),
                timeout_seconds: whole_seconds(left).clamp(1, self.lifetime()),
                stdin: false,
            };
            // Their output is in the file. The step prints only `stopped`, when it stopped what
            // the command left running; the rest of what comes back is dropped unread.
            let stopped = Arc::new(AtomicBool::new(false));
            let output = {
                let stopped = Arc::clone(&stopped);
                move |stream, data: Vec<u8>| {
                    if stream == Stream::Stdout && !data.is_empty() {
                        stopped.store(true, Ordering::Relaxed);
                    }
                }
            };
            match self.command(id, &request, Vec::new(), deadline, &mut None, output) {
                Ok(Command::Exited(0)) => {
                    if stopped.load(Ordering::Relaxed) {
                        let hint = match which {
                            Commands::Before => {
                                "; start what must keep running for the run, such as a \
                                 database, in services instead"
                            }
                            Commands::After => "",
                        };
                        (self.notes)(format!(
                            "{name} command {} of {total} left processes running, which were \
                             stopped when it ended{hint}",
                            index + 1
                        ));
                    }
                }
                Ok(Command::Exited(code)) => {
                    let exited = format!("{name} command {} of {total} exited {code}", index + 1);
                    let what = format!("{name} commands");
                    return Err(self.failed_with_output(id, &log, &exited, &what));
                }
                // The time ran out.
                Ok(Command::TimedOut) if deadline.is_some_and(|d| Instant::now() >= d) => {
                    return Err(Ok(Ended::TimedOut));
                }
                // A provider that timed the command out before its timeout, which is what is
                // left of the time, broke the contract: not the run's timeout.
                Ok(Command::TimedOut) => {
                    return Err(Err(Failure::Final(Error::new(
                        Kind::Failed,
                        format!(
                            "{name} command {} of {total} timed out on the provider before its \
                             timeout of {}s, what was left of the {}'s time",
                            index + 1,
                            request.timeout_seconds,
                            match which {
                                Commands::Before => "setup",
                                Commands::After => "run",
                            }
                        ),
                    ))));
                }
                Ok(Command::Cancelled) => return Err(Ok(Ended::Cancelled)),
                Err((step, error)) => {
                    return Err(Err(Failure::Provider {
                        doing: format!("{step} {name} command {}", index + 1),
                        error,
                        exited: None,
                        // After commands run once the CLI has acted: never again elsewhere.
                        cli_started: which == Commands::After,
                    }));
                }
            }
        }
        Ok(())
    }

    /// Why a before command or a service that `exited` failed the run: `Ok(Cancelled)` when
    /// the run was cancelled while its output was read back, else a final failure quoting the
    /// last 4 KiB of the output in the file `log` (`what`'s), as the redaction prints it, or
    /// saying why it couldn't be read back. Never retried, as a retry would run it again.
    fn failed_with_output(
        &self,
        id: &EnvironmentId,
        log: &Path,
        exited: &str,
        what: &str,
    ) -> Result<Ended, Failure> {
        let read = match self.redact(id, &[log.to_path_buf()], &[]) {
            Ok((read, _)) => read,
            // A cancel while it was read back ends the run as cancelled.
            Err(_) if self.cancelled() => return Ok(Ended::Cancelled),
            Err(failure) => {
                let why = match failure {
                    Failure::Final(error) => error.message,
                    Failure::Provider { doing, error, .. } => {
                        provider_message(self.cli, &doing, &error)
                    }
                };
                return Err(Failure::Final(Error::new(
                    Kind::Failed,
                    format!("{exited}; its output couldn't be read back: {why}"),
                )));
            }
        };
        let output = read.into_iter().next().flatten().unwrap_or_default();
        let mut start = output.len().saturating_sub(BEFORE_TAIL);
        while start < output.len() && (output[start] & 0xc0) == 0x80 {
            start += 1;
        }
        let output = String::from_utf8_lossy(&output[start..]);
        Err(Failure::Final(Error::new(
            Kind::Failed,
            format!(
                "{exited}; the end of the {what}' output, redacted:\n{}",
                output.trim_end()
            ),
        )))
    }

    /// Starts the spec's services in environment `id`, in order ([`SERVICE`]), each waited for
    /// until its command has returned, within the setup's deadline: they run on until the
    /// returned [`Services`] is dropped, or the environment is deleted. `Err(Ok(..))` is how the
    /// run ended meanwhile; a service whose command fails fails the run, quoting their output.
    fn services(
        &self,
        id: &EnvironmentId,
        deadline: Option<Instant>,
    ) -> Result<Services, Result<Ended, Failure>> {
        let mut services = Services(Vec::new());
        let log = self.layout.folder().join(SERVICES_FILE);
        let total = self.spec.services.len();
        for (index, command) in self.spec.services.iter().enumerate() {
            let number = index + 1;
            if self.cancelled() {
                return Err(Ok(Ended::Cancelled));
            }
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::MAX,
            };
            if left.is_zero() {
                return Err(Ok(Ended::TimedOut));
            }
            let mut argv = ["sh", "-c", SERVICE, "sh"].map(String::from).to_vec();
            argv.extend([
                self.cli.secret().to_string(),
                relative(&log),
                relative(&self.start),
                command.clone(),
            ]);
            let request = ExecRequest {
                argv,
                cwd: Some("/".into()),
                env: self.env.clone(),
                // It runs for the CLI's whole timeout too.
                timeout_seconds: whole_seconds(left.saturating_add(self.spec.timeout))
                    .clamp(1, self.lifetime()),
                stdin: false,
            };
            let running = match self
                .provider
                .start_within(id, &request, left, &|| self.cancelled())
            {
                Ok(running) => Arc::new(running),
                Err(_) if self.cancelled() => return Err(Ok(Ended::Cancelled)),
                Err(_) if deadline.is_some_and(|d| Instant::now() >= d) => {
                    return Err(Ok(Ended::TimedOut));
                }
                Err(error) => {
                    return Err(Err(Failure::Provider {
                        doing: format!("start service {number}"),
                        error,
                        exited: None,
                        cli_started: false,
                    }));
                }
            };
            // Its step prints only `ready`, once its command has returned; the rest of what
            // comes back is dropped unread.
            let (ready, returned) = mpsc::channel();
            let reader = std::thread::spawn({
                let running = Arc::clone(&running);
                move || {
                    let mut ready = Some(ready);
                    while let Some((stream, data)) = running.next() {
                        if stream == Stream::Stdout && !data.is_empty() {
                            ready.take().map(|ready| ready.send(()));
                        }
                    }
                }
            });
            loop {
                match returned.recv_timeout(POLL) {
                    Ok(()) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let _ = reader.join();
                        let exited = match Arc::try_unwrap(running).map(Running::wait) {
                            Ok(Ok(code)) => format!("service {number} of {total} exited {code}"),
                            Ok(Err(error)) => {
                                return Err(Err(Failure::Provider {
                                    doing: format!("run service {number}"),
                                    error,
                                    exited: None,
                                    cli_started: false,
                                }));
                            }
                            Err(_) => format!("service {number} of {total} ended"),
                        };
                        let exited = format!("{exited} before its command returned");
                        return Err(self.failed_with_output(id, &log, &exited, "services"));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let over = deadline.is_some_and(|d| Instant::now() >= d);
                if self.cancelled() || over {
                    let _ = running.cancel();
                    return Err(Ok(match over {
                        true => Ended::TimedOut,
                        false => Ended::Cancelled,
                    }));
                }
            }
            services.0.push(running);
        }
        Ok(services)
    }

    /// Puts `tar`, one of eevee's own (the mounts' or a restored session's), in environment `id`
    /// in parts ([`eevee_sandbox::parts`]) at the folder `parts`, one of the run's, each put
    /// waiting as long as the run's files' put, then unpacks it at the folder `into`
    /// ([`UNPACK_PARTS`], one of eevee's steps); `what` names it in a failure. `Err(Ok(..))` is
    /// how the run ended meanwhile.
    fn put_in_parts(
        &self,
        id: &EnvironmentId,
        tar: &[u8],
        parts: &Path,
        into: &Path,
        what: &str,
        deadline: Option<Instant>,
    ) -> Result<(), Result<Ended, Failure>> {
        let late = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if self.cancelled() {
            return Err(Ok(Ended::Cancelled));
        }
        let wait = || {
            let wait = self.provider.deadlines().transfer;
            match deadline {
                Some(deadline) => wait.min(deadline.saturating_duration_since(Instant::now())),
                None => wait,
            }
        };
        let put = eevee_sandbox::parts::put_parts(
            self.provider,
            id,
            &path_text(parts),
            tar,
            eevee_sandbox::parts::PUT_PART,
            &wait,
            &|| self.cancelled(),
        );
        match put {
            Ok(()) => {}
            Err(_) if self.cancelled() => return Err(Ok(Ended::Cancelled)),
            Err(_) if late() => return Err(Ok(Ended::TimedOut)),
            Err(error) => {
                return Err(Err(Failure::Provider {
                    doing: format!("put {what}"),
                    error,
                    exited: None,
                    cli_started: false,
                }));
            }
        }
        let mut argv = ["sh", "-c", UNPACK_PARTS, "sh"].map(String::from).to_vec();
        // `/` itself is `.`, where the step runs.
        let into = match relative(into) {
            into if into.is_empty() => ".".to_string(),
            into => into,
        };
        argv.extend([relative(parts), into]);
        let failed = |why: String| {
            Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{what} couldn't be unpacked in {}'s environment: {why}",
                    self.cli.binary()
                ),
            ))))
        };
        // Its output is dropped unread: the tar is eevee's own, packed here before the put.
        match self.step("unpack", id, argv, BTreeMap::new(), deadline, |_, _| {}) {
            Ok(Command::Exited(0)) => Ok(()),
            Ok(Command::Exited(code)) => failed(format!(
                "the step exited {code}; the image needs `cat` and `tar`"
            )),
            Ok(Command::TimedOut) if late() => Err(Ok(Ended::TimedOut)),
            Ok(Command::TimedOut) => {
                failed(format!("the step ran past {} seconds", step_seconds()))
            }
            Ok(Command::Cancelled) => Err(Ok(Ended::Cancelled)),
            Err((step, error)) => Err(Err(Failure::Provider {
                doing: format!("{step} the step that unpacks {what}"),
                error,
                exited: None,
                cli_started: false,
            })),
        }
    }

    /// Checks, in environment `id`, what eevee can't see from here ([`START_CHECK`]): when the
    /// CLI starts in the snapshot, the start folder and the folders above it up to the
    /// snapshot's; after before commands, which may have changed the run's own workdir, that
    /// folder and the run's folder above it, and whether it is still empty for a CLI that needs
    /// it so; in either, the CLI's project config in them, and its answer file. Only the step's
    /// exit code is read. `Err(Ok(..))` is how the run ended meanwhile.
    fn check_start(
        &self,
        id: &EnvironmentId,
        deadline: Option<Instant>,
    ) -> Result<(), Result<Ended, Failure>> {
        let snapshot = Path::new(SNAPSHOT_FOLDER);
        let before = !self.spec.before.is_empty() || !self.spec.services.is_empty();
        // In the product's own environment an earlier run's answer may be there too, wherever
        // it is.
        let answer = (self.line.answer_file.as_ref())
            .filter(|file| before || file.starts_with(snapshot) || self.existing.is_some());
        let top = match (self.check_start, before) {
            (true, _) => Some(snapshot.to_path_buf()),
            (false, true) => Some(self.layout.root.clone()),
            (false, false) => None,
        };
        if top.is_none() && answer.is_none() {
            return Ok(());
        }
        if self.cancelled() {
            return Err(Ok(Ended::Cancelled));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Ok(Ended::TimedOut));
        }
        let level = self.spec.profile.level;
        // A Claude session loads no settings files with only eevee's own flags; flags of the
        // product's own could load them after all, so such a session is checked as a run.
        let session = self.agent_session
            && self.spec.profile.settings == Settings::None
            && match &self.spec.agent {
                Agent::Claude { options, .. } => options.extra_args_unchecked.is_empty(),
                _ => false,
            };
        let names = project_names(self.cli, level, session);
        let empty = top.is_some() && needs_empty(self.cli, level);
        let mut argv = ["sh", "-c", START_CHECK, "sh"].map(String::from).to_vec();
        argv.extend([
            self.cli.secret().to_string(),
            top.as_deref().map(relative).unwrap_or_default(),
            match top {
                Some(_) => relative(&self.start),
                None => String::new(),
            },
            answer.map(|file| relative(file)).unwrap_or_default(),
            if empty { "1" } else { "" }.to_string(),
        ]);
        argv.extend(names.iter().map(|name| name.to_string()));
        let name = self.cli.binary();
        let start = self.start.display();
        let top = top.unwrap_or_default();
        let top = top.display();
        let refuse = |message: String| Err(Err(Failure::Final(refused(message))));
        // Its output is dropped unread: only its exit code says what it found.
        match self.step(
            "start-check",
            id,
            argv,
            BTreeMap::new(),
            deadline,
            |_, _| {},
        ) {
            Ok(Command::Exited(0)) => Ok(()),
            Ok(Command::Exited(3)) => refuse(format!(
                "{name} can't start in {start}: it isn't a folder in the environment"
            )),
            Ok(Command::Exited(4)) => refuse(format!(
                "{name} can't start in {start}: it, or a folder above it in {top}, is a link, \
                 so what would load from it can't be checked"
            )),
            Ok(Command::Exited(5)) => refuse(format!(
                "{name}'s answer file {} is already in the environment, where an earlier run's \
                 answer could become this one's",
                answer
                    .map(|file| file.display().to_string())
                    .unwrap_or_default()
            )),
            Ok(Command::Exited(6)) => refuse(format!(
                "{name}'s level {} needs an empty workdir, since it can't turn its reading tools \
                 off, and the before commands or services left files in {start}",
                level.name()
            )),
            Ok(Command::Exited(code)) if (10..10 + names.len() as i32).contains(&code) => {
                refuse(format!(
                    "{name} can't keep settings: none under project config in the environment: \
                     {} in {start} or a folder above it up to {top} would load, or a folder on \
                     the way to it is a link",
                    names[(code - 10) as usize]
                ))
            }
            Ok(Command::Exited(code)) => Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!("{name}'s start folder couldn't be checked: the check exited {code}"),
            )))),
            Ok(Command::TimedOut) if deadline.is_some_and(|d| Instant::now() >= d) => {
                Err(Ok(Ended::TimedOut))
            }
            Ok(Command::TimedOut) => Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{name}'s start folder couldn't be checked: the check ran past {} seconds",
                    step_seconds()
                ),
            )))),
            Ok(Command::Cancelled) => Err(Ok(Ended::Cancelled)),
            Err((step, error)) => Err(Err(Failure::Provider {
                doing: format!("{step} the start folder's check"),
                error,
                exited: None,
                cli_started: false,
            })),
        }
    }

    /// Readies, in environment `id`, the user a session's agent runs as
    /// ([`user::AGENT_SETUP`]): checks that eevee's steps there are root and that the agent's
    /// user can't reach their processes, then gives it the run's folders, the snapshot's, and the
    /// bridges' sockets.
    /// Bounded by the setup's `deadline`, not a step's minute, as the `chown` walks every file
    /// of the snapshot. Only the step's exit code is read.
    fn agent_user(
        &self,
        id: &EnvironmentId,
        placement: &ProviderPlacement,
        deadline: Option<Instant>,
    ) -> Result<(), Result<Ended, Failure>> {
        let mut paths = vec![relative(&self.layout.root)];
        if placement.from_snapshot.is_some() {
            paths.push(relative(Path::new(SNAPSHOT_FOLDER)));
        }
        // Not the mounts: one at a folder root's steps run programs from would become the
        // agent's.
        paths.extend(
            (self.spec.additions.sockets.iter())
                .map(|socket| socket.env_path.trim_start_matches('/').to_string()),
        );
        let until =
            deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(step_seconds()));
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Ok(Ended::TimedOut));
        }
        // The agent's variables, so the check finds the `perl` and `setpriv` its command will.
        let step = ExecRequest {
            argv: user::setup_command(self.cli.secret(), &paths),
            cwd: Some("/".into()),
            env: step_env("agent-setup", self.env.clone()),
            timeout_seconds: (left.as_secs_f64().ceil() as u64).max(1),
            stdin: false,
        };
        let name = self.cli.binary();
        let id_text = user::AGENT_ID;
        let refuse = |why: String| {
            Err(Err(Failure::Final(refused(format!(
                "{name}'s session on a provider runs its agent as a user of its own (uid \
                 {id_text}), so it can't reach the redactor that its output passes: {why}"
            )))))
        };
        // Its output is dropped unread: only its exit code says what it found.
        match self.command(id, &step, Vec::new(), Some(until), &mut None, |_, _| {}) {
            Ok(Command::Exited(0)) => Ok(()),
            Ok(Command::Exited(20)) => refuse(
                "eevee's steps there don't run as root, so they can't switch users; use an \
                 image whose user is root"
                    .into(),
            ),
            Ok(Command::Exited(21)) => refuse(
                "the switch to that user failed there; the image needs `setpriv` (util-linux) \
                 on its PATH, or perl's POSIX on x86-64 or arm64, and eevee's steps running as \
                 root"
                    .into(),
            ),
            Ok(Command::Exited(22)) => refuse(format!(
                "the switch to that user didn't take there: its user, group, or groups weren't \
                 {id_text} alone"
            )),
            Ok(Command::Exited(23)) => refuse(
                "that user could still open the output of eevee's processes there \
                 (/proc/<pid>/fd/1) for writing"
                    .into(),
            ),
            Ok(Command::Exited(25)) => refuse(
                "the image has no `id` on the agent's PATH, which the switch's check needs".into(),
            ),
            Ok(Command::Exited(24)) => Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!(
                    "{name}'s agent user couldn't be given its folders there: chown of {} \
                     failed",
                    paths.join(", ")
                ),
            )))),
            Ok(Command::Exited(code)) => Err(Err(Failure::Final(Error::new(
                Kind::Failed,
                format!("{name}'s agent user couldn't be readied: the step exited {code}"),
            )))),
            // The `chown` walks every file of the snapshot: say so, as a larger setup_timeout
            // is what helps.
            Ok(Command::TimedOut) => Err(Err(Failure::Final(Error::new(
                Kind::Timeout,
                format!(
                    "{name}'s setup on the provider timed out after {}s (its setup_timeout) \
                     while giving the agent's user its folders and the snapshot (chown -R, \
                     about 5 s per 100,000 files); raise setup_timeout for a larger snapshot",
                    self.setup_timeout.as_secs_f64()
                ),
            )))),
            Ok(Command::Cancelled) => Err(Ok(Ended::Cancelled)),
            Err((step, error)) => Err(Err(Failure::Provider {
                doing: format!("{step} the agent user's setup"),
                error,
                exited: None,
                cli_started: false,
            })),
        }
    }

    /// Reads `files` in environment `id` through the redaction, which prints them without the
    /// CLI's login, and the session's `trees` whole, which fail the read when they hold it. With
    /// trees, a save, the redaction's output comes back staged, in chunks ([`staged`]).
    fn redact(
        &self,
        id: &EnvironmentId,
        files: &[PathBuf],
        trees: &[PathBuf],
    ) -> Result<Redacted, Failure> {
        let names: Vec<String> = files.iter().map(|file| path_text(file)).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let tree_names: Vec<String> = trees.iter().map(|tree| path_text(tree)).collect();
        let tree_names: Vec<&str> = tree_names.iter().map(String::as_str).collect();
        let login = self
            .layout
            .login_file(self.cli)
            .map(|file| path_text(&file))
            .unwrap_or_default();
        let secrets = redacted_secrets(self.cli, self.spec);
        let form = match trees.is_empty() {
            true => Form::Base64,
            false => Form::Raw,
        };
        let argv = redact_command(form, &secrets, &login, &tree_names, &names);
        // Each step its own minute, which the run's timeout doesn't cut short: the CLI's output
        // comes only through them.
        let mut step = |name: &'static str, argv: Vec<String>| {
            let stdout = Arc::new(Mutex::new(Vec::new()));
            let command = {
                let stdout = Arc::clone(&stdout);
                self.step(
                    name,
                    id,
                    argv,
                    BTreeMap::new(),
                    None,
                    move |stream, data| {
                        if stream == Stream::Stdout {
                            stdout
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .extend(data);
                        }
                    },
                )
            };
            let printed = std::mem::take(&mut *stdout.lock().unwrap_or_else(|e| e.into_inner()));
            command.map(|command| (command, printed))
        };
        let (command, stdout) = match form {
            Form::Base64 => match step("redact", argv) {
                Ok((command, printed)) => (Ok(command), printed),
                Err(error) => (Err(error), Vec::new()),
            },
            Form::Raw => {
                // What the redaction may print: each file and the trees at their limits, and
                // room for the lines and paths.
                let limit = (REDACT_LIMIT as u64)
                    .saturating_mul(files.len() as u64 + 1)
                    .saturating_add(session::SESSION_LIMIT);
                let hex = || random_hex().map_err(Failure::Final);
                let folder = format!("tmp/eevee-save-{}{}", hex()?, hex()?);
                let wait = |failed: &Failed, n: u32| match failed {
                    Failed::Provider(_, error) => retry_wait(self.provider, error, n),
                    Failed::Damaged(_) => (n < RETRIES).then(|| BACKOFF * 2u32.pow(n)),
                    Failed::Ended(..) => None,
                };
                let sleep = |pause: Duration| sleep(pause, self.cancel);
                let steps = Steps {
                    run: &mut step,
                    wait: &wait,
                    sleep: &sleep,
                };
                match staged::fetch(argv, &folder, staged::CHUNK, limit, steps) {
                    Ok(out) => (Ok(Command::Exited(0)), out),
                    Err(Failed::Ended(command, printed)) => (Ok(command), printed),
                    Err(Failed::Provider(step, error)) => (Err((step, error)), Vec::new()),
                    Err(Failed::Damaged(why)) => {
                        return Err(Failure::Final(Error::new(
                            Kind::Unreadable,
                            format!(
                                "{}'s session couldn't be read back whole: {why}",
                                self.cli.binary()
                            ),
                        )));
                    }
                }
            }
        };
        let unread = |why: String| {
            Failure::Final(Error::new(
                Kind::Unreadable,
                format!(
                    "{}'s output couldn't be read without its login: {why}",
                    self.cli.binary()
                ),
            ))
        };
        let session = |message: String| {
            Err(Failure::Final(Error::new(
                Kind::Unreadable,
                format!("{}'s session {message}", self.cli.binary()),
            )))
        };
        match command {
            Ok(Command::Exited(0)) => {}
            Ok(Command::Exited(3)) if !trees.is_empty() => {
                return session(
                    "holds its login, or a value of it the redaction would replace, so eevee \
                     keeps no archive of it: a session can't be redacted without breaking it"
                        .into(),
                );
            }
            Ok(Command::Exited(2))
                if too_large(&stdout).is_some_and(|(_, path)| {
                    tree_names
                        .iter()
                        .any(|tree| Path::new(&path).starts_with(tree.trim_start_matches('/')))
                }) =>
            {
                let (size, path) = too_large(&stdout).expect("matched above");
                return session(format!(
                    "at /{path} holds {size} bytes, over the {} bytes (256 MiB) its archive may \
                     hold",
                    session::SESSION_LIMIT
                ));
            }
            Ok(Command::Exited(2)) => {
                return Err(unread(match too_large(&stdout) {
                    Some((size, path)) => format!(
                        "/{path} is {size} bytes, over the {REDACT_LIMIT} bytes (64 MiB) the \
                         redaction reads of one file"
                    ),
                    None => "the redaction printed something unexpected".into(),
                }));
            }
            Ok(Command::Exited(1)) if !trees.is_empty() => {
                let paths = tree_names
                    .iter()
                    .map(|tree| format!("/{}", tree.trim_start_matches('/')));
                let paths: Vec<String> = paths.collect();
                return Err(unread(format!(
                    "the redaction exited 1; each of {} must be a plain file or missing, and \
                     {}'s session at {} hold only folders and plain files, no link",
                    names.join(", "),
                    self.cli.binary(),
                    paths.join(", ")
                )));
            }
            Ok(Command::Exited(125)) if form == Form::Raw => {
                return Err(unread(
                    "the step that stages its session exited 125: the image needs gzip, tee, \
                     sha256sum, base64, wc, and cut, and /tmp must take a folder of eevee's"
                        .into(),
                ));
            }
            Ok(Command::Exited(code)) => {
                return Err(unread(format!(
                    "the redaction exited {code}; each of {} must be a plain file or missing",
                    names.join(", ")
                )));
            }
            Ok(Command::TimedOut) => {
                return Err(unread(format!(
                    "the redaction ran past {} seconds",
                    step_seconds()
                )));
            }
            Ok(Command::Cancelled) => return Err(unread("the run was cancelled".into())),
            Err((step, error)) => {
                return Err(Failure::Provider {
                    doing: format!("{step} the redaction"),
                    error,
                    exited: None,
                    cli_started: true,
                });
            }
        }
        redacted(form, &stdout, files.len(), trees.len()).map_err(unread)
    }

    /// Writes each output in the run's folder there to the same place in the run's folder here,
    /// such as Devin's export, which its stream reads.
    fn keep_outputs(&self, outputs: &BTreeMap<PathBuf, Option<Vec<u8>>>) -> Result<(), Failure> {
        for (path, contents) in outputs {
            let (Some(here), Some(contents)) = (self.here(path), contents) else {
                continue;
            };
            std::fs::write(&here, contents).map_err(|e| {
                Failure::Final(Error::new(
                    Kind::Failed,
                    format!("can't write {}: {e}", here.display()),
                ))
            })?;
        }
        Ok(())
    }

    /// Which of `paths` (relative to `/`) are in environment `id` already, before the run.
    fn existing_files(
        &self,
        id: &EnvironmentId,
        paths: &[String],
        deadline: Option<Instant>,
    ) -> Result<Vec<String>, Result<Ended, Failure>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut argv = [
            "sh",
            "-c",
            "for p; do if [ -e \"$p\" ] || [ -L \"$p\" ]; then printf '%s\\n' \"$p\"; fi; done",
            "sh",
        ]
        .map(String::from)
        .to_vec();
        argv.extend(paths.iter().cloned());
        let listed = Arc::new(Mutex::new(Vec::new()));
        let step = {
            let listed = Arc::clone(&listed);
            self.step(
                "existing-outputs",
                id,
                argv,
                BTreeMap::new(),
                deadline,
                move |stream, data| {
                    if stream == Stream::Stdout {
                        listed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend_from_slice(&data);
                    }
                },
            )
        };
        match step {
            Ok(Command::Exited(0)) => {}
            Ok(Command::Cancelled) => return Err(Ok(Ended::Cancelled)),
            Ok(Command::TimedOut) => return Err(Ok(Ended::TimedOut)),
            Ok(Command::Exited(code)) => {
                return Err(Err(Failure::Final(Error::new(
                    Kind::Failed,
                    format!(
                        "couldn't list the run's outputs already in the product's environment: \
                         the step exited {code}"
                    ),
                ))));
            }
            Err((step, error)) => {
                return Err(Err(Failure::Provider {
                    doing: format!("{step} the listing of the outputs already there"),
                    error,
                    exited: None,
                    cli_started: false,
                }));
            }
        }
        let listed = listed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(String::from_utf8_lossy(&listed)
            .lines()
            .filter(|line| paths.iter().any(|p| p == line))
            .map(str::to_string)
            .collect())
    }

    /// Removes the outputs an earlier attempt kept in the run's folder.
    fn clear_outputs(&self) {
        for path in &self.line.outputs {
            if let Some(here) = self.here(path) {
                let _ = std::fs::remove_file(here);
            }
        }
    }

    /// Where a file of the run's folder there is in the run's folder here; `None` for a file
    /// elsewhere, or in a folder of the run's folder.
    fn here(&self, path: &Path) -> Option<PathBuf> {
        let name = path.strip_prefix(self.layout.folder()).ok()?;
        (name.components().count() == 1).then(|| self.folder.join(name))
    }

    /// A run that ended before its CLI's output was read.
    fn ran(&self, shared: &Arc<Mutex<Shared>>, ended: Ended) -> Ran {
        Ran {
            ended,
            shared: Arc::clone(shared),
            stderr: Vec::new(),
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// How long the run's environment may live.
    fn lifetime(&self) -> u64 {
        self.lifetime
    }

    /// The run's error when its setup ran past its setup timeout, before the CLI started.
    fn setup_timed_out(&self) -> Error {
        Error::new(
            Kind::Timeout,
            format!(
                "{}'s setup on the provider timed out after {}s (its setup_timeout), before it \
                 started: creating its environment, writing its login, putting its files, \
                 starting its socket bridges, and running its before commands (transcript in {})",
                self.cli.binary(),
                self.setup_timeout.as_secs_f64(),
                self.folder.display()
            ),
        )
    }

    fn login_failed(&self, why: &str) -> Error {
        Error::new(
            Kind::Failed,
            format!(
                "{}'s login couldn't be written from the provider's secret {}: {why}",
                self.cli.binary(),
                self.cli.secret()
            ),
        )
    }

    /// Creates the run's environment on a thread of its own, holding the provider, and waits
    /// for it until `deadline` or a cancel: `None` when it stopped waiting first. A create
    /// given up on goes on there, and its environment is deleted once its id comes; one the
    /// provider never answers (it has `create`'s deadline, 10 minutes by default) leaves any
    /// environment it made to its lifetime.
    fn create(
        &self,
        request: &CreateRequest,
        deadline: Option<Instant>,
    ) -> Result<Option<EnvironmentId>, SandboxError> {
        // Set, under its lock, once the run stops waiting: the thread then deletes what comes.
        let abandoned = Arc::new(Mutex::new(false));
        let (send, created) = mpsc::channel();
        std::thread::spawn({
            let provider = Arc::clone(self.provider);
            let request = request.clone();
            let abandoned = Arc::clone(&abandoned);
            move || {
                let result = provider.create(&request);
                let abandoned = abandoned.lock().unwrap_or_else(|e| e.into_inner());
                match (*abandoned, result) {
                    (false, result) => {
                        let _ = send.send(result);
                    }
                    (true, Ok(id)) => {
                        drop(abandoned);
                        let _ = provider.delete(&id);
                    }
                    (true, Err(_)) => {}
                }
            }
        });
        loop {
            match created.recv_timeout(POLL) {
                Ok(result) => return result.map(Some),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SandboxError {
                        kind: ErrorKind::Provider,
                        message: "the thread waiting for create ended without its answer".into(),
                        retry_after_seconds: None,
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let late = deadline.is_some_and(|deadline| Instant::now() >= deadline);
            if self.cancelled() || late {
                *abandoned.lock().unwrap_or_else(|e| e.into_inner()) = true;
                // An answer that came just before is this run's to delete.
                if let Ok(Ok(id)) = created.try_recv() {
                    drop(Environment {
                        provider: Arc::clone(self.provider),
                        id,
                        notes: Arc::clone(&self.notes),
                        cancel: self.cancel,
                        deadline: std::cell::Cell::new(deadline),
                        hurry: std::cell::Cell::new(false),
                        kept: None,
                    });
                }
                return Ok(None);
            }
        }
    }

    /// Runs `request` in environment `id` with this run's cancel.
    fn command(
        &self,
        id: &EnvironmentId,
        request: &ExecRequest,
        stdin: Vec<u8>,
        until: Option<Instant>,
        behind: &mut Option<StdinBehind>,
        output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
    ) -> Result<Command, (&'static str, SandboxError)> {
        let cancel = || self.cancelled();
        run_command(
            self.provider,
            id,
            request,
            stdin,
            &cancel,
            until,
            behind,
            output,
        )
    }

    /// One of eevee's own steps, such as the login or the redaction, in environment `id`: `argv` from
    /// `/` with `env` and the step's `name` ([`STEP_VAR`]), for its minute or until `deadline`,
    /// whichever comes first, eevee stopping waiting then.
    fn step(
        &self,
        name: &'static str,
        id: &EnvironmentId,
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        deadline: Option<Instant>,
        output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
    ) -> Result<Command, (&'static str, SandboxError)> {
        let minute = Instant::now() + Duration::from_secs(step_seconds());
        let until = deadline.map_or(minute, |deadline| deadline.min(minute));
        let left = until.saturating_duration_since(Instant::now());
        let step = ExecRequest {
            argv,
            cwd: Some("/".into()),
            env: step_env(name, env),
            timeout_seconds: (left.as_secs_f64().ceil() as u64).clamp(1, step_seconds()),
            stdin: false,
        };
        self.command(id, &step, Vec::new(), Some(until), &mut None, output)
    }
}

/// Where the CLI's output goes as it comes: the stream's lines to the run's transcript and
/// events, its stderr to the stderr file and the end kept for messages.
struct Sink {
    shared: Arc<Mutex<Shared>>,
    /// The stream's last line, until its newline comes.
    pending: Vec<u8>,
    stderr_file: File,
    /// The last 64 KiB of stderr.
    stderr: Vec<u8>,
    /// How many bytes came back on a command whose output goes to its files: dropped unread.
    dropped: usize,
    /// Set by [`Sink::end`]: what a reader eevee stopped waiting for still hands over, after a
    /// cancel the provider never answered, goes nowhere, though the run hasn't ended yet.
    ended: bool,
}

impl Sink {
    fn stdout(&mut self, data: &[u8]) {
        if self.ended {
            return;
        }
        self.pending.extend_from_slice(data);
        while let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=at).collect();
            lock(&self.shared).line(&line);
        }
    }

    fn stderr(&mut self, data: &[u8]) {
        if self.ended {
            return;
        }
        let _ = self.stderr_file.write_all(data);
        self.stderr.extend_from_slice(data);
        let excess = self.stderr.len().saturating_sub(64 * 1024);
        self.stderr.drain(..excess);
    }

    /// The stream's last line, which has no newline; nothing goes out after it.
    fn end(&mut self) {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            lock(&self.shared).line(&line);
        }
        self.ended = true;
    }
}

/// How a command on a provider ended.
#[derive(Debug)]
pub(super) enum Command {
    Exited(i32),
    /// It reached its timeout and was stopped.
    TimedOut,
    Cancelled,
}

/// Runs `request` in environment `id` to its end, its timeout, or a cancel, which `cancelled`
/// reports and is polled every 50 ms; `stdin` is written and closed, when the request asks for
/// stdin, on a thread of its own, so a provider that stops reading it holds off neither the
/// timeout nor the cancel; `output` gets each chunk of output as it comes. If the provider
/// overruns the timeout by a minute, eevee cancels the command itself; if a cancel goes
/// unanswered for 30 seconds, or can't go out within a second, eevee stops waiting. For eevee's
/// own steps, which give `until`, eevee cancels the command and stops waiting at once at a
/// cancel or at `until`. The request itself, waiting for the provider's stdin behind another
/// message, stops at the cancel, ending `Cancelled`, and at `until` or the command's timeout,
/// ending `TimedOut`; one that fails before then, as when the provider took none of it, is the
/// provider's error at step `start`, the command not started. Once the command ends, or eevee stops it, eevee stops waiting for the
/// stdin's write (a message the provider read part of goes on out in the client: its docs say
/// why), and `behind` says whether it still is. An error says which step failed (`start`,
/// `send stdin to`, or `run`) and the provider's error.
#[allow(clippy::too_many_arguments)]
fn run_command(
    provider: &Provider,
    id: &EnvironmentId,
    request: &ExecRequest,
    stdin: Vec<u8>,
    cancelled: &dyn Fn() -> bool,
    until: Option<Instant>,
    behind: &mut Option<StdinBehind>,
    mut output: impl FnMut(Stream, Vec<u8>) + Send + 'static,
) -> Result<Command, (&'static str, SandboxError)> {
    // The request may wait for the provider's stdin behind another message: no longer than
    // the step's bound, or the command's own timeout, and not past a cancel.
    let wait = match until {
        Some(until) => until.saturating_duration_since(Instant::now()),
        None => Duration::from_secs(request.timeout_seconds),
    };
    let bound = Instant::now().checked_add(wait);
    let running = match provider.start_within(id, request, wait, cancelled) {
        Ok(running) => Arc::new(running),
        Err(_) if cancelled() => return Ok(Command::Cancelled),
        // Only the bound running out is a timeout. A request the provider took none of before
        // then, as when it stopped reading or closed its stdin, is the provider's error: the
        // command never started.
        Err(_) if bound.is_some_and(|bound| Instant::now() >= bound) => {
            return Ok(Command::TimedOut);
        }
        Err(e) => return Err(("start", e)),
    };
    *behind = Some(running.stdin_behind());
    // Set when the command ends or eevee stops it: the stdin's write then gives up.
    let stop_writing = Arc::new(AtomicBool::new(false));
    let writer = request.stdin.then(|| {
        let running = Arc::clone(&running);
        let stop = Arc::clone(&stop_writing);
        std::thread::spawn(move || {
            running.write_stdin(&stdin, true, &|| stop.load(Ordering::SeqCst))
        })
    });
    let reader = std::thread::spawn({
        let running = Arc::clone(&running);
        move || {
            while let Some((stream, data)) = running.next() {
                output(stream, data);
            }
        }
    });
    // `None`, never overdue, when the timeout is too far off to add to the clock.
    let overdue = Duration::from_secs(request.timeout_seconds)
        .checked_add(STOP_GRACE)
        .and_then(|wait| Instant::now().checked_add(wait));
    // When eevee asked the provider to stop it, and whether for a cancel.
    let mut stopped: Option<(Instant, bool)> = None;
    // The cancel returns at once, and goes out once the provider's stdin takes it, which a
    // message the provider paused reading may still hold.
    let stop = |by_cancel: bool| {
        stop_writing.store(true, Ordering::SeqCst);
        let _ = running.cancel();
        Some((Instant::now(), by_cancel))
    };
    while !reader.is_finished() {
        match stopped {
            // Eevee's own step stops waiting at once at a cancel, or at its bound, without the
            // provider's grace: nothing of it matters to the run then.
            None if cancelled() && until.is_some() => {
                stop(true);
                return Ok(Command::Cancelled);
            }
            None if cancelled() => stopped = stop(true),
            None if until.is_some_and(|until| Instant::now() >= until) => {
                stop(false);
                return Ok(Command::TimedOut);
            }
            None if overdue.is_some_and(|overdue| Instant::now() > overdue) => {
                stopped = stop(false);
            }
            // The provider doesn't answer, or, with the cancel not out after a second, isn't
            // reading its stdin; its reader ends when the provider does.
            Some((at, by_cancel))
                if at.elapsed() > cancel_grace()
                    || (at.elapsed() > UNSENT_CANCEL_GRACE && !running.cancel_sent()) =>
            {
                return Ok(match by_cancel {
                    true => Command::Cancelled,
                    false => Command::TimedOut,
                });
            }
            _ => {}
        }
        std::thread::sleep(POLL);
    }
    let _ = reader.join();
    // The command has ended: what it didn't read of its stdin needn't be written.
    stop_writing.store(true, Ordering::SeqCst);
    let wrote = writer.map(|writer| writer.join().unwrap_or(Ok(())));
    match stopped {
        Some((_, true)) => return Ok(Command::Cancelled),
        Some((_, false)) => return Ok(Command::TimedOut),
        None => {}
    }
    let ended = match Arc::try_unwrap(running) {
        Ok(running) => running.wait(),
        Err(_) => unreachable!("the reader and the writer, which held the others, have ended"),
    };
    match (ended, wrote) {
        (Ok(code), _) => Ok(Command::Exited(code)),
        (Err(e), _) if e.kind == ErrorKind::CommandTimeout => Ok(Command::TimedOut),
        // The provider's error that kept the stdin from being written says more.
        (Err(_), Some(Err(e))) => Err(("send stdin to", e)),
        (Err(e), _) => Err(("run", e)),
    }
}

/// A provider's exit code as the exit status a process on this machine would have had, so a
/// run's messages and its `exit_code` and `signal` read the same in both places: `128 + N` for
/// `N` from 1 to 64 is how a shell, and the contract, report a process signal `N` ended, so it
/// becomes that signal; any other code from 0 to 255 is an exit with it, and one outside that,
/// which no process exits with, a failure, read as 255.
fn exit_status(code: i32) -> ExitStatus {
    match (code, code.saturating_sub(128)) {
        (_, signal @ 1..=64) => ExitStatus::from_raw(signal),
        (0..=255, _) => ExitStatus::from_raw(code << 8),
        // No process exits so: a failure, as 255, never a success its low bits would make.
        _ => ExitStatus::from_raw(255 << 8),
    }
}

/// What a provider's error says, for the run's error.
fn provider_message(cli: Cli, doing: &str, error: &SandboxError) -> String {
    format!(
        "{} couldn't {doing} on the provider: {}: {}",
        cli.binary(),
        error.kind,
        tail(error.message.as_bytes())
    )
}

/// The run's error when it was cancelled between attempts.
fn cancelled(
    cli: Cli,
    shared: &Arc<Mutex<Shared>>,
    folder: &Path,
    transcript: &crate::once::Transcript,
) -> Error {
    lock(shared).ended(EndReason::Interrupted, Some("cancelled".into()));
    Error::new(
        Kind::Cancelled,
        format!(
            "{} was cancelled (transcript in {})",
            cli.binary(),
            folder.display()
        ),
    )
    .with_transcript(transcript)
}

/// Waits `wait`, or until `cancel` is set; whether it waited it all.
fn sleep(wait: Duration, cancel: &AtomicBool) -> bool {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
    }
    !cancel.load(Ordering::SeqCst)
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// `path`, absolute in the environment, relative to `/`.
fn relative(path: &Path) -> String {
    path_text(path).trim_start_matches('/').to_string()
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn idempotency_key() -> String {
    format!(
        "eevee-{}",
        random_hex().unwrap_or_else(|_| now_seconds().to_string())
    )
}

/// 16 random hex digits.
pub(crate) fn random_hex() -> Result<String, Error> {
    use std::io::Read;
    let mut bytes = [0u8; 8];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|e| Error::new(Kind::Failed, format!("can't read /dev/urandom: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::once::Transcript;
    use crate::streams::claude::ClaudeStream;

    #[test]
    fn the_start_check_looks_for_devins_own_config_only_below_full() {
        // At full Devin runs every call but those the deny rules name, which nothing in
        // `.devin/` overrides, and its config turns the other tools' imports off.
        assert!(project_names(Cli::Devin, Level::Full, false).is_empty());
        for level in [Level::ReadOnly, Level::Auto, Level::Ask] {
            assert_eq!(
                project_names(Cli::Devin, level, false),
                [".devin"],
                "{level:?}"
            );
        }
        let none = project_names(Cli::Devin, Level::None, false);
        assert!(
            none.contains(&".devin") && none.contains(&".mcp.json"),
            "{none:?}"
        );
        // The other CLIs' lists don't change at full.
        assert_eq!(
            project_names(Cli::Codex, Level::Full, false),
            [".codex/config.toml"]
        );
        assert_eq!(
            project_names(Cli::Claude, Level::Full, false),
            [".claude/settings.json", ".claude/settings.local.json"]
        );
    }

    #[test]
    fn a_carried_runs_workdir_is_the_one_archives_move_sessions_to() {
        let layout = Layout::new(true).unwrap();
        assert_eq!(layout.workdir(), carried_workdir());
        assert_eq!(carried_workdir(), Path::new("/tmp/eevee-run-session/work"));
    }

    #[test]
    fn the_start_check_looks_for_claudes_settings_only_where_they_load() {
        // run_once at a level with tools loads the project's settings
        // (`--setting-sources project`); a session (`--setting-sources=`) and safe mode don't.
        for level in [Level::ReadOnly, Level::Auto, Level::Full] {
            assert_eq!(
                project_names(Cli::Claude, level, false),
                [".claude/settings.json", ".claude/settings.local.json"],
                "{level:?}"
            );
        }
        assert!(project_names(Cli::Claude, Level::None, false).is_empty());
        for level in [Level::Ask, Level::Auto, Level::Full] {
            assert!(
                project_names(Cli::Claude, level, true).is_empty(),
                "{level:?}"
            );
        }
        // Codex's and Devin's sessions load what their runs do.
        for level in [Level::Ask, Level::Auto, Level::Full] {
            assert_eq!(
                project_names(Cli::Codex, level, true),
                project_names(Cli::Codex, level, false)
            );
            assert_eq!(
                project_names(Cli::Devin, level, true),
                project_names(Cli::Devin, level, false)
            );
        }
    }

    /// A provider stand-in that answers `initialize` and then, when `open`, reads its stdin
    /// until the client closes it, or else exits, which closes its connection. It runs nothing:
    /// [`retry_wait`] only asks whether the connection closed.
    fn stand_in_provider(open: bool) -> Provider {
        let script = r#"IFS= read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
printf '{"jsonrpc":"2.0","id":%s,"result":{"contract_versions":[1],"capabilities":{"snapshots":false,"network_allowlist":false,"services":false,"stdin":true,"max_lifetime_seconds":3600,"max_cpu":null,"max_memory":null}}}\n' "$id"
[ "$0" = open ] && exec cat >/dev/null"#;
        let command = [
            "/bin/sh",
            "-c",
            script,
            if open { "open" } else { "closed" },
        ];
        let command: Vec<String> = command.map(String::from).to_vec();
        Provider::spawn(&command, &serde_json::json!({}), &[]).unwrap()
    }

    fn sandbox_error(kind: ErrorKind, retry_after_seconds: Option<u64>) -> SandboxError {
        SandboxError {
            kind,
            message: "injected".into(),
            retry_after_seconds,
        }
    }

    #[test]
    fn a_passing_error_is_retried_three_times_with_doubling_waits() {
        let provider = stand_in_provider(true);
        for kind in [ErrorKind::NoResponse, ErrorKind::Quota] {
            let error = sandbox_error(kind, None);
            let waits: Vec<Option<Duration>> = (0..=RETRIES)
                .map(|attempt| retry_wait(&provider, &error, attempt))
                .collect();
            let seconds = |s| Some(Duration::from_secs(s));
            assert_eq!(waits, [seconds(1), seconds(2), seconds(4), None], "{kind}");
        }
    }

    #[test]
    fn the_providers_retry_after_lengthens_a_wait_up_to_the_ceiling() {
        let provider = stand_in_provider(true);
        let wait = |after: u64, attempt: u32| {
            retry_wait(
                &provider,
                &sandbox_error(ErrorKind::Quota, Some(after)),
                attempt,
            )
        };
        // Longer than the backoff, it is the wait; shorter, the backoff is.
        assert_eq!(wait(30, 0), Some(Duration::from_secs(30)));
        assert_eq!(wait(1, 2), Some(Duration::from_secs(4)));
        // At the ceiling, waited; past it, the run fails instead.
        let ceiling = MAX_RETRY_WAIT.as_secs();
        assert_eq!(wait(ceiling, 0), Some(MAX_RETRY_WAIT));
        assert_eq!(wait(ceiling + 1, 0), None);
        // Past the retries, however short the wait.
        assert_eq!(wait(1, RETRIES), None);
    }

    #[test]
    fn an_error_that_isnt_passing_is_never_retried() {
        let provider = stand_in_provider(true);
        for kind in [
            ErrorKind::CommandTimeout,
            ErrorKind::Auth,
            ErrorKind::NotFound,
            ErrorKind::Unsupported,
            ErrorKind::Invalid,
            ErrorKind::Provider,
        ] {
            let error = sandbox_error(kind, Some(1));
            assert_eq!(retry_wait(&provider, &error, 0), None, "{kind}");
        }
    }

    #[test]
    fn a_provider_whose_connection_closed_is_never_retried() {
        let provider = stand_in_provider(false);
        let until = Instant::now() + Duration::from_secs(10);
        while !provider.is_closed() {
            assert!(
                Instant::now() < until,
                "the provider's connection never closed"
            );
            std::thread::sleep(POLL);
        }
        let error = sandbox_error(ErrorKind::NoResponse, None);
        assert_eq!(retry_wait(&provider, &error, 0), None);
    }

    #[test]
    fn an_exit_code_outside_0_to_255_isnt_success() {
        for code in [256, 512, -256, -1, 1000] {
            let status = exit_status(code);
            assert!(!status.success(), "{code} reads as success");
        }
        assert!(exit_status(0).success());
        assert_eq!(exit_status(3).code(), Some(3));
        assert_eq!(exit_status(137).signal(), Some(9));
    }

    #[test]
    fn nothing_reaches_the_run_after_the_sinks_end() {
        // A reader eevee stopped waiting for, after a cancel the provider never answered, may
        // still hand over output while the environment is deleted, before the run has ended:
        // once its sink has ended it goes nowhere.
        let folder = std::env::temp_dir().join(format!("eevee-sink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let transcript = Transcript {
            raw: folder.join("raw"),
            events: folder.join("events"),
            stderr: folder.join("stderr"),
            export: None,
        };
        let (sender, receiver) = mpsc::channel();
        let (shared, stderr_file) =
            Shared::create(Box::new(ClaudeStream::new()), &transcript, Some(sender)).unwrap();
        let mut sink = Sink {
            shared,
            pending: Vec::new(),
            stderr_file,
            stderr: Vec::new(),
            dropped: 0,
            ended: false,
        };
        sink.stdout(br#"{"type":"system","subtype":"init","session_id":"s1","model":"m"}"#);
        sink.stderr(b"before\n");
        sink.end();
        sink.stdout(b"\n{\"type\":\"late\"}\n");
        sink.stderr(b"after\n");
        let sent: Vec<Event> = receiver.try_iter().collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let raw = std::fs::read_to_string(&transcript.raw).unwrap();
        assert!(!raw.contains("late"), "{raw}");
        assert_eq!(std::fs::read(&transcript.stderr).unwrap(), b"before\n");
        assert_eq!(sink.stderr, b"before\n");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
