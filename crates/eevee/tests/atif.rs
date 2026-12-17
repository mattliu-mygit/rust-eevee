//! ATIF from events: each CLI's recorded stream, read into events as `run_once` reads it, gives
//! the trajectory the per-CLI converters this replaces gave, kept as golden JSON under
//! `tests/fixtures/atif/`. Devin's trajectory is its own export, kept as Devin wrote it (see
//! `once_devin.rs`).

use std::path::{Path, PathBuf};

use eevee::atif::{Prompt, from_events};
use eevee::error::Kind;
use eevee::events::{EndReason, Event};
use eevee::once::replay;
use eevee::registry::Cli;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn read(path: &str) -> String {
    std::fs::read_to_string(fixtures().join(path)).unwrap()
}

/// `raw`'s trajectory as JSON, read as `cli`'s stream.
fn trajectory(cli: Cli, prompt: &Prompt, model: &str, raw: &str) -> Value {
    let events = replay(cli, raw).unwrap();
    serde_json::to_value(from_events(prompt, model, &events)).unwrap()
}

/// Each step's source and message, in order, checking the steps are numbered from 1.
fn turns(atif: &Value) -> Vec<(String, String)> {
    atif["steps"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(index, step)| {
            assert_eq!(step["step_id"], json!(index + 1));
            let source = step["source"].as_str().unwrap().to_string();
            (source, step["message"].as_str().unwrap().to_string())
        })
        .collect()
}

fn pairs(turns: &[(&str, &str)]) -> Vec<(String, String)> {
    turns
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn each_clis_fixture_gives_the_same_trajectory_as_before() {
    let cases = [
        (
            Cli::Claude,
            "claude/tool-and-subagent.jsonl",
            Prompt {
                system: Some("Answer with one JSON object."),
                user: "Run echo hi.",
            },
            "sonnet",
            "atif/claude/tool-and-subagent.json",
        ),
        (
            Cli::Codex,
            "codex/echo.jsonl",
            Prompt {
                system: None,
                user: "Run echo hi.",
            },
            "gpt-6",
            "atif/codex/echo.json",
        ),
        (
            Cli::Cursor,
            "cursor/read.jsonl",
            Prompt {
                system: None,
                user: "Read note.txt.",
            },
            "gemini-4-neon",
            "atif/cursor/read.json",
        ),
    ];
    for (cli, stream, prompt, model, golden) in cases {
        let events = replay(cli, &read(stream)).unwrap();
        let trajectory = from_events(&prompt, model, &events);
        let written = serde_json::to_string_pretty(&trajectory).unwrap() + "\n";
        assert!(
            written == read(golden),
            "{stream} should give {golden}, but gave:\n{written}"
        );
    }
}

#[test]
fn devins_events_come_from_its_export_not_a_stream() {
    let error = replay(Cli::Devin, "{\"reply\":\"hi\"}\n").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn a_run_cut_off_mid_thought_keeps_its_last_thinking() {
    let prompt = Prompt {
        system: None,
        user: "Draft a reply.",
    };
    let cursor = [
        json!({"type": "system", "subtype": "init", "session_id": "s1"}),
        json!({"type": "thinking", "subtype": "delta", "text": "Reading the note"}),
    ]
    .map(|event| event.to_string())
    .join("\n");
    let codex = json!({"type": "item.completed",
                       "item": {"type": "reasoning", "text": "Reading the note"}})
    .to_string();
    for atif in [
        trajectory(Cli::Cursor, &prompt, "m", &cursor),
        trajectory(Cli::Codex, &prompt, "m", &codex),
    ] {
        let last = atif["steps"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (&last["source"], &last["reasoning_content"]),
            (&json!("agent"), &json!("Reading the note"))
        );
    }
}

#[test]
fn a_failed_turn_says_why() {
    let prompt = Prompt {
        system: None,
        user: "Hi",
    };
    let atif = trajectory(Cli::Codex, &prompt, "m", &read("codex/failed.jsonl"));
    assert_eq!(
        turns(&atif),
        pairs(&[
            ("user", "Hi"),
            ("system", "Reconnecting... 1/5"),
            (
                "system",
                "The turn failed: stream disconnected before completion"
            ),
        ])
    );

    // An interrupted turn says so too; a completed one adds nothing.
    let events = [
        Event::TurnEnded {
            reason: EndReason::Interrupted,
            error: Some("cancelled".into()),
        },
        Event::TurnEnded {
            reason: EndReason::Completed,
            error: None,
        },
    ];
    let atif = serde_json::to_value(from_events(&prompt, "m", &events)).unwrap();
    assert_eq!(
        turns(&atif),
        pairs(&[
            ("user", "Hi"),
            ("system", "The turn was interrupted: cancelled")
        ])
    );
}

#[test]
fn output_that_isnt_a_stream_still_gives_the_prompt() {
    let prompt = Prompt {
        system: None,
        user: "Hi",
    };
    for (cli, raw) in [
        (Cli::Claude, "not json\n"),
        (Cli::Cursor, ""),
        (Cli::Codex, "Reading prompt from stdin...\n"),
    ] {
        let atif = trajectory(cli, &prompt, "m", raw);
        assert_eq!(turns(&atif), pairs(&[("user", "Hi")]));
        assert_eq!(atif["agent"]["name"], "unknown");
    }
}
