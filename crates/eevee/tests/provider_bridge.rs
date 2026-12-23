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
    let local = world.socket("s.sock");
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
    let stuck = world.socket("stuck.sock");
    let listener = UnixListener::bind(&stuck).unwrap();
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().take(1).collect();
        std::thread::sleep(Duration::from_secs(120));
        drop(held);
    });
    let local = world.socket("s.sock");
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
    let local = world.socket("s.sock");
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
    let local = world.socket("s.sock");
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
    let local = world.socket("s.sock");
    let seen = echo_server(&local);
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/refused.sock 5000 4 \"$dir/result-refused\"\n\
         perl \"$client\" tmp/echo.sock 5000 5 \"$dir/result-echo\"",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![
        bridge("/tmp/refused.sock", world.socket("nobody.sock")),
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
    let local = world.socket("s.sock");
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
    support::kill::assert_gone_soon(relay, "the relay");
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
        sockets: vec![bridge("/tmp/local.sock", world.socket("s.sock"))],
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
        // Spelled other than plainly, a path could name another bridge's socket, which its
        // relay would replace.
        ("/tmp//s.sock", "/tmp/s.sock", "plain"),
        ("/tmp/./s.sock", "/tmp/s.sock", "plain"),
        ("/tmp/s.sock/", "/tmp/s.sock", "plain"),
        ("//tmp/s.sock", "/tmp/s.sock", "plain"),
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
    // One under another: the relay couldn't make the folder its socket would be in.
    for (first, second) in [("/srv/a", "/srv/a/b"), ("/srv/a/b", "/srv/a")] {
        let mut spec = world.spec(claude(), Level::None, &provider);
        spec.additions.sockets = vec![
            bridge(first, "/tmp/a.sock".into()),
            bridge(second, "/tmp/b.sock".into()),
        ];
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("under"), "{error}");
    }

    // The relay's exit code says which bridge it couldn't listen at, as 10 + its index: at most
    // 32 bridges keep it under 256.
    let mut spec = world.spec(claude(), Level::None, &provider);
    let many = |count: usize| {
        (0..count)
            .map(|i| bridge(&format!("/tmp/s{i}.sock"), "/tmp/s.sock".into()))
            .collect::<Vec<_>>()
    };
    spec.additions.sockets = many(32);
    spec.check().unwrap();
    spec.additions.sockets = many(33);
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("33 bridges"), "{error}");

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

/// The relay's frames as a forging relay sends them: the connection's id, the kind, and the
/// payload, as the bridge's protocol lays them out.
fn frame(id: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = id.to_be_bytes().to_vec();
    frame.push(kind);
    frame.extend((payload.len() as u32).to_be_bytes());
    frame.extend(payload);
    frame
}

const OPEN: u8 = 1;
const DATA: u8 = 2;
const CLOSE: u8 = 3;
const WINDOW: u8 = 4;
const READY: u8 = 5;

/// A forging relay at the socket `marker`: a `perl` stand-in that, run as that relay, writes its
/// pid to `relay-pid`, sends ready, waits until the CLI has started ([`claude_waiting`] says
/// so in `cli-started`), then sends `frames` as they are, and writes each frame this machine
/// sends it to `relay-in` as `<id> <kind> <payload's first 8 bytes in hex>`, until its stdin
/// ends. Any other `perl` runs the real one.
fn forging_relay(world: &World, marker: &str, frames: &[u8]) {
    std::fs::write(world.path().join("ready.bin"), frame(0, READY, &[])).unwrap();
    std::fs::write(world.path().join("frames.bin"), frames).unwrap();
    std::fs::write(
        world.path().join("forger.pl"),
        r#"use strict;
my $dir = shift;
open(my $pid, '>', "$dir/relay-pid") or die; print $pid "$$\n"; close $pid;
binmode STDIN; binmode STDOUT;
open(my $ready, '<', "$dir/ready.bin") or die; binmode $ready;
my $hello = do { local $/; <$ready> }; close $ready;
syswrite(STDOUT, $hello) == length $hello or die;
for (1 .. 400) { last if -e "$dir/cli-started"; select(undef, undef, undef, 0.05); }
open(my $frames, '<', "$dir/frames.bin") or die; binmode $frames;
my $all = do { local $/; <$frames> }; close $frames;
my $at = 0;
while ($at < length $all) { my $n = syswrite(STDOUT, $all, 65536, $at); die unless defined $n; $at += $n; }
open(my $log, '>>', "$dir/relay-in") or die; select((select($log), $| = 1)[0]);
my $in = '';
while (sysread(STDIN, $in, 65536, length $in)) {
  while (length($in) >= 9) {
    my ($id, $kind, $len) = unpack('NCN', $in);
    last if length($in) < 9 + $len;
    my $payload = substr($in, 9, $len);
    substr($in, 0, 9 + $len) = '';
    print $log "$id $kind " . unpack('H*', substr($payload, 0, 8)) . "\n";
  }
}
"#,
    )
    .unwrap();
    world.stand_in(
        "perl",
        &format!(
            "case \"$1 $*\" in \"-e \"*'{marker}'*) exec /usr/bin/perl \"$dir/forger.pl\" \"$dir\";; \
             esac\nexec /usr/bin/perl \"$@\""
        ),
    );
}

/// A Claude stand-in that says it started in `cli-started`, reads its prompt, waits up to 10 s
/// until `until` (a shell condition) holds, then replays a short answer.
fn claude_waiting(world: &World, until: &str) {
    world.stand_in(
        "claude",
        &format!(
            "touch \"$dir/cli-started\"\ncat >/dev/null\ni=0\nwhile [ $i -lt 200 ]; do {until} && break; sleep 0.05; \
             i=$((i+1)); done\ncat '{}'",
            fixture("claude/text-blocks.jsonl").display()
        ),
    );
}

/// The shell condition that the forging relay has ended: eevee cancels it when the bridges end.
const RELAY_ENDED: &str =
    "[ -s \"$dir/relay-pid\" ] && ! kill -0 \"$(cat \"$dir/relay-pid\")\" 2>/dev/null";

/// What the run said about its bridges ending.
fn bridge_statuses(events: &[eevee::events::Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            eevee::events::Event::Status { text } if text.contains("socket bridges") => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

/// A forged stream from the relay that breaks the protocol ends every bridge: the run still
/// succeeds, as its CLI did, and says which bridges broke, in its outcome and a status; this
/// machine connects to nothing but the bridges' `local_path`s.
#[test]
fn a_relay_that_breaks_the_protocol_ends_the_bridges() {
    let big = vec![b'x'; 64 * 1024];
    let mut overrun = frame(1, OPEN, &0u32.to_be_bytes());
    for _ in 0..12 {
        overrun.extend(frame(1, DATA, &big));
    }
    let mut oversized = 1u32.to_be_bytes().to_vec();
    oversized.push(DATA);
    oversized.extend((64 * 1024 + 1u32).to_be_bytes());
    let mut reused = frame(1, OPEN, &0u32.to_be_bytes());
    reused.extend(frame(1, CLOSE, &[1]));
    reused.extend(frame(1, OPEN, &0u32.to_be_bytes()));
    let mut backwards = frame(5, OPEN, &0u32.to_be_bytes());
    backwards.extend(frame(5, CLOSE, &[1]));
    backwards.extend(frame(3, OPEN, &0u32.to_be_bytes()));
    let mut window = frame(1, OPEN, &0u32.to_be_bytes());
    window.extend(frame(1, WINDOW, &1u32.to_be_bytes()));
    // The cases are independent runs, side by side.
    let cases = [
        (
            "index",
            frame(1, OPEN, &2u32.to_be_bytes()),
            "isn't the bridge's protocol",
            false,
        ),
        (
            "path",
            frame(1, OPEN, b"decoy.sock"),
            "isn't the bridge's protocol",
            true,
        ),
        ("queue", overrun, "isn't the bridge's protocol", false),
        ("window", window, "isn't the bridge's protocol", false),
        ("oversized", oversized, "over 64 KiB", false),
        ("reused", reused, "isn't the bridge's protocol", false),
        ("backwards", backwards, "isn't the bridge's protocol", false),
        (
            "zero",
            frame(0, OPEN, &0u32.to_be_bytes()),
            "isn't the bridge's protocol",
            false,
        ),
    ];
    // Each case's stand-ins are written before any case starts a process (see
    // `support::side_by_side`).
    let worlds: Vec<World> = (cases.iter())
        .map(|(name, frames, ..)| {
            let world = World::new(&format!("bridge-forged-{name}"));
            forging_relay(&world, "tmp/forged.sock", frames);
            claude_waiting(&world, RELAY_ENDED);
            world
        })
        .collect();
    support::side_by_side(cases.len(), |case| {
        let (name, _, why, decoy) = &cases[case];
        let world = &worlds[case];
        // The bridges' socket here accepts and never reads, so what the relay sends piles up.
        let local = world.socket("s.sock");
        let listener = UnixListener::bind(&local).unwrap();
        let accepted = Arc::new(Mutex::new(Vec::new()));
        std::thread::spawn({
            let accepted = Arc::clone(&accepted);
            move || {
                for stream in listener.incoming().flatten() {
                    accepted.lock().unwrap().push(stream);
                }
            }
        });
        // A socket a forged open names by its path, which this machine must never reach.
        let decoy_path = world.socket("decoy.sock");
        let decoy_listener = UnixListener::bind(&decoy_path).unwrap();
        decoy_listener.set_nonblocking(true).unwrap();
        let provider = world.provider();
        let mut spec = world.spec(claude(), Level::None, &provider);
        spec.additions.sockets = vec![
            bridge("/tmp/forged.sock", local),
            bridge("/tmp/second.sock", world.socket("second.sock")),
        ];
        let (outcome, events) = run(&spec, "Go.");
        let outcome = outcome.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(outcome.answer, "First part.\n\nSecond part.", "{name}");
        assert_eq!(
            outcome.bridges_failed,
            ["/tmp/forged.sock", "/tmp/second.sock"],
            "{name}"
        );
        let statuses = bridge_statuses(&events);
        assert_eq!(statuses.len(), 1, "{name}: {statuses:?}");
        assert!(statuses[0].contains(why), "{name}: {statuses:?}");
        if *decoy {
            assert!(
                decoy_listener.accept().is_err(),
                "{name}: this machine reached the decoy"
            );
        }
        assert!(world.environments().is_empty(), "{name}");
    });
}

/// Bridges that broke while the CLI ran stay in the outcome through what runs after the CLI's
/// command, its after commands and the read back of its output; a run that fails there has no
/// outcome, and its error says only why it failed.
#[test]
fn bridges_that_broke_are_reported_after_the_after_commands() {
    let cases = [("after-ok", "true", true), ("after-fails", "exit 3", false)];
    let worlds: Vec<World> = (cases.iter())
        .map(|(name, ..)| {
            let world = World::new(&format!("bridge-after-{name}"));
            forging_relay(
                &world,
                "tmp/forged.sock",
                &frame(0, OPEN, &0u32.to_be_bytes()),
            );
            claude_waiting(&world, RELAY_ENDED);
            world
        })
        .collect();
    support::side_by_side(cases.len(), |case| {
        let (name, after, succeeds) = cases[case];
        let world = &worlds[case];
        let provider = world.provider();
        let mut spec = world.spec(claude(), Level::None, &provider);
        spec.additions.sockets = vec![bridge("/tmp/forged.sock", world.socket("s.sock"))];
        spec.after = vec![after.into()];
        let (outcome, events) = run(&spec, "Go.");
        assert_eq!(bridge_statuses(&events).len(), 1, "{name}: {events:?}");
        match (outcome, succeeds) {
            (Ok(outcome), true) => {
                assert_eq!(outcome.bridges_failed, ["/tmp/forged.sock"], "{name}")
            }
            (Err(error), false) => {
                assert!(
                    error.message.contains("after command 1 of 1 exited 3"),
                    "{name}: {error}"
                )
            }
            (outcome, _) => panic!("{name}: {outcome:?}"),
        }
        assert!(world.environments().is_empty(), "{name}");
    });
}

/// The relay opens one connection more than 32 at once: this machine answers it with an abort
/// and carries on, the bridges unbroken.
#[test]
fn a_33rd_connection_is_refused_and_the_bridges_go_on() {
    let world = World::new("bridge-forged-33");
    let local = world.socket("s.sock");
    let seen = echo_server(&local);
    let frames: Vec<u8> = (1..=33)
        .flat_map(|id| frame(id, OPEN, &0u32.to_be_bytes()))
        .collect();
    forging_relay(&world, "tmp/many.sock", &frames);
    claude_waiting(&world, "grep -q '^33 3 01$' \"$dir/relay-in\" 2>/dev/null");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/many.sock", local)];
    let (outcome, events) = run(&spec, "Go.");
    let outcome = outcome.unwrap();
    assert!(outcome.bridges_failed.is_empty(), "{outcome:?}");
    assert_eq!(bridge_statuses(&events), Vec::<String>::new());
    let sent = result(&world, "relay-in");
    let aborts: Vec<&str> = sent
        .lines()
        .filter(|line| line.ends_with(" 3 01"))
        .collect();
    assert_eq!(aborts, ["33 3 01"], "{sent}");
    assert!(seen.lock().unwrap().peak <= 32);
}

/// The relay is started during the setup, but carries the CLI's connections for the CLI's whole
/// timeout: a CLI that connects after the setup's time is up still gets through.
#[test]
fn a_bridge_outlives_the_setup_timeout() {
    let world = World::new("bridge-after-setup");
    let local = world.socket("s.sock");
    let seen = echo_server(&local);
    claude_with_clients(
        &world,
        "sleep 4\nperl \"$client\" tmp/late.sock 1000 3 \"$dir/result\" &",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(30);
    placement(&mut spec).setup_timeout = Duration::from_secs(3);
    spec.additions.sockets = vec![bridge("/tmp/late.sock", local)];
    let (outcome, _) = run(&spec, "Go.");
    let outcome = outcome.unwrap();
    assert!(outcome.bridges_failed.is_empty(), "{outcome:?}");
    assert_eq!(result(&world, "result"), "got 1000 bytes, same");
    assert_eq!(seen.lock().unwrap().received, 1000);
}

#[test]
fn a_relay_that_ends_during_the_setup_fails_the_run_before_the_cli_starts() {
    // A before command kills the relay: the CLI never runs without its bridges.
    let world = World::new("bridge-relay-dies");
    let ran = world.path().join("ran");
    world.stand_in("claude", &format!("echo ran >>'{}'", ran.display()));
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    let name = format!("dies-{}", std::process::id());
    spec.additions.sockets = vec![bridge(
        &format!("/tmp/{name}.sock"),
        world.socket("never.sock"),
    )];
    // The pattern is put together inside sh, so sh's own argv doesn't hold it.
    spec.before = vec![format!("p='{name}'; pkill -f \"tmp/$p.sock\"; sleep 1")];
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("before claude started"), "{error}");
    assert!(!ran.exists(), "the CLI ran with its bridges gone");
    assert!(world.environments().is_empty());
}

#[test]
fn a_local_path_too_long_for_a_socket_address_still_connects() {
    // The server listens at a short path; the bridge's local_path reaches it through a link
    // whose own path is longer than a socket's address holds (about 104 bytes).
    let world = World::new("bridge-long-local");
    let local = world.socket("s.sock");
    let seen = echo_server(&local);
    let deep = world
        .path()
        .join("a-folder-name-long-enough-to-pass-the-limit".repeat(3));
    std::fs::create_dir_all(&deep).unwrap();
    let long = deep.join("link-to-the-server.sock");
    assert!(long.as_os_str().len() > 110, "{}", long.display());
    std::os::unix::fs::symlink(&local, &long).unwrap();
    claude_with_clients(
        &world,
        "perl \"$client\" tmp/long.sock 1000 1 \"$dir/result-1\"",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/long.sock", long)];
    let (outcome, _) = run(&spec, "Go.");
    outcome.unwrap();
    assert_eq!(result(&world, "result-1"), "got 1000 bytes, same");
    assert_eq!(seen.lock().unwrap().received, 1000);
    // eevee's own short path to it goes with the run, once its threads are done.
    let mine = || -> Vec<_> {
        std::fs::read_dir("/tmp")
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("eevee-bridge-")
            })
            .filter(|entry| {
                std::fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|link| {
                        std::fs::read_link(link.path()).ok().as_deref()
                            == Some(&*deep.join("link-to-the-server.sock"))
                    })
            })
            .collect()
    };
    let since = Instant::now();
    while !mine().is_empty() && since.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let left = mine();
    assert!(
        left.is_empty(),
        "left behind: {:?}",
        left.iter().map(|e| e.path()).collect::<Vec<_>>()
    );
}

/// A client for the environment, run as `perl churn.pl <socket> <holds> <rounds> <result>`: it
/// holds `<holds>` connections open, then `<rounds>` times connects, asks for `hi`, reads to
/// the end, and closes; it writes `missed <n> of <rounds>` to `<result>`. It polls for the end
/// rather than wait in `sysread`: on macOS a reader blocked on a Unix socket now and then misses
/// the wakeup for the end its peer's `shutdown` sends right after writing, a kernel race this
/// test isn't about.
const CHURN: &str = r#"use strict;
use POSIX ();
use IO::Socket::UNIX;
use Socket qw(SOCK_STREAM);
$SIG{PIPE} = 'IGNORE';
my ($path, $holds, $rounds, $result) = @ARGV;
my @held;
for (1 .. $holds) {
  my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => $path) or die "hold: $!";
  syswrite($s, 'h');
  push @held, $s;
}
select(undef, undef, undef, 1);
my $missed = 0;
for (1 .. $rounds) {
  my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => $path) or do { $missed++; next };
  syswrite($s, 'c');
  $s->blocking(0);
  my $got = '';
  for (1 .. 2000) {
    my $n = sysread($s, $got, 64, length $got);
    last if defined $n && $n == 0;
    last if !defined $n && $! != POSIX::EAGAIN;
    select(undef, undef, undef, 0.005) unless $n;
  }
  close $s;
  $missed++ unless $got eq 'hi';
}
open(my $out, '>', $result) or die;
print $out "missed $missed of $rounds\n";
close $out;
"#;

#[test]
fn a_connection_under_the_cap_is_never_refused() {
    // 31 connections stay open while one more at a time opens and closes: the 32nd is always
    // under the cap at both ends, however soon after the last one's close the next one opens.
    let world = World::new("bridge-cap-churn");
    let local = world.socket("s.sock");
    let listener = UnixListener::bind(&local).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut first = [0u8; 1];
                if stream.read_exact(&mut first).is_err() {
                    return;
                }
                if first[0] == b'c' {
                    let _ = stream.write_all(b"hi");
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                let mut rest = [0u8; 64];
                while let Ok(1..) = stream.read(&mut rest) {}
            });
        }
    });
    let churn = world.path().join("churn.pl");
    std::fs::write(&churn, CHURN).unwrap();
    world.stand_in(
        "claude",
        &format!(
            "cat >/dev/null\ncd \"$FAKE_PROVIDER_ROOT\" || exit 1\n\
             perl '{}' tmp/cap.sock 31 300 \"$dir/result\"\ncat '{}'",
            churn.display(),
            fixture("claude/text-blocks.jsonl").display()
        ),
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.timeout = Duration::from_secs(60);
    spec.additions.sockets = vec![bridge("/tmp/cap.sock", local)];
    let (outcome, _) = run(&spec, "Go.");
    let outcome = outcome.unwrap();
    assert!(outcome.bridges_failed.is_empty(), "{outcome:?}");
    assert_eq!(result(&world, "result"), "missed 0 of 300");
}

#[test]
fn a_relay_that_cant_listen_or_start_fails_naming_the_path_and_its_exit() {
    // A file mount at /srv/taken: the relay can't make the folder its socket goes in, and exits
    // 10 before it listens.
    let world = World::new("bridge-cant-listen");
    let ran = world.path().join("ran");
    world.stand_in("claude", &format!("echo ran >>'{}'", ran.display()));
    let taken = world.path().join("taken");
    std::fs::write(&taken, "a file").unwrap();
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    placement(&mut spec).mounts = vec![eevee::spec::Mount {
        local: taken,
        at: "/srv/taken".into(),
        read_only: false,
    }];
    spec.additions.sockets = vec![bridge("/srv/taken/s.sock", world.socket("s.sock"))];
    spec.check().unwrap();
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("/srv/taken/s.sock"), "{error}");
    assert!(error.message.contains("exited 10"), "{error}");
    assert!(!ran.exists(), "the CLI ran");
    assert!(world.environments().is_empty());

    // An image without perl: the relay's command exits 127.
    let world = World::new("bridge-no-perl");
    world.stand_in("claude", &format!("echo ran >>'{}'", ran.display()));
    world.stand_in(
        "perl",
        "case \"$1 $*\" in \"-e \"*'tmp/no-perl.sock'*) exit 127;; esac\nexec /usr/bin/perl \"$@\"",
    );
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.additions.sockets = vec![bridge("/tmp/no-perl.sock", world.socket("s.sock"))];
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("exited 127"), "{error}");
    assert!(error.message.contains("perl not found"), "{error}");
    assert!(world.environments().is_empty());
}

#[test]
fn a_bridge_on_an_output_an_answer_file_or_a_mount_is_refused() {
    // The relay's socket would stand where the run reads a file back, or where a mount put
    // something: refused before anything is created.
    let world = World::new("bridge-collisions");
    let file = world.path().join("mounted");
    std::fs::write(&file, "x").unwrap();
    let folder = world.path().join("mounted-folder");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("inside"), "x").unwrap();
    let provider = world.provider();
    let mount = |local: &Path, at: &str| eevee::spec::Mount {
        local: local.to_path_buf(),
        at: at.into(),
        read_only: false,
    };
    for (name, env_path, outputs, mounts, why) in [
        (
            "output",
            "/srv/out.txt",
            vec!["/srv/out.txt"],
            vec![],
            "output",
        ),
        (
            "under-output",
            "/srv/out/s.sock",
            vec!["/srv/out"],
            vec![],
            "output",
        ),
        (
            "above-output",
            "/srv/out",
            vec!["/srv/out/a.txt"],
            vec![],
            "output",
        ),
        (
            "mount",
            "/srv/m",
            vec![],
            vec![mount(&file, "/srv/m")],
            "mount",
        ),
        (
            "above-mount",
            "/srv",
            vec![],
            vec![mount(&file, "/srv/m")],
            "mount",
        ),
        (
            "in-mount",
            "/srv/f/inside",
            vec![],
            vec![mount(&folder, "/srv/f")],
            "mount",
        ),
    ] {
        let mut spec = world.spec(claude(), Level::None, &provider);
        placement(&mut spec).outputs = outputs.into_iter().map(PathBuf::from).collect();
        placement(&mut spec).mounts = mounts;
        spec.additions.sockets = vec![bridge(env_path, world.socket("s.sock"))];
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{name}: {error}");
        assert!(error.message.contains(env_path), "{name}: {error}");
        assert!(error.message.contains(why), "{name}: {error}");
    }
    // A new file in a folder mount is fine: the relay makes its socket there.
    let mut spec = world.spec(claude(), Level::None, &provider);
    placement(&mut spec).mounts = vec![mount(&folder, "/srv/f")];
    spec.additions.sockets = vec![bridge("/srv/f/s.sock", world.socket("s.sock"))];
    spec.check().unwrap();

    // Devin's answer file, absolute, or relative to the snapshot's start folder.
    for (answer, start_in, env_path) in [
        ("/srv/answer.json", None, "/srv/answer.json"),
        (
            "answer.json",
            Some("/workspace/repo"),
            "/workspace/repo/answer.json",
        ),
        ("/srv/a/answer.json", None, "/srv/a"),
    ] {
        let mut agent = devin();
        if let eevee::spec::Agent::Devin { options, .. } = &mut agent {
            options.answer_file = Some(answer.into());
        }
        let mut spec = world.spec(agent, Level::Auto, &provider);
        spec.profile.network = true;
        spec.profile.web = true;
        if let Some(start) = start_in {
            placement(&mut spec).from_snapshot = Some("snap".into());
            placement(&mut spec).start_in = Some(start.into());
        }
        spec.additions.sockets = vec![bridge(env_path, world.socket("s.sock"))];
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{env_path}: {error}");
        assert!(
            error.message.contains("additions.sockets"),
            "{env_path}: {error}"
        );
        assert!(error.message.contains("answer file"), "{env_path}: {error}");
    }
    assert!(world.sent("create").is_empty());
}
