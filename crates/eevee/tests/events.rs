//! `events-v1`: every event encodes to JSON that fits `schema/events-v1.json` and decodes back
//! unchanged, the schema rejects what isn't an event, and `page-types/events.ts` is what ts-rs
//! renders from the Rust types now.

use std::path::{Path, PathBuf};

use eevee::events::*;
use serde_json::{Value, json};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn validator() -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(
        &std::fs::read_to_string(root().join("schema/events-v1.json")).unwrap(),
    )
    .unwrap();
    jsonschema::validator_for(&schema).expect("the events schema should compile")
}

/// One example of each variant, with the optional fields filled in some and empty in others.
fn examples() -> Vec<Event> {
    vec![
        Event::TurnStarted {
            turn_id: "turn-1".into(),
            session_id: Some("session-1".into()),
            agent: Some(AgentInfo {
                name: "example-cli".into(),
                version: Some("1.2.3".into()),
            }),
        },
        Event::TurnStarted {
            turn_id: "turn-2".into(),
            session_id: None,
            agent: Some(AgentInfo {
                name: "example-cli".into(),
                version: None,
            }),
        },
        Event::TurnStarted {
            turn_id: "turn-3".into(),
            session_id: None,
            agent: None,
        },
        Event::MessageDelta {
            message_id: "msg-1".into(),
            text: "Hel".into(),
        },
        Event::Message {
            message_id: "msg-1".into(),
            text: "Hello.".into(),
        },
        Event::Thinking {
            text: "Reading the file first.".into(),
            message_id: Some("msg-1".into()),
        },
        Event::Thinking {
            text: "Then the tests.".into(),
            message_id: None,
        },
        Event::MessageInfo {
            message_id: "msg-1".into(),
            model: Some("example-model".into()),
            usage: Some(TokenCounts {
                input_tokens: 120,
                output_tokens: 20,
                cache_read_tokens: 80,
                cache_write_tokens: 4,
            }),
        },
        Event::MessageInfo {
            message_id: "msg-2".into(),
            model: None,
            usage: None,
        },
        Event::UserMessage {
            text: "Say hi in one word.".into(),
        },
        Event::ToolStep {
            step_id: "step-1".into(),
            kind: ToolKind::Edit,
            title: "Edit src/lib.rs".into(),
            status: StepStatus::Completed,
            detail: Some("+1 -1".into()),
            files_changed: vec![
                FileChange {
                    path: "src/lib.rs".into(),
                    kind: FileChangeKind::Modified,
                },
                FileChange {
                    path: "src/new.rs".into(),
                    kind: FileChangeKind::Added,
                },
            ],
            call: Some(ToolCall {
                message_id: Some("msg-1".into()),
                name: "edit".into(),
                input: json!({"path": "src/lib.rs", "old": "a", "new": "b"}),
                output: Some("Edited src/lib.rs".into()),
                outcome: Some(json!({"exit_code": 0, "status": "completed"})),
            }),
        },
        Event::ToolStep {
            step_id: "step-2".into(),
            kind: ToolKind::Execute,
            title: "cargo test".into(),
            status: StepStatus::Running,
            detail: None,
            files_changed: vec![],
            call: Some(ToolCall {
                message_id: None,
                name: "shell".into(),
                input: json!({"command": "cargo test"}),
                output: None,
                outcome: None,
            }),
        },
        Event::ToolStep {
            step_id: "step-3".into(),
            kind: ToolKind::Other,
            title: "teleport".into(),
            status: StepStatus::Completed,
            detail: None,
            files_changed: vec![],
            call: None,
        },
        Event::ApprovalRequested {
            request_id: "req-1".into(),
            title: "Run cargo test?".into(),
            detail: None,
            options: vec![
                ApprovalOption {
                    option_id: "allow".into(),
                    label: "Allow once".into(),
                    kind: ApprovalKind::AllowOnce,
                },
                ApprovalOption {
                    option_id: "reject".into(),
                    label: "Reject always".into(),
                    kind: ApprovalKind::RejectAlways,
                },
            ],
            plan: None,
            operation: Some("command execution".into()),
            scope: Some("Run the tests".into()),
            details: json!({"kind": "commandExecution", "command": "cargo test", "cwd": null}),
        },
        Event::ApprovalRequested {
            request_id: "req-3".into(),
            title: "Release".into(),
            detail: None,
            options: vec![ApprovalOption {
                option_id: "approve".into(),
                label: "Approve".into(),
                kind: ApprovalKind::AllowOnce,
            }],
            plan: Some("1. Build\n2. Ship".into()),
            operation: None,
            scope: None,
            details: Value::Null,
        },
        Event::QuestionAsked {
            request_id: "req-2".into(),
            questions: vec![Question {
                id: "branch".into(),
                question: "Which branch?".into(),
                options: vec![
                    QuestionOption {
                        option_id: "main".into(),
                        label: "Main".into(),
                    },
                    QuestionOption {
                        option_id: "dev".into(),
                        label: "Dev".into(),
                    },
                ],
                multiple: false,
            }],
        },
        Event::Status {
            text: "Compacting".into(),
        },
        Event::Usage {
            tokens: TokenCounts {
                input_tokens: 1200,
                output_tokens: 300,
                cache_read_tokens: 800,
                cache_write_tokens: 0,
            },
            cost_usd: Some(0.0125),
        },
        Event::Usage {
            tokens: TokenCounts {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            cost_usd: None,
        },
        Event::ContextSize {
            used_tokens: 152_300,
            window_tokens: Some(1_000_000),
        },
        Event::ContextSize {
            used_tokens: 0,
            window_tokens: None,
        },
        Event::Compacted {
            summary: Some("Earlier turns edited src/lib.rs.".into()),
            native_id: Some("thread-1".into()),
            boundary_id: Some(r#"["turn-1","item-2"]"#.into()),
        },
        Event::Compacted {
            summary: None,
            native_id: None,
            boundary_id: None,
        },
        Event::SubAgent {
            agent_id: "agent-1".into(),
            title: "Search the tests".into(),
            status: StepStatus::Pending,
            call: None,
            native_item_id: None,
            native_status: Some("pendingInit".into()),
        },
        Event::SubAgent {
            agent_id: "agent-2".into(),
            title: "Say hi".into(),
            status: StepStatus::Completed,
            call: Some(ToolCall {
                message_id: Some("msg-2".into()),
                name: "Task".into(),
                input: json!({"description": "Say hi", "prompt": "Say hi in one word."}),
                output: Some("Hi".into()),
                outcome: None,
            }),
            native_item_id: Some("agent-2".into()),
            native_status: None,
        },
        Event::SubAgentEvent {
            agent_id: "agent-2".into(),
            event: Box::new(Event::Message {
                message_id: "msg-3".into(),
                text: "Hi".into(),
            }),
        },
        Event::SubAgentEvent {
            agent_id: "agent-2".into(),
            event: Box::new(Event::SubAgentEvent {
                agent_id: "agent-3".into(),
                event: Box::new(Event::Thinking {
                    text: "Nested.".into(),
                    message_id: None,
                }),
            }),
        },
        Event::TurnEnded {
            reason: EndReason::Completed,
            error: None,
        },
        Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some("the CLI exited with status 1".into()),
        },
        Event::Raw {
            source: "claude".into(),
            value: json!({"type": "system", "subtype": "hook_started", "n": [1, 2]}),
        },
    ]
}

/// The variant's `type` on the wire.
fn type_of(event: &Event) -> String {
    serde_json::to_value(event).unwrap()["type"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn every_event_round_trips_and_fits_the_schema() {
    let validator = validator();
    let examples = examples();

    let covered: std::collections::BTreeSet<String> = examples.iter().map(type_of).collect();
    let expected = [
        "turn_started",
        "message_delta",
        "message",
        "thinking",
        "message_info",
        "user_message",
        "tool_step",
        "approval_requested",
        "question_asked",
        "status",
        "usage",
        "context_size",
        "compacted",
        "sub_agent",
        "sub_agent_event",
        "turn_ended",
        "raw",
    ];
    assert_eq!(
        covered,
        expected.iter().map(|t| t.to_string()).collect(),
        "the examples should cover every variant"
    );

    for event in &examples {
        let encoded = serde_json::to_value(event).unwrap();
        let problems: Vec<String> = validator
            .iter_errors(&encoded)
            .map(|error| error.to_string())
            .collect();
        assert!(
            problems.is_empty(),
            "{encoded} breaks the schema: {problems:?}"
        );
        let decoded: Event = serde_json::from_value(encoded.clone())
            .unwrap_or_else(|error| panic!("{encoded} should decode: {error}"));
        assert_eq!(&decoded, event, "{encoded} should round-trip");
    }
}

#[test]
fn the_wire_format_is_snake_case_with_null_for_absent_options() {
    let event = Event::ToolStep {
        step_id: "step-1".into(),
        kind: ToolKind::Read,
        title: "Read a file".into(),
        status: StepStatus::Failed,
        detail: None,
        files_changed: vec![FileChange {
            path: "a.rs".into(),
            kind: FileChangeKind::Renamed,
        }],
        call: None,
    };
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        json!({
            "type": "tool_step",
            "step_id": "step-1",
            "kind": "read",
            "title": "Read a file",
            "status": "failed",
            "detail": null,
            "files_changed": [{"path": "a.rs", "kind": "renamed"}],
            "call": null,
        })
    );
    let approval = ApprovalOption {
        option_id: "o".into(),
        label: "l".into(),
        kind: ApprovalKind::AllowAlways,
    };
    assert_eq!(
        serde_json::to_value(&approval).unwrap()["kind"],
        "allow_always"
    );
}

#[test]
fn the_schema_rejects_what_is_not_an_event() {
    let validator = validator();
    let wrong = [
        json!({"type": "turn_paused", "turn_id": "turn-1"}),
        json!({"type": "message", "message_id": "msg-1"}),
        json!({"type": "tool_step", "step_id": "s", "kind": "teleport", "title": "t",
               "status": "running", "detail": null, "files_changed": []}),
        json!({"type": "turn_started", "turn_id": "turn-1", "extra": true}),
        json!({"type": "usage", "input_tokens": -1, "output_tokens": 0,
               "cache_read_tokens": 0, "cache_write_tokens": 0, "cost_usd": null}),
        json!({"turn_id": "turn-1"}),
        json!({"type": "context_size", "used_tokens": 10}),
        json!({"type": "tool_step", "step_id": "s", "kind": "read", "title": "t",
               "status": "running", "detail": null, "files_changed": [],
               "call": {"message_id": null, "input": {}, "output": null, "outcome": null}}),
        json!({"type": "message_info", "message_id": "m", "model": null,
               "usage": {"input_tokens": 1, "output_tokens": 1, "cache_read_tokens": 0}}),
        json!({"type": "sub_agent_event", "agent_id": "a",
               "event": {"type": "message", "message_id": "m"}}),
        json!({"type": "turn_started", "turn_id": "turn-1", "session_id": null,
               "agent": {"version": "1"}}),
    ];
    for event in wrong {
        assert!(
            !validator.is_valid(&event),
            "{event} should break the schema"
        );
    }
}

#[test]
fn the_page_types_are_current() {
    let path = root().join("page-types/events.ts");
    let fresh = eevee::events::page_types();
    if std::env::var_os("EEVEE_WRITE_PAGE_TYPES").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &fresh).unwrap();
    }
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        current == fresh,
        "page-types/events.ts is stale; run `EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events`"
    );
}
