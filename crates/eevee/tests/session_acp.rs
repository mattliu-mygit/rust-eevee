//! Sessions over ACP (the Agent Client Protocol): Devin's and Cursor's presets and a custom ACP
//! command start an agent, set the mode the spec's level needs, run turns whose `session/update`s
//! become events, wait for the user's answers to approvals and questions, steer and interrupt a
//! turn, resume a session, and stop the agent with everything it started. The agent here is a
//! stand-in (`tests/fixtures/acp-agent`), started as `devin` or `agent` from a temporary `PATH`,
//! which logs what it saw to `agent-log.jsonl` in its working folder.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::events::{
    AgentInfo, ApprovalKind, ApprovalOption, EndReason, Event, Question, QuestionOption,
    StepStatus, ToolCall, ToolKind,
};
use eevee::session::{Answer, Session, Turn, TurnOptions};
use eevee::spec::{
    Additions, Agent, CursorOptions, DevinOptions, Level, Login, Placement, Profile, RunSpec,
    Settings,
};
use serde_json::{Value, json};
use support::{Folder, assert_ends_soon, detached_sleeper, sleeper_pid, stand_in};

/// How long a test waits for an event before it fails.
const WAIT: Duration = Duration::from_secs(15);

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp-agent")
}

/// The `python3` on this process's `PATH`, which runs the stand-in.
fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

/// A temporary folder with the stand-in on its `bin/` as `devin` and as `agent` (Cursor's,
/// acting as Cursor's), an empty workdir, and a transcripts folder beside it.
struct Setup {
    folder: Folder,
}

impl Setup {
    fn new(name: &str) -> Setup {
        let folder = Folder::new(name);
        let setup = Setup { folder };
        std::fs::create_dir_all(setup.workdir()).unwrap();
        let (python, fixture) = (python(), fixture());
        let bin = setup.folder.bin();
        for (name, flags) in [("devin", ""), ("agent", " --cursor")] {
            stand_in(
                &bin,
                name,
                &format!(
                    "exec '{}' '{}'{flags} \"$@\"",
                    python.display(),
                    fixture.display()
                ),
            );
        }
        setup
    }

    fn workdir(&self) -> PathBuf {
        self.folder.path().join("work")
    }

    /// `agent` at `level` with the user's settings, on this setup's `PATH`.
    fn spec(&self, agent: Agent, level: Level) -> RunSpec {
        RunSpec {
            agent,
            profile: Profile {
                level,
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

    /// Devin at level `auto` (its smart mode), with the model `devin-model`.
    fn devin(&self) -> RunSpec {
        self.spec(
            Agent::Devin {
                model: Some("devin-model".into()),
                options: DevinOptions::default(),
            },
            Level::Auto,
        )
    }

    /// What the stand-in logged, in order.
    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.workdir().join("agent-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The entries the stand-in logged as `event`.
    fn logged(&self, event: &str) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|entry| entry["event"] == event)
            .collect()
    }

    /// Waits until the stand-in has logged an `event` entry for which `matches` holds.
    fn wait_logged(&self, event: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let since = Instant::now();
        loop {
            if let Some(entry) = self.logged(event).into_iter().find(|e| matches(e)) {
                return entry;
            }
            assert!(since.elapsed() < WAIT, "no {event} in {:?}", self.log());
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

fn started(turn_id: &str, session_id: &str, name: &str) -> Event {
    Event::TurnStarted {
        turn_id: turn_id.into(),
        session_id: Some(session_id.into()),
        agent: Some(AgentInfo {
            name: name.into(),
            version: Some("1.2.3".into()),
        }),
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

fn end(reason: EndReason, error: Option<&str>) -> Event {
    Event::TurnEnded {
        reason,
        error: error.map(str::to_string),
    }
}

fn qo(option_id: &str, label: &str) -> QuestionOption {
    QuestionOption {
        option_id: option_id.into(),
        label: label.into(),
    }
}

fn option(id: &str, label: &str, kind: ApprovalKind) -> ApprovalOption {
    ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    }
}

fn read_events(path: &Path) -> Vec<Event> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_turn_streams_messages_and_tool_steps() {
    let setup = Setup::new("session-stream");
    let mut spec = setup.devin();
    spec.system_prompt = Some("Be brief.".into());
    let session = Session::start(&spec).unwrap();
    assert_eq!(session.id(), "session-1");
    let turn = session.turn("Hello?").unwrap();
    let events = until(&turn, ended);
    assert_eq!(turn.wait(), Ok(EndReason::Completed));

    let read = |status, output: Option<&str>, outcome: Option<Value>| Event::ToolStep {
        step_id: "call-1".into(),
        kind: ToolKind::Read,
        title: "Read notes.txt".into(),
        status,
        detail: Some("notes.txt".into()),
        files_changed: Vec::new(),
        call: Some(ToolCall {
            message_id: None,
            name: "read_file".into(),
            input: json!({"path": "notes.txt"}),
            output: output.map(str::to_string),
            outcome,
        }),
    };
    let refused = json!({"id": 100, "method": "fs/read_text_file",
                         "params": {"sessionId": "session-1", "path": "/etc/hosts"}});
    assert_eq!(
        events,
        [
            started("turn-1", "session-1", "devin"),
            Event::Thinking {
                text: "Looking around.".into(),
                message_id: None,
            },
            delta("message-1", "Hello "),
            delta("message-1", "world."),
            message("message-1", "Hello world."),
            read(StepStatus::Pending, None, None),
            read(
                StepStatus::Completed,
                Some("two lines"),
                Some(json!({"content": "two lines", "exit": 0})),
            ),
            Event::Raw {
                source: "acp".into(),
                value: refused,
            },
            Event::Status {
                text: "Plan:\n- [completed] Read the notes\n- [in_progress] Answer".into(),
            },
            Event::Raw {
                source: "acp".into(),
                value: json!({"sessionUpdate": "mystery_update", "detail": 7}),
            },
            delta("message-2", "Done."),
            message("message-2", "Done."),
            Event::Usage {
                input_tokens: 100,
                output_tokens: 60,
                cache_read_tokens: 20,
                cache_write_tokens: 10,
                cost_usd: None,
            },
            end(EndReason::Completed, None),
        ]
    );

    // The preset's command line, in the workdir; level auto is Devin's smart mode, set before
    // the prompt; a new session's first prompt opens with the system prompt.
    let log = setup.log();
    assert_eq!(log[0]["argv"], json!(["acp", "--model=devin-model"]));
    assert_eq!(
        Path::new(log[0]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        setup.workdir().canonicalize().unwrap()
    );
    assert_eq!(
        setup.logged("new")[0]["params"],
        json!({"cwd": setup.workdir().display().to_string(), "mcpServers": [],
               "_meta": {"cognition.ai/persistOnCreate": true}})
    );
    let modes = setup.logged("mode");
    assert_eq!(modes.len(), 1, "{modes:?}");
    assert_eq!(modes[0]["method"], "session/set_mode");
    assert_eq!(
        modes[0]["params"],
        json!({"sessionId": "session-1", "modeId": "smart"})
    );
    // The session runs the spec's model: Devin takes `--model` only after `acp`, and before it
    // opens sessions on its default model.
    let prompt = &setup.logged("prompt")[0];
    assert_eq!(
        (prompt["mode"].as_str(), prompt["model"].as_str()),
        (Some("smart"), Some("devin-model"))
    );
    assert_eq!(
        prompt["prompt"],
        json!([{"type": "text", "text": "Be brief."}, {"type": "text", "text": "Hello?"}])
    );
    // The agent's request for a file is refused: the client offers none.
    let answer = setup.wait_logged("answer", |e| e["id"] == 100);
    assert_eq!(answer["error"]["code"], -32601);
    // Its environment is the run's: nothing of the parent's beyond the essentials.
    let env = log[0]["env"].as_object().unwrap();
    assert!(!env.contains_key("CARGO_MANIFEST_DIR"), "{env:?}");

    // The transcript: every JSON-RPC line both ways, and the events as the channel had them.
    let transcript = session.transcript().clone();
    let raw = std::fs::read_to_string(&transcript.raw).unwrap();
    assert!(raw.contains(r#""method":"session/prompt""#), "{raw}");
    assert!(raw.contains(r#""agent_message_chunk""#), "{raw}");
    assert_eq!(read_events(&transcript.events), events);

    // A second turn's prompt carries only its text.
    let turn = session.turn("Again?").unwrap();
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-2", "session-1", "devin"));
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_eq!(
        setup.logged("prompt")[1]["prompt"],
        json!([{"type": "text", "text": "Again?"}])
    );
    assert!(read_events(&transcript.events).ends_with(&events));
}

#[test]
fn an_approval_waits_for_respond() {
    let setup = Setup::new("session-approval");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Please approve the build").unwrap();
    let events = until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    assert_eq!(
        events.last(),
        Some(&Event::ApprovalRequested {
            request_id: "number:101".into(),
            // The request names only its tool call, whose title came with the call.
            title: "Run make build".into(),
            detail: Some("make build".into()),
            options: vec![
                option("allow", "Allow once", ApprovalKind::AllowOnce),
                option("reject", "Reject", ApprovalKind::RejectOnce),
            ],
            plan: None,
            // As the source reads them: the call's title, and its command.
            operation: Some("Run make build".into()),
            scope: None,
            details: json!({"kind": "commandExecution", "command": "make build", "cwd": null}),
        })
    );
    // The turn waits for the answer.
    assert_eq!(
        turn.events().recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(setup.logged("answer").is_empty());

    // An option the request doesn't offer, a text answer, and a request nobody made are refused.
    for (id, answer) in [
        ("number:101", Answer::Option("always".into())),
        ("number:101", Answer::Text(vec!["yes".into()])),
        ("999", Answer::Option("allow".into())),
    ] {
        let error = turn.respond(id, answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("number:101", Answer::Option("allow".into()))
        .unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            delta("message-1", "Chose allow."),
            message("message-1", "Chose allow."),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    assert_eq!(
        setup.logged("answer")[0]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
    );
    // Answered once, it can't be answered again.
    let error = turn
        .respond("number:101", Answer::Option("allow".into()))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn a_question_waits_for_respond_text() {
    let setup = Setup::new("session-question");
    let spec = setup.spec(
        Agent::Cursor {
            model: Some("cursor-model".into()),
            options: CursorOptions::default(),
        },
        Level::Ask,
    );
    let session = Session::start(&spec).unwrap();
    // Cursor's command line; it asks for its login, which it gets once; its mode for ask,
    // agent, is already the session's.
    let log = setup.log();
    assert_eq!(
        log[0]["argv"],
        json!(["--cursor", "--model=cursor-model", "acp"])
    );
    assert_eq!(
        setup.logged("authenticate")[0]["params"],
        json!({"methodId": "cursor_login"})
    );
    assert_eq!(setup.logged("new").len(), 2);
    assert!(setup.logged("mode").is_empty());

    let turn = session.turn("Which one?").unwrap();
    let events = until(&turn, |e| matches!(e, Event::QuestionAsked { .. }));
    assert_eq!(
        events,
        [
            started("turn-1", "session-1", "cursor-agent"),
            Event::Raw {
                source: "acp".into(),
                value: json!({"method": "cursor/update_todos",
                              "params": {"sessionId": "session-1",
                                         "todos": [{"content": "Build"}]}}),
            },
            Event::QuestionAsked {
                request_id: "number:201".into(),
                questions: vec![Question {
                    id: "q1".into(),
                    question: "Which target?".into(),
                    options: vec![qo("dev", "Dev"), qo("prod", "Prod")],
                    multiple: false,
                }],
            },
        ]
    );
    assert_eq!(
        turn.events().recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    // An answer that isn't one of the options, or answers the wrong number of questions, is
    // refused.
    for answer in [
        Answer::Text(vec!["Staging".into()]),
        Answer::Text(vec!["Dev".into(), "Prod".into()]),
        Answer::Option("dev".into()),
    ] {
        let error = turn.respond("number:201", answer).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    turn.respond("number:201", Answer::Text(vec!["Prod".into()]))
        .unwrap();
    // Then a plan, which waits for approval.
    let events = until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    assert_eq!(
        events,
        [Event::ApprovalRequested {
            request_id: "number:202".into(),
            title: "Release".into(),
            detail: None,
            options: vec![
                option("approve", "Approve", ApprovalKind::AllowOnce),
                option("reject", "Reject", ApprovalKind::RejectOnce),
            ],
            plan: Some("Two steps.\n\n1. Build\n2. Ship".into()),
            operation: None,
            scope: None,
            details: Value::Null,
        }]
    );
    turn.respond("number:202", Answer::Option("approve".into()))
        .unwrap();
    assert_eq!(
        until(&turn, ended),
        [
            delta("message-1", "Plan accepted."),
            message("message-1", "Plan accepted."),
            end(EndReason::Completed, None),
        ]
    );
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    let answers: Vec<Value> = setup
        .logged("answer")
        .into_iter()
        .map(|a| a["result"].clone())
        .collect();
    assert_eq!(
        answers,
        [
            json!({"outcome": {"outcome": "answered",
                               "answers": [{"questionId": "q1", "selectedOptionIds": ["prod"]}]}}),
            json!({"outcome": {"outcome": "accepted"}}),
        ]
    );
}

#[test]
fn steer_cancels_and_sends_next() {
    let setup = Setup::new("session-steer");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Take it slow").unwrap();
    assert_eq!(next(&turn), started("turn-1", "session-1", "devin"));
    setup.wait_logged("prompt", |_| true);
    turn.steer("Hello again").unwrap();
    let events = until(&turn, ended);
    assert_eq!(
        events,
        [end(EndReason::Interrupted, None)],
        "the steered turn ends interrupted"
    );
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-2", "session-1", "devin"));
    assert_eq!(events.last(), Some(&end(EndReason::Completed, None)));
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    // The cancel went first, then the next prompt.
    let order: Vec<String> = setup
        .log()
        .iter()
        .filter(|e| e["event"] == "cancel" || e["event"] == "prompt")
        .map(|e| match e["event"].as_str().unwrap() {
            "cancel" => "cancel".to_string(),
            _ => e["prompt"][0]["text"].as_str().unwrap().to_string(),
        })
        .collect();
    assert_eq!(order, ["Take it slow", "cancel", "Hello again"]);
    assert_eq!(
        setup.logged("cancel")[0]["params"],
        json!({"sessionId": "session-1"})
    );
    // Steering a turn that has ended is refused.
    let error = turn.steer("Too late").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn interrupt_ends_the_turn_interrupted() {
    let setup = Setup::new("session-interrupt");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Please approve the build").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    // Another turn can't start while one runs.
    let error = session.turn("Me too").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    turn.interrupt().unwrap();
    assert_eq!(until(&turn, ended), [end(EndReason::Interrupted, None)]);
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    // The waiting approval was answered cancelled, never approved.
    setup.wait_logged("cancel", |_| true);
    let answer = setup.wait_logged("answer", |e| e["id"] == 101);
    assert_eq!(
        answer["result"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    // Interrupting an ended turn changes nothing, and the session runs the next turn.
    turn.interrupt().unwrap();
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
}

#[test]
fn dropping_a_turn_interrupts_it() {
    let setup = Setup::new("session-drop-turn");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Please approve the build").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    drop(turn);
    // The dropped turn was cancelled and has ended, so the next turn starts at once.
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
    assert_eq!(setup.logged("cancel").len(), 1);
    // Its waiting approval was answered cancelled, never approved.
    let answer = setup.wait_logged("answer", |e| e["id"] == 101);
    assert_eq!(
        answer["result"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    // Dropping an ended turn sends nothing.
    drop(turn);
    assert_eq!(setup.logged("cancel").len(), 1);
}

#[test]
fn dropping_a_turn_returns_at_once_and_the_next_turn_waits() {
    // An agent that ignores the cancel: the drop doesn't wait for it.
    let setup = Setup::new("session-drop-deaf");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Take it slow, deaf").unwrap();
    assert_eq!(next(&turn), started("turn-1", "session-1", "devin"));
    setup.wait_logged("prompt", |_| true);
    let since = Instant::now();
    drop(turn);
    // Waiting for the turn would take the cancel's grace (15 s in these tests).
    assert!(
        since.elapsed() < Duration::from_secs(5),
        "{:?}",
        since.elapsed()
    );
    setup.wait_logged("cancel", |_| true);
    session.stop().unwrap();

    // An agent that ends its turn 1 s after the cancel: the drop returns at once, and the next
    // turn waits for the dropped one to end, then runs.
    let setup = Setup::new("session-drop-slow");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Take it slow, stop slowly").unwrap();
    assert_eq!(next(&turn), started("turn-1", "session-1", "devin"));
    setup.wait_logged("prompt", |_| true);
    let since = Instant::now();
    drop(turn);
    // Waiting for the turn would take at least the agent's 1 s.
    assert!(
        since.elapsed() < Duration::from_millis(950),
        "{:?}",
        since.elapsed()
    );
    let turn = session.turn("Hello?").unwrap();
    assert!(
        since.elapsed() >= Duration::from_millis(900),
        "{:?}",
        since.elapsed()
    );
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
}

#[test]
fn resume_loads_the_session() {
    let setup = Setup::new("session-resume");
    let mut spec = setup.devin();
    spec.system_prompt = Some("Be brief.".into());
    let session = Session::resume(&spec, "session-old").unwrap();
    assert_eq!(session.id(), "session-old");
    let load = &setup.logged("load")[0];
    assert_eq!(
        load["params"],
        json!({"sessionId": "session-old", "cwd": setup.workdir().display().to_string(),
               "mcpServers": []})
    );
    // `--model` sets only a new session's model, so the loaded session itself is switched to
    // the model it offers, then to smart mode; no other session is opened.
    assert_eq!(setup.logged("new"), Vec::<Value>::new());
    assert_eq!(
        setup
            .logged("config")
            .iter()
            .map(|e| e["params"].clone())
            .collect::<Vec<_>>(),
        [json!({"sessionId": "session-old", "configId": "model", "value": "devin-model"})]
    );
    assert_eq!(
        setup.logged("mode")[0]["params"],
        json!({"sessionId": "session-old", "modeId": "smart"})
    );

    // The history the load replayed isn't the turn's; the prompt carries no system prompt,
    // which the session already has.
    let turn = session.turn("Hello?").unwrap();
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-1", "session-old", "devin"));
    assert!(
        !events.iter().any(|e| format!("{e:?}").contains("replayed")),
        "{events:?}"
    );
    let prompt = &setup.logged("prompt")[0];
    assert_eq!(
        prompt["prompt"],
        json!([{"type": "text", "text": "Hello?"}])
    );
    assert_eq!(
        (prompt["mode"].as_str(), prompt["model"].as_str()),
        (Some("smart"), Some("devin-model"))
    );
    // The spec's own resume does the same.
    let mut spec = setup.devin();
    spec.resume = Some("session-older".into());
    let session = Session::start(&spec).unwrap();
    assert_eq!(session.id(), "session-older");
}

#[test]
fn a_loaded_session_keeps_its_model_under_a_name_it_doesnt_offer() {
    // `devin-fast` is an alias Devin resolves only for a new session; the loaded session offers
    // no model by that name, so it keeps the model, thought level, and speed it was created with,
    // and no other session is opened to learn what the alias means.
    let setup = Setup::new("session-resume-alias");
    let mut spec = setup.devin();
    spec.agent = Agent::Devin {
        model: Some("devin-fast".into()),
        options: DevinOptions::default(),
    };
    let session = Session::resume(&spec, "session-old").unwrap();
    assert_eq!(setup.logged("load").len(), 1);
    assert_eq!(setup.logged("new"), Vec::<Value>::new());
    assert_eq!(setup.logged("config"), Vec::<Value>::new());
    let turn = session.turn("Hello?").unwrap();
    until(&turn, ended);
    let prompt = &setup.logged("prompt")[0];
    assert_eq!(
        [&prompt["model"], &prompt["thought_level"], &prompt["speed"]],
        [&json!("old-model"), &json!("low"), &json!("standard")]
    );

    // A loaded session already on the spec's model isn't switched.
    let setup = Setup::new("session-resume-same");
    let mut spec = setup.devin();
    spec.agent = Agent::Devin {
        model: Some("old-model".into()),
        options: DevinOptions::default(),
    };
    let _session = Session::resume(&spec, "session-old").unwrap();
    assert_eq!(setup.logged("load").len(), 1);
    assert_eq!(setup.logged("config"), Vec::<Value>::new());

    // A new session takes the alias's model, thought level, and speed.
    let setup = Setup::new("session-new-alias");
    let mut spec = setup.devin();
    spec.agent = Agent::Devin {
        model: Some("devin-fast".into()),
        options: DevinOptions::default(),
    };
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("Hello?").unwrap();
    until(&turn, ended);
    let prompt = &setup.logged("prompt")[0];
    assert_eq!(
        [&prompt["model"], &prompt["thought_level"], &prompt["speed"]],
        [&json!("devin-model"), &json!("high"), &json!("fast")]
    );
}

/// Whether process `pid` is gone.
fn gone(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == -1 }
}

/// Starts a turn whose agent ignores `SIGTERM` and starts a child, and returns their ids.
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
    let setup = Setup::new("session-stop");
    let session = Session::start(&setup.devin()).unwrap();
    let (turn, agent, child) = agent_and_child(&setup, &session);
    assert!(!gone(agent) && !gone(child));
    // A session kept (keep_session) isn't deleted. `devin rm` runs in the session's own
    // folder, where the stand-in logs it.
    let removed = |session: &Session| {
        let folder = session.transcript().raw.parent().unwrap().to_path_buf();
        move || -> Vec<Value> {
            std::fs::read_to_string(folder.join("agent-log.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|e| e["argv"][0] == "rm")
                .map(|e| e["argv"].clone())
                .collect()
        }
    };
    let kept = removed(&session);
    let since = Instant::now();
    session.stop().unwrap();
    assert!(
        since.elapsed() < Duration::from_secs(10),
        "{:?}",
        since.elapsed()
    );
    assert_gone([agent, child]);
    // The running turn ends interrupted, saying why.
    let events = until(&turn, ended);
    assert_eq!(
        events.last(),
        Some(&end(EndReason::Interrupted, Some("the session stopped")))
    );
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    assert!(kept().is_empty());

    // Dropping a session stops it too; Devin, which keeps every session, then deletes one
    // nobody keeps, which it wasn't asked to keep before its first prompt.
    let mut spec = setup.devin();
    spec.profile.keep_session = false;
    let session = Session::start(&spec).unwrap();
    assert_eq!(
        setup.logged("new").last().unwrap()["params"],
        json!({"cwd": setup.workdir().display().to_string(), "mcpServers": []})
    );
    let (_turn, agent, child) = agent_and_child(&setup, &session);
    let removed = removed(&session);
    drop(session);
    assert_gone([agent, child]);
    assert_eq!(removed(), [json!(["rm", "session-1", "--force"])]);
}

#[test]
fn stop_ends_the_commands_the_agent_and_its_cleanup_detached() {
    // A Devin that starts a sleeper in a session of its own, as a detached command does, and
    // whose `devin rm` leaves one running below its group.
    let setup = Setup::new("session-stop-detached");
    let (agent_pid, rm_pid) = (
        setup.folder.path().join("agent-sleeper.pid"),
        setup.folder.path().join("rm-sleeper.pid"),
    );
    stand_in(
        &setup.folder.bin(),
        "devin",
        &format!(
            "case \"$1\" in\nrm)\n{}  ;;\n*)\n{}  ;;\nesac\nexec '{}' '{}' \"$@\"",
            detached_sleeper(&rm_pid, true),
            detached_sleeper(&agent_pid, false),
            python().display(),
            fixture().display()
        ),
    );
    let mut spec = setup.devin();
    spec.profile.keep_session = false;
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("Hello").unwrap();
    until(&turn, ended);
    drop(turn);
    session.stop().unwrap();
    assert_ends_soon(sleeper_pid(&agent_pid), "the agent's, after the stop");
    assert_ends_soon(sleeper_pid(&rm_pid), "devin rm's, after the stop");
}

#[test]
fn each_preset_sets_the_mode_its_level_needs_and_refuses_one_it_lacks() {
    let setup = Setup::new("session-modes");
    let devin = setup.devin();
    let with = |base: &RunSpec, change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let prompt_mode = |spec: &RunSpec| {
        let session = Session::start(spec).unwrap();
        let turn = session.turn("Hello?").unwrap();
        until(&turn, ended);
        let prompts = setup.logged("prompt");
        prompts.last().unwrap()["mode"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // Devin: ask is its default mode, which asks before commands; auto its smart mode; full,
    // with the user's opt-in, its bypass mode.
    assert_eq!(
        prompt_mode(&with(&devin, &|s| s.profile.level = Level::Ask)),
        "accept-edits"
    );
    assert_eq!(prompt_mode(&devin), "smart");
    assert_eq!(
        prompt_mode(&with(&devin, &|s| {
            s.profile.level = Level::Full;
            s.allow_full_locally = true;
        })),
        "bypass"
    );
    // A custom ACP command runs in its own default mode, whatever the level.
    let custom = setup.spec(
        Agent::Acp {
            command: vec![
                python().display().to_string(),
                fixture().display().to_string(),
            ],
            env: BTreeMap::from([("STAND_IN_MODES".to_string(), "plan,ask".to_string())]),
        },
        Level::Auto,
    );
    assert_eq!(prompt_mode(&custom), "plan");

    let started = setup.logged("started").len();
    let refused = |spec: &RunSpec, words: &[&str]| {
        let error = Session::start(spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        for word in words {
            assert!(error.message.contains(word), "{word:?} in {error}");
        }
    };
    // Levels sessions don't run, full here without the user's opt-in, and Cursor's levels it
    // has no mode for are refused before anything starts.
    let cursor = setup.spec(
        Agent::Cursor {
            model: None,
            options: CursorOptions::default(),
        },
        Level::Auto,
    );
    refused(&with(&devin, &|s| s.profile.level = Level::None), &["none"]);
    refused(
        &with(&devin, &|s| s.profile.level = Level::ReadOnly),
        &["read_only"],
    );
    refused(&with(&devin, &|s| s.profile.level = Level::Full), &["full"]);
    refused(&cursor, &["cursor", "auto"]);
    refused(
        &with(&cursor, &|s| {
            s.profile.level = Level::Full;
            s.allow_full_locally = true;
        }),
        &["cursor", "full"],
    );
    refused(
        &with(&devin, &|s| {
            s.answer_schema = Some(json!({"type": "object"}))
        }),
        &["answer_schema"],
    );
    assert_eq!(setup.logged("started").len(), started);
    // An agent that doesn't offer the mode a level needs is refused once it says so, and
    // stopped.
    let limited = with(&devin, &|s| {
        s.additions
            .env
            .insert("STAND_IN_MODES".into(), "accept-edits,ask".into());
    });
    refused(&limited, &["devin", "smart", "accept-edits, ask"]);
    assert!(setup.logged("prompt").len() == 4);
}

#[test]
fn an_agent_exiting_mid_turn_fails_the_turn() {
    let setup = Setup::new("session-exit");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Please crash").unwrap();
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-1", "session-1", "devin"));
    assert_eq!(
        events.last(),
        Some(&end(
            EndReason::Failed,
            Some("devin exited during the turn: crashed on purpose")
        ))
    );
    let error = turn.wait().unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("crashed on purpose"), "{error}");
    // The session takes no more turns.
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("devin exited"), "{error}");
}

#[test]
fn steer_cancels_a_waiting_approval_before_the_next_prompt() {
    let setup = Setup::new("session-steer-approval");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Please approve the build").unwrap();
    until(&turn, |e| matches!(e, Event::ApprovalRequested { .. }));
    turn.steer("Hello again").unwrap();
    assert_eq!(until(&turn, ended), [end(EndReason::Interrupted, None)]);
    let events = until(&turn, ended);
    assert_eq!(events[0], started("turn-2", "session-1", "devin"));
    assert_eq!(turn.wait(), Ok(EndReason::Completed));
    // The approval was answered cancelled, never approved, before the next prompt went out.
    let order: Vec<Value> = setup
        .log()
        .into_iter()
        .filter(|e| ["cancel", "answer", "prompt"].contains(&e["event"].as_str().unwrap()))
        .map(|e| match e["event"].as_str().unwrap() {
            "answer" => json!(["answer", e["id"], e["result"]]),
            "prompt" => json!(["prompt", e["prompt"][0]["text"]]),
            other => json!([other]),
        })
        .collect();
    let cancelled = json!({"outcome": {"outcome": "cancelled"}});
    assert_eq!(
        order[..4],
        [
            json!(["prompt", "Please approve the build"]),
            json!(["cancel"]),
            json!(["answer", 101, cancelled]),
            json!(["prompt", "Hello again"]),
        ]
    );
}

#[test]
fn an_agent_refusing_the_mode_is_refused_and_stopped() {
    let setup = Setup::new("session-mode-refused");
    let mut spec = setup.devin();
    spec.additions
        .env
        .insert("STAND_IN_REFUSE_MODES".into(), "1".into());
    let error = Session::start(&spec).map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    for word in ["devin", "refused the mode smart", "auto"] {
        assert!(error.message.contains(word), "{word:?} in {error}");
    }
    assert_eq!(setup.logged("mode").len(), 1);
    assert!(setup.logged("prompt").is_empty());
    let pid = setup.logged("started")[0]["pid"].as_i64().unwrap() as i32;
    let since = Instant::now();
    while !gone(pid) {
        assert!(since.elapsed() < WAIT, "the agent still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn devins_connection_retry_starts_the_message_over() {
    let setup = Setup::new("session-retry");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("retry").unwrap();
    let status = |text: &str| Event::Status { text: text.into() };
    // The cut text and the thought that came with it go: the message's text starts over under
    // its id, and the finished message holds the retried text once.
    assert_eq!(
        until(&turn, ended),
        [
            started("turn-1", "session-1", "devin"),
            delta("message-1", "Whole "),
            message("message-1", ""),
            status("Lost the connection to the model; the agent tries again."),
            message("message-1", ""),
            status("Lost the connection to the model; the agent tries again (attempt 1 of 3)."),
            delta("message-1", "Whole "),
            delta("message-1", "text."),
            message("message-1", "Whole text."),
            end(EndReason::Completed, None),
        ]
    );
}

#[test]
fn a_turn_past_its_timeout_ends_interrupted() {
    let setup = Setup::new("session-timeout");
    let mut spec = setup.devin();
    spec.timeout = Duration::from_secs(1);
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("Take it slow, stop slowly").unwrap();
    assert_eq!(next(&turn), started("turn-1", "session-1", "devin"));
    // Once the timeout has cancelled the turn, while it is still ending, steering it is refused,
    // not dropped.
    setup.wait_logged("cancel", |_| true);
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
    let error = turn.steer("Hello again").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // Nothing was sent after the timed-out turn, and the session runs the next turn.
    assert_eq!(setup.logged("prompt").len(), 1);
    let turn = session.turn("Hello?").unwrap();
    assert_eq!(
        until(&turn, ended).last(),
        Some(&end(EndReason::Completed, None))
    );
}

#[test]
fn settings_an_agent_cant_enforce_are_refused() {
    let setup = Setup::new("session-settings");
    let custom = setup.spec(
        Agent::Acp {
            command: vec![
                python().display().to_string(),
                fixture().display().to_string(),
            ],
            env: BTreeMap::new(),
        },
        Level::Ask,
    );
    let cursor = setup.spec(
        Agent::Cursor {
            model: None,
            options: CursorOptions::default(),
        },
        Level::Ask,
    );
    assert_eq!(custom.check(), Ok(()));
    assert_eq!(cursor.check(), Ok(()));
    let with = |base: &RunSpec, change: &dyn Fn(&mut RunSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let cases: Vec<(RunSpec, &str)> = vec![
        (
            with(&custom, &|s| s.profile.settings = Settings::None),
            "settings: none",
        ),
        (
            with(&custom, &|s| s.profile.network = false),
            "network: false",
        ),
        (with(&custom, &|s| s.profile.web = false), "web: false"),
        (
            with(&custom, &|s| s.profile.folders = vec!["/elsewhere".into()]),
            "folders",
        ),
        (
            with(&custom, &|s| {
                s.profile.effort = Some(eevee::spec::Effort::High)
            }),
            "effort",
        ),
        (
            with(&custom, &|s| s.profile.keep_session = false),
            "keep_session: false",
        ),
        // Cursor keeps its chat in the user's home, which eevee never cleans.
        (
            with(&cursor, &|s| s.profile.keep_session = false),
            "keep_session: false",
        ),
    ];
    for (spec, setting) in cases {
        let error = spec.check().unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(setting), "{setting:?} in {error}");
        let error = Session::start(&spec).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    assert!(setup.logged("started").is_empty());
}

#[test]
fn an_interrupt_while_a_steer_lands_drops_the_steer() {
    // The agent ends the first turn 1 s after the steer's cancel; the user interrupts 200 ms
    // after steering, before the steered prompt goes out.
    let setup = Setup::new("session-steer-then-interrupt");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("Take it slow, stop slowly").unwrap();
    next(&turn);
    setup.wait_logged("prompt", |_| true);
    turn.steer("Take it slow, steered").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    turn.interrupt().unwrap();
    let events = until(&turn, ended);
    assert!(
        matches!(
            events.last(),
            Some(Event::TurnEnded {
                reason: EndReason::Interrupted,
                ..
            })
        ),
        "{events:?}"
    );
    assert_eq!(turn.wait(), Ok(EndReason::Interrupted));
    // Nothing follows: the steered prompt never went out.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(turn.events().try_recv().is_err());
    let prompts = setup.logged("prompt");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    session.stop().unwrap();
}

#[test]
fn an_interrupt_right_after_a_steers_turn_ended_stops_the_steered_turn() {
    // The steered prompt goes out under the lock that ends the first turn, so an interrupt
    // from the first turn's end on finds the steered turn running.
    // Each round's stand-ins are written before any round starts a process (see
    // `support::side_by_side`).
    let setups: Vec<_> = (0..8)
        .map(|round| Setup::new(&format!("session-steer-end-interrupt-{round}")))
        .collect();
    let ends = support::side_by_side(8, |round| {
        let setup = &setups[round];
        let session = Session::start(&setup.devin()).unwrap();
        let turn = session.turn("Take it slow").unwrap();
        next(&turn);
        setup.wait_logged("prompt", |_| true);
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
        session.stop().unwrap();
        end
    });
    for (round, end) in ends.iter().enumerate() {
        assert!(
            matches!(
                end,
                Some(Event::TurnEnded {
                    reason: EndReason::Interrupted,
                    ..
                })
            ),
            "round {round}: {end:?}"
        );
    }
}

#[test]
fn an_agent_exiting_mid_turn_fails_the_turn_while_a_child_holds_its_stdout() {
    // The agent's stdout never closes, since a child it detached keeps it: its exit is seen by
    // its process.
    let setup = Setup::new("session-exit-held");
    let pid_file = setup.folder.path().join("holder.pid");
    support::holding_stdout(&setup.folder.bin(), "devin", &pid_file);
    let session = Session::start(&setup.devin()).unwrap();
    let holder = sleeper_pid(&pid_file);
    let started = Instant::now();
    let turn = session.turn("Please crash").unwrap();
    let events = until(&turn, ended);
    let took = started.elapsed();
    unsafe { libc::kill(holder, libc::SIGKILL) };
    assert!(
        matches!(events.last(), Some(Event::TurnEnded { reason: EndReason::Failed, error: Some(e) })
            if e.contains("exited during the turn")),
        "after {took:?}: {events:?}"
    );
    // Well short of a cancel's grace (15 s in these tests).
    assert!(took < Duration::from_secs(10), "after {took:?}");
    assert_eq!(turn.wait().unwrap_err().kind, Kind::Failed);
    let error = session.turn("Hello?").map(|_| ()).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
}

/// An empty `transcript_dir` means the workdir's parent, as its docs say: it isn't refused, and
/// the session's transcript folder is made there.
#[test]
fn an_empty_transcript_dir_means_the_workdirs_parent() {
    let setup = Setup::new("session-empty-transcripts");
    let mut spec = setup.devin();
    spec.transcript_dir = PathBuf::new();
    assert_eq!(spec.check().map_err(|e| e.message), Ok(()));
    let before: Vec<_> = std::fs::read_dir(setup.folder.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let session = Session::start(&spec).unwrap();
    let made: Vec<_> = std::fs::read_dir(setup.folder.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| !before.contains(name))
        .collect();
    assert_eq!(
        made.len(),
        1,
        "one transcript folder beside the workdir: {made:?}"
    );
    session.stop().unwrap();
}

/// The ids of the agent's requests the stand-in logged answers for, with whether each was an
/// error, in order.
fn answers(setup: &Setup) -> Vec<(Value, bool)> {
    setup
        .logged("answer")
        .into_iter()
        .map(|answer| (answer["id"].clone(), !answer["error"].is_null()))
        .collect()
}

#[test]
fn two_requests_whose_ids_differ_only_in_type_are_both_answered() {
    let setup = Setup::new("acp-session-twin-ids");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("twin").unwrap();
    let mut ids = Vec::new();
    while ids.len() < 2 {
        if let Event::ApprovalRequested { request_id, .. } = next(&turn) {
            ids.push(request_id);
        }
    }
    assert_ne!(ids[0], ids[1]);
    for id in &ids {
        turn.respond(id, Answer::Option("allow".into())).unwrap();
    }
    setup.wait_logged("answer", |answer| answer["id"] == json!("7"));
    setup.wait_logged("answer", |answer| answer["id"] == json!(7));
    assert_eq!(answers(&setup), [(json!(7), false), (json!("7"), false)]);
    turn.interrupt().unwrap();
    until(&turn, ended);
}

#[test]
fn a_request_reusing_an_open_requests_id_is_refused_and_the_first_still_waits() {
    let setup = Setup::new("acp-session-reused-id");
    let session = Session::start(&setup.devin()).unwrap();
    let turn = session.turn("reuse").unwrap();
    let request_id = loop {
        if let Event::ApprovalRequested { request_id, .. } = next(&turn) {
            break request_id;
        }
    };
    // The second is refused with an error, never shown, and the first is still answerable.
    setup.wait_logged("answer", |answer| answer["id"] == json!(9));
    assert_eq!(answers(&setup), [(json!(9), true)]);
    turn.respond(&request_id, Answer::Option("allow".into()))
        .unwrap();
    let since = Instant::now();
    while answers(&setup).len() < 2 {
        assert!(since.elapsed() < WAIT, "{:?}", setup.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(answers(&setup), [(json!(9), true), (json!(9), false)]);
    turn.interrupt().unwrap();
    let events = until(&turn, ended);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ApprovalRequested { .. })),
        "{events:?}"
    );
}

#[test]
fn a_per_turn_option_a_cli_cant_take_is_refused() {
    // Devin's effort is in its model's name, and it compacts its context on its own: a turn
    // asking for either is refused before anything is sent, and the session goes on.
    let setup = Setup::new("session-turn-options");
    let session = Session::start(&setup.devin()).unwrap();
    for options in [
        TurnOptions {
            effort: Some(eevee::spec::Effort::High),
            ..TurnOptions::default()
        },
        TurnOptions {
            context_budget: Some(200_000),
            ..TurnOptions::default()
        },
    ] {
        let error = session
            .turn_with("Hello", &options)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    }
    assert!(setup.logged("prompt").is_empty(), "{:?}", setup.log());
    until(&session.turn("Hello").unwrap(), ended);
    assert_eq!(setup.logged("prompt").len(), 1);
}

#[test]
fn devin_rejected_rules_go_in_the_config_the_session_starts_with() {
    // A session with only rejected rules still gets a config of its own: the user's with the
    // rules as deny rules and their hook (`tests/once_devin.rs` runs the hook itself).
    let setup = Setup::new("session-devin-reject");
    let home = setup.folder.path().join("home");
    std::fs::create_dir_all(home.join(".config/devin")).unwrap();
    std::fs::write(
        home.join(".config/devin/config.json"),
        r#"{"permissions": {"deny": ["Exec(sudo)"]}}"#,
    )
    .unwrap();
    let mut spec = setup.devin();
    spec.additions
        .env
        .insert("HOME".into(), home.display().to_string());
    if let Agent::Devin { options, .. } = &mut spec.agent {
        options.reject = vec!["Exec(pkill)".into()];
    }
    let session = Session::start(&spec).unwrap();
    let turn = session.turn("Hello?").unwrap();
    until(&turn, ended);
    let argv: Vec<String> =
        serde_json::from_value(setup.logged("started")[0]["argv"].clone()).unwrap();
    let at = argv.iter().position(|a| a == "--config").expect("--config");
    assert_eq!(argv[at + 2], "acp", "{argv:?}");
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(&argv[at + 1]).unwrap()).unwrap();
    assert_eq!(
        config["permissions"]["deny"],
        json!(["Exec(sudo)", "Exec(pkill)"])
    );
    // The hook runs a file beside the config, which holds the rules and the script, so the
    // command Devin shows when the hook rejects a call is short.
    let command = config["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let hook = Path::new(&argv[at + 1]).with_file_name("devin-reject.pl");
    assert_eq!(command, format!("exec perl '{}'", hook.display()));
    let text = std::fs::read_to_string(&hook).unwrap();
    assert!(text.contains("\n@ARGV = ('Exec(pkill)');\n"), "{text}");
    session.stop().unwrap();
}
