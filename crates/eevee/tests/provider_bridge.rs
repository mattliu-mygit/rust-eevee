//! Socket bridges (`Additions::sockets`): on a provider, a relay in the environment listens at
//! each bridge's `env_path` and carries each connection to a fresh connection to its
//! `local_path` on this machine, over one long-running command's stdin and stdout. These tests
//! run a socket server on this machine and clients in the fake provider's environment, which
//! run on this machine too, under `$FAKE_PROVIDER_ROOT`.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`
//! ([`provider`]), as in `tests/provider_run.rs`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::spec::{Additions, Level, Login, Placement, SocketBridge};
use provider::*;

/// A client for the environment, run as `perl client.pl <socket> <size> <seed> <result>
/// [<barrier folder>]` from the environment's root: it connects to `<socket>`; with a barrier,
/// marks itself there and waits until two clients have; then sends `<size>` bytes made from
/// `<seed>` (for ever when `<size>` is `endless`), closes its writing side, reads until the end,
/// and writes `got <n> bytes, same` or `got <n> bytes, different` to `<result>`.
const CLIENT: &str = r#"use strict;
use IO::Socket::UNIX;
use Socket qw(SOCK_STREAM);
$SIG{PIPE} = 'IGNORE';
my ($path, $size, $seed, $result, $barrier) = @ARGV;
my $report = sub { open(my $out, '>', $result) or die; print $out "$_[0]\n"; close $out; };
my $socket = IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => $path)
  or do { $report->("can't connect: $!"); exit 1 };
if (defined $barrier) {
  mkdir $barrier;
  open(my $mark, '>', "$barrier/$seed") or die; close $mark;
  my $until = time + 20;
  while (time < $until) {
    opendir(my $folder, $barrier) or die;
    my @marks = grep { !/^\./ } readdir $folder;
    last if @marks >= 2;
    select(undef, undef, undef, 0.05);
  }
}
my $unit = join '', map { chr(($_ * 31 + $seed) % 256) } 0 .. 4095;
my $endless = $size eq 'endless';
my $data = $endless ? $unit x 16 : substr($unit x (int($size / 4096) + 1), 0, $size);
my $writer = fork;
die "fork: $!" unless defined $writer;
if (!$writer) {
  while (1) {
    my $at = 0;
    while ($at < length $data) {
      my $wrote = syswrite($socket, $data, 65536, $at);
      exit 0 unless defined $wrote;
      $at += $wrote;
    }
    last unless $endless;
  }
  shutdown($socket, 1);
  exit 0;
}
my $got = '';
while (1) {
  my $read = sysread($socket, $got, 65536, length $got);
  last unless $read;
}
waitpid($writer, 0);
$report->("got " . length($got) . " bytes, " . ($got eq $data ? "same" : "different"));
"#;

/// A `perl` stand-in that, run as the relay (`perl -e …`) of the socket at `marker`, writes its pid and its
/// environment to the test's folder, then runs the real `perl`.
fn recording_perl(world: &World, marker: &str) {
    world.stand_in(
        "perl",
        &format!(
            "case \"$1 $*\" in \"-e \"*'{marker}'*) echo $$ >\"$dir/relay-pid\"; \
             env >\"$dir/relay-env\";; esac\nexec /usr/bin/perl \"$@\""
        ),
    );
}

/// What an echo server on this machine saw.
#[derive(Default)]
struct Seen {
    active: usize,
    peak: usize,
    received: usize,
    ended: usize,
}

/// An echo server listening at `path` on this machine: each connection gets back what it sends,
/// and the server's writing side closes once the connection's has.
fn echo_server(path: &Path) -> Arc<Mutex<Seen>> {
    let listener = UnixListener::bind(path).unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    std::thread::spawn({
        let seen = Arc::clone(&seen);
        move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    {
                        let mut seen = seen.lock().unwrap();
                        seen.active += 1;
                        seen.peak = seen.peak.max(seen.active);
                    }
                    let mut buffer = vec![0; 64 * 1024];
                    while let Ok(n @ 1..) = stream.read(&mut buffer) {
                        if stream.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                        seen.lock().unwrap().received += n;
                    }
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let mut seen = seen.lock().unwrap();
                    seen.active -= 1;
                    seen.ended += 1;
                });
            }
        }
    });
    seen
}

/// A Claude stand-in that reads its prompt, runs `clients` from the environment's root (with
/// `$client` the client script), waits for them, and replays a short answer.
fn claude_with_clients(world: &World, clients: &str) {
    let client = world.path().join("client.pl");
    std::fs::write(&client, CLIENT).unwrap();
    world.stand_in(
        "claude",
        &format!(
            "cat >/dev/null\nclient='{}'\ncd \"$FAKE_PROVIDER_ROOT\" || exit 1\n{clients}\nwait\n\
             cat '{}'",
            client.display(),
            fixture("claude/text-blocks.jsonl").display()
        ),
    );
}

fn result(world: &World, name: &str) -> String {
    std::fs::read_to_string(world.path().join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .trim()
        .to_string()
}

fn bridge(env_path: &str, local_path: PathBuf) -> SocketBridge {
    SocketBridge {
        env_path: env_path.into(),
        local_path,
    }
}

#[test]
fn a_socket_bridge_carries_two_concurrent_connections_both_ways() {
    let world = World::new("bridge-two");
    let local = world.path().join("s.sock");
    let seen = echo_server(&local);
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/b.sock 300000 1 \"$dir/result-1\" \"$dir/barrier\" &\n\
         perl \"$client\" tmp/b.sock 300000 2 \"$dir/result-2\" \"$dir/barrier\" &",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/b.sock", local)];
    let (outcome, _) = run(&spec, "Go.");
    assert_eq!(outcome.unwrap().answer, "First part.\n\nSecond part.");
    assert_eq!(result(&world, "result-1"), "got 300000 bytes, same");
    assert_eq!(result(&world, "result-2"), "got 300000 bytes, same");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.peak, 2);
    assert_eq!(seen.received, 600000);
    assert_eq!(seen.ended, 2);
    assert!(world.environments().is_empty());
    world.assert_no_secret();
}

#[test]
fn a_slow_connection_holds_up_no_other() {
    // This machine's server for the first bridge never reads: its connection fills its window
    // and waits, while the second bridge's carries 300 KB both ways. (The first client, which
    // holds none of the CLI's pipes and isn't its job, ends with the environment.)
    let world = World::new("bridge-slow");
    let stuck = world.path().join("stuck.sock");
    let listener = UnixListener::bind(&stuck).unwrap();
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().take(1).collect();
        std::thread::sleep(Duration::from_secs(120));
        drop(held);
    });
    let local = world.path().join("s.sock");
    let seen = echo_server(&local);
    claude_with_clients(
        &world,
        "(perl \"$client\" tmp/stuck.sock endless 8 \"$dir/result-stuck\" \\\n\
             </dev/null >/dev/null 2>&1 &)\n\
         sleep 1\n\
         perl \"$client\" tmp/echo.sock 300000 9 \"$dir/result-echo\"",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![
        bridge("/tmp/stuck.sock", stuck),
        bridge("/tmp/echo.sock", local),
    ];
    let started = Instant::now();
    let (outcome, _) = run(&spec, "Go.");
    outcome.unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(result(&world, "result-echo"), "got 300000 bytes, same");
    assert_eq!(seen.lock().unwrap().received, 300000);
    assert!(world.environments().is_empty());
}

#[test]
fn a_bridge_survives_large_frames() {
    // 1 MiB each way, sent in writes of up to 64 KiB, on one connection.
    let world = World::new("bridge-large");
    let local = world.path().join("s.sock");
    let seen = echo_server(&local);
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/large.sock 1048576 7 \"$dir/result\" &",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/large.sock", local)];
    let (outcome, _) = run(&spec, "Go.");
    outcome.unwrap();
    assert_eq!(result(&world, "result"), "got 1048576 bytes, same");
    assert_eq!(seen.lock().unwrap().received, 1048576);
    assert!(world.environments().is_empty());
}

#[test]
fn the_relay_never_receives_the_login_variable() {
    let world = World::new("bridge-login");
    let local = world.path().join("s.sock");
    let _seen = echo_server(&local);
    recording_perl(&world, "tmp/login-relay.sock");
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/login-relay.sock 1000 3 \"$dir/result\" &",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/login-relay.sock", local)];
    let (outcome, _) = run(&spec, "Go.");
    outcome.unwrap();
    assert_eq!(result(&world, "result"), "got 1000 bytes, same");
    let env = result(&world, "relay-env");
    assert!(!env.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{env}");
    for secret in secrets() {
        assert!(!env.contains(&secret), "the relay got {secret:?}");
    }
    world.assert_no_secret();
}

#[test]
fn a_connection_this_machine_refuses_closes_cleanly() {
    // The first bridge's socket here has no server: its client's connection closes without
    // data, and the second bridge, in the same run, carries its connection.
    let world = World::new("bridge-refused");
    let local = world.path().join("s.sock");
    let seen = echo_server(&local);
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/refused.sock 5000 4 \"$dir/result-refused\"\n\
         perl \"$client\" tmp/echo.sock 5000 5 \"$dir/result-echo\"",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![
        bridge("/tmp/refused.sock", world.path().join("nobody.sock")),
        bridge("/tmp/echo.sock", local),
    ];
    let started = Instant::now();
    let (outcome, _) = run(&spec, "Go.");
    outcome.unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(result(&world, "result-refused"), "got 0 bytes, different");
    assert_eq!(result(&world, "result-echo"), "got 5000 bytes, same");
    assert_eq!(seen.lock().unwrap().ended, 1);
    assert!(world.environments().is_empty());
}

#[test]
fn a_cancel_mid_transfer_ends_both_sides() {
    let world = World::new("bridge-cancel");
    let local = world.path().join("s.sock");
    let seen = echo_server(&local);
    recording_perl(&world, "tmp/cancel-relay.sock");
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/cancel-relay.sock endless 6 \"$dir/result\" &",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/cancel-relay.sock", local)];
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::spawn({
        let (cancel, seen) = (Arc::clone(&cancel), Arc::clone(&seen));
        move || {
            let until = Instant::now() + Duration::from_secs(30);
            while seen.lock().unwrap().received < 512 * 1024 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::SeqCst);
        }
    });
    let (outcome, _) = run_cancelled(&spec, "Go.", &cancel);
    let error = outcome.unwrap_err();
    assert_eq!(error.kind, Kind::Cancelled, "{error}");
    assert!(seen.lock().unwrap().received >= 512 * 1024);
    // This machine's connection has closed, and the relay has ended.
    let until = Instant::now() + Duration::from_secs(5);
    while seen.lock().unwrap().ended < 1 {
        assert!(Instant::now() < until, "the connection here is still open");
        std::thread::sleep(Duration::from_millis(20));
    }
    let relay: i32 = result(&world, "relay-pid").parse().unwrap();
    support::assert_ends_soon(relay, "the relay");
    assert!(world.environments().is_empty());
}

#[test]
fn on_this_machine_a_bridge_changes_nothing() {
    let world = World::new("bridge-local");
    world.stand_in(
        "claude",
        &format!(
            "cat >/dev/null\ncat '{}'",
            fixture("claude/text-blocks.jsonl").display()
        ),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.placement = Placement::Local;
    spec.login = Login::Stored;
    spec.additions = Additions {
        env: BTreeMap::from([(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", world.bin().display()),
        )]),
        sockets: vec![bridge("/tmp/local.sock", world.path().join("s.sock"))],
        ..Additions::default()
    };
    let (outcome, _) = run(&spec, "Go.");
    assert_eq!(outcome.unwrap().answer, "First part.\n\nSecond part.");
    assert!(world.sent("exec").is_empty());
}

#[test]
fn a_bridge_the_spec_cant_keep_is_refused() {
    let world = World::new("bridge-refusals");
    let provider = world.provider();
    for (env_path, local_path, why) in [
        ("tmp/relative.sock", "/tmp/s.sock", "absolute"),
        ("/tmp/eevee-run-1/s.sock", "/tmp/s.sock", "run's folder"),
        ("/tmp/s.sock", "relative.sock", "absolute"),
        (
            &*format!("/tmp/{}.sock", "x".repeat(110)),
            "/tmp/s.sock",
            "long",
        ),
    ] {
        let mut spec = world.spec(claude(), Level::None, &provider);
        spec.additions.sockets = vec![bridge(env_path, local_path.into())];
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{env_path}");
        assert!(error.message.contains(why), "{env_path}: {error}");
    }
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![
        bridge("/tmp/same.sock", "/tmp/a.sock".into()),
        bridge("/tmp/same.sock", "/tmp/b.sock".into()),
    ];
    let error = spec.check().unwrap_err();
    assert!(error.message.contains("twice"), "{error}");

    // A provider that can't give a command stdin can't carry a bridge.
    let provider = world.provider_with(serde_json::json!([]), serde_json::json!({"stdin": false}));
    // Devin, whose prompt is a file, needs no stdin of its own.
    let mut spec = world.spec(devin(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/s.sock", "/tmp/s.sock".into())];
    let (outcome, _) = run(&spec, "Go.");
    let error = outcome.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("socket"), "{error}");
    assert!(world.sent("create").is_empty());
}
