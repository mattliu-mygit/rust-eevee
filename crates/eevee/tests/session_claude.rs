//! Sessions on Claude Code's interactive print mode (`claude --print --input-format stream-json
//! --output-format stream-json`): each level starts Claude with the command line its source runs,
//! a turn's stream becomes the events `run_once` reads from it, permission prompts
//! (`can_use_tool`) wait for the user's answer, a turn can be steered and interrupted, a session
//! resumes, compaction is reported, and stopping the session stops Claude with everything it
//! started. The `claude` here is a stand-in (`tests/fixtures/claude-session`) on a temporary
//! `PATH`, which logs what it read to `agent-log.jsonl` in its working folder.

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
use eevee::session::{Answer, ClaudeApplied, Session, Turn, TurnOptions};
use eevee::spec::{
    Additions, Agent, ClaudeOptions, Effort, Level, Login, McpServer, Placement, Profile, RunSpec,
    Settings,
};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};
use support::{Folder, stand_in};

/// How long a test waits for an event before it fails.
const WAIT: Duration = Duration::from_secs(15);

/// What answers a denied permission prompt.
const DENIED: &str = "User denied; do not retry";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-session")
}

/// The `python3` on this process's `PATH`, which runs the stand-in.
fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

/// A temporary folder with the stand-in on its `bin/` as `claude`, an empty workdir, and a
/// transcripts folder beside it.
struct Setup {
    folder: Folder,
}

impl Setup {
    fn new(name: &str) -> Setup {
        let folder = Folder::new(name);
        let setup = Setup { folder };
        std::fs::create_dir_all(setup.workdir()).unwrap();
        stand_in(
            &setup.folder.bin(),
            "claude",
            &format!(
                "exec '{}' '{}' \"$@\"",
                python().display(),
                fixture().display()
            ),
        );
        setup
    }

    fn workdir(&self) -> PathBuf {
        self.folder.path().join("work")
    }

    /// Claude as the session it is ported from runs it: level ask, no settings, partial messages.
    fn spec(&self) -> RunSpec {
        RunSpec {
            agent: Agent::Claude {
                model: None,
                options: ClaudeOptions {
                    partial_messages: true,
                    ..ClaudeOptions::default()
                },
            },
            profile: Profile {
                level: Level::Ask,
                settings: Settings::None,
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

    /// What the stand-in logged, in order.
    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.workdir().join("agent-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The messages the stand-in read, in order.
    fn read(&self) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|entry| entry["event"] == "read")
            .map(|entry| entry["message"].clone())
            .collect()
    }

    /// The command lines the stand-in started with, in order.
    fn argvs(&self) -> Vec<Vec<String>> {
        self.log()
            .into_iter()
            .filter(|entry| entry["event"] == "started")
            .map(|entry| serde_json::from_value(entry["argv"].clone()).unwrap())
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

/// An option a CLI names by its label alone, which is its id.
fn qo(label: &str) -> QuestionOption {
    QuestionOption {
        option_id: label.into(),
        label: label.into(),
    }
}

/// Claude's version as eevee read it from `claude --version` before the turn, which a turn's
/// `TurnStarted` carries until Claude's stream says its own.
const READ: &str = "2.1.314";

fn started(turn_id: &str, session_id: &str, version: Option<&str>) -> Event {
    Event::TurnStarted {
        turn_id: turn_id.into(),
        session_id: Some(session_id.into()),
        agent: Some(AgentInfo {
            name: "claude-code".into(),
            version: version.map(str::to_string),
        }),
    }
}

fn end(reason: EndReason, error: Option<&str>) -> Event {
    Event::TurnEnded {
        reason,
        error: error.map(str::to_string),
    }
}

/// The stand-in's message `id` naming its model, which it sends before each message.
fn info(id: &str) -> Event {
    Event::MessageInfo {
        message_id: id.into(),
        model: Some("claude-stand-in".into()),
        usage: None,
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
        source: "claude".into(),
        value,
    }
}

/// The permission prompt's answer, as Claude takes it.
fn answered(request_id: &str, response: Value) -> Value {
    json!({"type": "control_response",
           "response": {"subtype": "success", "request_id": request_id, "response": response}})
}

/// The answers the stand-in read to its permission prompt `request_id`.
fn answers_to(setup: &Setup, request_id: &str) -> Vec<Value> {
    setup
        .read()
        .into_iter()
        .filter(|m| m["type"] == "control_response" && m["response"]["request_id"] == request_id)
        .collect()
}

fn read_events(path: &Path) -> Vec<Event> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The source's command line for a session `id`, new or resumed.
fn source_argv(session: &str) -> Vec<String> {
    [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-chrome",
        "--permission-mode",
        "default",
        "--permission-prompt-tool",
        "stdio",
        "--setting-sources=",
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        session,
    ]
    .map(String::from)
    .to_vec()
}

#[test]
fn a_turn_streams_messages_and_tool_steps() {
    let setup = Setup::new("claude-session-stream");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    // A new session's id is a UUID of eevee's, which Claude takes.
    let parts: Vec<usize> = id.split('-').map(str::len).collect();
    assert_eq!(parts, [8, 4, 4, 4, 12], "{id}");
    assert!(
        id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()),
        "{id}"
    );
    assert_eq!(&id[14..15], "4", "{id}");

    // No Claude runs until a turn starts one, as the source starts one per turn.
    assert!(setup.log().is_empty(), "{:?}", setup.log());

    // A recorded stream becomes the events run_once reads from it, between the turn's start and
    // its end.
    let turn = session.turn("replay partial-messages").unwrap();
    let events = until(&turn, ended);
    assert_eq!(turn.wait(), Ok(EndReason::Completed));

    // The turn's Claude ran the source's command line, in the workdir, with the run's
    // environment, was initialized as the source does, then got the turn's message.
    let log = setup.log();
    assert_eq!(setup.argvs(), [source_argv(&format!("--session-id={id}"))]);
    assert_eq!(
        Path::new(log[0]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        setup.workdir().canonicalize().unwrap()
    );
    let env = log[0]["env"].as_object().unwrap();
    assert!(!env.contains_key("CARGO_MANIFEST_DIR"), "{env:?}");
    let read = setup.read();
    assert_eq!(read.len(), 2, "{read:?}");
    assert_eq!(read[0]["type"], "control_request");
    assert_eq!(
        read[0]["request"],
        json!({"subtype": "initialize", "hooks": null, "forwardSubagentText": true})
    );
    // Its settings aren't read: the spec doesn't ask, and the turn has no options of its own.
    assert_eq!(read[1]["type"], "user");
    let read_call = |status, output: Option<&str>| Event::ToolStep {
        step_id: "toolu_1".into(),
        kind: ToolKind::Read,
        title: "Read /work/diff.patch".into(),
        status,
        detail: None,
        files_changed: Vec::new(),
        call: Some(ToolCall {
            message_id: Some("msg_1".into()),
            name: "Read".into(),
            input: json!({"file_path": "/work/diff.patch"}),
            output: output.map(str::to_string),
            outcome: None,
        }),
    };
    let delta = |id: &str, text: &str| Event::MessageDelta {
        message_id: id.into(),
        text: text.into(),
    };
    assert_eq!(
        events,
        [
            started("turn-1", &id, Some(READ)),
            delta("msg_1", "Let me read "),
            delta("msg_1", "the diff."),
            raw(
                json!({"type": "stream_event", "parent_tool_use_id": null, "session_id": id,
                       "event": {"type": "content_block_stop", "index": 0}})
            ),
            message("msg_1", "Let me read the diff."),
            read_call(StepStatus::Running, None),
            read_call(StepStatus::Failed, Some("no such file")),
            delta("message-1", "Nothing "),
            delta("message-1", "broke."),
            message("message-1", "Nothing broke."),
            Event::Compacted {
                summary: None,
                native_id: Some(id.clone()),
                boundary_id: None,
            },
            raw(Value::String("not json".into())),
            end(EndReason::Completed, None),
        ]
    );
    // The prompt went as a user message naming the session.
    assert_eq!(
        setup.read()[1],
        json!({"type": "user", "message": {"role": "user", "content": "replay partial-messages"},
               "parent_tool_use_id": null, "session_id": id})
    );

    // The transcript: every line both ways, and the events as the channel had them.
    let transcript = session.transcript().clone();
    let raw_lines = std::fs::read_to_string(&transcript.raw).unwrap();
    assert!(
        raw_lines.contains(r#""subtype":"initialize""#),
        "{raw_lines}"
    );
    assert!(
        raw_lines.contains(r#""content_block_delta""#),
        "{raw_lines}"
    );
    assert_eq!(read_events(&transcript.events), events);

    // The next turn, on the same Claude, knows Claude's version from the stream's init, and
    // reports the result's usage and cost.
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-2", &id, Some("2.1.314")),
            info("msg-hello"),
            message("msg-hello", "Hello."),
            Event::Usage {
                input_tokens: 100,
                output_tokens: 5,
                cache_read_tokens: 20,
                cache_write_tokens: 10,
                cost_usd: Some(0.02),
            },
            end(EndReason::Completed, None),
        ]
    );
    // Each turn ran a Claude of its own: the second resumes the session the first saved.
    assert_eq!(
        setup.argvs(),
        [
            source_argv(&format!("--session-id={id}")),
            source_argv(&format!("--resume={id}")),
        ]
    );

    // A failed result fails the turn, saying why.
    let turn = session.turn("fail").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Failed, Some("error_max_turns")))
    );
    assert_eq!(turn.wait(), Ok(EndReason::Failed));
}

#[test]
fn an_approval_waits_for_respond() {
    let setup = Setup::new("claude-session-approval");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let input = json!({"file_path": "notes.txt", "content": "hello"});
    let write = |status, output: Option<&str>| Event::ToolStep {
        step_id: "toolu-write".into(),
        kind: ToolKind::Edit,
        title: "Write notes.txt".into(),
        status,
        detail: None,
        files_changed: Vec::new(),
        call: Some(ToolCall {
            message_id: Some("msg-approve".into()),
            name: "Write".into(),
            input: input.clone(),
            output: output.map(str::to_string),
            outcome: None,
        }),
    };
    let asked = Event::ApprovalRequested {
        request_id: "request-1".into(),
        title: "Write notes.txt".into(),
        detail: Some(serde_json::to_string_pretty(&input).unwrap()),
        options: vec![
            ApprovalOption {
                option_id: "allow".into(),
                label: "Allow".into(),
                kind: ApprovalKind::AllowOnce,
            },
            ApprovalOption {
                option_id: "deny".into(),
                label: "Deny".into(),
                kind: ApprovalKind::RejectOnce,
            },
        ],
        plan: None,
        // As the source reads them: the tool, the file it names, and the change.
        operation: Some("Write".into()),
        scope: Some("notes.txt".into()),
        details: json!({"kind": "fileChange",
            "changes": [{"path": "notes.txt", "change": {"kind": "update", "move_path": null}}],
            "grant_root": null, "reason": null}),
    };

    let turn = session.turn("Please approve the write").unwrap();
    assert_eq!(
        until(&turn, |e| matches!(e, Event::ApprovalRequested { .. })),
        [
            started("turn-1", &id, Some(READ)),
            info("msg-approve"),
            write(StepStatus::Running, None),
            asked.clone(),
        ]
    );
    // The turn waits for the answer.
    assert_eq!(
        turn.events().recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(answers_to(&setup, "request-1").is_empty());
    // An option the request doesn't offer, a text answer, and a request nobody made are refused.
    for (request, answer) in [
        ("request-1", Answer::Option("always".into())),
        ("request-1", Answer::Text(vec!["yes".into()])),
        ("request-9", Answer::Option("allow".into())),
    ] {
        let error = turn.respond(request, answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("request-1", Answer::Option("allow".into()))
        .unwrap();
    // A Write whose result isn't an error changed its file, as the source reads it.
    let mut written = write(StepStatus::Completed, Some("File created"));
    if let Event::ToolStep { files_changed, .. } = &mut written {
        *files_changed = vec![FileChange {
            path: "notes.txt".into(),
            kind: FileChangeKind::Modified,
        }];
    }
    assert_eq!(
        until(&turn, ended),
        [
            written,
            info("msg-approved"),
            message("msg-approved", "Wrote it."),
            end(EndReason::Completed, None),
        ]
    );
    // Allowing sends the call's input back unchanged, as the source does.
    assert_eq!(
        answers_to(&setup, "request-1"),
        [answered(
            "request-1",
            json!({"behavior": "allow", "updatedInput": input})
        )]
    );
    // Answered once, it can't be answered again.
    let error = turn
        .respond("request-1", Answer::Option("allow".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");

    // Denying.
    let turn = session.turn("Please approve the write").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    turn.respond("request-1", Answer::Option("deny".into()))
        .unwrap();
    let events = until(&turn, ended);
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    // A failed Write changed nothing.
    assert!(
        events.contains(&write(StepStatus::Failed, Some(DENIED))),
        "{events:?}"
    );
    assert_eq!(
        answers_to(&setup, "request-1")[1],
        answered("request-1", json!({"behavior": "deny", "message": DENIED}))
    );

    // An explicit cancel denies too.
    let turn = session.turn("Please approve the write").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    turn.respond("request-1", Answer::Cancel).unwrap();
    until(&turn, ended);
    assert_eq!(
        answers_to(&setup, "request-1")[2]["response"]["response"]["behavior"],
        "deny"
    );
}

#[test]
fn a_question_waits_for_respond_text() {
    let setup = Setup::new("claude-session-question");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let questions = json!([{"question": "Which color?", "header": "Color", "multiSelect": false,
                            "options": [{"label": "BLUE", "description": "Blue"},
                                        {"label": "GREEN", "description": "Green"}]}]);
    let turn = session.turn("Ask a question").unwrap();
    assert_eq!(
        until(&turn, |e| matches!(e, Event::QuestionAsked { .. })),
        [
            started("turn-1", &id, Some(READ)),
            Event::QuestionAsked {
                request_id: "request-2".into(),
                questions: vec![Question {
                    id: "Which color?".into(),
                    question: "Which color?".into(),
                    options: vec![qo("BLUE"), qo("GREEN")],
                    multiple: false,
                }],
            },
        ]
    );
    assert_eq!(
        turn.events().recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    // An option id, the wrong number of answers, and an empty answer are refused.
    for answer in [
        Answer::Option("allow".into()),
        Answer::Text(vec!["BLUE".into(), "GREEN".into()]),
        Answer::Text(vec!["  ".into()]),
    ] {
        let error = turn.respond("request-2", answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("request-2", Answer::Text(vec!["GREEN".into()]))
        .unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            info("msg-answered"),
            message("msg-answered", "Chose GREEN."),
            end(EndReason::Completed, None),
        ]
    );
    // The answers go in the tool's input, by question, as the source sends them.
    assert_eq!(
        answers_to(&setup, "request-2"),
        [answered(
            "request-2",
            json!({"behavior": "allow", "updatedInput": {
                "questions": questions, "answers": {"Which color?": "GREEN"}}})
        )]
    );

    // A multi-select question, which an answer of one option per question can't answer, is
    // denied at once, as the source does, and kept as it came.
    let turn = session.turn("Ask a multiple question").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(&events[1], Event::Raw { value, .. }
                 if value["request"]["tool_name"] == "AskUserQuestion"),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::QuestionAsked { .. })),
        "{events:?}"
    );
    assert_eq!(
        &events[2..],
        [
            info("msg-asked-nothing"),
            message("msg-asked-nothing", "Asked nothing."),
            end(EndReason::Completed, None),
        ]
    );
    let denied = &answers_to(&setup, "request-2")[1];
    assert_eq!(denied["response"]["response"]["behavior"], "deny");
    assert!(
        denied["response"]["response"]["message"]
            .as_str()
            .unwrap()
            .contains("single-select"),
        "{denied}"
    );
}

#[test]
fn steer_cancels_and_sends_next() {
    let setup = Setup::new("claude-session-steer");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let turn = session.turn("Take it slow").unwrap();
    assert_eq!(next(&turn), started("turn-1", &id, Some(READ)));
    setup.wait_read(|m| m["type"] == "user");
    turn.steer("Hello again").unwrap();
    assert_eq!(
        until(&turn, ended),
        [end(EndReason::Interrupted, None)],
        "the steered turn ends interrupted"
    );
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-2", &id, Some(READ)));
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    // The interrupt went first; the steered message started the next turn's Claude, which
    // resumes the session, once the interrupted turn's had stopped.
    let order = order(&setup);
    assert_eq!(
        order,
        [
            json!("initialize"),
            json!("Take it slow"),
            json!("interrupt"),
            json!("initialize"),
            json!("Hello again"),
        ]
    );
    assert_eq!(
        setup.argvs(),
        [
            source_argv(&format!("--session-id={id}")),
            source_argv(&format!("--resume={id}")),
        ]
    );
    assert_exited(pid(&setup, 0));
    let error = turn.steer("Too late").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn dropping_a_turn_interrupts_it() {
    let setup = Setup::new("claude-session-drop-turn");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Please approve the write").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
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
    let interrupts = std::fs::read_to_string(&session.transcript().raw)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|m| m["request"]["subtype"] == "interrupt")
        .count();
    assert_eq!(interrupts, 1);
}

#[test]
fn interrupt_ends_the_turn_interrupted() {
    let setup = Setup::new("claude-session-interrupt");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Please approve the write").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    let error = session.turn("Me too").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    turn.interrupt().unwrap();
    assert_eq!(until(&turn, ended), [end(EndReason::Interrupted, None)]);
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    // The waiting prompt was denied, never allowed, after the interrupt, as the transcript of
    // what went to Claude shows (its Claude may stop before it reads the denial).
    let sent: Vec<Value> = std::fs::read_to_string(&session.transcript().raw)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|m| {
            m["request"]["subtype"] == "interrupt"
                || (m["type"] == "control_response" && m["response"]["request_id"] == "request-1")
        })
        .collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0]["request"]["subtype"], "interrupt");
    assert_eq!(
        sent[1],
        answered("request-1", json!({"behavior": "deny", "message": DENIED}))
    );
    let error = turn
        .respond("request-1", Answer::Option("allow".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // Interrupting an ended turn changes nothing, and the session runs the next turn.
    turn.interrupt().unwrap();
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
}

#[test]
fn resume_loads_the_session() {
    let setup = Setup::new("claude-session-resume");
    let mut spec = setup.spec();
    spec.agent = Agent::Claude {
        model: Some("sonnet".into()),
        options: ClaudeOptions {
            partial_messages: true,
            ..ClaudeOptions::default()
        },
    };
    let session = Session::resume(&spec, "old-session").unwrap();
    assert_eq!(session.id(), "old-session");
    let turn = session.turn("Hello?").unwrap();
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-1", "old-session", Some(READ)));
    // The turn's Claude resumes it from the first turn on.
    let mut argv = source_argv("--resume=old-session");
    argv.push("--model=sonnet".into());
    assert_eq!(setup.argvs(), [argv]);
    assert_eq!(setup.read()[1]["session_id"], "old-session");

    // The spec's own resume does the same.
    spec.resume = Some("older-session".into());
    let session = Session::start(&spec).unwrap();
    assert_eq!(session.id(), "older-session");
    until(&session.turn("Hello?").unwrap(), ended);
    assert!(
        setup.argvs()[1].contains(&"--resume=older-session".to_string()),
        "{:?}",
        setup.argvs()
    );

    // A session Claude doesn't have fails its first turn, saying so, as the source's does.
    let session = Session::resume(&setup.spec(), "missing-session").unwrap();
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("No conversation found"), "{error}");
}

#[test]
fn claude_compaction_becomes_compacted() {
    let setup = Setup::new("claude-session-compact");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let turn = session.turn("Please compact").unwrap();
    let system = |fields: Value| {
        let mut line = json!({"type": "system", "session_id": id});
        line.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        raw(line)
    };
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-1", &id, Some(READ)),
            // As the source reads them: compacting, then the boundary, keyed by its uuid.
            Event::Status {
                text: "compacting".into(),
            },
            Event::Compacted {
                summary: None,
                native_id: Some(id.clone()),
                boundary_id: Some("boundary-1".into()),
            },
            system(
                json!({"subtype": "status", "status": null, "compact_result": "success",
                          "uuid": "status-2"})
            ),
            info("msg-compacted"),
            message("msg-compacted", "Compacted."),
            end(EndReason::Completed, None),
        ]
    );
}

/// Whether process `pid` is gone.
fn gone(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == -1 }
}

/// Starts a turn whose Claude ignores `SIGTERM` and starts a child, and returns their ids.
fn agent_and_child(setup: &Setup, session: &Session) -> (Turn, i32, i32) {
    let turn = session.turn("Start children").unwrap();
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

#[track_caller]
fn assert_gone(pids: [i32; 2]) {
    let since = Instant::now();
    while !pids.iter().all(|pid| gone(*pid)) {
        assert!(since.elapsed() < WAIT, "{pids:?} still run");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn stop_kills_the_agent_and_its_children() {
    let setup = Setup::new("claude-session-stop");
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
    let setup = Setup::new("claude-session-crash");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("crash").unwrap();
    let events = until(&turn, ended);
    match events.last() {
        Some(Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some(error),
        }) => assert!(error.contains("crashed on purpose"), "{error}"),
        other => panic!("{other:?}"),
    }
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    // The next turn starts Claude again, resuming the session its first message saved.
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    assert_eq!(
        setup.argvs()[1],
        source_argv(&format!("--resume={}", session.id()))
    );
}

#[test]
fn a_turn_past_its_timeout_ends_interrupted() {
    let setup = Setup::new("claude-session-timeout");
    let mut spec = setup.spec();
    spec.timeout = Duration::from_secs(1);
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    let turn = session.turn("Take it slow, stop slowly").unwrap();
    assert_eq!(next(&turn), started("turn-1", &id, Some(READ)));
    setup.wait_read(|m| m["request"]["subtype"] == "interrupt");
    let error = turn.steer("Hello again").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("timed out"), "{error}");
    assert_eq!(
        until(&turn, ended),
        [end(EndReason::Interrupted, Some("timed out after 1s"))]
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
fn each_level_and_setting_maps_to_claudes_command_line() {
    let setup = Setup::new("claude-session-levels");
    let base = setup.spec();
    let with = |change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    // The command line and environment a spec starts Claude with, its session id dropped.
    let started_with = |spec: &RunSpec| -> (Vec<String>, serde_json::Map<String, Value>) {
        let session = Session::start(spec).unwrap();
        until(&session.turn("Hello?").unwrap(), ended);
        let entry = setup
            .log()
            .into_iter()
            .rfind(|e| e["event"] == "started")
            .unwrap();
        session.stop().unwrap();
        let argv: Vec<String> = serde_json::from_value(entry["argv"].clone()).unwrap();
        let argv = argv
            .into_iter()
            .filter(|a| !a.starts_with("--session-id="))
            .collect();
        (argv, entry["env"].as_object().unwrap().clone())
    };
    let strs = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let head = strs(&[
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-chrome",
    ]);
    let line = |rest: &[&str]| {
        let mut argv = head.clone();
        argv.extend(strs(rest));
        argv
    };

    // auto: Claude's auto mode, a person answering what it asks about; the user's settings.
    let auto = with(&|s| {
        s.profile.level = Level::Auto;
        s.profile.settings = Settings::User;
        s.agent = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
    });
    assert_eq!(
        started_with(&auto).0,
        line(&[
            "--permission-mode",
            "auto",
            "--permission-prompt-tool",
            "stdio"
        ])
    );
    // With web off, the web tools are denied.
    assert_eq!(
        started_with(&with(&|s| {
            *s = auto.clone();
            s.profile.web = false;
        }))
        .0,
        line(&[
            "--permission-mode",
            "auto",
            "--permission-prompt-tool",
            "stdio",
            "--disallowedTools",
            "WebFetch",
            "WebSearch",
        ])
    );
    // full: bypassPermissions, only with allow_full_locally.
    let full = with(&|s| {
        *s = auto.clone();
        s.profile.level = Level::Full;
    });
    let error = Session::start(&full).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    let full = RunSpec {
        allow_full_locally: true,
        ..full
    };
    assert_eq!(
        started_with(&full).0,
        line(&[
            "--permission-mode",
            "bypassPermissions",
            "--allow-dangerously-skip-permissions",
            "--permission-prompt-tool",
            "stdio",
        ])
    );

    // Shared settings and Claude's options.
    let everything = with(&|s| {
        s.agent = Agent::Claude {
            model: Some("opus".into()),
            options: ClaudeOptions {
                tools: Some(vec!["Read".into(), "Write".into(), "Bash".into()]),
                allowed_tools: vec!["Bash(make *)".into()],
                disallowed_tools: vec!["mcp__chat__*".into()],
                budget_usd: Some(2.5),
                disable_auto_memory: true,
                disable_project_instructions: true,
                partial_messages: false,
                context_budget: Some(300_000),
                report_settings: true,
                session_id: None,
                extra_args_unchecked: vec!["--extra".into()],
            },
        };
        s.profile.folders = vec!["/elsewhere".into()];
        s.profile.effort = Some(Effort::High);
        s.system_prompt = Some("Be brief.".into());
        s.additions.mcp_servers = vec![McpServer {
            name: "notes".into(),
            command: vec!["notes-server".into(), "--stdio".into()],
            env: BTreeMap::from([("NOTES".to_string(), "1".to_string())]),
        }];
    });
    let (argv, env) = started_with(&everything);
    assert_eq!(
        argv,
        line(&[
            "--permission-mode",
            "default",
            "--permission-prompt-tool",
            "stdio",
            "--setting-sources=",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{"notes":{"command":"notes-server","args":["--stdio"],"env":{"NOTES":"1"}}}}"#,
            "--model=opus",
            "--settings",
            r#"{"autoCompactEnabled":true,"autoCompactWindow":300000,"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"","DISABLE_AUTO_COMPACT":"0","DISABLE_COMPACT":"0"}}"#,
            "--tools",
            "Read,Write,Bash",
            "--add-dir",
            "/elsewhere",
            "--allowedTools",
            "Bash(make *)",
            "--disallowedTools",
            "mcp__chat__*",
            "--max-budget-usd",
            "2.5",
            "--system-prompt=Be brief.",
            "--extra",
        ])
    );
    // Effort goes in the environment, as the source sets it: `--effort` can persist.
    assert_eq!(env["CLAUDE_CODE_EFFORT_LEVEL"], "high");
    assert_eq!(env["CLAUDE_CODE_DISABLE_AUTO_MEMORY"], "1");
    assert_eq!(env["CLAUDE_CODE_DISABLE_CLAUDE_MDS"], "1");
    // The context budget's variables, as the source sets them.
    assert_eq!(env["DISABLE_COMPACT"], "0");
    assert_eq!(env["DISABLE_AUTO_COMPACT"], "0");
    assert_eq!(env["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "");
    // With the user's settings, the spec's MCP servers add to the user's.
    let (argv, _) = started_with(&with(&|s| {
        *s = everything.clone();
        s.profile.settings = Settings::User;
    }));
    assert!(
        !argv.contains(&"--setting-sources=".to_string()),
        "{argv:?}"
    );
    assert!(
        !argv.contains(&"--strict-mcp-config".to_string()),
        "{argv:?}"
    );
    assert!(argv.contains(&"--mcp-config".to_string()), "{argv:?}");

    // What a session can't run is refused before Claude starts.
    let before = setup.argvs().len();
    for spec in [
        with(&|s| s.profile.level = Level::None),
        with(&|s| s.profile.level = Level::ReadOnly),
        with(&|s| s.answer_schema = Some(json!({"type": "object"}))),
        with(&|s| s.profile.network = false),
        // Only the source's context windows.
        with(&|s| {
            s.agent = Agent::Claude {
                model: None,
                options: ClaudeOptions {
                    context_budget: Some(123_000),
                    ..ClaudeOptions::default()
                },
            }
        }),
        // Claude refuses auto without the user's settings (E14).
        with(&|s| s.profile.level = Level::Auto),
    ] {
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    assert_eq!(setup.argvs().len(), before);
}

#[test]
fn a_workdirs_own_settings_dont_stop_a_session_that_loads_none() {
    // A session with settings off loads no settings files (`--setting-sources=`), so a workdir's
    // own `.claude/settings.json` and `.claude/settings.local.json`, which run_once's
    // `--setting-sources project` would load, don't keep it from starting.
    let setup = Setup::new("claude-session-project-settings");
    let claude = setup.workdir().join(".claude");
    std::fs::create_dir_all(&claude).unwrap();
    for file in ["settings.json", "settings.local.json"] {
        std::fs::write(claude.join(file), r#"{"permissions": {"allow": ["Bash"]}}"#).unwrap();
    }
    let spec = setup.spec();
    assert_eq!(spec.check(), Ok(()));
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    assert_eq!(setup.argvs(), [source_argv(&format!("--session-id={id}"))]);
}

/// The pid of the stand-in started `n`th (from 0).
fn pid(setup: &Setup, n: usize) -> i64 {
    setup
        .log()
        .into_iter()
        .filter(|e| e["event"] == "started")
        .nth(n)
        .unwrap()["pid"]
        .as_i64()
        .unwrap()
}

#[test]
fn a_result_waits_for_the_sub_agents_the_turn_started() {
    // A result can come before a sub-agent running in the background finishes: the turn ends
    // once it has, with its lines in the turn.
    let setup = Setup::new("claude-session-background");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let turn = session.turn("Look around in the background").unwrap();
    let events = until(&turn, ended);
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    let input = json!({"description": "Look around", "prompt": "Look around.",
                       "run_in_background": true});
    let agent = |status, output: Option<&str>| Event::SubAgent {
        agent_id: "toolu-agent".into(),
        title: "Look around".into(),
        status,
        call: Some(ToolCall {
            message_id: Some("msg-background".into()),
            name: "Agent".into(),
            input: input.clone(),
            output: output.map(str::to_string),
            outcome: None,
        }),
        native_item_id: Some("toolu-agent".into()),
        native_status: None,
    };
    let task = |fields: Value| {
        let mut line = json!({"type": "system", "session_id": id, "task_id": "task-1",
                              "tool_use_id": "toolu-agent"});
        line.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        raw(line)
    };
    let in_agent = |event: Event| Event::SubAgentEvent {
        agent_id: "toolu-agent".into(),
        event: Box::new(event),
    };
    assert_eq!(
        events,
        [
            started("turn-1", &id, Some(READ)),
            info("msg-background"),
            agent(StepStatus::Running, None),
            task(json!({"subtype": "task_started", "description": "Look around"})),
            agent(StepStatus::Completed, Some("Started in the background")),
            info("msg-started"),
            message("msg-started", "Started it."),
            // After the result: the sub-agent's own lines, then its finish, then the turn's end.
            in_agent(info("msg-sub")),
            in_agent(message("msg-sub", "Found it.")),
            task(
                json!({"subtype": "task_notification", "status": "completed",
                        "summary": "Found it."})
            ),
            end(EndReason::Completed, None),
        ]
    );
    // The next turn holds only its own.
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-2", &id, Some(READ)),
            info("msg-hello"),
            message("msg-hello", "Hello."),
            Event::Usage {
                input_tokens: 100,
                output_tokens: 5,
                cache_read_tokens: 20,
                cache_write_tokens: 10,
                cost_usd: Some(0.02),
            },
            end(EndReason::Completed, None),
        ]
    );
}

#[test]
fn a_withdrawn_request_fails_the_turn() {
    // Claude withdrawing a prompt that waits for the user fails the turn, as the source does,
    // so no approval is left that nobody can answer; Claude is stopped and the next turn
    // resumes the session.
    let setup = Setup::new("claude-session-withdraw");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let turn = session.turn("withdraw").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(&events[1], Event::ApprovalRequested { request_id, .. } if request_id == "request-3"),
        "{events:?}"
    );
    let why = "claude withdrew its request request-3 while it waited for an answer";
    assert_eq!(events.last(), Some(&end(EndReason::Failed, Some(why))));
    assert_eq!(events.len(), 3, "{events:?}");
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Protocol, "{error}");
    let error = turn
        .respond("request-3", Answer::Option("allow".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    assert_eq!(setup.argvs()[1], source_argv(&format!("--resume={id}")));
}

#[test]
fn a_reused_request_id_fails_the_turn() {
    let setup = Setup::new("claude-session-reuse");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("reuse").unwrap();
    let events = until(&turn, ended);
    assert_eq!(
        events.last(),
        Some(&end(
            EndReason::Failed,
            Some("claude reused the request id request-4 in one turn")
        ))
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ApprovalRequested { .. }))
            .count(),
        1,
        "{events:?}"
    );
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Protocol, "{error}");
    // Nothing was allowed.
    assert!(
        answers_to(&setup, "request-4")
            .iter()
            .all(|a| a["response"]["response"]["behavior"] == "deny"),
        "{:?}",
        answers_to(&setup, "request-4")
    );
}

#[test]
fn unreadable_questions_are_denied_at_once() {
    let setup = Setup::new("claude-session-unreadable");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Ask an unreadable question").unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(&events[1], Event::Raw { value, .. }
                 if value["request"]["tool_name"] == "AskUserQuestion"),
        "{events:?}"
    );
    assert_eq!(
        &events[2..],
        [
            info("msg-unreadable"),
            message("msg-unreadable", "Asked nothing."),
            end(EndReason::Completed, None),
        ]
    );
    let denied = &answers_to(&setup, "request-2")[0]["response"]["response"];
    assert_eq!(denied["behavior"], "deny");
    assert!(
        denied["message"]
            .as_str()
            .unwrap()
            .contains("couldn't read"),
        "{denied}"
    );
}

#[test]
fn an_interrupted_streamed_message_gets_its_final_message() {
    let setup = Setup::new("claude-session-trickle");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("trickle").unwrap();
    let delta = |text: &str| Event::MessageDelta {
        message_id: "msg-trickle".into(),
        text: text.into(),
    };
    let events = until(&turn, |e| *e == delta("ing"));
    assert_eq!(&events[1..], [delta("Work"), delta("ing")]);
    turn.interrupt().unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            message("msg-trickle", "Working"),
            end(EndReason::Interrupted, None),
        ]
    );
    // A turn whose messages all ended gets no more of them.
    let turn = session.turn("Hello?").unwrap();
    let events = until(&turn, ended);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::Message { .. }))
            .count(),
        1,
        "{events:?}"
    );
}

/// Asserts process `pid` is gone, reaped: no Claude runs.
#[track_caller]
fn assert_exited(pid: i64) {
    let since = Instant::now();
    loop {
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output_locked()
            .unwrap();
        if String::from_utf8_lossy(&out.stdout).trim().is_empty() {
            return;
        }
        assert!(since.elapsed() < WAIT, "{pid} still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn each_turn_runs_its_own_claude_and_none_runs_between_turns() {
    let setup = Setup::new("claude-session-per-turn");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    for n in 0..2 {
        let turn = session.turn("Hello?").unwrap();
        assert_eq!(
            until(&turn, ended).last(),
            Some(&end(EndReason::Completed, None))
        );
        // Once the turn has ended its Claude is stopped and reaped.
        assert_exited(pid(&setup, n));
    }
    assert_eq!(
        setup.argvs(),
        [
            source_argv(&format!("--session-id={id}")),
            source_argv(&format!("--resume={id}")),
        ]
    );
    // The turns go on in one transcript, numbered on.
    let written = read_events(&session.transcript().events);
    let turns: Vec<&Event> = written
        .iter()
        .filter(|e| matches!(e, Event::TurnStarted { .. }))
        .collect();
    assert_eq!(
        turns,
        [
            &started("turn-1", &id, Some(READ)),
            &started("turn-2", &id, Some(READ))
        ]
    );

    // Until a message has been sent, the session isn't saved: a turn whose Claude didn't start
    // leaves the next opening it with its id again (`--session-id`).
    let mut spec = setup.spec();
    spec.additions
        .env
        .insert("STAND_IN_EXIT_ONCE".into(), "1".into());
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(next(&turn), started("turn-1", &id, Some(READ)));
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
    let new = source_argv(&format!("--session-id={id}"));
    assert_eq!(setup.argvs()[2..], [new.clone(), new]);
}

#[test]
fn a_session_that_isnt_kept_is_refused() {
    // Each turn's Claude resumes the session the turn before saved, so a Claude session that
    // isn't kept could run only its first turn: it is refused before anything starts.
    let setup = Setup::new("claude-session-not-kept");
    let mut spec = setup.spec();
    spec.profile.keep_session = false;
    assert_eq!(spec.check(), Ok(()), "run_once's check is unaffected");
    for start in [Session::start(&spec), Session::resume(&spec, "old-session")] {
        let error = start.map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("keep_session"), "{error}");
    }
    assert!(setup.log().is_empty(), "{:?}", setup.log());
}

/// Steers a turn whose Claude is slow to stop (it ignores `SIGTERM`), toward `text`, and
/// returns once the interrupted turn has ended, while the steered turn's start waits for that
/// Claude to stop.
fn steer_a_lingering_turn(setup: &Setup, session: &Session, text: &str) -> Turn {
    let turn = session.turn("Take it slow, linger").unwrap();
    next(&turn);
    setup.wait_read(|m| m["type"] == "user");
    turn.steer(text).unwrap();
    assert_eq!(until(&turn, ended), [end(EndReason::Interrupted, None)]);
    turn
}

#[test]
fn an_interrupt_during_a_steered_start_holds() {
    let setup = Setup::new("claude-session-steer-interrupt");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let turn = steer_a_lingering_turn(&setup, &session, "Take it slow again");
    // The steered turn's Claude hasn't started yet: the interrupt is kept for it.
    assert_eq!(setup.argvs().len(), 1);
    turn.interrupt().unwrap();
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-2", &id, Some(READ)));
    assert_eq!(events.last(), Some(&end(EndReason::Interrupted, None)));
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    // The steered message went out, then the interrupt.
    let read = order(&setup);
    assert_eq!(
        read[read.len() - 3..],
        [
            json!("initialize"),
            json!("Take it slow again"),
            json!("interrupt"),
        ]
    );
}

#[test]
fn a_stop_during_a_steered_start_starts_no_claude() {
    let setup = Setup::new("claude-session-steer-stop");
    let session = Session::start(&setup.spec()).unwrap();
    let id = session.id().to_string();
    let turn = steer_a_lingering_turn(&setup, &session, "Hello again");
    assert_eq!(setup.argvs().len(), 1);
    session.stop().unwrap();
    let events = until(&turn, ended);
    assert_eq!(
        events,
        [
            started("turn-2", &id, Some(READ)),
            end(EndReason::Interrupted, Some("the session stopped")),
        ]
    );
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(setup.argvs().len(), 1, "{:?}", setup.argvs());
    assert_exited(pid(&setup, 0));
}

#[test]
fn a_new_session_opens_under_the_id_the_spec_names() {
    let setup = Setup::new("claude-session-chosen-id");
    let id = "0b1d6c56-4f2a-4c3e-9a51-2f7e8d9c0a1b";
    let mut spec = setup.spec();
    if let Agent::Claude { options, .. } = &mut spec.agent {
        options.session_id = Some(id.into());
    }
    let session = Session::start(&spec).unwrap();
    assert_eq!(session.id(), id);
    until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(setup.argvs(), [source_argv(&format!("--session-id={id}"))]);
    for bad in ["0B1D6C56-4F2A-4C3E-9A51-2F7E8D9C0A1B", "--resume=x", ""] {
        if let Agent::Claude { options, .. } = &mut spec.agent {
            options.session_id = Some(bad.into());
        }
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{bad}: {error}");
    }
    if let Agent::Claude { options, .. } = &mut spec.agent {
        options.session_id = Some(id.into());
    }
    let error = Session::resume(&spec, id).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn a_stop_from_another_thread_while_a_turn_starts_sends_no_message() {
    // Claude never answers initialize: the turn waits there on one thread while another stops
    // the shared session, which ends the start at once and sends Claude no message.
    let setup = Setup::new("claude-session-stop-starting");
    let spec = with_settings(&setup, json!({"hold_initialize": true}));
    let session = std::sync::Arc::new(Session::start(&spec).unwrap());
    let starting = std::thread::spawn({
        let session = std::sync::Arc::clone(&session);
        move || session.turn("Hello?").map(|_| ())
    });
    setup.wait_read(|m| m["request"]["subtype"] == "initialize");
    let since = Instant::now();
    session.stop().unwrap();
    let error = starting.join().unwrap().unwrap_err();
    assert!(
        since.elapsed() < Duration::from_secs(10),
        "{:?}",
        since.elapsed()
    );
    assert_ne!(error.kind, Kind::Timeout, "{error}");
    assert!(prompts(&setup).is_empty());
    assert_exited(pid(&setup, 0));
    let error = session.turn("Again?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn what_claude_does_after_a_turn_reaches_no_turn() {
    // After a background sub-agent finishes, Claude may go on by itself: the turn has ended
    // and its Claude is stopped by then, so none of that reaches any turn.
    let setup = Setup::new("claude-session-after");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session
        .turn("Look around in the background, then go on")
        .unwrap();
    let events = until(&turn, ended);
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_exited(pid(&setup, 0));
    let turn = session.turn("Hello?").unwrap();
    let next_events = until(&turn, ended);
    assert_eq!(next_events.last(), Some(&end(EndReason::Completed, None)));
    let all = format!("{events:?}{next_events:?}");
    assert!(!all.contains("Unprompted"), "{all}");
    let raw_lines = std::fs::read_to_string(&session.transcript().raw).unwrap();
    assert!(!raw_lines.contains("Unprompted"), "{raw_lines}");
    assert!(
        !format!("{:?}", setup.log()).contains("went on"),
        "{:?}",
        setup.log()
    );
}

/// Asserts that none of the Claudes the session started still runs.
#[track_caller]
fn assert_none_run(setup: &Setup) {
    let starts = setup
        .log()
        .into_iter()
        .filter(|e| e["event"] == "started")
        .count();
    for n in 0..starts {
        assert_exited(pid(setup, n));
    }
}

/// A `Session::turn` racing the end of a steered turn, from another thread, is refused while
/// the steered turn's Claude starts and runs: its check reads the old turn's process before the
/// steer's flag, which the steer sets while it holds that process's lock.
#[test]
fn a_turn_racing_a_steer_is_refused() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Each round's stand-ins are written before any round starts a process (see
    // `support::side_by_side`).
    let setups: Vec<_> = (0..8)
        .map(|round| Setup::new(&format!("claude-session-steer-race-{round}")))
        .collect();
    let raced = support::side_by_side(8, |round| {
        let setup = &setups[round];
        let session = Session::start(&setup.spec()).unwrap();
        let turn = session.turn("Take it slow").unwrap();
        next(&turn);
        setup.wait_read(|m| m["type"] == "user");
        let stop = AtomicBool::new(false);
        let won = std::thread::scope(|scope| {
            let racer = scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(second) = session.turn("Take it slow, racer") {
                        return Some(second);
                    }
                }
                None
            });
            std::thread::sleep(Duration::from_millis(20));
            turn.steer("Take it slow, steered").unwrap();
            // The steered turn holds until interrupted: nothing else may start meanwhile.
            std::thread::sleep(Duration::from_millis(1500));
            stop.store(true, Ordering::SeqCst);
            racer.join().unwrap()
        });
        let raced = won.is_some();
        drop(won);
        drop(turn);
        session.stop().unwrap();
        assert_none_run(setup);
        raced
    });
    assert!(
        !raced.contains(&true),
        "a turn started while a steered turn was starting or running: {raced:?}"
    );
}

/// One thread: a product that sends its next prompt as soon as it reads the steered turn's
/// `TurnEnded` is refused, and once the session stops, no Claude it started runs.
#[test]
fn a_turn_right_after_a_steered_turn_ended_is_refused() {
    // Each round's stand-ins are written before any round starts a process (see
    // `support::side_by_side`).
    let setups: Vec<_> = (0..6)
        .map(|round| Setup::new(&format!("claude-session-steer-next-{round}")))
        .collect();
    let raced = support::side_by_side(6, |round| {
        let setup = &setups[round];
        let session = Session::start(&setup.spec()).unwrap();
        let turn = session.turn("Take it slow").unwrap();
        next(&turn);
        setup.wait_read(|m| m["type"] == "user");
        turn.steer("Take it slow, steered").unwrap();
        until(&turn, ended);
        let second = session.turn("Take it slow, next");
        let raced = second.is_ok();
        if raced {
            std::thread::sleep(Duration::from_millis(1000));
        }
        drop(second);
        drop(turn);
        session.stop().unwrap();
        assert_none_run(setup);
        raced
    });
    assert!(
        !raced.contains(&true),
        "a turn started while the steered turn was starting: {raced:?}"
    );
}

#[test]
fn an_interrupt_while_a_steer_lands_drops_the_steer() {
    // Claude ends the first turn 1 s after the steer's interrupt; the user interrupts 200 ms
    // after steering, before the steered turn's Claude starts.
    let setup = Setup::new("claude-session-steer-then-interrupt");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Take it slow, stop slowly").unwrap();
    next(&turn);
    setup.wait_read(|m| m["type"] == "user");
    turn.steer("Take it slow, steered").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    turn.interrupt().unwrap();
    let events = until(&turn, ended);
    assert_eq!(events.last(), Some(&end(EndReason::Interrupted, None)));
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    // Nothing follows: no Claude started for the steered message.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(turn.events().try_recv().is_err());
    assert_eq!(setup.argvs().len(), 1);
    session.stop().unwrap();
    assert_none_run(&setup);
}

#[test]
fn an_interrupt_right_after_a_steers_turn_ended_stops_the_steered_turn() {
    // The product reads the steered-from turn's end and interrupts at once: the steered turn,
    // whose Claude may not have started yet, still ends interrupted.
    // Each round's stand-ins are written before any round starts a process (see
    // `support::side_by_side`).
    let setups: Vec<_> = (0..8)
        .map(|round| Setup::new(&format!("claude-session-steer-end-interrupt-{round}")))
        .collect();
    let ends = support::side_by_side(8, |round| {
        let setup = &setups[round];
        let session = Session::start(&setup.spec()).unwrap();
        let turn = session.turn("Take it slow").unwrap();
        next(&turn);
        setup.wait_read(|m| m["type"] == "user");
        turn.steer("Take it slow, steered").unwrap();
        until(&turn, ended);
        turn.interrupt().unwrap();
        let mut end = None;
        while let Ok(event) = turn.events().recv_timeout(Duration::from_secs(10)) {
            if ended(&event) {
                end = Some(event);
                break;
            }
        }
        drop(turn);
        session.stop().unwrap();
        end
    });
    for (round, end) in ends.iter().enumerate() {
        match end {
            Some(event) => assert!(
                matches!(
                    event,
                    Event::TurnEnded {
                        reason: EndReason::Interrupted,
                        ..
                    }
                ),
                "round {round}: {event:?}"
            ),
            None => panic!("round {round}: the steered turn kept running"),
        }
    }
}

#[test]
fn a_turn_dropped_right_after_a_steers_turn_ended_stops_the_steered_turn() {
    // Each round's stand-ins are written before any round starts a process (see
    // `support::side_by_side`).
    let setups: Vec<_> = (0..3)
        .map(|round| Setup::new(&format!("claude-session-steer-end-drop-{round}")))
        .collect();
    support::side_by_side(3, |round| {
        let setup = &setups[round];
        let session = Session::start(&setup.spec()).unwrap();
        let turn = session.turn("Take it slow").unwrap();
        next(&turn);
        setup.wait_read(|m| m["type"] == "user");
        turn.steer("Take it slow, steered").unwrap();
        until(&turn, ended);
        drop(turn);
        // The steered turn is cancelled, so the next turn needn't wait for it to run out, the
        // cancel's grace and more (19 s in these tests).
        let started = Instant::now();
        let next_turn = session.turn("Hello?");
        assert!(
            next_turn.is_ok() && started.elapsed() < Duration::from_secs(17),
            "round {round}: {:?} after {:?}",
            next_turn.err(),
            started.elapsed()
        );
        // The steered turn's Claude was interrupted, however long that took.
        let read = order(setup);
        let steered = (read.iter())
            .position(|m| m == "Take it slow, steered")
            .unwrap();
        assert!(
            read[steered..].contains(&json!("interrupt")),
            "round {round}: {read:?}"
        );
        session.stop().unwrap();
    });
}

#[test]
fn a_flag_shaped_session_id_is_refused() {
    let setup = Setup::new("claude-session-flag-id");
    for bad in ["", "--dangerously-skip-permissions", "a b"] {
        let error = Session::resume(&setup.spec(), bad).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{bad:?}: {error}");
        assert!(error.message.contains("resume"), "{bad:?}: {error}");
    }
    assert!(setup.argvs().is_empty());
}

#[test]
fn an_agent_exiting_mid_turn_fails_the_turn_while_a_child_holds_its_stdout() {
    // The agent's stdout never closes, since a child it detached keeps it: its exit is seen by
    // its process.
    let setup = Setup::new("claude-session-exit-held");
    let pid_file = setup.folder.path().join("holder.pid");
    support::holding_stdout(&setup.folder.bin(), "claude", &pid_file);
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
fn a_turns_claude_has_ended_when_the_turn_has() {
    // Between turns no Claude runs: the turn's end comes once its Claude has exited.
    let running = |pid: i64| {
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output_locked()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    };
    // Each round's stand-ins are written before any round starts a process (see
    // `support::side_by_side`).
    let setups: Vec<_> = (0..6)
        .map(|round| Setup::new(&format!("claude-session-ended-{round}")))
        .collect();
    let still_running: Vec<usize> = support::side_by_side(6, |round| {
        let setup = &setups[round];
        let session = Session::start(&setup.spec()).unwrap();
        let turn = session.turn("Hello?").unwrap();
        until(&turn, ended);
        assert_eq!(turn.wait().unwrap(), EndReason::Completed);
        let ran_on = running(pid(setup, 0));
        drop(turn);
        session.stop().unwrap();
        ran_on.then_some(round)
    })
    .into_iter()
    .flatten()
    .collect();
    assert_eq!(
        still_running,
        Vec::<usize>::new(),
        "rounds whose Claude ran on"
    );
}

/// A session's start gives Claude's `--version` the check's own 10 s, not the turn's timeout, so
/// a 1 s timeout doesn't fail a start whose `claude --version` takes 1.5 s.
#[test]
fn a_starts_version_check_is_not_capped_at_the_turns_timeout() {
    let setup = Setup::new("claude-session-slow-version");
    support::bare_stand_in(
        &setup.folder.bin(),
        "claude",
        &format!(
            "[ \"$1\" = --version ] && {{ sleep 1.5; echo '{}'; exit 0; }}\nexec '{}' '{}' \"$@\"",
            support::version_line("claude").unwrap(),
            python().display(),
            fixture().display()
        ),
    );
    let mut spec = setup.spec();
    spec.timeout = Duration::from_secs(1);
    let started = Session::start(&spec);
    assert!(started.is_ok(), "{:?}", started.err());
}

#[test]
fn claude_effort_per_turn_starts_the_turn_with_it() {
    let setup = Setup::new("claude-turn-effort");
    let mut spec = setup.spec();
    spec.profile.effort = Some(Effort::High);
    let session = Session::start(&spec).unwrap();
    let low = TurnOptions {
        effort: Some(Effort::Low),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Hello?", &low).unwrap(), ended);
    // The next turn without options runs with the spec's effort again.
    until(&session.turn("Hello?").unwrap(), ended);
    let efforts: Vec<Value> = setup
        .log()
        .into_iter()
        .filter(|entry| entry["event"] == "started")
        .map(|entry| entry["env"]["CLAUDE_CODE_EFFORT_LEVEL"].clone())
        .collect();
    assert_eq!(efforts, [json!("low"), json!("high")]);
    // Claude has no effort minimal, for a turn as for a spec; nothing starts.
    let minimal = TurnOptions {
        effort: Some(Effort::Minimal),
        ..TurnOptions::default()
    };
    let error = session
        .turn_with("Hello?", &minimal)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(setup.argvs().len(), 2);
}

#[test]
fn context_budget_per_turn_where_supported() {
    // Claude: the turn's Claude runs with the budget's settings and variables, as a spec's
    // budget starts it; the next turn without one runs without them.
    let setup = Setup::new("claude-turn-budget");
    let session = Session::start(&setup.spec()).unwrap();
    let budget = TurnOptions {
        context_budget: Some(400_000),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Hello?", &budget).unwrap(), ended);
    until(&session.turn("Hello?").unwrap(), ended);
    let starts: Vec<Value> = setup
        .log()
        .into_iter()
        .filter(|entry| entry["event"] == "started")
        .collect();
    let settings = |start: &Value| -> Option<String> {
        let argv: Vec<String> = serde_json::from_value(start["argv"].clone()).unwrap();
        let at = argv.iter().position(|a| a == "--settings")?;
        Some(argv[at + 1].clone())
    };
    assert_eq!(
        settings(&starts[0]).as_deref(),
        Some(
            r#"{"autoCompactEnabled":true,"autoCompactWindow":400000,"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"","DISABLE_AUTO_COMPACT":"0","DISABLE_COMPACT":"0"}}"#
        )
    );
    assert_eq!(starts[0]["env"]["DISABLE_COMPACT"], "0");
    assert_eq!(settings(&starts[1]), None);
    assert_eq!(starts[1]["env"]["DISABLE_COMPACT"], Value::Null);
    // Only the source's windows.
    let odd = TurnOptions {
        context_budget: Some(123_000),
        ..TurnOptions::default()
    };
    let error = session.turn_with("Hello?", &odd).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(setup.argvs().len(), 2);
}

#[test]
fn a_claude_question_takes_answers_by_its_text() {
    let setup = Setup::new("claude-session-answers");
    let session = Session::start(&setup.spec()).unwrap();
    let turn = session.turn("Ask a question").unwrap();
    until(&turn, |e| matches!(e, Event::QuestionAsked { .. }));
    let answers = |id: &str, texts: &[&str]| {
        Answer::Answers(BTreeMap::from([(
            id.to_string(),
            texts.iter().map(|t| t.to_string()).collect(),
        )]))
    };
    // One non-empty answer to each question, named by its text, as the source takes them.
    for refused in [
        answers("Which colour?", &["GREEN"]),
        answers("Which color?", &["GREEN", "BLUE"]),
        answers("Which color?", &[]),
        answers("Which color?", &[" "]),
    ] {
        let error = turn.respond("request-2", refused).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("request-2", answers("Which color?", &["GREEN"]))
        .unwrap();
    until(&turn, ended);
    assert_eq!(
        answers_to(&setup, "request-2")[0]["response"]["response"]["updatedInput"]["answers"],
        json!({"Which color?": "GREEN"})
    );
}

/// The setup's spec, asking for Claude's settings at each turn.
fn reporting(setup: &Setup) -> RunSpec {
    let mut spec = setup.spec();
    if let Agent::Claude { options, .. } = &mut spec.agent {
        options.report_settings = true;
    }
    spec
}

/// A setup whose stand-in answers `get_settings` and lists its models as `settings` says, its
/// spec asking for them at each turn.
fn with_settings(setup: &Setup, settings: Value) -> RunSpec {
    let mut spec = reporting(setup);
    spec.additions
        .env
        .insert("STAND_IN_CLAUDE_SETTINGS".into(), settings.to_string());
    spec
}

/// The user messages the stand-in read.
fn prompts(setup: &Setup) -> Vec<Value> {
    setup
        .read()
        .into_iter()
        .filter(|m| m["type"] == "user")
        .collect()
}

#[test]
fn claudes_applied_settings_are_reported() {
    let setup = Setup::new("claude-applied");
    let session = Session::start(&reporting(&setup)).unwrap();
    assert_eq!(session.claude_settings(), None);
    let low = TurnOptions {
        effort: Some(Effort::Low),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Hello?", &low).unwrap(), ended);
    assert_eq!(
        session.claude_settings(),
        Some(ClaudeApplied {
            model: "claude-stand-in".into(),
            effort: Some("low".into()),
            supported_efforts: ["low", "medium", "high", "xhigh", "max"]
                .map(String::from)
                .to_vec(),
        })
    );
    // Settings Claude doesn't say in a form eevee reads don't stop a turn that asks for no
    // effort: it runs, and nothing is reported.
    let setup = Setup::new("claude-applied-unread");
    let spec = with_settings(&setup, json!({"models": null}));
    let session = Session::start(&spec).unwrap();
    let events = until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_eq!(session.claude_settings(), None);
    // But one that asks for an effort is refused before its message.
    let error = session.turn_with("Hello?", &low).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(prompts(&setup).len(), 1);
}

/// The control requests the stand-in read, by subtype, and its user messages, by content.
fn order(setup: &Setup) -> Vec<Value> {
    setup
        .read()
        .into_iter()
        .map(|m| match m["type"].as_str().unwrap() {
            "user" => m["message"]["content"].clone(),
            _ => m["request"]["subtype"].clone(),
        })
        .collect()
}

#[test]
fn claudes_settings_are_read_only_when_asked() {
    // Without `report_settings`, a turn with no options of its own goes straight from
    // `initialize` to its message, and nothing is reported.
    let setup = Setup::new("claude-settings-unasked");
    let session = Session::start(&setup.spec()).unwrap();
    until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(order(&setup), [json!("initialize"), json!("Hello?")]);
    assert_eq!(session.claude_settings(), None);
    // A turn with its own effort still reads them, to refuse one Claude doesn't apply, but
    // reports nothing.
    let low = TurnOptions {
        effort: Some(Effort::Low),
        ..TurnOptions::default()
    };
    until(&session.turn_with("Again?", &low).unwrap(), ended);
    assert_eq!(
        order(&setup)[2..],
        [json!("initialize"), json!("get_settings"), json!("Again?")]
    );
    assert_eq!(session.claude_settings(), None);
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    let setup = Setup::new("claude-settings-unasked-capped");
    let mut spec = with_settings(
        &setup,
        json!({"applied": {"model": "claude-stand-in", "effort": "medium"}}),
    );
    if let Agent::Claude { options, .. } = &mut spec.agent {
        options.report_settings = false;
    }
    let session = Session::start(&spec).unwrap();
    let error = session.turn_with("Hello?", &high).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("applies effort medium"), "{error}");
    assert_eq!(session.claude_settings(), None);
    // With it, every turn reads them, one with no options included, and reports them.
    let setup = Setup::new("claude-settings-asked");
    let session = Session::start(&reporting(&setup)).unwrap();
    until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(
        order(&setup),
        [json!("initialize"), json!("get_settings"), json!("Hello?")]
    );
    assert_eq!(
        session.claude_settings().map(|applied| applied.model),
        Some("claude-stand-in".into())
    );
}

#[test]
fn an_effort_claude_doesnt_apply_is_refused_and_the_applied_one_reported() {
    // Claude caps the effort at medium, as a model or an organization can: a turn asking for
    // high is refused before its message, saying what Claude applies, which the session then
    // reports; a turn asking for what Claude applies runs, still opening the session.
    let setup = Setup::new("claude-capped");
    let spec = with_settings(
        &setup,
        json!({"applied": {"model": "claude-stand-in", "effort": "medium"}}),
    );
    let session = Session::start(&spec).unwrap();
    let id = session.id().to_string();
    let high = TurnOptions {
        effort: Some(Effort::High),
        ..TurnOptions::default()
    };
    let error = session.turn_with("Hello?", &high).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("applies effort medium"), "{error}");
    assert!(prompts(&setup).is_empty());
    let applied = session.claude_settings().unwrap();
    assert_eq!(applied.effort.as_deref(), Some("medium"));
    let medium = TurnOptions {
        effort: Some(Effort::Medium),
        ..TurnOptions::default()
    };
    let events = until(&session.turn_with("Hello?", &medium).unwrap(), ended);
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_eq!(prompts(&setup).len(), 1);
    // The refused turn sent no message, so the session was still new.
    assert!(
        setup
            .argvs()
            .iter()
            .all(|argv| argv.contains(&format!("--session-id={id}"))),
        "{:?}",
        setup.argvs()
    );
    // The spec's own effort isn't checked: a session that sets it runs as it did before.
    let mut capped = spec.clone();
    capped.profile.effort = Some(Effort::High);
    let session = Session::start(&capped).unwrap();
    let events = until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_eq!(
        session.claude_settings().unwrap().effort.as_deref(),
        Some("medium")
    );
    // A model that supports no effort takes none.
    let setup = Setup::new("claude-no-effort");
    let spec = with_settings(
        &setup,
        json!({"models": [{"value": "default", "resolvedModel": "claude-stand-in",
                           "supportsEffort": false}],
               "applied": {"model": "claude-stand-in", "effort": null}}),
    );
    let session = Session::start(&spec).unwrap();
    let error = session.turn_with("Hello?", &high).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(
        session.claude_settings(),
        Some(ClaudeApplied {
            model: "claude-stand-in".into(),
            effort: None,
            supported_efforts: Vec::new(),
        })
    );
}

#[test]
fn a_context_budget_claudes_settings_dont_apply_is_refused() {
    let setup = Setup::new("claude-budget-unapplied");
    let spec = with_settings(
        &setup,
        json!({"effective": {"autoCompactEnabled": false, "autoCompactWindow": 300000}}),
    );
    let session = Session::start(&spec).unwrap();
    let budget = TurnOptions {
        context_budget: Some(300_000),
        ..TurnOptions::default()
    };
    let error = session
        .turn_with("Hello?", &budget)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("context budget"), "{error}");
    // A settings error refuses it too, as the source refuses it.
    let setup = Setup::new("claude-budget-errors");
    let spec = with_settings(&setup, json!({"errors": [{"message": "a policy"}]}));
    let session = Session::start(&spec).unwrap();
    let error = session
        .turn_with("Hello?", &budget)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(prompts(&setup).is_empty());
    // Applied, it runs.
    until(&session.turn("Hello?").unwrap(), ended);
    assert_eq!(prompts(&setup).len(), 1);
}

#[test]
fn settings_claude_doesnt_answer_say_why_a_turns_options_cant_be_checked() {
    let budget = TurnOptions {
        context_budget: Some(300_000),
        ..TurnOptions::default()
    };
    let low = TurnOptions {
        effort: Some(Effort::Low),
        ..TurnOptions::default()
    };
    // An error answer: refused, saying Claude's error.
    let setup = Setup::new("claude-settings-error");
    let spec = with_settings(&setup, json!({"error": "settings read blew up"}));
    let session = Session::start(&spec).unwrap();
    for options in [budget, low] {
        let error = session
            .turn_with("Hello?", &options)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains("settings read blew up"), "{error}");
    }
    assert!(prompts(&setup).is_empty());
    // Claude exiting instead fails the turn, as it would at its message.
    let setup = Setup::new("claude-settings-exit");
    let spec = with_settings(&setup, json!({"exit": true}));
    let session = Session::start(&spec).unwrap();
    let error = session
        .turn_with("Hello?", &budget)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(prompts(&setup).is_empty());
}
