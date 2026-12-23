//! Sessions on `codex app-server`: each level starts the app-server and opens its thread as the
//! session it is ported from does, a turn's notifications become events, approval and
//! user-input requests wait for the user's answer, a turn can be steered (Codex's own
//! `turn/steer`) and interrupted, a thread resumes, sub-agents and compaction are reported, and
//! stopping the session stops Codex with everything it started. The `codex` here is a stand-in
//! (`tests/fixtures/codex-app-server`) on a temporary `PATH`, which logs what it read to
//! `agent-log.jsonl` in its working folder.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::{
    AgentInfo, ApprovalKind, ApprovalOption, EndReason, Event, FileChange, FileChangeKind,
    Question, QuestionOption, StepStatus, ToolCall, ToolKind,
};
use eevee::session::{Answer, CodexServer, ModelInfo, Session, Turn, TurnOptions};
use eevee::spec::{
    Additions, Agent, CodexOptions, Effort, Level, Login, McpServer, Placement, Profile, RunSpec,
    Settings,
};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};
use support::{Folder, bare_stand_in};

/// How long a test waits for an event before it fails.
const WAIT: Duration = Duration::from_secs(15);

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex-app-server")
}

fn recording() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex-app/session.jsonl")
}

/// The `python3` on this process's `PATH`, which runs the stand-in.
fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

/// A temporary folder with the stand-in on its `bin/` as `codex`, an empty workdir, and a
/// transcripts folder beside it.
struct Setup {
    folder: Folder,
}

impl Setup {
    fn new(name: &str) -> Setup {
        let folder = Folder::new(name);
        let setup = Setup { folder };
        std::fs::create_dir_all(setup.workdir()).unwrap();
        // Its `--version` says the version its `userAgent` does.
        bare_stand_in(
            &setup.folder.bin(),
            "codex",
            &format!(
                "if [ \"$1\" = --version ]; then\n\
                   agent=\"${{STAND_IN_USER_AGENT:-codex-cli/0.162.1}}\"\n\
                   echo \"codex-cli ${{agent#*/}}\"\n\
                   exit 0\n\
                 fi\n\
                 exec '{}' '{}' \"$@\"",
                python().display(),
                fixture().display()
            ),
        );
        setup
    }

    fn workdir(&self) -> PathBuf {
        self.folder.path().join("work")
    }

    /// The workdir as the spec names it, which eevee gives Codex.
    fn cwd(&self) -> String {
        self.workdir().display().to_string()
    }

    /// The workdir with its links resolved, as the stand-in reports it in its items.
    fn real(&self) -> String {
        self.workdir().canonicalize().unwrap().display().to_string()
    }

    /// Codex as the session it is ported from runs it: level auto (`on-request` approvals in
    /// the workspace-write sandbox), the user's settings, the session kept.
    fn spec(&self) -> RunSpec {
        RunSpec {
            agent: Agent::Codex {
                model: None,
                options: CodexOptions::default(),
            },
            profile: Profile {
                level: Level::Auto,
                settings: Settings::User,
                folders: Vec::new(),
                network: true,
                web: true,
                effort: None,
                keep_session: true,
            },
            workdir: self.workdir(),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions {
                env: BTreeMap::from([(
                    "PATH".to_string(),
                    format!("{}:/usr/bin:/bin", self.folder.bin().display()),
                )]),
                ..Additions::default()
            },
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(60),
            transcript_dir: self.folder.path().join("transcripts"),
            allow_full_locally: false,
            parent_env: None,
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        }
    }

    /// [`Setup::spec`] with Codex's model `model`, which the stand-in's threads run.
    fn spec_of_model(&self, model: &str) -> RunSpec {
        RunSpec {
            agent: Agent::Codex {
                model: Some(model.into()),
                options: CodexOptions::default(),
            },
            ..self.spec()
        }
    }

    /// What the stand-in logged, in order.
    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.workdir().join("agent-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The last start the stand-in logged, and the messages it read since.
    fn last_run(&self) -> (Value, Vec<Value>) {
        let log = self.log();
        let at = log.iter().rposition(|e| e["event"] == "started").unwrap();
        let read = log[at + 1..]
            .iter()
            .filter(|e| e["event"] == "read")
            .map(|e| e["message"].clone())
            .collect();
        (log[at].clone(), read)
    }

    /// The messages the stand-in read, in order.
    fn read(&self) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|entry| entry["event"] == "read")
            .map(|entry| entry["message"].clone())
            .collect()
    }

    /// The client's answers to the stand-in's request `id`.
    fn answers_to(&self, id: Value) -> Vec<Value> {
        self.read()
            .into_iter()
            .filter(|m| m.get("method").is_none() && m["id"] == id)
            .collect()
    }

    /// Waits until the stand-in has read a message for which `matches` holds.
    fn wait_read(&self, matches: impl Fn(&Value) -> bool) -> Value {
        let since = Instant::now();
        loop {
            if let Some(message) = self.read().into_iter().find(|m| matches(m)) {
                return message;
            }
            assert!(since.elapsed() < WAIT, "not read: {:?}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The turn's next event.
#[track_caller]
fn next(turn: &Turn) -> Event {
    turn.events().recv_timeout(WAIT).expect("an event")
}

/// The turn's events up to and including the first for which `stop` holds.
#[track_caller]
fn until(turn: &Turn, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        let event = next(turn);
        let done = stop(&event);
        events.push(event);
        if done {
            return events;
        }
    }
}

fn ended(event: &Event) -> bool {
    matches!(event, Event::TurnEnded { .. })
}

fn asked(event: &Event) -> bool {
    matches!(
        event,
        Event::ApprovalRequested { .. } | Event::QuestionAsked { .. }
    ) || matches!(event, Event::SubAgentEvent { event, .. } if asked(event))
}

fn agent() -> Option<AgentInfo> {
    Some(AgentInfo {
        name: "codex".into(),
        version: Some("0.162.1".into()),
    })
}

fn started(turn_id: &str, thread: &str) -> Event {
    Event::TurnStarted {
        turn_id: turn_id.into(),
        session_id: Some(thread.into()),
        agent: agent(),
    }
}

fn end(reason: EndReason, error: Option<&str>) -> Event {
    Event::TurnEnded {
        reason,
        error: error.map(str::to_string),
    }
}

fn delta(id: &str, text: &str) -> Event {
    Event::MessageDelta {
        message_id: id.into(),
        text: text.into(),
    }
}

fn message(id: &str, text: &str) -> Event {
    Event::Message {
        message_id: id.into(),
        text: text.into(),
    }
}

fn raw(value: Value) -> Event {
    Event::Raw {
        source: "codex".into(),
        value,
    }
}

fn sub(agent_id: &str, event: Event) -> Event {
    Event::SubAgentEvent {
        agent_id: agent_id.into(),
        event: Box::new(event),
    }
}

/// An option a CLI names by its label alone, which is its id.
fn qo(label: &str) -> QuestionOption {
    QuestionOption {
        option_id: label.into(),
        label: label.into(),
    }
}

/// An approval's options, as the source answers them: `accept` or `decline`.
fn options() -> Vec<ApprovalOption> {
    vec![
        ApprovalOption {
            option_id: "accept".into(),
            label: "Allow".into(),
            kind: ApprovalKind::AllowOnce,
        },
        ApprovalOption {
            option_id: "decline".into(),
            label: "Deny".into(),
            kind: ApprovalKind::RejectOnce,
        },
    ]
}

fn pretty(value: Value) -> Option<String> {
    Some(serde_json::to_string_pretty(&value).unwrap())
}

fn command_approval(request_id: &str, command: &str, cwd: &str, reason: Option<&str>) -> Event {
    let mut detail = json!({"command": command, "cwd": cwd});
    if let Some(reason) = reason {
        detail["reason"] = json!(reason);
    }
    Event::ApprovalRequested {
        request_id: request_id.into(),
        title: format!("Run {command}"),
        detail: pretty(detail),
        options: options(),
        plan: None,
        operation: Some("command execution".into()),
        scope: reason.map(str::to_string),
        details: json!({"kind": "commandExecution", "command": command, "cwd": cwd}),
    }
}

fn read_events(path: &Path) -> Vec<Event> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn gone(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == -1 }
}

#[track_caller]
fn assert_gone(pids: [i32; 2]) {
    let since = Instant::now();
    while !pids.iter().all(|pid| gone(*pid)) {
        assert!(since.elapsed() < WAIT, "{pids:?} still run");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_turn_streams_messages_and_tool_steps() {
    let setup = Setup::new("codex-session-stream");
    let session = Session::start(&setup.spec()).unwrap();
    // The session is Codex's thread.
    assert_eq!(session.id(), "thread-1");
    let cwd = setup.cwd();

    let turn = session.turn("Hello?").unwrap();
    let events = until(&turn, ended);
    assert_eq!(turn.wait(), Ok(EndReason::Completed));

    // One app-server for the session, in the workdir, with the run's environment: initialized,
    // its thread started as the source starts it (level auto), then the turn.
    let (start, read) = setup.last_run();
    assert_eq!(
        start["argv"],
        json!([
            "app-server",
            "-c",
            "sandbox_workspace_write.network_access=true"
        ])
    );
    assert_eq!(
        Path::new(start["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        setup.workdir().canonicalize().unwrap()
    );
    assert!(
        !start["env"]
            .as_object()
            .unwrap()
            .contains_key("CARGO_MANIFEST_DIR")
    );
    assert_eq!(
        read,
        [
            json!({"method": "initialize", "id": 0, "params": {"clientInfo": {
                "name": "eevee", "title": "eevee", "version": env!("CARGO_PKG_VERSION")}}}),
            json!({"method": "initialized", "params": {}}),
            json!({"method": "thread/start", "id": 1, "params": {
                "cwd": cwd, "approvalPolicy": "on-request", "sandbox": "workspace-write"}}),
            json!({"method": "turn/start", "id": 2, "params": {
                "threadId": "thread-1", "input": [{"type": "text", "text": "Hello?"}]}}),
        ]
    );

    let command = json!({"command": "/bin/zsh -lc 'ls'", "cwd": setup.real(),
                         "commandActions": [{"type": "listFiles", "command": "ls", "path": null}]});
    let list = |status, output: Option<&str>, outcome: Option<Value>| Event::ToolStep {
        step_id: "cmd-1".into(),
        kind: ToolKind::Read,
        title: "List files".into(),
        status,
        detail: None,
        files_changed: Vec::new(),
        call: Some(ToolCall {
            message_id: None,
            name: "commandExecution".into(),
            input: command.clone(),
            output: output.map(str::to_string),
            outcome,
        }),
    };
    let changes = json!([{"path": "notes.txt", "kind": {"type": "add"}, "diff": "+hi\n"}]);
    let edit = |status, output: Option<&str>, outcome: Option<Value>| Event::ToolStep {
        step_id: "edit-1".into(),
        kind: ToolKind::Edit,
        title: "Add notes.txt".into(),
        status,
        detail: None,
        files_changed: vec![FileChange {
            path: "notes.txt".into(),
            kind: FileChangeKind::Added,
        }],
        call: Some(ToolCall {
            message_id: None,
            name: "fileChange".into(),
            input: json!({"changes": changes}),
            output: output.map(str::to_string),
            outcome,
        }),
    };
    assert_eq!(
        events,
        [
            started("turn-1", "thread-1"),
            Event::Thinking {
                text: "Looking around.".into(),
                message_id: None,
            },
            delta("msg-1", "Hel"),
            delta("msg-1", "lo."),
            message("msg-1", "Hello."),
            list(StepStatus::Running, None, None),
            list(
                StepStatus::Completed,
                Some("notes.txt\n"),
                Some(json!({"status": "completed", "exitCode": 0, "durationMs": 5}))
            ),
            edit(StepStatus::Running, None, None),
            edit(
                StepStatus::Completed,
                Some(""),
                Some(json!({"status": "completed"}))
            ),
            // The turn's usage, each model call's summed, its input less its cache reads.
            Event::Usage {
                input_tokens: 120,
                output_tokens: 40,
                cache_read_tokens: 80,
                cache_write_tokens: 0,
                cost_usd: None,
            },
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None,
            },
        ]
    );

    // The transcript: every line both ways, and the events as the channel had them.
    let transcript = session.transcript().clone();
    let raw_lines = std::fs::read_to_string(&transcript.raw).unwrap();
    assert!(
        raw_lines.contains(r#""method":"turn/start""#),
        "{raw_lines}"
    );
    assert!(
        raw_lines.contains("item/commandExecution/outputDelta"),
        "{raw_lines}"
    );
    assert_eq!(read_events(&transcript.events), events);

    // The next turn runs on the same app-server.
    let turn = session.turn("Hello again").unwrap();
    assert_eq!(next(&turn), started("turn-2", "thread-1"));
    until(&turn, ended);
    assert_eq!(
        setup
            .log()
            .iter()
            .filter(|e| e["event"] == "started")
            .count(),
        1
    );

    // A failed turn fails, saying why.
    let turn = session.turn("fail").unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-3", "thread-1"),
            Event::Status {
                text: "the model is unavailable".into()
            },
            end(EndReason::Failed, Some("the model is unavailable")),
        ]
    );
    assert_eq!(turn.wait(), Ok(EndReason::Failed));
}

#[test]
fn the_recorded_session_replays() {
    // The recording: level auto, no settings, a thread nobody keeps.
    let setup = Setup::new("codex-session-replay");
    let mut spec = setup.spec();
    spec.profile.settings = Settings::None;
    spec.profile.keep_session = false;
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("replay session").unwrap();
    let mut events = Vec::new();
    let respond = |event: &Event| match event {
        Event::QuestionAsked { request_id, .. } => turn
            .respond(
                request_id,
                Answer::Text(vec!["alpha".into(), "invented".into()]),
            )
            .unwrap(),
        Event::ApprovalRequested { request_id, .. } => turn
            .respond(request_id, Answer::Option("accept".into()))
            .unwrap(),
        _ => {}
    };
    loop {
        let event = next(&turn);
        respond(&event);
        let done = ended(&event);
        events.push(event);
        if done {
            break;
        }
    }

    // What the client wrote is what the recording has, but for the workdir and the prompt.
    let cwd = setup.cwd();
    let expected: Vec<Value> = std::fs::read_to_string(recording())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["direction"] == "client")
        .map(|entry| {
            let text = entry["message"]
                .to_string()
                .replace("/invented/project", &cwd)
                .replace("thread-invented-1", "thread-1")
                .replace("Inspect the invented fixture.", "replay session");
            serde_json::from_str(&text).unwrap()
        })
        .collect();
    let (_, read) = setup.last_run();
    assert_eq!(read, expected);

    let request = |id: &str| {
        events
            .iter()
            .find(|e| {
                matches!(e, Event::ApprovalRequested { request_id, .. } | Event::QuestionAsked { request_id, .. } if request_id == id)
            })
            .cloned()
            .unwrap_or_else(|| panic!("no {id} in {events:?}"))
    };
    assert_eq!(
        request("string:command-approval-invented-1"),
        command_approval(
            "string:command-approval-invented-1",
            "printf READY",
            "/invented/project",
            Some("Run the invented command.")
        )
    );
    assert_eq!(
        request("string:file-approval-invented-1"),
        Event::ApprovalRequested {
            request_id: "string:file-approval-invented-1".into(),
            title: "Update /invented/project/old.txt".into(),
            detail: pretty(json!({
                "changes": [{"path": "/invented/project/old.txt",
                             "kind": {"type": "update", "move_path": "/invented/project/new.txt"}}],
                "grantRoot": "/invented/project",
                "reason": "Move the invented file.",
            })),
            options: options(),
            plan: None,
            operation: Some("file change".into()),
            scope: Some("Move the invented file.".into()),
            details: json!({"kind": "fileChange",
                "changes": [{"path": "/invented/project/old.txt",
                             "change": {"kind": "update",
                                        "move_path": "/invented/project/new.txt"}}],
                "grant_root": "/invented/project", "reason": "Move the invented file."}),
        }
    );
    assert_eq!(
        request("string:permission-approval-invented-1"),
        Event::ApprovalRequested {
            request_id: "string:permission-approval-invented-1".into(),
            title: "Grant permissions: Allow invented network access.".into(),
            detail: pretty(json!({"permissions": {"network": {"enabled": true}},
                                  "cwd": "/invented/project"})),
            options: options(),
            plan: None,
            operation: Some("permission request".into()),
            scope: Some("Allow invented network access.".into()),
            details: json!({"kind": "permissionProfile", "cwd": "/invented/project",
                            "profile": {"network": {"enabled": true}}}),
        }
    );
    assert_eq!(
        request("string:input-invented-1"),
        Event::QuestionAsked {
            request_id: "string:input-invented-1".into(),
            questions: vec![
                Question {
                    id: "question-a".into(),
                    question: "Which invented option?".into(),
                    options: vec![qo("Alpha")],
                    multiple: false,
                },
                Question {
                    id: "question-b".into(),
                    question: "Supply invented text?".into(),
                    options: Vec::new(),
                    multiple: false,
                },
            ],
        }
    );
    // The moved file is a rename.
    assert!(events.iter().any(|e| matches!(e,
    Event::ToolStep { step_id, files_changed, .. }
        if step_id == "file-invented-1"
            && files_changed == &[FileChange {
                path: "/invented/project/old.txt".into(),
                kind: FileChangeKind::Renamed,
            }])));
    // The spawned child and its activity are sub-agents; the streamed message gets its final
    // message at the turn's end.
    let tail = &events[events.len() - 4..];
    assert_eq!(
        tail[0],
        Event::SubAgent {
            agent_id: "thread-invented-child-1".into(),
            title: "spawnAgent".into(),
            status: StepStatus::Running,
            call: Some(ToolCall {
                message_id: None,
                name: "spawnAgent".into(),
                input: json!({"tool": "spawnAgent", "senderThreadId": "thread-1",
                              "receiverThreadIds": ["thread-invented-child-1"]}),
                output: None,
                outcome: None,
            }),
            native_item_id: Some("child-invented-1".into()),
            native_status: Some("running".into()),
        }
    );
    assert_eq!(
        &tail[1..],
        [
            Event::SubAgent {
                agent_id: "thread-invented-child-1".into(),
                title: "researcher".into(),
                status: StepStatus::Running,
                call: None,
                native_item_id: Some("activity-invented-1".into()),
                native_status: None,
            },
            message("message-invented-1", "READY"),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(events[1], delta("message-invented-1", "READY"));
}

#[test]
fn an_approval_waits_for_respond() {
    let setup = Setup::new("codex-session-approval");
    let session = Session::start(&setup.spec()).unwrap();
    let cwd = setup.real();
    let command = json!({"command": "touch notes.txt", "cwd": cwd, "commandActions": []});
    let step = |status, outcome: Option<Value>| Event::ToolStep {
        step_id: "cmd-approve".into(),
        kind: ToolKind::Execute,
        title: "Run touch notes.txt".into(),
        status,
        detail: None,
        files_changed: Vec::new(),
        call: Some(ToolCall {
            message_id: None,
            name: "commandExecution".into(),
            input: command.clone(),
            output: outcome.as_ref().map(|_| String::new()),
            outcome,
        }),
    };
    let approval = command_approval(
        "string:approval-1",
        "touch notes.txt",
        &cwd,
        Some("Run it."),
    );

    let turn = session.turn("Please approve").unwrap();
    assert_eq!(
        until(&turn, asked),
        [
            started("turn-1", "thread-1"),
            step(StepStatus::Running, None),
            approval.clone(),
        ]
    );
    // The turn waits for the answer.
    assert_eq!(
        turn.events().recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(setup.answers_to(json!("approval-1")).is_empty());
    // An option the request doesn't offer, a text answer, and a request nobody made are refused.
    for (request, answer) in [
        (
            "string:approval-1",
            Answer::Option("acceptForSession".into()),
        ),
        ("string:approval-1", Answer::Text(vec!["yes".into()])),
        ("approval-1", Answer::Option("accept".into())),
        ("string:approval-9", Answer::Option("accept".into())),
    ] {
        let error = turn.respond(request, answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("string:approval-1", Answer::Option("accept".into()))
        .unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            step(
                StepStatus::Completed,
                Some(json!({"status": "completed", "exitCode": 0}))
            ),
            message("msg-answer", "accept"),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(
        setup.answers_to(json!("approval-1")),
        [json!({"id": "approval-1", "result": {"decision": "accept"}})]
    );
    // Answered once, it can't be answered again.
    let error = turn
        .respond("string:approval-1", Answer::Option("accept".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");

    // Declining; a numeric request id stays distinct from a string one.
    let turn = session.turn("Please approve, number").unwrap();
    let events = until(&turn, asked);
    assert!(matches!(events.last(),
        Some(Event::ApprovalRequested { request_id, .. }) if request_id == "number:7"));
    turn.respond("number:7", Answer::Option("decline".into()))
        .unwrap();
    assert_eq!(
        until(&turn, ended)[1..],
        [
            message("msg-answer", "decline"),
            end(EndReason::Completed, None)
        ]
    );
    assert_eq!(
        setup.answers_to(json!(7)),
        [json!({"id": 7, "result": {"decision": "decline"}})]
    );

    // An explicit cancel declines too.
    let turn = session.turn("Please approve").unwrap();
    until(&turn, asked);
    turn.respond("string:approval-3", Answer::Cancel).unwrap();
    until(&turn, ended);
    assert_eq!(
        setup.answers_to(json!("approval-3")),
        [json!({"id": "approval-3", "result": {"decision": "decline"}})]
    );

    // A file change names its files; permissions grant only what was asked, for the turn.
    let turn = session.turn("Please change a file").unwrap();
    let events = until(&turn, asked);
    assert_eq!(
        events.last().unwrap(),
        &Event::ApprovalRequested {
            request_id: "string:file-4".into(),
            title: "Change files".into(),
            detail: pretty(json!({
                "changes": [{"path": "old.txt", "kind": {"type": "update", "move_path": "new.txt"}},
                            {"path": "gone.txt", "kind": {"type": "delete"}}],
                "grantRoot": cwd,
                "reason": "Move it.",
            })),
            options: options(),
            plan: None,
            operation: Some("file change".into()),
            scope: Some("Move it.".into()),
            details: json!({"kind": "fileChange",
                "changes": [{"path": "old.txt",
                             "change": {"kind": "update", "move_path": "new.txt"}},
                            {"path": "gone.txt", "change": {"kind": "delete"}}],
                "grant_root": cwd, "reason": "Move it."}),
        }
    );
    turn.respond("string:file-4", Answer::Option("decline".into()))
        .unwrap();
    until(&turn, ended);
    assert_eq!(
        setup.answers_to(json!("file-4")),
        [json!({"id": "file-4", "result": {"decision": "decline"}})]
    );
    for (n, answer, result) in [
        (
            5,
            "accept",
            json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"}),
        ),
        (6, "decline", json!({"permissions": {}, "scope": "turn"})),
    ] {
        let turn = session.turn("Please grant permissions").unwrap();
        until(&turn, asked);
        let id = format!("permissions-{n}");
        turn.respond(&format!("string:{id}"), Answer::Option(answer.into()))
            .unwrap();
        until(&turn, ended);
        assert_eq!(
            setup.answers_to(json!(id)),
            [json!({"id": id, "result": result})]
        );
    }
}

#[test]
fn a_question_waits_for_respond_text() {
    let setup = Setup::new("codex-session-question");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("A question").unwrap();
    assert_eq!(
        until(&turn, asked),
        [
            started("turn-1", "thread-1"),
            Event::QuestionAsked {
                request_id: "string:question-1".into(),
                questions: vec![
                    Question {
                        id: "colour".into(),
                        question: "Which colour?".into(),
                        options: vec![qo("Blue"), qo("Red")],
                        multiple: false,
                    },
                    Question {
                        id: "name".into(),
                        question: "What name?".into(),
                        options: Vec::new(),
                        multiple: false,
                    },
                ],
            },
        ]
    );
    // At least one answer and no more than the questions, none empty; an option answer is
    // refused.
    for answer in [
        Answer::Text(Vec::new()),
        Answer::Text(vec!["Blue".into(), "Ada".into(), "More".into()]),
        Answer::Text(vec!["Blue".into(), " ".into()]),
        Answer::Option("accept".into()),
    ] {
        let error = turn.respond("string:question-1", answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond(
        "string:question-1",
        Answer::Text(vec!["Blue".into(), "Ada".into()]),
    )
    .unwrap();
    until(&turn, ended);
    assert_eq!(
        setup.answers_to(json!("question-1")),
        [json!({"id": "question-1", "result": {"answers": {
            "colour": {"answers": ["Blue"]}, "name": {"answers": ["Ada"]}}}})]
    );

    // A cancelled question is answered with an error, never an answer.
    let turn = session.turn("A question").unwrap();
    until(&turn, asked);
    turn.respond("string:question-2", Answer::Cancel).unwrap();
    until(&turn, ended);
    assert_eq!(
        setup.answers_to(json!("question-2")),
        [json!({"id": "question-2",
                "error": {"code": -32004, "message": "The user cancelled the request"}})]
    );

    // Fewer answers answer the first questions.
    let turn = session.turn("A question").unwrap();
    until(&turn, asked);
    turn.respond("string:question-3", Answer::Text(vec!["Red".into()]))
        .unwrap();
    until(&turn, ended);
    assert_eq!(
        setup.answers_to(json!("question-3")),
        [json!({"id": "question-3", "result": {"answers": {"colour": {"answers": ["Red"]}}}})]
    );
}

#[test]
fn steer_goes_into_the_running_turn() {
    let setup = Setup::new("codex-session-steer");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Take it slow").unwrap();
    assert_eq!(next(&turn), started("turn-1", "thread-1"));
    assert_eq!(next(&turn), delta("msg-slow", "Work"));
    turn.steer("and more").unwrap();
    // Codex's own steer: the text goes into the running turn, which goes on and ends once.
    assert_eq!(
        until(&turn, ended),
        [
            delta("msg-steered", "steered: and more"),
            message("msg-steered", "steered: and more"),
            message("msg-slow", "Work"),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    let steer = setup.wait_read(|m| m["method"] == "turn/steer");
    assert_eq!(
        steer["params"],
        json!({"threadId": "thread-1", "expectedTurnId": "turn-1",
               "input": [{"type": "text", "text": "and more"}]})
    );
    // Steering an ended turn is refused.
    let error = turn.steer("too late").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // No turn/start went out for the steer.
    assert_eq!(
        setup
            .read()
            .iter()
            .filter(|m| m["method"] == "turn/start")
            .count(),
        1
    );
}

#[test]
fn dropping_a_turn_interrupts_it() {
    let setup = Setup::new("codex-session-drop-turn");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Take it slow approval").unwrap();
    until(&turn, asked);
    drop(turn);
    // The dropped turn was interrupted and has ended, so the next turn starts at once.
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    // Once the turn has ended its channel closes, so a loop over its events ends.
    assert_eq!(
        turn.events().recv_timeout(Duration::from_secs(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
    let interrupts = setup
        .read()
        .into_iter()
        .filter(|m| m["method"] == "turn/interrupt")
        .count();
    assert_eq!(interrupts, 1);
}

#[test]
fn interrupt_ends_the_turn_interrupted() {
    let setup = Setup::new("codex-session-interrupt");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Take it slow approval").unwrap();
    let events = until(&turn, asked);
    assert_eq!(events[0], started("turn-1", "thread-1"));
    turn.interrupt().unwrap();
    assert_eq!(until(&turn, ended), [end(EndReason::Interrupted, None)]);
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    // The interrupt names the turn; the approval still waiting is answered with an error,
    // never approved.
    let interrupt = setup.wait_read(|m| m["method"] == "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "thread-1", "turnId": "turn-1"})
    );
    setup.wait_read(|m| m["id"] == "approval-slow");
    assert_eq!(
        setup.answers_to(json!("approval-slow")),
        [json!({"id": "approval-slow",
                "error": {"code": -32004, "message": "Turn was cancelled"}})]
    );
    let error = turn
        .respond("string:approval-slow", Answer::Option("accept".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // An interrupt once the turn has ended does nothing; the next turn runs.
    turn.interrupt().unwrap();
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );

    // A turn that completes while a request waits answers it with an error.
    let turn = session.turn("early end").unwrap();
    assert_eq!(
        until(&turn, ended)[1..],
        [
            command_approval(
                "string:approval-early",
                "make",
                &setup.real(),
                Some("Run it.")
            ),
            end(EndReason::Completed, None),
        ]
    );
    setup.wait_read(|m| m["id"] == "approval-early");
    assert_eq!(
        setup.answers_to(json!("approval-early")),
        [json!({"id": "approval-early",
                "error": {"code": -32004, "message": "Turn completed before a response"}})]
    );
}

#[test]
fn resume_loads_the_session() {
    let setup = Setup::new("codex-session-resume");
    let session = Session::resume(&setup.spec(), "thread-existing").unwrap();
    assert_eq!(session.id(), "thread-existing");
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(next(&turn), started("turn-1", "thread-existing"));
    until(&turn, ended);
    let (_, read) = setup.last_run();
    assert_eq!(
        read[2],
        json!({"method": "thread/resume", "id": 1, "params": {
            "threadId": "thread-existing", "cwd": setup.cwd(),
            "approvalPolicy": "on-request", "sandbox": "workspace-write"}})
    );
    assert_eq!(read[3]["params"]["threadId"], "thread-existing");
    session.stop().unwrap();

    // `Session::start` with `resume` set resumes too.
    let mut spec = setup.spec();
    spec.resume = Some("thread-existing".into());
    assert_eq!(Session::start(&spec).unwrap().id(), "thread-existing");

    // A thread Codex doesn't have fails, saying so, and stops Codex.
    let error = match Session::resume(&setup.spec(), "missing-thread") {
        Err(error) => error,
        Ok(_) => panic!("resumed a missing thread"),
    };
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("no rollout found"), "{error}");
    assert!(error.message.contains("missing-thread"), "{error}");
    // Its transcript is the session's, kept for the failure.
    let transcript = error.transcript.as_ref().expect("a transcript");
    assert!(transcript.raw.exists(), "{}", transcript.raw.display());
    let (start, _) = setup.last_run();
    let pid = start["pid"].as_i64().unwrap() as i32;
    assert_gone([pid, pid]);
}

fn agent_and_child(setup: &Setup, session: &Session) -> (Turn, i32, i32) {
    let turn = session.turn("Start processes").unwrap();
    let pids = setup.workdir().join("pids.json");
    let since = Instant::now();
    let pids: Value = loop {
        if let Some(pids) = std::fs::read_to_string(&pids)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
        {
            break pids;
        }
        assert!(since.elapsed() < WAIT, "no pids.json");
        std::thread::sleep(Duration::from_millis(20));
    };
    let pid = |key: &str| pids[key].as_i64().unwrap() as i32;
    std::fs::remove_file(setup.workdir().join("pids.json")).unwrap();
    (turn, pid("agent"), pid("child"))
}

#[test]
fn stop_kills_the_agent_and_its_children() {
    let setup = Setup::new("codex-session-stop");
    let session = Session::start(&setup.spec()).unwrap();
    let (turn, agent, child) = agent_and_child(&setup, &session);
    assert!(!gone(agent) && !gone(child));
    let since = Instant::now();
    session.stop().unwrap();
    assert!(
        since.elapsed() < Duration::from_secs(10),
        "{:?}",
        since.elapsed()
    );
    assert_gone([agent, child]);
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Interrupted, Some("the session stopped")))
    );
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));

    // Dropping a session stops it too.
    let session = Session::start(&setup.spec()).unwrap();
    let (_turn, agent, child) = agent_and_child(&setup, &session);
    drop(session);
    assert_gone([agent, child]);
}

#[test]
fn an_agent_exiting_mid_turn_fails_the_turn() {
    let setup = Setup::new("codex-session-crash");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("crash").unwrap();
    match until(&turn, ended).last() {
        Some(Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some(error),
        }) => assert!(error.contains("crashed on purpose"), "{error}"),
        other => panic!("{other:?}"),
    }
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    // The session's app-server is gone: the next turn fails.
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
}

#[test]
fn a_turn_past_its_timeout_ends_interrupted() {
    let setup = Setup::new("codex-session-timeout");
    let mut spec = setup.spec();
    spec.timeout = Duration::from_secs(1);
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("Take it slow").unwrap();
    assert_eq!(next(&turn), started("turn-1", "thread-1"));
    setup.wait_read(|m| m["method"] == "turn/interrupt");
    let error = turn.steer("Hello again").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(
        until(&turn, ended)[1..],
        [
            message("msg-slow", "Work"),
            end(EndReason::Interrupted, Some("timed out after 1s"))
        ]
    );
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    assert_eq!(error.transcript.as_deref(), Some(session.transcript()));
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
}

#[test]
fn codex_child_agents_become_sub_agent_events() {
    let setup = Setup::new("codex-session-children");
    let session = Session::start(&setup.spec()).unwrap();
    let cwd = setup.real();
    let turn = session.turn("Ask the children").unwrap();
    let spawn = |status, native: &str| Event::SubAgent {
        agent_id: "thread-child".into(),
        title: "Look around.".into(),
        status,
        call: Some(ToolCall {
            message_id: None,
            name: "spawnAgent".into(),
            input: json!({"tool": "spawnAgent", "senderThreadId": "thread-1",
                          "receiverThreadIds": ["thread-child"], "prompt": "Look around."}),
            output: None,
            outcome: None,
        }),
        native_item_id: Some("spawn-1".into()),
        native_status: Some(native.into()),
    };
    let child_started = sub(
        "thread-child",
        Event::TurnStarted {
            turn_id: "child-turn".into(),
            session_id: Some("thread-child".into()),
            agent: agent(),
        },
    );
    // A sub-agent's request comes top-level, where the turn's user answers it.
    let approval = command_approval("string:child-approval", "ls", &cwd, None);
    assert_eq!(
        until(&turn, asked),
        [
            started("turn-1", "thread-1"),
            spawn(StepStatus::Running, "pendingInit"),
            child_started,
            spawn(StepStatus::Running, "running"),
            sub(
                "thread-child",
                Event::UserMessage {
                    text: "Look around.".into()
                }
            ),
            sub("thread-child", message("child-msg", "Looking.")),
            approval,
        ]
    );
    // A child's request is answered like any other, by its id.
    turn.respond("string:child-approval", Answer::Option("accept".into()))
        .unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            sub("thread-child", message("child-said", "accept")),
            sub(
                "thread-child",
                Event::SubAgent {
                    agent_id: "thread-grandchild".into(),
                    title: "Dig.".into(),
                    status: StepStatus::Running,
                    call: Some(ToolCall {
                        message_id: None,
                        name: "spawnAgent".into(),
                        input: json!({"tool": "spawnAgent", "senderThreadId": "thread-child",
                                      "receiverThreadIds": ["thread-grandchild"],
                                      "prompt": "Dig."}),
                        output: None,
                        outcome: None,
                    }),
                    native_item_id: Some("spawn-2".into()),
                    native_status: Some("running".into()),
                }
            ),
            sub(
                "thread-grandchild",
                Event::TurnStarted {
                    turn_id: "grand-turn".into(),
                    session_id: Some("thread-grandchild".into()),
                    agent: agent(),
                }
            ),
            sub("thread-grandchild", message("grand-msg", "Dug.")),
            sub("thread-grandchild", end(EndReason::Completed, None)),
            sub("thread-child", end(EndReason::Completed, None)),
            Event::SubAgent {
                agent_id: "thread-child".into(),
                title: "researcher".into(),
                status: StepStatus::Completed,
                call: None,
                native_item_id: Some("activity-1".into()),
                native_status: None,
            },
            message("msg-root", "All done."),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(
        setup.answers_to(json!("child-approval")),
        [json!({"id": "child-approval", "result": {"decision": "accept"}})]
    );
}

#[test]
fn interrupting_a_turn_rejects_its_childrens_requests_and_interrupts_them() {
    let setup = Setup::new("codex-session-children-cancel");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("children cancel").unwrap();
    let events = until(&turn, asked);
    assert_eq!(
        events[1],
        Event::SubAgent {
            agent_id: "thread-child".into(),
            title: "sub-agent".into(),
            status: StepStatus::Running,
            call: None,
            native_item_id: None,
            native_status: None,
        }
    );
    turn.interrupt().unwrap();
    assert_eq!(until(&turn, ended), [end(EndReason::Interrupted, None)]);
    // As the source: the child's request is rejected, then the root is interrupted, and once it
    // has ended, its still-running child.
    setup.wait_read(|m| {
        m["method"] == "turn/interrupt" && m["params"]["threadId"] == "thread-child"
    });
    let read = setup.read();
    let order: Vec<Value> = read
        .iter()
        .filter(|m| m["id"] == "child-approval" || m["method"] == "turn/interrupt")
        .map(|m| match m.get("method") {
            Some(_) => m["params"].clone(),
            None => m.clone(),
        })
        .collect();
    assert_eq!(
        order,
        [
            json!({"id": "child-approval",
                   "error": {"code": -32004, "message": "Owning root was cancelled"}}),
            json!({"threadId": "thread-1", "turnId": "turn-1"}),
            json!({"threadId": "thread-child", "turnId": "child-turn"}),
        ]
    );
}

#[test]
fn codex_compaction_becomes_compacted() {
    let setup = Setup::new("codex-session-compact");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Please compact").unwrap();
    let compacting = || Event::Status {
        text: "compacting".into(),
    };
    // The stale turn's item and the deprecated thread/compacted add nothing.
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-1", "thread-1"),
            compacting(),
            // Keyed as the source keys it.
            Event::Compacted {
                summary: None,
                native_id: Some("thread-1".into()),
                boundary_id: Some(r#"["turn-1","boundary"]"#.into()),
            },
            Event::SubAgent {
                agent_id: "child".into(),
                title: "sub-agent".into(),
                status: StepStatus::Running,
                call: None,
                native_item_id: None,
                native_status: None,
            },
            sub(
                "child",
                Event::TurnStarted {
                    turn_id: "child-turn".into(),
                    session_id: Some("child".into()),
                    agent: agent(),
                }
            ),
            sub("child", compacting()),
            sub(
                "child",
                Event::Compacted {
                    summary: None,
                    native_id: Some("child".into()),
                    boundary_id: Some(r#"["child-turn","child-boundary"]"#.into()),
                },
            ),
            sub("child", end(EndReason::Completed, None)),
            end(EndReason::Completed, None),
        ]
    );
}

#[test]
fn unknown_notifications_become_raw() {
    let setup = Setup::new("codex-session-unknown");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("unknown").unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-1", "thread-1"),
            raw(json!({"method": "future/inventedNotification", "params": {
                "threadId": "thread-1", "turnId": "turn-1", "detail": "invented"}})),
            raw(json!({"method": "account/rateLimits/updated", "params": {"rateLimits": {}}})),
            message("msg-1", "Still here."),
            end(EndReason::Completed, None),
        ]
    );
}

#[test]
fn requests_eevee_cant_take_fail_the_turn() {
    let setup = Setup::new("codex-session-unsupported");
    let session = Session::start(&setup.spec()).unwrap();

    // A request the client doesn't offer is refused, and the turn fails and is interrupted.
    let turn = session.turn("unsupported").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { reason: EndReason::Failed, error: Some(e) }) if e.contains("item/tool/call")),
        "{events:?}"
    );
    assert_eq!(turn.wait().unwrap_err().kind, Kind::Protocol);
    setup.wait_read(|m| m["method"] == "turn/interrupt");
    assert_eq!(
        setup.answers_to(json!("tool-call-1")),
        [json!({"id": "tool-call-1",
                "error": {"code": -32601, "message": "Unsupported server request"}})]
    );

    // A permissions request asking for more than eevee can read is refused, never granted.
    let turn = session.turn("permissions, broaden").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(
            events.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Failed,
                ..
            })
        ),
        "{events:?}"
    );
    setup.wait_read(|m| m["id"] == "permissions-2");
    assert_eq!(
        setup.answers_to(json!("permissions-2")),
        [json!({"id": "permissions-2",
                "error": {"code": -32602, "message": "Invalid request payload"}})]
    );

    // A request id used twice breaks the protocol: the turn fails and Codex is stopped.
    let turn = session.turn("duplicate").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { reason: EndReason::Failed, error: Some(e) }) if e.contains("dup-1")),
        "{events:?}"
    );
    assert_eq!(turn.wait().unwrap_err().kind, Kind::Protocol);
    setup.wait_read(|m| m["id"] == "dup-1" && m.get("method").is_none());
    assert_eq!(
        setup.answers_to(json!("dup-1")),
        [json!({"id": "dup-1",
                "error": {"code": -32600, "message": "Duplicate server request ID"}})]
    );
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
}

#[test]
fn each_level_and_setting_maps_to_the_app_server_and_its_thread() {
    let setup = Setup::new("codex-session-levels");
    let base = setup.spec();
    let cwd = setup.cwd();
    let with = |change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    // The command line, environment, and thread/start and first turn/start a spec starts.
    let started_with = |spec: &RunSpec| -> (Vec<String>, BTreeMap<String, String>, Value, Value) {
        let session = Session::start(spec).unwrap();
        until(&session.turn("Hello?").unwrap(), ended);
        session.stop().unwrap();
        let (start, read) = setup.last_run();
        let argv = serde_json::from_value(start["argv"].clone()).unwrap();
        let env = serde_json::from_value(start["env"].clone()).unwrap();
        // A turn with an effort first asks model/list, which lists it for the thread's model.
        let turn = (read.iter())
            .find(|m| m["method"] == "turn/start")
            .expect("turn/start");
        (argv, env, read[2]["params"].clone(), turn["params"].clone())
    };
    let strs = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let thread = |policy: &str, sandbox: &str| json!({"cwd": cwd, "approvalPolicy": policy, "sandbox": sandbox});

    // auto: the source's own, on-request approvals in the workspace-write sandbox.
    let (argv, _, start, _) = started_with(&base);
    assert_eq!(
        argv,
        strs(&[
            "app-server",
            "-c",
            "sandbox_workspace_write.network_access=true"
        ])
    );
    assert_eq!(start, thread("on-request", "workspace-write"));

    // ask: Codex asks before anything but its trusted reads, edits included.
    let (argv, _, start, _) = started_with(&with(&|s| s.profile.level = Level::Ask));
    assert_eq!(
        argv,
        strs(&[
            "app-server",
            "-c",
            "sandbox_workspace_write.network_access=true"
        ])
    );
    assert_eq!(start, thread("untrusted", "workspace-write"));

    // full, only when the user allowed it on this machine: no approvals, no sandbox.
    let full = with(&|s| {
        s.profile.level = Level::Full;
        s.allow_full_locally = true;
    });
    let (argv, _, start, _) = started_with(&full);
    assert_eq!(argv, strs(&["app-server"]));
    assert_eq!(start, thread("never", "danger-full-access"));

    // The shared settings and Codex's options: the model, effort per turn, folders, web search,
    // MCP servers turned off, a thread nobody keeps, extra arguments. (With the user's settings
    // the network stays on: the user's MCP servers load.)
    let (argv, _, start, turn) = started_with(&with(&|s| {
        s.agent = Agent::Codex {
            model: Some("gpt-stand-in".into()),
            options: CodexOptions {
                disabled_mcp_servers: vec!["slack".into()],
                extra_args_unchecked: vec!["--enable".into(), "something".into()],
                ..CodexOptions::default()
            },
        };
        s.profile.effort = Some(Effort::High);
        s.profile.web = false;
        s.profile.folders = vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")];
        s.profile.keep_session = false;
    }));
    assert_eq!(
        argv,
        strs(&[
            "app-server",
            "-c",
            "model=\"gpt-stand-in\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            "sandbox_workspace_write.writable_roots=[\"/tmp/a\",\"/tmp/b\"]",
            "-c",
            "mcp_servers.slack.enabled=false",
            "-c",
            "web_search=\"disabled\"",
            "--enable",
            "something",
        ])
    );
    assert_eq!(
        start,
        json!({"cwd": cwd, "approvalPolicy": "on-request", "sandbox": "workspace-write",
               "ephemeral": true})
    );
    assert_eq!(
        turn,
        json!({"threadId": "thread-1", "input": [{"type": "text", "text": "Hello?"}],
               "effort": "high"})
    );
    // The network off, with no settings, so no MCP server of the user's loads.
    let (argv, _, _, _) = started_with(&with(&|s| {
        s.profile.settings = Settings::None;
        s.profile.network = false;
        s.profile.keep_session = false;
    }));
    assert!(
        argv.contains(&"sandbox_workspace_write.network_access=false".to_string()),
        "{argv:?}"
    );
    // Codex's lowest effort, which only Codex takes.
    let (_, _, _, turn) = started_with(&with(&|s| s.profile.effort = Some(Effort::Minimal)));
    assert_eq!(turn["effort"], "minimal");

    // No settings: web search live, and an isolated home: Codex's own (its login) outside the
    // run's empty home.
    let (argv, env, _, _) = started_with(&with(&|s| {
        s.profile.settings = Settings::None;
        s.profile.keep_session = false;
    }));
    assert_eq!(
        argv,
        strs(&[
            "app-server",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            "web_search=\"live\"",
        ])
    );
    let home = PathBuf::from(&env["HOME"]);
    let codex_home = PathBuf::from(&env["CODEX_HOME"]);
    assert_ne!(home, PathBuf::from(std::env::var("HOME").unwrap()));
    assert!(
        home.starts_with(&codex_home) && home != codex_home,
        "{env:?}"
    );
    // The isolated home is removed once the session stops.
    assert!(!codex_home.exists());

    // A system prompt opens a new thread's first prompt only.
    let session = Session::start(&with(&|s| s.system_prompt = Some("Be brief.".into()))).unwrap();
    until(&session.turn("Hello?").unwrap(), ended);
    until(&session.turn("Again?").unwrap(), ended);
    session.stop().unwrap();
    let (_, read) = setup.last_run();
    let texts: Vec<&Value> = read
        .iter()
        .filter(|m| m["method"] == "turn/start")
        .map(|m| &m["params"]["input"][0]["text"])
        .collect();
    assert_eq!(texts, [&json!("Be brief.\n\nHello?"), &json!("Again?")]);

    // A context budget goes into the thread's config from the Codex version the source sets it
    // on through the last tested one, whose config schema still has the key. Each version is a
    // Codex of its own, whose `--version` and `userAgent` agree.
    let budget = |version: &str| {
        let setup = Setup::new(&format!("codex-session-budget-{version}"));
        let mut spec = setup.spec();
        spec.agent = Agent::Codex {
            model: None,
            options: CodexOptions {
                context_budget: Some(200_000),
                ..CodexOptions::default()
            },
        };
        spec.additions
            .env
            .insert("STAND_IN_USER_AGENT".into(), format!("codex-cli/{version}"));
        let started = Session::start(&spec).map(|session| {
            until(&session.turn("Hello?").unwrap(), ended);
            session.stop().unwrap();
            setup.last_run().1[2]["params"].clone()
        });
        (setup, started)
    };
    for version in ["0.153.4", "0.162.1"] {
        let (_setup, start) = budget(version);
        assert_eq!(
            start.unwrap()["config"],
            json!({"model_auto_compact_token_limit": 200000}),
            "{version}"
        );
    }
    // A Codex newer than last tested runs, but not with a budget it may not take.
    let error = budget("0.163.0").1.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("context_budget"), "{error}");
    assert!(error.message.contains("0.153.4 through 0.162.1"), "{error}");
    // One older than the minimum doesn't start at all.
    let error = budget("0.144.1").1.unwrap_err();
    assert_eq!(error.kind, Kind::CliVersion, "{error}");
}

#[test]
fn product_mcp_servers_go_in_each_threads_config() {
    let setup = Setup::new("codex-session-mcp");
    let mut spec = setup.spec();
    spec.agent = Agent::Codex {
        model: None,
        options: CodexOptions {
            context_budget: Some(200_000),
            approved_mcp_servers: vec!["notes".into()],
            ..CodexOptions::default()
        },
    };
    spec.additions.mcp_servers = vec![
        McpServer {
            name: "notes".into(),
            command: vec!["notes-server".into(), "--stdio".into()],
            env: BTreeMap::from([("NOTES".into(), "1".into())]),
        },
        McpServer {
            name: "chat-tools".into(),
            command: vec!["/bin/chat-tools".into()],
            env: BTreeMap::new(),
        },
    ];
    // Only the approved server's table says its tools run without asking.
    let notes = json!({"command": "notes-server", "args": ["--stdio"], "env": {"NOTES": "1"},
                       "default_tools_approval_mode": "approve"});
    let config = json!({
        "model_auto_compact_token_limit": 200000,
        "mcp_servers.notes": notes,
        "mcp_servers.chat-tools": {"command": "/bin/chat-tools", "args": [], "env": {}},
    });
    // A new thread and a resumed one both get them; the command line doesn't.
    let session = Session::start(&spec).unwrap();
    until(&session.turn("Hello?").unwrap(), ended);
    session.stop().unwrap();
    let resumed = Session::resume(&spec, "thread-1").unwrap();
    until(&resumed.turn("Again?").unwrap(), ended);
    resumed.stop().unwrap();
    let opened: Vec<(Value, Value)> = (setup.read().into_iter())
        .filter(|m| m["method"] == "thread/start" || m["method"] == "thread/resume")
        .map(|m| (m["method"].clone(), m["params"]["config"].clone()))
        .collect();
    assert_eq!(
        opened,
        [
            (json!("thread/start"), config.clone()),
            (json!("thread/resume"), config)
        ]
    );
    let (start, _) = setup.last_run();
    assert_eq!(
        start["argv"],
        json!([
            "app-server",
            "-c",
            "sandbox_workspace_write.network_access=true"
        ])
    );
    // The stand-in, as Codex, reads them as servers by name.
    let servers: Vec<Value> = (setup.log().into_iter())
        .filter(|e| e["event"] == "mcp_servers")
        .map(|e| e["servers"]["notes"].clone())
        .collect();
    assert_eq!(servers, vec![notes; 2]);

    // On a shared app-server, each session's thread gets its own servers.
    let setup = Setup::new("codex-session-mcp-shared");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let mut first = setup.spec();
    first.additions.mcp_servers = vec![McpServer {
        name: "chat".into(),
        command: vec!["chat-tools".into()],
        env: BTreeMap::from([("CHAT".into(), "one".into())]),
    }];
    let mut second = first.clone();
    second.additions.mcp_servers[0].env = BTreeMap::from([("CHAT".into(), "two".into())]);
    let one = Session::start_on(&server, &first).unwrap();
    let two = Session::start_on(&server, &second).unwrap();
    let threads: Vec<(Value, Value)> = (setup.log().into_iter())
        .filter(|e| e["event"] == "mcp_servers")
        .map(|e| {
            (
                e["thread"].clone(),
                e["servers"]["chat"]["env"]["CHAT"].clone(),
            )
        })
        .collect();
    assert_eq!(
        threads,
        [
            (json!("thread-1"), json!("one")),
            (json!("thread-2"), json!("two"))
        ]
    );
    // Anything else of its additions is still the server's.
    let mut other = first.clone();
    other.additions.env.insert("OTHER".into(), "1".into());
    let error = Session::start_on(&server, &other).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("additions"), "{error}");
    one.stop().unwrap();
    two.stop().unwrap();
    server.stop();
}

/// An MCP server, in Python, whose one tool `greet` says hello to its `name`.
const GREET_SERVER: &str = r#"import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    method = message["method"]
    if method == "tools/list":
        result = {"tools": [{"name": "greet", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        name = message["params"]["arguments"]["name"]
        result = {"content": [{"type": "text", "text": "Hello, " + name}]}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#;

/// A spec at `ask` whose thread has the MCP server `chat`, [`GREET_SERVER`], unapproved.
fn ask_with_greet(setup: &Setup) -> RunSpec {
    let server = setup.folder.path().join("greet-server.py");
    std::fs::write(&server, GREET_SERVER).unwrap();
    let mut spec = setup.spec();
    spec.profile.level = Level::Ask;
    spec.additions.mcp_servers = vec![McpServer {
        name: "chat".into(),
        command: vec![python().display().to_string(), server.display().to_string()],
        env: BTreeMap::new(),
    }];
    spec
}

fn mcp_option(id: &str, label: &str, kind: ApprovalKind) -> ApprovalOption {
    ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    }
}

#[test]
fn an_unapproved_servers_tool_call_at_ask_is_an_approval() {
    // At `ask` Codex asks before the tool call with an MCP elicitation, which comes as an
    // approval naming the server and the tool, with the options Codex offers.
    let setup = Setup::new("codex-session-mcp-ask");
    let session = Session::start(&ask_with_greet(&setup)).unwrap();
    let greet = r#"mcp chat greet {"name": "Ada"}"#;
    let turn = session.turn(greet).unwrap();
    let events = until(&turn, asked);
    assert_eq!(
        events.last().unwrap(),
        &Event::ApprovalRequested {
            request_id: "string:elicit-1".into(),
            title: r#"Allow the chat MCP server to run tool "greet"?"#.into(),
            detail: pretty(json!({"server": "chat", "arguments": {"name": "Ada"}})),
            options: vec![
                mcp_option("accept", "Allow", ApprovalKind::AllowOnce),
                mcp_option(
                    "accept_session",
                    "Allow for this session",
                    ApprovalKind::AllowAlways
                ),
                mcp_option("accept_always", "Always allow", ApprovalKind::AllowAlways),
                mcp_option("decline", "Deny", ApprovalKind::RejectOnce),
            ],
            plan: None,
            operation: Some("MCP tool call".into()),
            scope: Some("chat".into()),
            details: json!({"kind": "mcpToolCall", "server": "chat", "tool": null,
                            "arguments": {"name": "Ada"}}),
        }
    );
    // The turn waits for the answer, and takes only one of the options.
    assert_eq!(
        turn.events().recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    for answer in [
        Answer::Option("cancel".into()),
        Answer::Text(vec!["yes".into()]),
    ] {
        let error = turn.respond("string:elicit-1", answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("string:elicit-1", Answer::Option("accept".into()))
        .unwrap();
    let events = until(&turn, ended);
    assert_eq!(
        events[events.len() - 2..],
        [
            message("msg-mcp", "The tool said: Hello, Ada"),
            end(EndReason::Completed, None)
        ]
    );
    assert_eq!(
        setup.answers_to(json!("elicit-1")),
        [json!({"id": "elicit-1", "result": {"action": "accept"}})]
    );

    // Each option is Codex's answer: for the session and for good keep the approval, and a
    // decline, or a cancel, skips the call while the turn goes on.
    for (n, option, result, said) in [
        (
            2,
            Answer::Option("accept_session".into()),
            json!({"action": "accept", "_meta": {"persist": "session"}}),
            "The tool said: Hello, Ada",
        ),
        (
            3,
            Answer::Option("accept_always".into()),
            json!({"action": "accept", "_meta": {"persist": "always"}}),
            "The tool said: Hello, Ada",
        ),
        (
            4,
            Answer::Option("decline".into()),
            json!({"action": "decline"}),
            r#"The call was not made: {"action": "decline"}"#,
        ),
        (
            5,
            Answer::Cancel,
            json!({"action": "decline"}),
            r#"The call was not made: {"action": "decline"}"#,
        ),
    ] {
        let turn = session.turn(greet).unwrap();
        until(&turn, asked);
        turn.respond(&format!("string:elicit-{n}"), option).unwrap();
        let events = until(&turn, ended);
        assert_eq!(
            events[events.len() - 2..],
            [message("msg-mcp", said), end(EndReason::Completed, None)],
            "{n}"
        );
        assert_eq!(
            setup.answers_to(json!(format!("elicit-{n}"))),
            [json!({"id": format!("elicit-{n}"), "result": result})]
        );
    }
    session.stop().unwrap();

    // Only what Codex offers: without `persist`, allowing once or denying.
    let setup = Setup::new("codex-session-mcp-ask-once");
    let mut spec = ask_with_greet(&setup);
    spec.additions
        .env
        .insert("STAND_IN_PERSIST".into(), "null".into());
    let session = Session::start(&spec).unwrap();
    let turn = session.turn(greet).unwrap();
    let events = until(&turn, asked);
    let Some(Event::ApprovalRequested { options, .. }) = events.last() else {
        panic!("{events:?}");
    };
    assert_eq!(
        options,
        &[
            mcp_option("accept", "Allow", ApprovalKind::AllowOnce),
            mcp_option("decline", "Deny", ApprovalKind::RejectOnce),
        ]
    );
    for option in ["accept_session", "accept_always"] {
        let error = turn
            .respond("string:elicit-1", Answer::Option(option.into()))
            .unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("accept, decline"), "{error}");
    }
    turn.respond("string:elicit-1", Answer::Option("decline".into()))
        .unwrap();
    until(&turn, ended);
    session.stop().unwrap();
}

#[test]
fn an_mcp_servers_own_elicitation_is_declined() {
    // A form asking for data, or a link to open, is no approval: it is declined at once, and a
    // status says so, while the turn goes on.
    let setup = Setup::new("codex-session-elicit");
    let session = Session::start(&setup.spec()).unwrap();
    for (n, words, asked) in [
        (1, "elicit form", "a form asking for input: Who are you?"),
        (2, "elicit url", "a link to open: Sign in to continue."),
    ] {
        let turn = session.turn(words).unwrap();
        let events = until(&turn, ended);
        let (what, message_text) = asked.split_once(": ").unwrap();
        assert_eq!(
            events[1..],
            [
                Event::Status {
                    text: format!(
                        "Declined the notes MCP server's request, {what}, which eevee can't \
                         answer: {message_text}"
                    )
                },
                message("msg-elicit", r#"Answered: {"action": "decline"}"#),
                end(EndReason::Completed, None),
            ],
            "{words}"
        );
        assert_eq!(
            setup.answers_to(json!(format!("elicit-{n}"))),
            [json!({"id": format!("elicit-{n}"), "result": {"action": "decline"}})]
        );
    }
    session.stop().unwrap();
}

#[test]
fn settings_a_session_cant_keep_are_refused() {
    let setup = Setup::new("codex-session-refused");
    let base = setup.spec();
    let refused = |change: &dyn Fn(&mut RunSpec), says: &str| {
        let mut spec = base.clone();
        change(&mut spec);
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(says), "{says}: {error}");
    };
    refused(&|s| s.profile.level = Level::None, "none");
    refused(
        &|s| {
            s.profile.level = Level::ReadOnly;
            s.profile.settings = Settings::None;
            s.profile.keep_session = false;
            s.profile.network = false;
        },
        "read_only",
    );
    refused(&|s| s.profile.level = Level::Full, "full");
    refused(
        &|s| {
            s.profile.level = Level::Full;
            s.allow_full_locally = true;
            s.profile.network = false;
        },
        "network",
    );
    refused(
        &|s| s.answer_schema = Some(json!({"type": "object"})),
        "answer_schema",
    );
    refused(
        &|s| {
            s.additions.files = vec![(PathBuf::from("a"), Vec::new(), 0o644)];
        },
        "additions.files",
    );
    // An MCP server whose name a config key can't hold, with no command, or turned off too.
    let server = |name: &str, command: &[&str]| McpServer {
        name: name.into(),
        command: command.iter().map(|word| word.to_string()).collect(),
        env: BTreeMap::new(),
    };
    for name in ["", "my tools", "a.b", "x\"y"] {
        refused(
            &|s| s.additions.mcp_servers = vec![server(name, &["chat-server"])],
            "letters, digits, - and _",
        );
    }
    refused(
        &|s| s.additions.mcp_servers = vec![server("chat", &[])],
        "the MCP server chat has no command",
    );
    refused(
        &|s| {
            s.agent = Agent::Codex {
                model: None,
                options: CodexOptions {
                    disabled_mcp_servers: vec!["chat".into()],
                    ..CodexOptions::default()
                },
            };
            s.additions.mcp_servers = vec![server("chat", &["chat-server"])];
        },
        "both in additions.mcp_servers and options.disabled_mcp_servers",
    );
    // Only the spec's own servers can be approved.
    refused(
        &|s| {
            s.agent = Agent::Codex {
                model: None,
                options: CodexOptions {
                    approved_mcp_servers: vec!["notes".into()],
                    ..CodexOptions::default()
                },
            };
            s.additions.mcp_servers = vec![server("chat", &["chat-server"])];
        },
        "options.approved_mcp_servers names \"notes\", which isn't one of additions.mcp_servers",
    );
    refused(
        &|s| {
            s.profile.keep_session = false;
            s.resume = Some("thread-existing".into());
        },
        "keep_session",
    );
    // `Session::resume` refuses what `Session::start` with `resume` set refuses.
    let resume_refused = |change: &dyn Fn(&mut RunSpec), says: &str| {
        let mut spec = base.clone();
        change(&mut spec);
        let error = Session::resume(&spec, "thread-existing")
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(says), "{says}: {error}");
    };
    resume_refused(&|s| s.profile.keep_session = false, "keep_session");
    resume_refused(
        &|s| {
            s.profile.settings = Settings::None;
            s.profile.keep_session = false;
        },
        "can't resume with settings: none",
    );
    refused(
        &|s| {
            s.agent = Agent::Codex {
                model: None,
                options: CodexOptions {
                    context_budget: Some(123),
                    ..CodexOptions::default()
                },
            }
        },
        "context_budget",
    );
    // Nothing started.
    assert!(setup.log().is_empty(), "{:?}", setup.log());
}

/// Whether `pid` has exited: gone, or a zombie its session hasn't reaped yet (a session reaps
/// its agent when it stops).
fn exited(pid: i32) -> bool {
    let stat = std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output_locked()
        .unwrap();
    let stat = String::from_utf8_lossy(&stat.stdout);
    gone(pid) || stat.trim().is_empty() || stat.trim().starts_with('Z')
}

/// Waits until `pid` has exited, at most `within`, and says how long it took.
#[track_caller]
fn exits_within(pid: i32, within: Duration) -> Duration {
    let since = Instant::now();
    while !exited(pid) {
        assert!(
            since.elapsed() < within,
            "{pid} still runs after {within:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    since.elapsed()
}

#[test]
fn an_unconfirmed_interrupt_of_a_failed_turn_stops_codex() {
    let setup = Setup::new("codex-session-deaf");
    let session = Session::start(&setup.spec()).unwrap();
    let pid = setup.last_run().0["pid"].as_i64().unwrap() as i32;
    let turn = session.turn("unsupported, deaf").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(
            events.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Failed,
                ..
            })
        ),
        "{events:?}"
    );
    setup.wait_read(|m| m["method"] == "turn/interrupt");
    // Codex never confirms the interrupt: it is stopped about 1 s on, not after the user's
    // interrupt's grace (`session_cancel_grace`, 15 s in these tests).
    let took = exits_within(pid, Duration::from_secs(12));
    assert!(took < Duration::from_secs(8), "{took:?}");
    // The session is closed, as after Codex exits.
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("interrupt"), "{error}");
}

#[test]
fn a_sub_agent_still_running_after_its_turn_is_interrupted_and_must_confirm() {
    // Confirmed: the session goes on.
    let setup = Setup::new("codex-session-orphan");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("orphan").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    let interrupt = setup.wait_read(|m| m["method"] == "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "orphan", "turnId": "orphan-turn"})
    );
    std::thread::sleep(Duration::from_millis(1500));
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    session.stop().unwrap();

    // Never confirmed, or refused: Codex is stopped and the session closed.
    for words in ["orphan, deaf", "orphan, refuse"] {
        let setup = Setup::new("codex-session-orphan-stopped");
        let session = Session::start(&setup.spec()).unwrap();
        let pid = setup.last_run().0["pid"].as_i64().unwrap() as i32;
        let turn = session.turn(words).unwrap();
        assert_eq!(
            until(&turn, ended).last(),
            Some(&end(EndReason::Completed, None))
        );
        let took = exits_within(pid, Duration::from_secs(12));
        assert!(took < Duration::from_secs(8), "{words}: {took:?}");
        let error = session.turn("Hello?").map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Failed, "{words}: {error}");
    }
}

#[test]
fn an_agent_exiting_mid_turn_fails_the_turn_while_a_child_holds_its_stdout() {
    // The agent's stdout never closes, since a child it detached keeps it: its exit is seen by
    // its process.
    let setup = Setup::new("codex-session-exit-held");
    let pid_file = setup.folder.path().join("holder.pid");
    support::holding_stdout(&setup.folder.bin(), "codex", &pid_file);
    let session = Session::start(&setup.spec()).unwrap();
    let started = Instant::now();
    let turn = session.turn("crash").unwrap();
    let events = until(&turn, ended);
    let took = started.elapsed();
    unsafe { libc::kill(support::sleeper_pid(&pid_file), libc::SIGKILL) };
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { reason: EndReason::Failed, error: Some(e) })
            if e.contains("exited during the turn")),
        "after {took:?}: {events:?}"
    );
    // Well short of a cancel's grace (15 s in these tests).
    assert!(took < Duration::from_secs(10), "after {took:?}");
    assert_eq!(turn.wait().unwrap_err().kind, Kind::Failed);
}

#[test]
fn codex_effort_per_turn_sets_the_turn_effort() {
    let setup = Setup::new("codex-turn-effort");
    let mut spec = setup.spec();
    spec.profile.effort = Some(Effort::High);
    let session = Session::start(&spec).unwrap();
    let low = TurnOptions {
        effort: Some(Effort::Minimal),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Hello?", &low).unwrap(), ended);
    until(&session.turn("Again?").unwrap(), ended);
    let efforts: Vec<Value> = setup
        .read()
        .iter()
        .filter(|m| m["method"] == "turn/start")
        .map(|m| m["params"]["effort"].clone())
        .collect();
    assert_eq!(efforts, [json!("minimal"), json!("high")]);
    // Codex's `max` and `ultra` go by Codex's names, for the models whose efforts list them.
    for (effort, name) in [(Effort::Max, "max"), (Effort::Ultra, "ultra")] {
        let options = TurnOptions {
            effort: Some(effort),
            ..TurnOptions::default()
        };
        until(&session.turn_with("Hello?", &options).unwrap(), ended);
        let sent = setup
            .read()
            .iter()
            .filter(|m| m["method"] == "turn/start")
            .map(|m| m["params"]["effort"].clone())
            .next_back();
        assert_eq!(sent, Some(json!(name)));
    }
    session.stop().unwrap();

    // With no effort in the spec, a turn after one that named an effort must name one: Codex
    // may keep the last one sent.
    let setup = Setup::new("codex-turn-effort-kept");
    let session = Session::start(&setup.spec()).unwrap();
    until(&session.turn("Hello?").unwrap(), ended);
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Again?", &high).unwrap(), ended);
    let error = session.turn("Once more?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("effort"), "{error}");
    let starts: Vec<Value> = setup
        .read()
        .iter()
        .filter(|m| m["method"] == "turn/start")
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].get("effort"), None);
    assert_eq!(starts[1]["effort"], "high");
}

/// The methods the stand-in read, in order.
fn methods(setup: &Setup) -> Vec<String> {
    (setup.read().iter())
        .filter_map(|m| m["method"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn a_codex_turns_effort_must_be_one_model_list_lists_for_the_threads_model() {
    // invented-model lists low, medium, high, and xhigh; Codex would take max for it without an
    // error, so eevee refuses it before turn/start, on its own app-server and on a shared one.
    let effort = |effort| TurnOptions {
        effort: Some(effort),
        ..TurnOptions::default()
    };
    let setup = Setup::new("codex-effort-listed");
    let spec = setup.spec_of_model("invented-model");
    let session = Session::start(&spec).unwrap();
    let error = session
        .turn_with("Hello?", &effort(Effort::Max))
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error.message.contains(
            "the model invented-model takes the efforts low, medium, high, xhigh, not max"
        ),
        "{error}"
    );
    assert!(!methods(&setup).contains(&"turn/start".to_string()));
    // A listed effort goes, after the list that holds it.
    until(
        &session.turn_with("Hello?", &effort(Effort::High)).unwrap(),
        ended,
    );
    let read = methods(&setup);
    let tail = &read[read.len() - 3..];
    assert_eq!(tail, ["model/list", "model/list", "turn/start"], "{read:?}");
    let sent = (setup.read().into_iter())
        .rfind(|m| m["method"] == "turn/start")
        .unwrap();
    assert_eq!(sent["params"]["effort"], "high");
    // A turn naming none sends none, and asks for no list.
    let before = methods(&setup).len();
    let fresh = Setup::new("codex-effort-none");
    let none = Session::start(&fresh.spec_of_model("invented-model")).unwrap();
    until(&none.turn("Hello?").unwrap(), ended);
    assert!(!methods(&fresh).contains(&"model/list".to_string()));
    assert_eq!(methods(&setup).len(), before);
    // The spec's effort, sent with a turn naming none, is checked the same way.
    let spec_max = RunSpec {
        profile: Profile {
            effort: Some(Effort::Max),
            ..spec.profile.clone()
        },
        ..spec.clone()
    };
    let error = Session::start(&spec_max)
        .unwrap()
        .turn("Hello?")
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    session.stop().unwrap();

    // On a shared app-server, the session's list is the server's.
    let setup = Setup::new("codex-effort-listed-shared");
    let spec = setup.spec_of_model("invented-model");
    let server = CodexServer::start(&spec).unwrap();
    let session = Session::start_on(&server, &spec).unwrap();
    assert_eq!(session.codex_models().unwrap(), server.models().unwrap());
    let error = session
        .turn_with("Hello?", &effort(Effort::Ultra))
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("not ultra"), "{error}");
    until(
        &session.turn_with("Hello?", &effort(Effort::Low)).unwrap(),
        ended,
    );
    assert_eq!(
        (methods(&setup).iter())
            .filter(|method| *method == "turn/start")
            .count(),
        1
    );
}

#[test]
fn a_codex_effort_that_cant_be_checked_says_why_and_a_turn_without_one_runs() {
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    for (mode, kind, says) in [
        ("refuse", Kind::Failed, "no models today"),
        ("bad-effort", Kind::Protocol, "an effort that isn't valid"),
        (
            "twice",
            Kind::Protocol,
            "lists the model invented-model more than once",
        ),
        (
            "unlisted",
            Kind::Refused,
            "doesn't list the thread's model stand-in-model",
        ),
    ] {
        let setup = Setup::new("codex-effort-unchecked");
        let mut spec = match mode {
            "twice" => setup.spec_of_model("invented-model"),
            _ => setup.spec(),
        };
        spec.additions
            .env
            .insert("STAND_IN_MODELS".into(), mode.into());
        let session = Session::start(&spec).unwrap();
        if mode == "refuse" || mode == "bad-effort" {
            // The list itself says why it can't be had.
            let error = session.codex_models().unwrap_err();
            assert_eq!(error.kind, kind, "{mode}: {error}");
            assert!(error.message.contains("model/list"), "{mode}: {error}");
        }
        let error = session.turn_with("Hello?", &high).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, kind, "{mode}: {error}");
        assert!(error.message.contains(says), "{mode}: {error}");
        if mode == "refuse" || mode == "bad-effort" {
            assert!(
                error
                    .message
                    .contains("the effort high can't be checked against model/list"),
                "{mode}: {error}"
            );
        }
        assert!(
            !methods(&setup).contains(&"turn/start".to_string()),
            "{mode}"
        );
        // The product decides: a turn naming no effort runs with Codex's own.
        let turn = session.turn("Hello?").unwrap();
        assert_eq!(
            until(&turn, ended).last(),
            Some(&end(EndReason::Completed, None)),
            "{mode}"
        );
    }
}

#[test]
fn a_codex_turn_takes_only_its_threads_own_context_budget() {
    let setup = Setup::new("codex-turn-budget");
    let mut spec = setup.spec();
    spec.agent = Agent::Codex {
        model: None,
        options: CodexOptions {
            context_budget: Some(200_000),
            ..CodexOptions::default()
        },
    };
    let session = Session::start(&spec).unwrap();
    let same = TurnOptions {
        context_budget: Some(200_000),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Hello?", &same).unwrap(), ended);
    let other = TurnOptions {
        context_budget: Some(300_000),
        ..TurnOptions::default()
    };
    let error = session.turn_with("Again?", &other).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("reload"), "{error}");
    let starts = setup
        .read()
        .iter()
        .filter(|m| m["method"] == "turn/start")
        .count();
    assert_eq!(starts, 1);
}

#[test]
fn a_codex_question_takes_several_answers_by_question_id() {
    let setup = Setup::new("codex-session-answers");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("A question").unwrap();
    until(&turn, asked);
    let answers = |pairs: &[(&str, &[&str])]| {
        Answer::Answers(
            pairs
                .iter()
                .map(|(id, texts)| {
                    (
                        id.to_string(),
                        texts.iter().map(|t| t.to_string()).collect(),
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        )
    };
    // Every question's, by its id, as the source answers them; nothing else.
    for refused in [
        answers(&[("colour", &["Blue"])]),
        answers(&[("colour", &["Blue"]), ("size", &["Big"])]),
        answers(&[
            ("colour", &["Blue"]),
            ("name", &["Ada"]),
            ("size", &["Big"]),
        ]),
    ] {
        let error = turn.respond("string:question-1", refused).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond(
        "string:question-1",
        answers(&[("colour", &["Blue", "Red"]), ("name", &["Ada"])]),
    )
    .unwrap();
    until(&turn, ended);
    assert_eq!(
        setup.answers_to(json!("question-1")),
        [json!({"id": "question-1", "result": {"answers": {
            "colour": {"answers": ["Blue", "Red"]}, "name": {"answers": ["Ada"]}}}})]
    );
    // An approval takes one of its options, not answers.
    let turn = session.turn("Please approve").unwrap();
    let events = until(&turn, asked);
    let Some(Event::ApprovalRequested { request_id, .. }) = events.last() else {
        panic!("{events:?}");
    };
    let error = turn
        .respond(request_id, answers(&[("colour", &["Blue"])]))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    turn.respond(request_id, Answer::Cancel).unwrap();
    until(&turn, ended);
}

// A shared app-server: one `codex app-server` for many sessions, each a thread on it.

/// The app-server's pid, as the stand-in logged its only start.
fn server_pid(setup: &Setup) -> i32 {
    let starts: Vec<Value> = setup
        .log()
        .into_iter()
        .filter(|entry| entry["event"] == "started")
        .collect();
    assert_eq!(starts.len(), 1, "one app-server: {starts:?}");
    starts[0]["pid"].as_i64().unwrap() as i32
}

/// The `turn/interrupt`s the stand-in read, by their params.
fn interrupts(setup: &Setup) -> Vec<Value> {
    setup
        .read()
        .into_iter()
        .filter(|m| m["method"] == "turn/interrupt")
        .map(|m| m["params"].clone())
        .collect()
}

/// The client's messages in the transcript file `raw`, in order.
fn sent(raw: &Path) -> Vec<Value> {
    std::fs::read_to_string(raw)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|m| m.get("method").is_some() && m["id"].is_i64())
        .collect()
}

/// Asserts `turn` says nothing for a while: nothing reached it.
#[track_caller]
fn quiet(turn: &Turn) {
    match turn.events().recv_timeout(Duration::from_millis(400)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        other => panic!("the turn heard {other:?}"),
    }
}

#[test]
fn two_sessions_share_one_app_server_and_an_interrupt_stays_in_its_thread() {
    // Review Focus 4: two chats on one app-server, one interrupted; the other's turn goes on.
    let setup = Setup::new("codex-shared-interrupt");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    assert_eq!((first.id(), second.id()), ("thread-1", "thread-2"));
    server_pid(&setup);

    let one = first.turn("park").unwrap();
    assert_eq!(next(&one), started("turn-1", "thread-1"));
    assert_eq!(next(&one), delta("msg-park-1", "Parked"));
    let two = second.turn("park approval").unwrap();
    // Each session counts its own turns.
    assert_eq!(next(&two), started("turn-1", "thread-2"));
    assert!(asked(&next(&two)));
    assert_eq!(next(&two), delta("msg-park-2", "Parked"));

    one.interrupt().unwrap();
    assert_eq!(
        until(&one, ended),
        [
            message("msg-park-1", "Parked"),
            end(EndReason::Interrupted, None)
        ]
    );
    assert_eq!(one.wait(), Ok(EndReason::Interrupted));
    // Only the first thread's turn was interrupted; the second's heard nothing of it, and its
    // approval still waits.
    assert_eq!(
        interrupts(&setup),
        [json!({"threadId": "thread-1", "turnId": "turn-1"})]
    );
    quiet(&two);
    two.respond("string:approval-park-2", Answer::Option("accept".into()))
        .unwrap();
    setup.wait_read(|m| m["id"] == "approval-park-2");
    assert_eq!(
        setup.answers_to(json!("approval-park-2")),
        [json!({"id": "approval-park-2", "result": {"decision": "accept"}})]
    );
    // The first session's turn can't answer the second's request.
    let error = one
        .respond("string:approval-park-2", Answer::Option("accept".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    two.steer("and done").unwrap();
    assert_eq!(
        until(&two, ended),
        [
            delta("msg-steered", "steered: and done"),
            message("msg-steered", "steered: and done"),
            message("msg-park-2", "Parked"),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(two.wait(), Ok(EndReason::Completed));

    // The interrupted session takes its next turn on the same app-server.
    let turn = first.turn("Hello?").unwrap();
    assert_eq!(next(&turn), started("turn-2", "thread-1"));
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    server_pid(&setup);

    // The app-server was initialized once, and each thread opened with its own session's
    // settings; each session's transcript keeps its own request ids, the server's the ids
    // that went out.
    let read = setup.read();
    let methods: Vec<&str> = read
        .iter()
        .filter_map(|m| m["method"].as_str())
        .take(4)
        .collect();
    assert_eq!(
        methods,
        ["initialize", "initialized", "thread/start", "thread/start"]
    );
    assert_eq!(
        read[2],
        json!({"method": "thread/start", "id": 1, "params": {
            "cwd": setup.cwd(), "approvalPolicy": "on-request", "sandbox": "workspace-write"}})
    );
    assert_eq!(read[3]["id"], 2);
    let own: Vec<(Value, Value)> = sent(&second.transcript().raw)
        .into_iter()
        .map(|m| (m["method"].clone(), m["id"].clone()))
        .collect();
    assert_eq!(
        own,
        [
            (json!("thread/start"), json!(0)),
            (json!("turn/start"), json!(1)),
            (json!("turn/steer"), json!(2))
        ]
    );
    let all = sent(&server.transcript().raw);
    assert_eq!(all[0]["method"], "initialize");
    assert_eq!(all[0]["id"], 0);
    assert_eq!(all.len(), 8, "{all:?}");
}

#[test]
fn a_shared_session_takes_its_own_level_workdir_and_thread_settings() {
    let setup = Setup::new("codex-shared-settings");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let other = setup.folder.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let mut spec = setup.spec();
    spec.profile.level = Level::Ask;
    spec.profile.keep_session = false;
    spec.workdir = other.clone();
    let session = Session::start_on(&server, &spec).unwrap();
    let turn = session.turn("Hello?").unwrap();
    until(&turn, ended);
    let start = setup.wait_read(|m| m["method"] == "thread/start");
    assert_eq!(
        start["params"],
        json!({"cwd": other.display().to_string(), "approvalPolicy": "untrusted",
               "sandbox": "workspace-write", "ephemeral": true})
    );
    // A resumed thread is the session's.
    let resumed = Session::resume_on(&server, &setup.spec(), "thread-existing").unwrap();
    assert_eq!(resumed.id(), "thread-existing");
    let turn = resumed.turn("Hello?").unwrap();
    assert_eq!(next(&turn), started("turn-1", "thread-existing"));
    until(&turn, ended);
    // Another session can't hold the same thread.
    let error = match Session::resume_on(&server, &setup.spec(), "thread-existing") {
        Err(error) => error,
        Ok(_) => panic!("two sessions on one thread"),
    };
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("thread-existing"), "{error}");
    // A thread Codex doesn't have fails, and the app-server runs on.
    let error = match Session::resume_on(&server, &setup.spec(), "missing-thread") {
        Err(error) => error,
        Ok(_) => panic!("resumed a missing thread"),
    };
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(server.running());
    let turn = resumed.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    server_pid(&setup);
}

#[test]
fn a_session_that_would_change_the_shared_app_server_is_refused() {
    let setup = Setup::new("codex-shared-refused");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let refused = |spec: RunSpec, says: &str| {
        let error = match Session::start_on(&server, &spec) {
            Err(error) => error,
            Ok(_) => panic!("started a session that changes the app-server: {says}"),
        };
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(says), "{says}: {error}");
    };
    let mut spec = setup.spec();
    spec.agent = Agent::Codex {
        model: Some("another-model".into()),
        options: CodexOptions::default(),
    };
    refused(spec, "command line");
    let mut spec = setup.spec();
    spec.profile.folders = vec![setup.folder.path().join("more")];
    refused(spec, "command line");
    let mut spec = setup.spec();
    spec.profile.web = false;
    refused(spec, "command line");
    let mut spec = setup.spec();
    spec.additions.env.insert("EXTRA".into(), "value".into());
    refused(spec, "environment");
    let mut spec = setup.spec();
    spec.parent_env = Some(BTreeMap::from([("HOME".into(), "/home/user".into())]));
    refused(spec, "environment");
    let mut spec = setup.spec();
    spec.agent = Agent::Claude {
        model: None,
        options: Default::default(),
    };
    refused(spec, "Codex");
    // What a session can't run anyway is refused as Session::start refuses it.
    let mut spec = setup.spec();
    spec.profile.level = Level::ReadOnly;
    refused(spec, "read_only");
    // A server opens no thread.
    let mut spec = setup.spec();
    spec.resume = Some("thread-existing".into());
    let error = CodexServer::start(&spec).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // Nothing went to the app-server for them.
    assert_eq!(
        setup
            .read()
            .iter()
            .filter(|m| m["method"] == "thread/start")
            .count(),
        0
    );
}

#[test]
fn a_sessions_stop_leaves_the_shared_app_server_running() {
    let setup = Setup::new("codex-shared-stop");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let pid = server_pid(&setup);
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    let one = first.turn("park").unwrap();
    until(&one, |e| matches!(e, Event::MessageDelta { .. }));
    let two = second.turn("park").unwrap();
    until(&two, |e| matches!(e, Event::MessageDelta { .. }));

    first.stop().unwrap();
    assert_eq!(
        until(&one, ended).last(),
        Some(&end(EndReason::Interrupted, Some("the session stopped")))
    );
    // Its turn was interrupted on the app-server, which runs on, the other turn with it.
    let interrupt = setup.wait_read(|m| m["method"] == "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "thread-1", "turnId": "turn-1"})
    );
    assert!(!gone(pid));
    assert!(server.running());
    quiet(&two);
    let error = first.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    two.steer("on").unwrap();
    assert_eq!(
        until(&two, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    // Past the stop's grace too, since Codex confirmed it.
    std::thread::sleep(support::test_timing().session_cancel_grace + Duration::from_secs(1));
    assert!(server.running());

    // A new session opens on it; dropping one mid-turn interrupts it the same way.
    let third = Session::start_on(&server, &setup.spec()).unwrap();
    assert_eq!(third.id(), "thread-3");
    let turn = third.turn("park").unwrap();
    until(&turn, |e| matches!(e, Event::MessageDelta { .. }));
    drop(turn);
    drop(third);
    setup.wait_read(|m| m["method"] == "turn/interrupt" && m["params"]["threadId"] == "thread-3");
    let turn = second.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    assert!(!gone(pid));
    server_pid(&setup);
}

#[test]
fn a_session_stopped_before_codex_names_its_turn_interrupts_it_once_named() {
    let setup = Setup::new("codex-shared-stop-starting");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let pid = server_pid(&setup);
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    // Codex names the turn 1 s after its turn/start; the session stops meanwhile, from another
    // thread than the one waiting in turn().
    std::thread::scope(|scope| {
        let starting = scope.spawn(|| first.turn("park late").map(|_| ()));
        setup.wait_read(|m| m["method"] == "turn/start");
        first.stop().unwrap();
        let _ = starting.join().unwrap();
    });
    // The turn Codex names is interrupted, and Codex's confirming it lets the session go.
    let interrupt = setup.wait_read(|m| m["method"] == "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "thread-1", "turnId": "turn-1"})
    );
    std::thread::sleep(support::test_timing().session_cancel_grace + Duration::from_secs(1));
    assert!(server.running());
    assert!(!gone(pid));
    let turn = second.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
}

#[test]
fn a_stopped_sessions_turn_codex_never_ends_stops_the_shared_app_server() {
    let setup = Setup::new("codex-shared-stop-deaf");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let pid = server_pid(&setup);
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    let one = first.turn("park deaf").unwrap();
    until(&one, |e| matches!(e, Event::MessageDelta { .. }));
    let two = second.turn("park").unwrap();
    until(&two, |e| matches!(e, Event::MessageDelta { .. }));
    let stopped = Instant::now();
    first.stop().unwrap();
    setup.wait_read(|m| m["method"] == "turn/interrupt");
    // Codex never ends the stopped session's turn: once the stop's grace is up, the
    // app-server is stopped, and the other session's turn fails, saying why.
    let grace = support::test_timing().session_cancel_grace;
    let took = exits_within(pid, grace + Duration::from_secs(10));
    assert!(stopped.elapsed() >= grace, "{:?}", stopped.elapsed());
    assert!(took < grace + Duration::from_secs(5), "{took:?}");
    match until(&two, ended).last() {
        Some(Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some(error),
        }) => assert!(error.contains("for another session"), "{error}"),
        other => panic!("{other:?}"),
    }
    assert!(!server.running());
}

#[test]
fn the_shared_app_server_dying_fails_every_session_on_it() {
    let setup = Setup::new("codex-shared-crash");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    let one = first.turn("park").unwrap();
    until(&one, |e| matches!(e, Event::MessageDelta { .. }));
    let two = second.turn("crash").unwrap();
    for turn in [&one, &two] {
        match until(turn, ended).last() {
            Some(Event::TurnEnded {
                reason: EndReason::Failed,
                error: Some(error),
            }) => assert!(error.contains("crashed on purpose"), "{error}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(turn.wait().unwrap_err().kind, Kind::Failed);
    }
    for session in [&first, &second] {
        let error = session.turn("Hello?").map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Failed, "{error}");
    }
    assert!(!server.running());
    let error = Session::start_on(&server, &setup.spec())
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert_eq!(server.models().unwrap_err().kind, Kind::Failed);
}

#[test]
fn one_sessions_broken_protocol_stops_the_shared_app_server_for_all() {
    // As the source stops its one app-server when a turn breaks the protocol.
    let setup = Setup::new("codex-shared-fatal");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let pid = server_pid(&setup);
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    let two = second.turn("park").unwrap();
    until(&two, |e| matches!(e, Event::MessageDelta { .. }));
    let one = first.turn("duplicate").unwrap();
    let events = until(&one, ended);
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { reason: EndReason::Failed, error: Some(e) })
            if e.contains("twice")),
        "{events:?}"
    );
    exits_within(pid, Duration::from_secs(10));
    match until(&two, ended).last() {
        Some(Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some(error),
        }) => assert!(error.contains("for another session"), "{error}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_shared_app_server_stops_with_its_last_session() {
    let setup = Setup::new("codex-shared-last-drop");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let pid = server_pid(&setup);
    let first = Session::start_on(&server, &setup.spec()).unwrap();
    let second = Session::start_on(&server, &setup.spec()).unwrap();
    // The sessions keep it once the product lets go of it.
    drop(server);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!gone(pid));
    drop(first);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!gone(pid));
    let turn = second.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    drop(turn);
    drop(second);
    exits_within(pid, Duration::from_secs(10));

    // Stopping it fails the sessions on it.
    let setup = Setup::new("codex-shared-server-stop");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let pid = server_pid(&setup);
    let session = Session::start_on(&server, &setup.spec()).unwrap();
    let turn = session.turn("park").unwrap();
    until(&turn, |e| matches!(e, Event::MessageDelta { .. }));
    server.stop();
    match until(&turn, ended).last() {
        Some(Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some(error),
        }) => assert!(error.contains("CodexServer::stop"), "{error}"),
        other => panic!("{other:?}"),
    }
    assert!(gone(pid));
    assert!(!server.running());
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
}

#[test]
fn configured_effort_reads_only_the_configs_effort_for_a_folder() {
    let setup = Setup::new("codex-shared-configured-effort");
    let server = CodexServer::start(&setup.spec()).unwrap();
    let folder = setup.spec().workdir;
    assert_eq!(server.configured_effort(&folder).unwrap(), None);
    let asked: Vec<Value> = setup
        .read()
        .into_iter()
        .filter(|m| m["method"] == "config/read")
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(
        asked,
        [json!({"cwd": folder.display().to_string(), "includeLayers": false})]
    );
    for (mode, answer) in [
        ("ultra", Ok(Some("ultra".to_string()))),
        ("refuse", Err(Kind::Failed)),
        ("number", Err(Kind::Protocol)),
        ("bad-name", Err(Kind::Protocol)),
    ] {
        let setup = Setup::new("codex-shared-configured-effort-mode");
        let mut spec = setup.spec();
        spec.additions
            .env
            .insert("STAND_IN_EFFORT".into(), mode.into());
        let server = CodexServer::start(&spec).unwrap();
        let read = server
            .configured_effort(&spec.workdir)
            .map_err(|error| error.kind);
        assert_eq!(read, answer, "{mode}");
    }
}

#[test]
fn models_lists_what_the_app_server_offers() {
    let setup = Setup::new("codex-shared-models");
    // A model the recording lists, so the stand-in adds none of its own.
    let spec = setup.spec_of_model("invented-model");
    let server = CodexServer::start(&spec).unwrap();
    assert_eq!(server.version().as_deref(), Some("0.162.1"));
    let effort = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert_eq!(
        server.models().unwrap(),
        [
            ModelInfo {
                id: "invented-model".into(),
                display_name: Some("Invented Model".into()),
                supported_efforts: effort(&["low", "medium", "high", "xhigh"]),
                default_effort: Some("medium".into()),
                hidden: false,
                is_default: true,
            },
            ModelInfo {
                id: "invented-hidden".into(),
                display_name: Some("Invented Hidden".into()),
                supported_efforts: effort(&["minimal", "low"]),
                default_effort: Some("low".into()),
                hidden: true,
                is_default: false,
            },
        ]
    );
    let asked: Vec<Value> = setup
        .read()
        .into_iter()
        .filter(|m| m["method"] == "model/list")
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(
        asked,
        [
            json!({"includeHidden": true, "limit": 100, "cursor": null}),
            json!({"includeHidden": true, "limit": 100, "cursor": "invented-page-2"}),
        ]
    );
    // Sessions on the server go on beside it.
    let session = Session::start_on(&server, &spec).unwrap();
    let turn = session.turn("Hello?").unwrap();
    until(&turn, ended);
    assert_eq!(server.models().unwrap().len(), 2);

    // A list that doesn't read is refused whole.
    for (mode, kind) in [
        ("repeat-cursor", Kind::Protocol),
        ("bad-effort", Kind::Protocol),
        ("many-pages", Kind::Protocol),
        ("refuse", Kind::Failed),
    ] {
        let setup = Setup::new("codex-shared-models-bad");
        let mut spec = setup.spec();
        spec.additions
            .env
            .insert("STAND_IN_MODELS".into(), mode.into());
        let server = CodexServer::start(&spec).unwrap();
        let error = server.models().unwrap_err();
        assert_eq!(error.kind, kind, "{mode}: {error}");
        let pages = setup
            .read()
            .iter()
            .filter(|m| m["method"] == "model/list")
            .count();
        let most = if mode == "many-pages" { 16 } else { 2 };
        assert!(pages <= most, "{mode}: {pages}");
        if mode == "many-pages" {
            assert_eq!(pages, 16);
        }
    }
}
