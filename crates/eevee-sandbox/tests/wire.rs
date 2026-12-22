//! The fake provider over its real transport: raw JSON-RPC lines on the stdin and stdout of
//! `fake-provider serve`.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};

/// A running `fake-provider serve` with its own state folder.
struct Session {
    child: Child,
    /// Taken when dropped, which makes the fake stop its commands and exit.
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
    state: PathBuf,
    next_id: u64,
}

impl Session {
    fn start() -> Session {
        Session::start_with(&[])
    }

    fn start_with(env: &[(&str, &str)]) -> Session {
        // Tests run in parallel, so each session's folder carries a number of its own.
        static SESSIONS: AtomicU64 = AtomicU64::new(0);
        let state = std::env::temp_dir().join(format!(
            "fake-provider-test-{}-{}",
            std::process::id(),
            SESSIONS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&state);
        let mut child = Command::new(env!("CARGO_BIN_EXE_fake-provider"))
            .arg("serve")
            .env("FAKE_PROVIDER_STATE", &state)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn_locked()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let line = line.unwrap();
                let message = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("stdout line {line:?} isn't JSON: {e}"));
                if send.send(message).is_err() {
                    return;
                }
            }
        });
        Session {
            child,
            stdin: Some(stdin),
            lines,
            state,
            next_id: 0,
        }
    }

    /// Writes one raw line to the provider's stdin.
    fn write(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    /// Sends a request and returns its id.
    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn next_line(&self) -> Value {
        self.lines
            .recv_timeout(Duration::from_secs(20))
            .expect("the provider should answer within 20 seconds")
    }

    /// Reads lines until the response to `id`, returning the notifications seen on the way.
    fn response(&self, id: u64) -> (Value, Vec<Value>) {
        let mut notifications = Vec::new();
        loop {
            let line = self.next_line();
            assert_eq!(line["jsonrpc"], "2.0", "{line}");
            if line["id"] == json!(id) {
                return (line, notifications);
            }
            assert!(line.get("id").is_none(), "unexpected response {line}");
            notifications.push(line);
        }
    }

    /// Sends a request and returns its result, failing on an error.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let (response, _) = self.response(id);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    /// Sends a request that must fail and returns its error object.
    fn error(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let (response, _) = self.response(id);
        assert_eq!(response["error"]["code"], -32000, "{response}");
        response["error"].clone()
    }

    fn create(&mut self, definition: Value) -> String {
        self.create_keyed(definition, &format!("key-{}", self.next_id))
    }

    fn create_keyed(&mut self, definition: Value, key: &str) -> String {
        let result = self.call(
            "create",
            json!({
                "definition": definition,
                "labels": {"owner": "test", "product": "wire"},
                "idempotency_key": key,
                "from_snapshot": null,
            }),
        );
        result["id"].as_str().unwrap().to_string()
    }

    /// Runs `script` with `sh -c` and returns its exit code and its stdout.
    fn sh(&mut self, env: &str, script: &str) -> (i64, String) {
        let id = self.send("exec", exec_params(env, &["sh", "-c", script]));
        let (response, notifications) = self.response(id);
        assert!(response.get("error").is_none(), "exec failed: {response}");
        let (stdout, _) = streams(&notifications);
        (
            response["result"]["exit_code"].as_i64().unwrap(),
            stdout.concat(),
        )
    }
}

impl Drop for Session {
    /// Closes the fake's stdin, which stops every command it runs, and kills it only if it
    /// hasn't exited 5 seconds later, since a kill would leave its commands running.
    fn drop(&mut self) {
        drop(self.stdin.take());
        let until = Instant::now() + Duration::from_secs(5);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.state);
    }
}

fn definition() -> Value {
    json!({
        "image": "python:3.12-slim",
        "install": null,
        "workdir": "/workspace",
        "resources": {"cpu": "1", "memory": "1Gi"},
        "lifetime_seconds": 3600,
        "network": {"mode": "off"},
        "secrets": [],
        "services": null,
    })
}

fn exec_params(env: &str, argv: &[&str]) -> Value {
    json!({
        "id": env,
        "argv": argv,
        "cwd": null,
        "env": {},
        "timeout_seconds": 60,
        "stdin": false,
    })
}

/// Each stream's decoded `exec/output` chunks, in order.
fn streams(notifications: &[Value]) -> (Vec<String>, Vec<String>) {
    use base64::Engine;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    for notification in notifications {
        assert_eq!(notification["method"], "exec/output", "{notification}");
        let params = &notification["params"];
        let data = base64::engine::general_purpose::STANDARD
            .decode(params["data_base64"].as_str().unwrap())
            .unwrap();
        let data = String::from_utf8(data).unwrap();
        match params["stream"].as_str().unwrap() {
            "stdout" => stdout.push(data),
            "stderr" => stderr.push(data),
            other => panic!("unknown stream {other}"),
        }
    }
    (stdout, stderr)
}

fn kind(error: &Value) -> &str {
    error["data"]["kind"].as_str().unwrap()
}

#[test]
fn a_session_over_stdio_creates_runs_and_deletes() {
    let mut session = Session::start();

    let initialized = session.call(
        "initialize",
        json!({"contract_versions": [1], "options": {}}),
    );
    assert_eq!(initialized["contract_versions"], json!([1]));

    let env = session.create(definition());

    let id = session.send(
        "exec",
        exec_params(&env, &["sh", "-c", "echo out; echo err >&2; exit 3"]),
    );
    let (response, notifications) = session.response(id);
    assert_eq!(response["result"], json!({"exit_code": 3}), "{response}");
    for notification in &notifications {
        assert_eq!(notification["params"]["request_id"], json!(id));
    }
    let (stdout, stderr) = streams(&notifications);
    assert_eq!(stdout, ["out\n"]);
    assert_eq!(stderr, ["err\n"]);

    assert_eq!(session.call("delete", json!({"id": env})), json!({}));

    let error = session.error("exec", exec_params(&env, &["true"]));
    assert_eq!(kind(&error), "not_found", "{error}");
}

#[test]
fn secrets_reach_commands_and_nothing_else_does() {
    let mut session = Session::start_with(&[("FAKE_PROVIDER_SECRET_TOKEN", "s3cret")]);
    let mut with_secret = definition();
    with_secret["secrets"] = json!(["TOKEN"]);
    let env = session.create(with_secret);

    let (code, stdout) = session.sh(
        &env,
        r#"printf %s "$TOKEN"; env | grep FAKE_PROVIDER_ | grep -v '^FAKE_PROVIDER_ROOT='"#,
    );
    assert_eq!(
        (code, stdout.as_str()),
        (1, "s3cret"),
        "only the named secret, by its name, and the environment's root"
    );

    let mut params = exec_params(&env, &["true"]);
    params["env"] = json!({"TOKEN": "replaced"});
    let error = session.error("exec", params);
    assert_eq!(kind(&error), "invalid", "{error}");
    assert!(
        error["message"].as_str().unwrap().contains("TOKEN"),
        "{error}"
    );

    let before = session.call("list", json!({"labels": {}}));
    let mut unknown = definition();
    unknown["secrets"] = json!(["MISSING"]);
    let error = session.error(
        "create",
        json!({"definition": unknown, "labels": {}, "idempotency_key": "m", "from_snapshot": null}),
    );
    assert_eq!(kind(&error), "invalid", "{error}");
    assert!(
        error["message"].as_str().unwrap().contains("MISSING"),
        "{error}"
    );
    assert_eq!(
        session.call("list", json!({"labels": {}})),
        before,
        "nothing created"
    );
}

#[test]
fn a_reused_idempotency_key_returns_the_first_environment() {
    let mut session = Session::start();
    let first = session.create_keyed(definition(), "same");
    let mut other = definition();
    other["workdir"] = json!("/elsewhere");
    assert_eq!(session.create_keyed(other.clone(), "same"), first);
    let mut refused = definition();
    refused["lifetime_seconds"] = json!(0);
    refused["secrets"] = json!(["MISSING"]);
    assert_eq!(
        session.create_keyed(refused, "same"),
        first,
        "the key is looked up before the definition is checked"
    );

    session.call("delete", json!({"id": first}));
    assert_ne!(
        session.create_keyed(other, "same"),
        first,
        "a deleted one frees its key"
    );
}

#[test]
fn put_and_get_move_files_and_keep_paths_inside_the_environment() {
    use base64::Engine;
    let base64 = base64::engine::general_purpose::STANDARD;
    let mut session = Session::start();
    let env = session.create(definition());

    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(3);
    header.set_mode(0o755);
    builder
        .append_data(&mut header, "sub/run.sh", &b"hi\n"[..])
        .unwrap();
    let tar = base64.encode(builder.into_inner().unwrap());
    session.call(
        "put",
        json!({"id": env, "path": "/workspace/in", "tar_base64": tar}),
    );
    let (code, stdout) = session.sh(&env, "test -x in/sub/run.sh && cat in/sub/run.sh");
    assert_eq!((code, stdout.as_str()), (0, "hi\n"));

    let entries = |tar_base64: &Value| -> Vec<String> {
        let tar = base64.decode(tar_base64.as_str().unwrap()).unwrap();
        tar::Archive::new(tar.as_slice())
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect()
    };
    let folder = session.call("get", json!({"id": env, "path": "/workspace/in"}));
    assert_eq!(entries(&folder["tar_base64"]), ["sub", "sub/run.sh"]);
    let file = session.call(
        "get",
        json!({"id": env, "path": "/workspace/in/sub/run.sh"}),
    );
    assert_eq!(entries(&file["tar_base64"]), ["run.sh"]);

    let error = session.error("get", json!({"id": env, "path": "/workspace/missing"}));
    assert_eq!(kind(&error), "not_found", "{error}");
    let error = session.error(
        "put",
        json!({"id": env, "path": "/workspace/../../x", "tar_base64": tar}),
    );
    assert_eq!(kind(&error), "invalid", "{error}");
    let mut params = exec_params(&env, &["true"]);
    params["cwd"] = json!("/..");
    assert_eq!(kind(&session.error("exec", params)), "invalid");
}

#[test]
fn commands_find_the_environments_root_in_fake_provider_root() {
    use base64::Engine;
    let mut session = Session::start();
    let env = session.create(definition());

    // A stand-in for a command that writes an absolute path in the environment.
    let mut params = exec_params(
        &env,
        &[
            "sh",
            "-c",
            r#"mkdir -p "$FAKE_PROVIDER_ROOT/out" && printf hi > "$FAKE_PROVIDER_ROOT/out/answer""#,
        ],
    );
    params["env"] = json!({"FAKE_PROVIDER_ROOT": "/elsewhere"});
    let id = session.send("exec", params);
    let (response, _) = session.response(id);
    assert_eq!(response["result"], json!({"exit_code": 0}), "{response}");

    let file = session.call("get", json!({"id": env, "path": "/out/answer"}));
    let tar = base64::engine::general_purpose::STANDARD
        .decode(file["tar_base64"].as_str().unwrap())
        .unwrap();
    let mut archive = tar::Archive::new(tar.as_slice());
    let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
    assert_eq!(text, "hi");

    let (code, stdout) = session.sh(&env, r#"printf %s "$FAKE_PROVIDER_ROOT""#);
    assert_eq!(code, 0);
    assert_eq!(
        std::fs::canonicalize(&stdout).unwrap(),
        std::fs::canonicalize(session.state.join("envs").join(&env).join("root")).unwrap()
    );
}

#[test]
fn a_put_read_only_folder_stays_read_only_and_its_environment_is_removed_whole() {
    use base64::Engine;
    let mut session = Session::start();
    let env = session.create(definition());

    // The folder's entry comes first, with mode 0555, before the file it holds.
    let mut builder = tar::Builder::new(Vec::new());
    let mut folder = tar::Header::new_gnu();
    folder.set_entry_type(tar::EntryType::Directory);
    folder.set_mode(0o555);
    folder.set_size(0);
    builder
        .append_data(&mut folder, "skill", std::io::empty())
        .unwrap();
    let mut file = tar::Header::new_gnu();
    file.set_mode(0o444);
    file.set_size(3);
    builder
        .append_data(&mut file, "skill/SKILL.md", &b"hi\n"[..])
        .unwrap();
    let tar = base64::engine::general_purpose::STANDARD.encode(builder.into_inner().unwrap());
    session.call("put", json!({"id": env, "path": "/", "tar_base64": tar}));
    let (code, stdout) = session.sh(
        &env,
        r#"cd "$FAKE_PROVIDER_ROOT/skill" && [ ! -w . ] && [ ! -w SKILL.md ] && cat SKILL.md"#,
    );
    assert_eq!((code, stdout.as_str()), (0, "hi\n"));

    session.call("delete", json!({"id": env}));
    for kind in ["envs", "trash"] {
        let left: Vec<_> = std::fs::read_dir(session.state.join(kind))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert!(left.is_empty(), "{kind}: {left:?}");
    }
}

#[test]
fn a_snapshot_restores_the_workdir_into_a_new_environment() {
    let mut session = Session::start();
    let env = session.create(definition());
    session.sh(&env, "echo kept > file");
    let snapshot = session.call("snapshot", json!({"id": env}))["snapshot_id"].clone();
    session.call("delete", json!({"id": env}));

    let restored = session.call(
        "create",
        json!({"definition": definition(), "labels": {}, "idempotency_key": "r", "from_snapshot": snapshot}),
    )["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(session.sh(&restored, "cat file"), (0, "kept\n".to_string()));

    session.call("delete_snapshot", json!({"snapshot_id": snapshot}));
    session.call("delete_snapshot", json!({"snapshot_id": snapshot}));
    let error = session.error(
        "create",
        json!({"definition": definition(), "labels": {}, "idempotency_key": "g", "from_snapshot": snapshot}),
    );
    assert_eq!(kind(&error), "not_found", "{error}");
}

#[test]
fn list_snapshots_finds_labeled_snapshots_until_they_are_deleted() {
    let mut session = Session::start();
    let env = session.create(definition());
    session.sh(&env, "echo kept > file");
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let labels = json!({"store": "deps", "which": "a"});
    let labeled =
        session.call("snapshot", json!({"id": env, "labels": labels}))["snapshot_id"].clone();
    let other = session.call(
        "snapshot",
        json!({"id": env, "labels": {"store": "deps", "which": "b"}}),
    )["snapshot_id"]
        .clone();
    let unlabeled =
        session.call("snapshot", json!({"id": env, "labels": {}}))["snapshot_id"].clone();
    let plain = session.call("snapshot", json!({"id": env}))["snapshot_id"].clone();

    let listed = session.call("list_snapshots", json!({"labels": {"which": "a"}}));
    let found = &listed["snapshots"];
    assert_eq!(found.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(found[0]["snapshot_id"], labeled);
    assert_eq!(found[0]["labels"], labels);
    assert_eq!(found[0]["state"], "ready");
    assert_eq!(
        found[0]["size_bytes"], 5,
        "the snapshot holds file, 5 bytes"
    );
    let created = found[0]["created_unix_seconds"].as_u64().unwrap();
    assert!(
        (before..before + 60).contains(&created),
        "{created} vs {before}"
    );

    let ids = |listed: &Value| -> Vec<Value> {
        listed["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["snapshot_id"].clone())
            .collect()
    };
    let deps = session.call("list_snapshots", json!({"labels": {"store": "deps"}}));
    let mut want = vec![labeled.clone(), other.clone()];
    want.sort_by_key(|id| id.as_str().unwrap().to_string());
    assert_eq!(ids(&deps), want);
    // No labels lists every snapshot, the unlabeled ones included.
    let all = session.call("list_snapshots", json!({"labels": {}}));
    for id in [&labeled, &other, &unlabeled, &plain] {
        assert!(ids(&all).contains(id), "{id} isn't in {all}");
    }

    session.call("delete_snapshot", json!({"snapshot_id": labeled}));
    let deps = session.call("list_snapshots", json!({"labels": {"store": "deps"}}));
    assert_eq!(ids(&deps), std::slice::from_ref(&other));
    for id in [&other, &unlabeled, &plain] {
        session.call("delete_snapshot", json!({"snapshot_id": id}));
    }
    let all = session.call("list_snapshots", json!({"labels": {}}));
    assert_eq!(all, json!({"snapshots": []}));
}

#[test]
fn a_snapshot_label_outside_the_rule_is_invalid_naming_it() {
    let mut session = Session::start();
    let env = session.create(definition());
    for (key, value) in [("bad.key", "v"), ("key", "ends_"), ("key", "")] {
        let error = session.error("snapshot", json!({"id": env, "labels": {key: value}}));
        assert_eq!(kind(&error), "invalid", "{key}={value}: {error}");
        assert!(error["message"].as_str().unwrap().contains(key), "{error}");
        let error = session.error("list_snapshots", json!({"labels": {key: value}}));
        assert_eq!(
            kind(&error),
            "invalid",
            "list_snapshots {key}={value}: {error}"
        );
    }
    assert_eq!(
        session.call("list_snapshots", json!({"labels": {}})),
        json!({"snapshots": []})
    );
}

#[test]
fn without_snapshot_labels_labeled_snapshots_and_list_snapshots_are_unsupported() {
    let mut session = Session::start_with(&[(
        "FAKE_PROVIDER_CAPABILITIES",
        r#"{"snapshot_labels": false}"#,
    )]);
    let initialized = session.call(
        "initialize",
        json!({"contract_versions": [1], "options": {}}),
    );
    assert_eq!(initialized["capabilities"]["snapshot_labels"], false);
    let env = session.create(definition());
    let error = session.error("snapshot", json!({"id": env, "labels": {"store": "deps"}}));
    assert_eq!(kind(&error), "unsupported", "{error}");
    let error = session.error("list_snapshots", json!({"labels": {}}));
    assert_eq!(kind(&error), "unsupported", "{error}");
    // Without labels, a snapshot works as on any provider with snapshots.
    let snapshot =
        session.call("snapshot", json!({"id": env, "labels": {}}))["snapshot_id"].clone();
    session.call("delete_snapshot", json!({"snapshot_id": snapshot}));
}

#[test]
fn a_timeout_stops_the_command_and_what_it_started() {
    let mut session = Session::start();
    let env = session.create(definition());
    let mut params = exec_params(&env, &["sh", "-c", "sleep 60 & echo $! > pid; wait"]);
    params["timeout_seconds"] = json!(1);
    let error = session.error("exec", params);
    assert_eq!(kind(&error), "command_timeout", "{error}");

    let (code, _) = session.sh(&env, "sleep 0.5; kill -0 $(cat pid)");
    assert_ne!(code, 0, "the background sleep was killed too");
}

/// Reads lines until the responses to both ids, skipping notifications, in the order of the ids.
fn two_responses(session: &Session, first: u64, second: u64) -> [Value; 2] {
    let (mut a, mut b) = (None, None);
    while a.is_none() || b.is_none() {
        let line = session.next_line();
        match line["id"].as_u64() {
            Some(id) if id == first => a = Some(line),
            Some(id) if id == second => b = Some(line),
            _ => assert!(line.get("id").is_none(), "unexpected response {line}"),
        }
    }
    [a.unwrap(), b.unwrap()]
}

#[test]
fn cancel_stops_a_command_even_one_just_sent() {
    let mut session = Session::start();
    let env = session.create(definition());
    let exec = session.send("exec", exec_params(&env, &["sleep", "60"]));
    let cancel = session.send("cancel", json!({"request_id": exec}));
    let [exec_answer, cancel_answer] = two_responses(&session, exec, cancel);
    assert_eq!(kind(&exec_answer["error"]), "provider", "{exec_answer}");
    assert_eq!(exec_answer["error"]["message"], "cancelled");
    assert_eq!(cancel_answer["result"], json!({}), "{cancel_answer}");

    assert_eq!(
        session.call("cancel", json!({"request_id": 999})),
        json!({})
    );
}

#[test]
fn delete_stops_the_environments_commands() {
    let mut session = Session::start();
    let env = session.create(definition());
    let exec = session.send(
        "exec",
        exec_params(&env, &["sh", "-c", "echo started; sleep 60"]),
    );
    assert_eq!(session.next_line()["method"], "exec/output");
    let delete = session.send("delete", json!({"id": env}));
    let [exec_answer, delete_answer] = two_responses(&session, exec, delete);
    assert_eq!(kind(&exec_answer["error"]), "not_found", "{exec_answer}");
    assert_eq!(delete_answer["result"], json!({}), "{delete_answer}");
}

#[test]
fn an_exec_sent_just_before_delete_fails_as_gone_and_leaves_nothing_running() {
    let mut session = Session::start();
    let seconds = marked_seconds("17.4242");
    for _ in 0..10 {
        let env = session.create(definition());
        let exec = session.send("exec", exec_params(&env, &["sleep", &seconds]));
        let delete = session.send("delete", json!({"id": env}));
        let [exec_answer, delete_answer] = two_responses(&session, exec, delete);
        assert_eq!(kind(&exec_answer["error"]), "not_found", "{exec_answer}");
        assert_eq!(delete_answer["result"], json!({}), "{delete_answer}");
    }
    assert_none_running(&format!("sleep {seconds}"));
}

/// `seconds` with this test process's id appended to its fraction, so a command's line names
/// this process's tests alone, not those of another checkout's tests running at once.
fn marked_seconds(seconds: &str) -> String {
    format!("{seconds}{}", std::process::id())
}

/// Asserts no process whose command line holds `marker` is left, looking again until none is, for
/// up to 10 s, which kills on a loaded machine may take to land.
fn assert_none_running(marker: &str) {
    let since = std::time::Instant::now();
    loop {
        let survivors = Command::new("pgrep")
            .args(["-f", marker])
            .output_locked()
            .unwrap();
        if survivors.stdout.is_empty() {
            return;
        }
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "commands survived their environment: {}",
            String::from_utf8_lossy(&survivors.stdout)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_killed_provider_leaves_none_of_its_commands_running() {
    let mut session = Session::start();
    let env = session.create(definition());
    // A held loop, as eevee's services keep, and one in a group of its own would be left alone,
    // with no parent to stop them, by a fake killed with SIGKILL.
    let marker = format!("held-7731-{}", std::process::id());
    let script = format!(": {marker}; echo started; while :; do sleep 1; done");
    session.send("exec", exec_params(&env, &["sh", "-c", &script]));
    assert_eq!(session.next_line()["method"], "exec/output");
    session.child.kill().unwrap();
    session.child.wait().unwrap();
    assert_none_running(&marker);
}

#[test]
fn delete_stops_a_command_that_keeps_writing_files() {
    let mut session = Session::start();
    let env = session.create(definition());
    let marker = format!("writer-5521-{}", std::process::id());
    let script =
        format!(": {marker}; i=0; while true; do i=$((i+1)); mkdir -p d$i; touch d$i/f; done");
    let exec = session.send("exec", exec_params(&env, &["sh", "-c", &script]));
    std::thread::sleep(Duration::from_secs(1));
    let delete = session.send("delete", json!({"id": env}));
    let [exec_answer, delete_answer] = two_responses(&session, exec, delete);
    assert_eq!(kind(&exec_answer["error"]), "not_found", "{exec_answer}");
    assert_eq!(delete_answer["result"], json!({}), "{delete_answer}");
    assert_none_running(&marker);
}

/// A delete that removed the folder in place before stopping its commands would leave a moment,
/// while the files beside the workdir go, when the workdir is gone but the environment isn't: an
/// exec that looked the environment up then couldn't start its command, and would fail as a
/// provider error rather than as gone. Execs go out every 2 ms until the delete answers, so some
/// land in that moment on a fast machine or a loaded one. A few hundred files hold it open; more
/// only slow the `put`, which with 4,800 files ran past the 20 s answer wait on a loaded Mac.
#[test]
fn an_exec_racing_delete_fails_as_gone_with_many_files_beside_the_workdir() {
    use base64::Engine;
    let mut builder = tar::Builder::new(Vec::new());
    for file in 0..300 {
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, format!("f/{file}"), &b""[..])
            .unwrap();
    }
    let tar = base64::engine::general_purpose::STANDARD.encode(builder.into_inner().unwrap());

    let mut session = Session::start();
    let seconds = marked_seconds("17.5353");
    for _ in 0..2 {
        let env = session.create(definition());
        session.call(
            "put",
            json!({"id": env, "path": "/data", "tar_base64": tar}),
        );
        let mut execs = vec![session.send("exec", exec_params(&env, &["sleep", &seconds]))];
        let delete = session.send("delete", json!({"id": env}));
        let mut answers = std::collections::HashMap::new();
        while !answers.contains_key(&delete) {
            assert!(execs.len() < 5000, "the delete didn't answer");
            execs.push(session.send("exec", exec_params(&env, &["sleep", &seconds])));
            std::thread::sleep(Duration::from_millis(2));
            while let Ok(line) = session.lines.try_recv() {
                if let Some(id) = line["id"].as_u64() {
                    answers.insert(id, line);
                }
            }
        }
        let delete_answer = &answers[&delete];
        assert_eq!(delete_answer["result"], json!({}), "{delete_answer}");
        for exec in execs {
            while !answers.contains_key(&exec) {
                let line = session.next_line();
                if let Some(id) = line["id"].as_u64() {
                    answers.insert(id, line);
                }
            }
            let answer = &answers[&exec];
            assert_eq!(answer["error"]["data"]["kind"], "not_found", "{answer}");
        }
    }
    assert_none_running(&format!("sleep {seconds}"));
}

#[test]
fn stdin_notifications_feed_the_command() {
    let mut session = Session::start();
    let env = session.create(definition());
    let mut params = exec_params(&env, &["cat"]);
    params["stdin"] = json!(true);
    let exec = session.send("exec", params);
    for (data, close) in [("aGVsbG8K", false), ("", true)] {
        session.write(json!({"jsonrpc": "2.0", "method": "exec/stdin",
            "params": {"request_id": exec, "data_base64": data, "close": close}}));
    }
    let (response, notifications) = session.response(exec);
    assert_eq!(response["result"], json!({"exit_code": 0}), "{response}");
    assert_eq!(streams(&notifications).0.concat(), "hello\n");
}

#[test]
fn an_environment_past_its_lifetime_is_gone() {
    let mut session = Session::start();
    let mut short = definition();
    short["lifetime_seconds"] = json!(1);
    let env = session.create(short);

    let error = session.error("exec", exec_params(&env, &["sleep", "30"]));
    assert_eq!(
        kind(&error),
        "not_found",
        "a running command ends with it: {error}"
    );
    let listed = session.call("list", json!({"labels": {}}));
    assert_eq!(listed, json!({"environments": []}));
    assert_eq!(session.call("delete", json!({"id": env})), json!({}));
}

#[test]
fn list_matches_every_given_label() {
    let mut session = Session::start();
    let env = session.create(definition());
    let listed = session.call("list", json!({"labels": {"product": "wire"}}));
    assert_eq!(
        listed,
        json!({"environments": [{"id": env, "labels": {"owner": "test", "product": "wire"}, "state": "running"}]})
    );
    let listed = session.call("list", json!({"labels": {"product": "wire", "job": "x"}}));
    assert_eq!(listed, json!({"environments": []}));
}

#[test]
fn a_label_outside_the_rule_is_invalid_naming_it() {
    let mut session = Session::start();
    let long = "v".repeat(55);
    let bad = [
        ("bad=key", "v"),
        ("bad.key", "v"),
        ("key", "a.b"),
        ("key", "a b"),
        ("key", "ends_"),
        ("key", ""),
        ("long", long.as_str()),
    ];
    for (key, value) in bad {
        let error = session.error(
            "create",
            json!({
                "definition": definition(),
                "labels": {"owner": "test", key: value},
                "idempotency_key": format!("bad-label-{key}-{value}"),
                "from_snapshot": null,
            }),
        );
        assert_eq!(kind(&error), "invalid", "{key}={value}: {error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(key), "{key}={value}: {message}");
        let error = session.error("list", json!({"labels": {key: value}}));
        assert_eq!(kind(&error), "invalid", "list {key}={value}: {error}");
    }
    let listed = session.call("list", json!({"labels": {"owner": "test"}}));
    assert_eq!(listed, json!({"environments": []}));
    // At the limit: key and value 58 characters together.
    let fits = "v".repeat(54);
    session.call(
        "create",
        json!({
            "definition": definition(),
            "labels": {"long": fits},
            "idempotency_key": "fits",
            "from_snapshot": null,
        }),
    );
}

#[test]
fn settings_override_versions_and_capabilities_and_refusals_follow_them() {
    let mut session = Session::start_with(&[
        ("FAKE_PROVIDER_CONTRACT_VERSIONS", "[2]"),
        (
            "FAKE_PROVIDER_CAPABILITIES",
            r#"{"snapshots": false, "stdin": false, "max_lifetime_seconds": 3600}"#,
        ),
    ]);
    let initialized = session.call(
        "initialize",
        json!({"contract_versions": [1], "options": {}}),
    );
    assert_eq!(initialized["contract_versions"], json!([2]));
    assert_eq!(initialized["capabilities"]["snapshots"], false);
    assert_eq!(initialized["capabilities"]["network_allowlist"], true);

    let mut long = definition();
    long["lifetime_seconds"] = json!(3601);
    let error = session.error(
        "create",
        json!({"definition": long, "labels": {}, "idempotency_key": "l", "from_snapshot": null}),
    );
    assert_eq!(kind(&error), "invalid", "{error}");

    let env = session.create(definition());
    assert_eq!(
        kind(&session.error("snapshot", json!({"id": env}))),
        "unsupported"
    );
    let mut params = exec_params(&env, &["cat"]);
    params["stdin"] = json!(true);
    assert_eq!(kind(&session.error("exec", params)), "unsupported");
}

#[test]
fn unknown_methods_and_unreadable_lines_are_errors() {
    let mut session = Session::start();
    assert_eq!(kind(&session.error("resize", json!({}))), "unsupported");

    let stdin = session.stdin.as_mut().unwrap();
    writeln!(stdin, "not json").unwrap();
    stdin.flush().unwrap();
    let line = session.next_line();
    assert_eq!(line["id"], Value::Null, "{line}");
    assert_eq!(kind(&line["error"]), "invalid", "{line}");
}

/// Several providers starting at once on one state folder, whose trash holds what an earlier
/// provider left, all start: none removes the trash folder another is creating.
#[test]
fn providers_sharing_a_state_folder_all_start() {
    let state = std::env::temp_dir().join(format!("fake-provider-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    for round in 0..20 {
        for left in 0..4 {
            let folder = state.join("trash").join(format!("env-{round}-{left}"));
            std::fs::create_dir_all(folder.join("work")).unwrap();
            std::fs::write(folder.join("work/file"), "left").unwrap();
        }
        let providers: Vec<Child> = (0..8)
            .map(|_| {
                Command::new(env!("CARGO_BIN_EXE_fake-provider"))
                    .arg("serve")
                    .env("FAKE_PROVIDER_STATE", &state)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn_locked()
                    .unwrap()
            })
            .collect();
        for provider in providers {
            let output = provider.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "round {round}: a provider failed to start: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(state.join("trash").is_dir());
    }
    let _ = std::fs::remove_dir_all(&state);
}
