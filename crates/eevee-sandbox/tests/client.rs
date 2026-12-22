//! The client against `fake-provider serve`, through the client's own process and transport.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Deadlines, Provider};
use eevee_sandbox::error::{Error, ErrorKind};
use eevee_sandbox::spawn::Spawn;
use eevee_sandbox::types::*;

/// A client of a `fake-provider serve` with its own state folder, which it removes when dropped.
struct Fake {
    provider: Option<Provider>,
    state: PathBuf,
}

impl Fake {
    fn start() -> Fake {
        Fake::try_start(&[]).unwrap()
    }

    fn try_start(env: &[(&str, &str)]) -> Result<Fake, Error> {
        let state = std::env::temp_dir().join(format!("fake-provider-client-{}", unique()));
        let _ = std::fs::remove_dir_all(&state);
        let mut pairs = vec![(
            "FAKE_PROVIDER_STATE".to_string(),
            state.display().to_string(),
        )];
        pairs.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let command = [env!("CARGO_BIN_EXE_fake-provider").to_string()];
        let provider = Provider::spawn(&command, &serde_json::json!({}), &pairs);
        if provider.is_err() {
            let _ = std::fs::remove_dir_all(&state);
        }
        Ok(Fake {
            provider: Some(provider?),
            state,
        })
    }
}

impl std::ops::Deref for Fake {
    type Target = Provider;

    fn deref(&self) -> &Provider {
        self.provider.as_ref().unwrap()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        drop(self.provider.take());
        let _ = std::fs::remove_dir_all(&self.state);
    }
}

/// A number no other call in this test process gets, for folders, labels, and keys.
fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn labels() -> BTreeMap<String, String> {
    BTreeMap::from([("test".to_string(), unique())])
}

fn create_request(labels: &BTreeMap<String, String>) -> CreateRequest {
    CreateRequest {
        definition: EnvironmentDefinition {
            image: "python:3.12-slim".to_string(),
            install: None,
            workdir: "/workspace".to_string(),
            resources: Resources {
                cpu: "1".to_string(),
                memory: "1Gi".to_string(),
            },
            lifetime_seconds: 3600,
            network: Network::Off,
            secrets: vec![],
            services: None,
        },
        labels: labels.clone(),
        idempotency_key: unique(),
        from_snapshot: None,
    }
}

fn command(argv: &[&str]) -> ExecRequest {
    ExecRequest {
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        cwd: None,
        env: BTreeMap::new(),
        timeout_seconds: 60,
        stdin: false,
    }
}

/// Runs `request` and returns its exit code, stdout, and stderr.
fn run(
    provider: &Provider,
    id: &EnvironmentId,
    request: &ExecRequest,
) -> Result<(i32, Vec<u8>, Vec<u8>), Error> {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = provider.exec(
        id,
        request,
        &mut |stream, data| match stream {
            Stream::Stdout => stdout.extend_from_slice(data),
            Stream::Stderr => stderr.extend_from_slice(data),
        },
        &|| false,
    )?;
    Ok((code, stdout, stderr))
}

/// The one entry of a tar `get` returned for a single file: its name, mode, and bytes.
fn only_entry(tar: &[u8]) -> (String, u32, Vec<u8>) {
    use std::io::Read;
    let mut archive = tar::Archive::new(tar);
    let mut entries: Vec<_> = archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().display().to_string();
            let mode = entry.header().mode().unwrap() & 0o7777;
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            (name, mode, data)
        })
        .collect();
    assert_eq!(entries.len(), 1, "one entry");
    entries.pop().unwrap()
}

fn ids(listed: Vec<Listed>) -> Vec<EnvironmentId> {
    let mut ids: Vec<_> = listed.into_iter().map(|listed| listed.id).collect();
    ids.sort();
    ids
}

#[test]
fn create_exec_put_get_snapshot_list_delete_against_the_fake() {
    let fake = Fake::start();
    let labels = labels();
    let first = fake.create(&create_request(&labels)).unwrap();

    let (code, stdout, stderr) = run(
        &fake,
        &first,
        &command(&["sh", "-c", "echo out; echo err >&2; exit 3"]),
    )
    .unwrap();
    assert_eq!(code, 3);
    assert_eq!(stdout, b"out\n");
    assert_eq!(stderr, b"err\n");

    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(6);
    header.set_mode(0o755);
    builder
        .append_data(&mut header, "a.txt", &b"hello\n"[..])
        .unwrap();
    fake.put(&first, "/workspace", &builder.into_inner().unwrap())
        .unwrap();
    let tar = fake.get(&first, "/workspace/a.txt").unwrap();
    assert_eq!(
        only_entry(&tar),
        ("a.txt".to_string(), 0o755, b"hello\n".to_vec())
    );

    let mut outside = command(&["sh", "-c", "echo x > outside.txt"]);
    outside.cwd = Some("/".to_string());
    assert_eq!(run(&fake, &first, &outside).unwrap().0, 0);
    let check = command(&["sh", "-c", "test -f a.txt && test ! -e ../outside.txt"]);
    assert_ne!(
        run(&fake, &first, &check).unwrap().0,
        0,
        "the first environment has outside.txt"
    );

    let snapshot = fake.snapshot(&first).unwrap();
    let mut restored = create_request(&labels);
    restored.from_snapshot = Some(snapshot.clone());
    let second = fake.create(&restored).unwrap();
    assert_eq!(
        run(&fake, &second, &check).unwrap().0,
        0,
        "the second environment has workdir/a.txt and not outside.txt"
    );
    fake.delete_snapshot(&snapshot).unwrap();

    let mut both = vec![first.clone(), second.clone()];
    both.sort();
    assert_eq!(ids(fake.list(&labels).unwrap()), both);

    fake.delete(&first).unwrap();
    fake.delete(&second).unwrap();
    assert_eq!(ids(fake.list(&labels).unwrap()), []);
}

#[test]
fn a_labeled_snapshot_is_listed_by_its_labels_until_deleted() {
    let fake = Fake::start();
    let labels = labels();
    let environment = fake.create(&create_request(&labels)).unwrap();
    let mut store = labels.clone();
    store.insert("store".to_string(), "deps".to_string());
    let labeled = fake.snapshot_labeled(&environment, &store).unwrap();
    let unlabeled = fake.snapshot(&environment).unwrap();

    let listed = fake.list_snapshots(&labels).unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].snapshot_id, labeled);
    assert_eq!(listed[0].labels, store);
    assert_eq!(listed[0].state, "ready");
    assert!(
        fake.list_snapshots(&BTreeMap::new())
            .unwrap()
            .iter()
            .any(|found| found.snapshot_id == unlabeled)
    );

    fake.delete_snapshot(&labeled).unwrap();
    fake.delete_snapshot(&unlabeled).unwrap();
    assert_eq!(fake.list_snapshots(&labels).unwrap(), []);
    fake.delete(&environment).unwrap();
}

/// A provider that doesn't report `snapshot_labels`, as one written before it existed, could
/// ignore a snapshot's labels: the client asks it neither, refusing both itself.
#[test]
fn the_client_refuses_snapshot_labels_a_provider_doesnt_report() {
    let fake = Fake::try_start(&[(
        "FAKE_PROVIDER_CAPABILITIES",
        r#"{"snapshot_labels": false}"#,
    )])
    .unwrap();
    assert!(!fake.capabilities().snapshot_labels);
    let labels = labels();
    let environment = fake.create(&create_request(&labels)).unwrap();
    let error = fake.snapshot_labeled(&environment, &labels).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    assert!(error.message.contains("snapshot_labels"), "{error}");
    let error = fake.list_snapshots(&labels).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    // Asked nothing: a snapshot without labels still works.
    let snapshot = fake
        .snapshot_labeled(&environment, &BTreeMap::new())
        .unwrap();
    fake.delete_snapshot(&snapshot).unwrap();
    fake.delete(&environment).unwrap();
}

/// Kills, when dropped, every process whose command line holds its marker.
struct Leftover(&'static str);

impl Drop for Leftover {
    fn drop(&mut self) {
        let _ = std::process::Command::new("pkill")
            .args(["-KILL", "-f", self.0])
            .status_locked();
    }
}

#[test]
fn a_provider_that_dies_fails_every_pending_and_later_call_with_no_response() {
    let fake = Fake::start();
    // The fake dies by SIGKILL, which leaves its command running: stopped by its marker when
    // the test ends, however it ends.
    let _command = Leftover("sleep 60.4242");
    let id = fake.create(&create_request(&labels())).unwrap();
    std::thread::scope(|scope| {
        let pending = scope.spawn(|| {
            let result = run(&fake, &id, &command(&["sleep", "60.4242"]));
            (result, Instant::now())
        });
        std::thread::sleep(Duration::from_millis(500));
        let status = std::process::Command::new("kill")
            .args(["-9", &fake.pid().to_string()])
            .status_locked()
            .unwrap();
        assert!(status.success());
        let killed = Instant::now();
        let (result, ended) = pending.join().unwrap();
        assert_eq!(result.unwrap_err().kind, ErrorKind::NoResponse);
        assert!(
            ended.duration_since(killed) < Duration::from_secs(2),
            "exec returned {:?} after the kill",
            ended.duration_since(killed)
        );
    });
    assert_eq!(fake.check().unwrap_err().kind, ErrorKind::NoResponse);
}

#[test]
fn ten_mebibytes_of_binary_output_arrive_intact_and_in_order() {
    let fake = Fake::start();
    let id = fake.create(&create_request(&labels())).unwrap();
    let mut request = command(&["sh", "-c", "head -c 10485760 /dev/urandom | tee out.bin"]);
    request.cwd = Some("/".to_string());
    let (code, stdout, _) = run(&fake, &id, &request).unwrap();
    assert_eq!(code, 0);
    assert_eq!(stdout.len(), 10_485_760);
    let (_, _, written) = only_entry(&fake.get(&id, "/out.bin").unwrap());
    assert!(stdout == written, "stdout differs from out.bin");
}

#[test]
fn stdin_round_trips_through_start() {
    let fake = Fake::start();
    let id = fake.create(&create_request(&labels())).unwrap();
    let mut request = command(&["cat"]);
    request.stdin = true;
    let running = fake.start(&id, &request).unwrap();
    running.write(b"hello\n").unwrap();
    running.close_stdin().unwrap();
    let mut stdout = Vec::new();
    while let Some((stream, data)) = running.next() {
        assert_eq!(stream, Stream::Stdout);
        stdout.extend_from_slice(&data);
    }
    assert_eq!(stdout, b"hello\n");
    assert_eq!(running.wait().unwrap(), 0);
}

#[test]
fn cancel_stops_a_running_command() {
    let fake = Fake::start();
    let id = fake.create(&create_request(&labels())).unwrap();
    let started = Instant::now();
    let error = fake
        .exec(&id, &command(&["sleep", "60"]), &mut |_, _| {}, &|| {
            started.elapsed() > Duration::from_millis(300)
        })
        .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Provider, "cancelled")
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_failing_install_deletes_the_environment() {
    let fake = Fake::start();
    let labels = labels();
    let mut request = create_request(&labels);
    request.definition.install = Some("echo broken >&2; exit 1".to_string());
    let error = fake.create(&request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    assert!(error.message.contains("broken"), "{error}");
    assert_eq!(ids(fake.list(&labels).unwrap()), []);
}

#[test]
fn a_provider_speaking_only_contract_2_is_refused_naming_both_versions() {
    let Err(error) = Fake::try_start(&[("FAKE_PROVIDER_CONTRACT_VERSIONS", "[2]")]) else {
        panic!("a provider speaking only contract 2 was accepted");
    };
    assert!(
        error.message.contains("[1]") && error.message.contains("[2]"),
        "{error}"
    );
}

/// A provider written in `sh`: it answers `initialize`, request 0, then runs `script`.
fn sh_provider(script: &str) -> Provider {
    let initialized = r#"{"jsonrpc":"2.0","id":0,"result":{"contract_versions":[1],"capabilities":{"snapshots":false,"network_allowlist":false,"services":false,"stdin":false,"max_lifetime_seconds":60,"max_cpu":null,"max_memory":null}}}"#;
    let script = format!("read -r line\necho '{initialized}'\n{script}");
    let command = ["sh", "-c", &script, "sh-provider"].map(String::from);
    Provider::spawn(&command, &serde_json::json!({}), &[]).unwrap()
}

#[test]
fn stray_stdout_lines_are_ignored_and_calls_in_flight_go_on() {
    // A provider built on a JSON-RPC library answers with its own error codes, and one whose
    // dependency logs to stdout writes lines that aren't the contract's in the middle of an exec.
    let provider = sh_provider(
        r#"
read -r line
echo '{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}'
echo '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}'
read -r line
echo '{"jsonrpc":"2.0","method":"exec/output","params":{"request_id":2,"stream":"stdout","data_base64":"b3V0Cg=="}}'
echo '(node:42) DeprecationWarning: debug: not json'
echo '{"note":"a JSON line with no id or method"}'
echo '{"jsonrpc":"2.0","id":2,"result":{"exit_code":7}}'
read -r line
echo 'leaving' >&2
"#,
    );

    let error = provider.check().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Provider, "{error}");
    assert!(error.message.contains("-32601"), "{error}");
    assert!(error.message.contains("Method not found"), "{error}");

    let id = EnvironmentId("env-1".to_string());
    let (code, stdout, _) = run(&provider, &id, &command(&["true"])).unwrap();
    assert_eq!(
        (code, stdout.as_slice()),
        (7, &b"out\n"[..]),
        "the exec's real answer"
    );

    let error = provider.check().unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(error.message.contains("leaving"), "{error}");
    for noted in ["Parse error", "debug: not json", "no id or method"] {
        assert!(error.message.contains(noted), "{noted} is noted: {error}");
    }
}

#[test]
fn an_answer_with_an_unusable_id_fails_waiting_and_later_calls_with_no_response() {
    // It answers the exec, request 1, with a string id, then keeps running until stdin closes.
    let provider = sh_provider(
        r#"
read -r line
echo '{"jsonrpc":"2.0","id":"1","result":{"exit_code":0}}'
while read -r line; do :; done
"#,
    );
    let id = EnvironmentId("env-1".to_string());
    let running = provider.start(&id, &command(&["true"])).unwrap();
    let (send, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(running.wait()));
    let error = answer
        .recv_timeout(Duration::from_secs(5))
        .expect("the exec should fail within 5 seconds")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(error.message.contains(r#"\"id\":\"1\""#), "{error}");

    let error = provider.check().unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(error.message.contains("names no request"), "{error}");
}

#[test]
fn a_provider_that_exits_while_another_process_holds_its_stdout_fails_calls_with_no_response() {
    // The background `sleep` inherits the provider's stdout, which stays open after it exits.
    let provider = sh_provider("read -r line\nsleep 5 &\n");
    let started = Instant::now();
    let error = provider.check().unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    // Not when the `sleep` ends, 5 s on.
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_check_the_provider_never_answers_fails_with_no_response_at_its_deadline() {
    // It reads the first check, request 1, and doesn't answer; answers it late, after the second
    // check, request 2; then exits at the third.
    let provider = sh_provider(
        r#"
read -r line
read -r line
echo '{"jsonrpc":"2.0","id":1,"result":{}}'
echo '{"jsonrpc":"2.0","id":2,"result":{}}'
read -r line
"#,
    );
    let started = Instant::now();
    let error = provider
        .check_within(Duration::from_millis(300))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(
        error
            .message
            .contains("didn't answer check within 0.3 seconds"),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );

    // The late answer goes to no call; the next check gets its own.
    provider.check().unwrap();
    let error = provider.check().unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(
        error
            .message
            .contains("ignored the provider's answer to unknown request 1"),
        "the late answer is noted: {error}"
    );
}

#[test]
fn calls_the_provider_never_answers_fail_with_no_response_at_their_deadlines() {
    // It reads create, put, snapshot, and delete, requests 1 to 4, and answers none; it exits
    // when its stdin closes.
    let provider = sh_provider("while read -r line; do :; done\n").with_deadlines(Deadlines {
        check: Duration::from_millis(300),
        create: Duration::from_millis(300),
        transfer: Duration::from_millis(300),
        cleanup: Duration::from_millis(300),
        stop: Duration::from_millis(300),
    });
    let id = EnvironmentId("env-1".to_string());
    let started = Instant::now();
    let failures = [
        ("create", provider.create(&create_request(&labels())).err()),
        ("put", provider.put(&id, "/workspace", b"").err()),
        ("snapshot", provider.snapshot(&id).err()),
        ("delete", provider.delete(&id).err()),
    ];
    for (method, error) in failures {
        let error = error.unwrap_or_else(|| panic!("{method} succeeded"));
        assert_eq!(error.kind, ErrorKind::NoResponse, "{method}: {error}");
        assert!(
            error
                .message
                .contains(&format!("didn't answer {method} within 0.3 seconds")),
            "{error}"
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn the_default_deadlines_are_the_contracts() {
    let deadlines = Deadlines::default();
    assert_eq!(deadlines.check, Duration::from_secs(60));
    assert_eq!(deadlines.create, Duration::from_secs(600));
    assert_eq!(deadlines.transfer, Duration::from_secs(600));
    assert_eq!(deadlines.cleanup, Duration::from_secs(120));
    assert_eq!(deadlines.stop, Duration::from_secs(30));
}

/// A provider that answers only `initialize` and reads every message after it, with `stop` of
/// 300 ms.
fn silent_provider() -> std::sync::Arc<Provider> {
    std::sync::Arc::new(
        sh_provider("while read -r line; do :; done\n").with_deadlines(Deadlines {
            stop: Duration::from_millis(300),
            ..Deadlines::default()
        }),
    )
}

#[test]
fn an_exec_the_provider_never_answers_fails_with_no_response_past_its_timeout() {
    let provider = silent_provider();
    let (result, took) = within_10s({
        let provider = std::sync::Arc::clone(&provider);
        move || {
            let mut request = command(&["sleep", "60"]);
            request.timeout_seconds = 1;
            let id = EnvironmentId("env-1".to_string());
            provider.exec(&id, &request, &mut |_, _| {}, &|| false)
        }
    });
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(
        error.message.contains(
            "didn't answer exec within 0.3 seconds past its command's timeout of 1 seconds"
        ),
        "{error}"
    );
    assert!(took >= Duration::from_millis(1300), "took {took:?}");
    assert!(took < Duration::from_secs(4), "took {took:?}");
    // Only that call gave up: the connection goes on.
    assert!(!provider.is_closed());
}

#[test]
fn a_cancelled_exec_the_provider_never_answers_fails_with_no_response() {
    let provider = silent_provider();
    let (result, took) = within_10s({
        let provider = std::sync::Arc::clone(&provider);
        move || {
            let started = Instant::now();
            let id = EnvironmentId("env-1".to_string());
            provider.exec(&id, &command(&["sleep", "60"]), &mut |_, _| {}, &|| {
                started.elapsed() > Duration::from_millis(200)
            })
        }
    });
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(
        error
            .message
            .contains("didn't answer exec within 0.3 seconds of its cancel"),
        "{error}"
    );
    assert!(took < Duration::from_secs(4), "took {took:?}");
    assert!(!provider.is_closed());
}

#[test]
fn a_started_command_cancelled_from_another_thread_stops_waiting_for_its_answer() {
    // As the runner does: one thread reads the output while another cancels.
    let provider = silent_provider();
    let id = EnvironmentId("env-1".to_string());
    let running = std::sync::Arc::new(provider.start(&id, &command(&["sleep", "60"])).unwrap());
    let canceller = {
        let running = std::sync::Arc::clone(&running);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            running.cancel()
        })
    };
    let (result, took) = within_10s({
        let running = std::sync::Arc::clone(&running);
        move || {
            while running.next().is_some() {}
            running.ended()
        }
    });
    canceller.join().unwrap().unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(error.message.contains("of its cancel"), "{error}");
    assert!(took < Duration::from_secs(4), "took {took:?}");
}

/// A process outside the command's group holding its output, as a command another thread started
/// at the same moment can on macOS, by inheriting the output's pipe; it ends once the file
/// `$1` exists, or after 20 s.
const ESCAPED: &str = "perl -e 'exit 0 if fork; setpgrp(0, 0); for (1 .. 200) { last if -e $ARGV[0]; select(undef, undef, undef, 0.1) }' \"$1\"";

/// Creates its file when dropped, ending the processes ESCAPED left.
struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

fn release() -> Release {
    Release(std::env::temp_dir().join(format!("fake-provider-release-{}", unique())))
}

#[test]
fn a_command_timed_out_while_a_process_outside_its_group_holds_its_output_is_answered() {
    let fake = std::sync::Arc::new(Fake::start());
    let id = fake.create(&create_request(&labels())).unwrap();
    let release = release();
    let mut request = command(&["sh", "-c", ESCAPED, "sh", &release.0.display().to_string()]);
    request.timeout_seconds = 1;
    let (result, took) = within_10s({
        let fake = std::sync::Arc::clone(&fake);
        move || run(&fake, &id, &request)
    });
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::CommandTimeout, "{error}");
    assert!(took < Duration::from_secs(8), "took {took:?}");
}

#[test]
fn a_command_cancelled_while_a_process_outside_its_group_holds_its_output_is_answered() {
    let fake = std::sync::Arc::new(Fake::start());
    let id = fake.create(&create_request(&labels())).unwrap();
    let release = release();
    let script = format!("{ESCAPED}; sleep 60");
    let request = command(&["sh", "-c", &script, "sh", &release.0.display().to_string()]);
    let (result, took) = within_10s({
        let fake = std::sync::Arc::clone(&fake);
        move || {
            let started = Instant::now();
            fake.exec(&id, &request, &mut |_, _| {}, &|| {
                started.elapsed() > Duration::from_millis(500)
            })
        }
    });
    let error = result.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Provider, "cancelled")
    );
    assert!(took < Duration::from_secs(8), "took {took:?}");
}

/// A provider that answers `initialize`, then stops reading its stdin, staying alive.
fn stalled_provider(deadlines: Deadlines) -> std::sync::Arc<Provider> {
    std::sync::Arc::new(sh_provider("sleep 30\n").with_deadlines(deadlines))
}

/// Runs `call` on a thread of its own and returns its result and how long it took, or panics
/// when it takes over 10 seconds; the thread is left behind then, holding what it borrowed.
fn within_10s<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> (T, Duration) {
    let (send, answer) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || send.send(call()));
    let result = answer
        .recv_timeout(Duration::from_secs(10))
        .expect("the call should end within 10 seconds");
    (result, started.elapsed())
}

/// A mebibyte, more than any pipe holds, so writing it blocks until the provider reads.
const MEBIBYTE: usize = 1024 * 1024;

#[test]
fn a_put_the_provider_doesnt_read_stops_waiting_at_its_deadline() {
    let provider = stalled_provider(Deadlines {
        transfer: Duration::from_millis(300),
        ..Deadlines::default()
    });
    let id = EnvironmentId("env-1".to_string());
    let (result, took) = within_10s({
        let provider = std::sync::Arc::clone(&provider);
        move || provider.put(&id, "/workspace", &vec![0; MEBIBYTE])
    });
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(took < Duration::from_secs(5), "took {took:?}");
    // Part of the put's line is in the provider's stdin and goes on out once the provider reads
    // again; a call meanwhile waits for it, up to its own deadline.
    let started = Instant::now();
    let error = provider
        .check_within(Duration::from_millis(300))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(error.message.contains("didn't answer check"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn a_put_stops_at_its_cancel() {
    let provider = stalled_provider(Deadlines::default());
    let id = EnvironmentId("env-1".to_string());
    let (result, took) = within_10s({
        let provider = std::sync::Arc::clone(&provider);
        move || {
            let started = Instant::now();
            provider.put_within(
                &id,
                "/workspace",
                &vec![0; MEBIBYTE],
                Duration::from_secs(600),
                &|| started.elapsed() > Duration::from_millis(300),
            )
        }
    });
    let error = result.unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::NoResponse | ErrorKind::Provider),
        "{error}"
    );
    assert!(took < Duration::from_secs(5), "took {took:?}");
}

#[test]
fn a_put_answered_late_stops_waiting_at_its_cancel() {
    // It reads the put, and never answers it.
    let provider = std::sync::Arc::new(sh_provider("while read -r line; do :; done\n"));
    let id = EnvironmentId("env-1".to_string());
    let (result, took) = within_10s({
        let provider = std::sync::Arc::clone(&provider);
        move || {
            let started = Instant::now();
            provider.put_within(&id, "/workspace", b"", Duration::from_secs(600), &|| {
                started.elapsed() > Duration::from_millis(300)
            })
        }
    });
    let error = result.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Provider, "cancelled")
    );
    assert!(took < Duration::from_secs(3), "took {took:?}");
    // Nothing was left half-written: the next call goes on, and gets the provider's silence.
    let error = provider
        .check_within(Duration::from_millis(300))
        .unwrap_err();
    assert!(error.message.contains("didn't answer check"), "{error}");
}

#[test]
fn a_stdin_write_stops_once_its_caller_gives_up() {
    let provider = stalled_provider(Deadlines::default());
    let id = EnvironmentId("env-1".to_string());
    let mut request = command(&["cat"]);
    request.stdin = true;
    // The exec request fits in the pipe; the stdin after it doesn't.
    let running = std::sync::Arc::new(provider.start(&id, &request).unwrap());
    let (result, took) = within_10s({
        let running = std::sync::Arc::clone(&running);
        move || {
            let started = Instant::now();
            running.write_stdin(&vec![0; MEBIBYTE], true, &|| {
                started.elapsed() > Duration::from_millis(300)
            })
        }
    });
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(took < Duration::from_secs(4), "took {took:?}");
    assert!(
        std::sync::Arc::try_unwrap(running).is_ok(),
        "the writer let go of the command"
    );
}

#[test]
fn a_provider_dropped_while_a_write_waits_on_it_still_stops() {
    let provider = sh_provider("sleep 30\n");
    let id = EnvironmentId("env-1".to_string());
    let mut request = command(&["cat"]);
    request.stdin = true;
    let running = provider.start(&id, &request).unwrap();
    let pid = provider.pid();
    // A write with no bound of its caller's, which waits on the provider.
    std::thread::spawn(move || running.write(&vec![0; MEBIBYTE]));
    std::thread::sleep(Duration::from_millis(300));
    let ((), took) = within_10s(move || drop(provider));
    assert!(took < Duration::from_secs(8), "took {took:?}");
    let alive = std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .status_locked()
        .unwrap()
        .success();
    assert!(!alive, "the provider still runs");
}

#[test]
fn a_put_given_up_on_while_the_provider_pauses_leaves_the_connection_working() {
    // It pauses 2 seconds, as a provider busy parsing a large line would, then reads the put,
    // request 1, which it doesn't answer, and answers the delete, request 2.
    let provider = std::sync::Arc::new(
        sh_provider(
            r#"
sleep 2
read -r line
read -r line
echo '{"jsonrpc":"2.0","id":2,"result":{}}'
while read -r line; do :; done
"#,
        )
        .with_deadlines(Deadlines {
            transfer: Duration::from_millis(300),
            ..Deadlines::default()
        }),
    );
    let id = EnvironmentId("env-1".to_string());
    let (result, took) = within_10s({
        let (provider, id) = (std::sync::Arc::clone(&provider), id.clone());
        move || provider.put(&id, "/workspace", &vec![0; MEBIBYTE])
    });
    assert_eq!(result.unwrap_err().kind, ErrorKind::NoResponse);
    assert!(
        took < Duration::from_secs(4),
        "the put's caller waited {took:?}"
    );
    // The put's line goes on out once the provider reads again, and the next call follows it.
    let (deleted, _) = within_10s(move || provider.delete(&id));
    deleted.unwrap();
}

#[test]
fn a_start_or_cancel_behind_a_message_going_out_honours_its_caller() {
    // A put given up on leaves the rest of its line going out to a provider that reads
    // nothing more; what follows waits for the stdin.
    let provider = stalled_provider(Deadlines::default());
    let id = EnvironmentId("env-1".to_string());
    let (result, _) = within_10s({
        let (provider, id) = (std::sync::Arc::clone(&provider), id.clone());
        move || {
            provider.put_within(
                &id,
                "/workspace",
                &vec![0; MEBIBYTE],
                Duration::from_millis(100),
                &|| false,
            )
        }
    });
    assert!(result.is_err());
    // A start stops at its deadline, and at its cancel.
    let (result, took) = within_10s({
        let (provider, id) = (std::sync::Arc::clone(&provider), id.clone());
        move || {
            provider
                .start_within(
                    &id,
                    &command(&["true"]),
                    Duration::from_millis(300),
                    &|| false,
                )
                .map(|_| ())
        }
    });
    assert_eq!(result.unwrap_err().kind, ErrorKind::NoResponse);
    assert!(took < Duration::from_secs(4), "took {took:?}");
    let (result, took) = within_10s({
        let (provider, id) = (std::sync::Arc::clone(&provider), id.clone());
        move || {
            let started = Instant::now();
            provider
                .start_within(&id, &command(&["true"]), Duration::from_secs(600), &|| {
                    started.elapsed() > Duration::from_millis(300)
                })
                .map(|_| ())
        }
    });
    let error = result.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Provider, "cancelled")
    );
    assert!(took < Duration::from_secs(4), "took {took:?}");
    assert!(!provider.is_closed());
}

#[test]
fn a_cancel_returns_at_once_and_says_when_it_went_out() {
    // It reads the exec, request 1, then pauses 2 s before reading on.
    let provider = sh_provider(
        r#"
read -r line
sleep 2
while read -r line; do :; done
"#,
    );
    let id = EnvironmentId("env-1".to_string());
    let mut request = command(&["cat"]);
    request.stdin = true;
    let running = std::sync::Arc::new(provider.start(&id, &request).unwrap());
    // The stdin's message holds the provider's stdin while the provider pauses.
    let writer = {
        let running = std::sync::Arc::clone(&running);
        std::thread::spawn(move || running.write(&vec![0; MEBIBYTE]))
    };
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    running.cancel().unwrap();
    // Behind the stdin's message it would wait for the provider's pause, about 1.8 s.
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert!(
        !running.cancel_sent(),
        "the cancel went out past the stdin's message"
    );
    writer.join().unwrap().unwrap();
    let since = Instant::now();
    while !running.cancel_sent() {
        assert!(
            since.elapsed() < Duration::from_secs(5),
            "the cancel never went out"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_provider_that_exited_is_closed() {
    let provider = sh_provider("exit 0\n");
    assert!(provider.check().is_err());
    assert!(provider.is_closed());
}

#[test]
fn a_provider_that_closed_its_stdin_is_closed_saying_so() {
    // It answers initialize, then closes its stdin and stays alive with its stdout open.
    let provider = sh_provider("exec 0<&-\nsleep 20\n");
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    let error = provider.check().unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoResponse, "{error}");
    assert!(error.message.contains("closed its stdin"), "{error}");
    assert!(provider.is_closed());
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn a_put_on_one_fake_and_a_delete_on_another_leave_no_folder() {
    // Two fake providers on one state folder: the delete through one waits for a put the other
    // is still unpacking, so the put can't make the deleted environment's folder again.
    let fake = Fake::try_start(&[("FAKE_PROVIDER_PUT_DELAY_MS", "1000")]).unwrap();
    let command = [env!("CARGO_BIN_EXE_fake-provider").to_string()];
    let env = [(
        "FAKE_PROVIDER_STATE".to_string(),
        fake.state.display().to_string(),
    )];
    let other = Provider::spawn(&command, &serde_json::json!({}), &env).unwrap();
    let id = fake.create(&create_request(&labels())).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(2);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, "in/a", &b"hi"[..])
        .unwrap();
    let tar = builder.into_inner().unwrap();
    std::thread::scope(|scope| {
        let put = scope.spawn(|| fake.put(&id, "/workspace", &tar));
        std::thread::sleep(Duration::from_millis(300));
        other.delete(&id).unwrap();
        let put = put.join().unwrap();
        assert!(
            put.as_ref()
                .map_or_else(|error| error.kind == ErrorKind::NotFound, |()| true),
            "{put:?}"
        );
    });
    drop(other);
    assert!(
        !fake.state.join("envs").join(&id.0).exists(),
        "the put made the deleted environment's folder again"
    );
}
