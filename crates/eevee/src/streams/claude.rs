//! Claude Code's `stream-json` (with `--verbose`, and `--include-partial-messages` when asked)
//! read into events.
//!
//! - `system`/`init` starts a turn and names the session; `system`/`compact_boundary` is a
//!   compaction.
//! - `assistant` lines hold one content block each once it ends: text (a [`Event::Message`],
//!   whose text is every text block of that message so far), thinking, or a tool call. A `Task`
//!   or `Agent` call is a subagent.
//! - `user` lines hold tool results, which complete or fail the call's step.
//! - `stream_event` lines, with partial messages, carry a message's text as it is written.
//! - `result` is the run's answer, structured answer, usage, and end.
//!
//! A line with a `parent_tool_use_id` belongs to a subagent and is kept as [`Event::Raw`], as is
//! anything else this reader doesn't use.

use std::collections::HashMap;

use serde_json::Value;

use super::{Finished, Stream};
use crate::events::{EndReason, Event, StepStatus, ToolKind};
use crate::once::Usage;

const SOURCE: &str = "claude";

#[derive(Default)]
pub(crate) struct ClaudeStream {
    turns: u32,
    session_id: Option<String>,
    /// The message partial messages are streaming now.
    streaming: Option<String>,
    /// Messages that came without an id, numbered.
    unnamed: u32,
    /// Each message's text so far, by id.
    texts: HashMap<String, String>,
    /// Each tool call's step: whether it's a subagent, its kind, and its title.
    calls: HashMap<String, Call>,
    finished: Option<Finished>,
}

struct Call {
    subagent: bool,
    kind: ToolKind,
    title: String,
}

impl ClaudeStream {
    pub(crate) fn new() -> ClaudeStream {
        ClaudeStream::default()
    }

    fn next_unnamed(&mut self) -> String {
        self.unnamed += 1;
        format!("message-{}", self.unnamed)
    }

    /// The message an `assistant` line belongs to: its own id, else the one streaming now, else
    /// a new name.
    fn message_id(&mut self, line: &Value) -> String {
        match line["message"]["id"].as_str() {
            Some(id) => id.to_string(),
            None => match &self.streaming {
                Some(id) => id.clone(),
                None => self.next_unnamed(),
            },
        }
    }

    fn assistant(&mut self, line: &Value) -> Vec<Event> {
        let id = self.message_id(line);
        let mut events = Vec::new();
        for block in line["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    let text = self.texts.entry(id.clone()).or_default();
                    text.push_str(block["text"].as_str().unwrap_or_default());
                    events.push(Event::Message {
                        message_id: id.clone(),
                        text: text.clone(),
                    });
                }
                Some("thinking") => events.push(Event::Thinking {
                    text: block["thinking"].as_str().unwrap_or_default().to_string(),
                }),
                Some("tool_use") => {
                    let step = block["id"].as_str().unwrap_or_default().to_string();
                    let name = block["name"].as_str().unwrap_or_default();
                    let call = call(name, &block["input"]);
                    events.push(step_event(&step, &call, StepStatus::Running));
                    self.calls.insert(step, call);
                }
                _ => events.push(raw(block.clone())),
            }
        }
        events
    }

    fn user(&mut self, line: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        for block in line["message"]["content"].as_array().into_iter().flatten() {
            let id = block["tool_use_id"].as_str();
            match (block["type"].as_str(), id.and_then(|id| self.calls.get(id))) {
                (Some("tool_result"), Some(call)) => {
                    let status = if block["is_error"] == Value::Bool(true) {
                        StepStatus::Failed
                    } else {
                        StepStatus::Completed
                    };
                    events.push(step_event(id.unwrap_or_default(), call, status));
                }
                _ => events.push(raw(block.clone())),
            }
        }
        events
    }

    fn stream_event(&mut self, line: &Value) -> Vec<Event> {
        let event = &line["event"];
        match event["type"].as_str() {
            Some("message_start") => {
                let id = match event["message"]["id"].as_str() {
                    Some(id) => id.to_string(),
                    None => self.next_unnamed(),
                };
                self.streaming = Some(id);
                Vec::new()
            }
            Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                let id = match &self.streaming {
                    Some(id) => id.clone(),
                    None => {
                        let id = self.next_unnamed();
                        self.streaming = Some(id.clone());
                        id
                    }
                };
                vec![Event::MessageDelta {
                    message_id: id,
                    text: event["delta"]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                }]
            }
            _ => vec![raw(line.clone())],
        }
    }

    fn result(&mut self, line: &Value) -> Vec<Event> {
        if let Some(id) = line["session_id"].as_str()
            && self.session_id.is_none()
        {
            self.session_id = Some(id.to_string());
        }
        let count = |key: &str| line["usage"][key].as_u64().unwrap_or(0);
        let usage = line["usage"].is_object().then(|| Usage {
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            cache_read_tokens: count("cache_read_input_tokens"),
            cache_write_tokens: count("cache_creation_input_tokens"),
            cost_usd: line["total_cost_usd"].as_f64(),
        });
        let answer = line["result"].as_str().unwrap_or_default().to_string();
        let succeeded = line["subtype"] == "success" && line["is_error"] != Value::Bool(true);
        let error = (!succeeded).then(|| {
            let subtype = line["subtype"].as_str().unwrap_or("error");
            if answer.is_empty() {
                subtype.to_string()
            } else {
                format!("{subtype}: {answer}")
            }
        });
        let end = if succeeded {
            EndReason::Completed
        } else {
            EndReason::Failed
        };
        let mut events = Vec::new();
        if let Some(usage) = &usage {
            events.push(Event::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                cost_usd: usage.cost_usd,
            });
        }
        events.push(Event::TurnEnded {
            reason: end,
            error: error.clone(),
        });
        self.finished = Some(Finished {
            answer,
            structured: line
                .get("structured_output")
                .filter(|value| !value.is_null())
                .cloned(),
            usage,
            end,
            error,
        });
        events
    }
}

impl Stream for ClaudeStream {
    fn line(&mut self, text: &str) -> Vec<Event> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            return vec![raw(Value::String(text.to_string()))];
        };
        if !line["parent_tool_use_id"].is_null() {
            return vec![raw(line)];
        }
        match (line["type"].as_str(), line["subtype"].as_str()) {
            (Some("system"), Some("init")) => {
                if let Some(id) = line["session_id"].as_str() {
                    self.session_id = Some(id.to_string());
                }
                self.turns += 1;
                vec![Event::TurnStarted {
                    turn_id: format!("turn-{}", self.turns),
                }]
            }
            (Some("system"), Some("compact_boundary")) => vec![Event::Compacted { summary: None }],
            (Some("assistant"), _) => self.assistant(&line),
            (Some("user"), _) => self.user(&line),
            (Some("stream_event"), _) => self.stream_event(&line),
            (Some("result"), _) => self.result(&line),
            _ => vec![raw(line)],
        }
    }

    fn session_id(&self) -> Option<String> {
        self.session_id.clone()
    }

    fn result(&self) -> Option<&Finished> {
        self.finished.as_ref()
    }
}

fn raw(value: Value) -> Event {
    Event::Raw {
        source: SOURCE.into(),
        value,
    }
}

fn step_event(id: &str, call: &Call, status: StepStatus) -> Event {
    if call.subagent {
        Event::SubAgent {
            agent_id: id.to_string(),
            title: call.title.clone(),
            status,
        }
    } else {
        Event::ToolStep {
            step_id: id.to_string(),
            kind: call.kind,
            title: call.title.clone(),
            status,
            detail: None,
            files_changed: Vec::new(),
        }
    }
}

/// A tool call's kind and title, from Claude Code's tool name and input.
fn call(name: &str, input: &Value) -> Call {
    let text = |key: &str| input[key].as_str().map(str::to_string);
    let (kind, subject) = match name {
        "Bash" | "PowerShell" => {
            return Call {
                subagent: false,
                kind: ToolKind::Execute,
                title: text("command").unwrap_or_else(|| name.to_string()),
            };
        }
        "Task" | "Agent" => {
            return Call {
                subagent: true,
                kind: ToolKind::Other,
                title: text("description").unwrap_or_else(|| name.to_string()),
            };
        }
        "Read" => (ToolKind::Read, text("file_path")),
        "NotebookRead" => (ToolKind::Read, text("notebook_path")),
        "Edit" | "MultiEdit" | "Write" => (ToolKind::Edit, text("file_path")),
        "NotebookEdit" => (ToolKind::Edit, text("notebook_path")),
        "Grep" | "Glob" => (ToolKind::Search, text("pattern")),
        "LS" => (ToolKind::Search, text("path")),
        "WebFetch" => (ToolKind::Fetch, text("url")),
        "WebSearch" => (ToolKind::Fetch, text("query")),
        "TodoWrite" | "ExitPlanMode" => (ToolKind::Think, None),
        _ => (ToolKind::Other, None),
    };
    Call {
        subagent: false,
        kind,
        title: match subject {
            Some(subject) => format!("{name} {subject}"),
            None => name.to_string(),
        },
    }
}
