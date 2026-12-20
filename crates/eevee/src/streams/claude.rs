//! Claude Code's `stream-json` (with `--verbose`, and `--include-partial-messages` when asked)
//! read into events.
//!
//! - `system`/`init` starts a turn and names the session and Claude Code's version;
//!   `system`/`status` `compacting` is a status, and `system`/`compact_boundary` a compaction,
//!   naming the session and the boundary's `uuid`, as the source keys it.
//! - `assistant` lines hold one content block each once it ends: text (a [`Event::Message`],
//!   whose text is every text block of that message so far, a blank line between blocks),
//!   thinking, or a tool call. A `Task` or `Agent` call is a subagent. The message's model and
//!   usage, which each line repeats, are an [`Event::MessageInfo`].
//! - `user` lines hold tool results, which complete or fail the call's step with its output. A
//!   `Write`, `Edit`, or `NotebookEdit` whose result says it isn't an error (`is_error: false`)
//!   changed its file, as the source reads it: a modification, since Claude doesn't say whether
//!   `Write` created the file.
//! - `stream_event` lines, with partial messages, carry a message's text as it is written, a
//!   blank line before each text block after the first, as the finished message has.
//! - `result` is the run's answer, structured answer, usage, and end.
//!
//! A line with a `parent_tool_use_id` belongs to the subagent that call launched: its
//! `assistant` and `user` lines are read the same way, a `user` line's text being the task the
//! subagent was given ([`Event::UserMessage`]), and each event is wrapped in an
//! [`Event::SubAgentEvent`]. Anything else this reader doesn't use is kept as [`Event::Raw`].

use std::collections::HashMap;

use serde_json::Value;

use super::{Finished, Stream, result_text};
use crate::events::{
    AgentInfo, EndReason, Event, FileChange, FileChangeKind, StepStatus, TokenCounts, ToolCall,
    ToolKind,
};
use crate::once::Usage;

const SOURCE: &str = "claude";
/// Claude Code's name in transcripts.
pub(crate) const AGENT: &str = "claude-code";

#[derive(Default)]
pub(crate) struct ClaudeStream {
    turns: u32,
    session_id: Option<String>,
    /// The message partial messages are streaming now.
    streaming: Option<String>,
    /// The content block the streaming message's last text came in, once one has: a new text
    /// block's text streams after a blank line, as the finished message joins its blocks.
    streamed_block: Option<Option<u64>>,
    /// Messages that came without an id, numbered.
    unnamed: u32,
    /// Each message's text so far, by id.
    texts: HashMap<String, String>,
    /// Each tool call's step: whether it's a subagent, its kind, its title, and the call.
    calls: HashMap<String, Call>,
    finished: Option<Finished>,
}

struct Call {
    subagent: bool,
    kind: ToolKind,
    title: String,
    call: ToolCall,
}

impl ClaudeStream {
    pub(crate) fn new() -> ClaudeStream {
        ClaudeStream::default()
    }

    fn next_unnamed(&mut self) -> String {
        self.unnamed += 1;
        format!("message-{}", self.unnamed)
    }

    /// The message an `assistant` line belongs to: its own id, else the one streaming now (in
    /// the main conversation), else a new name.
    fn message_id(&mut self, line: &Value, subagent: bool) -> String {
        match (line["message"]["id"].as_str(), &self.streaming) {
            (Some(id), _) => id.to_string(),
            (None, Some(id)) if !subagent => id.clone(),
            _ => self.next_unnamed(),
        }
    }

    fn assistant(&mut self, line: &Value, subagent: bool) -> Vec<Event> {
        let id = self.message_id(line, subagent);
        let message = &line["message"];
        let mut events = Vec::new();
        let model = message["model"].as_str().map(str::to_string);
        let usage = message["usage"].is_object().then(|| {
            let count = |key: &str| message["usage"][key].as_u64().unwrap_or(0);
            TokenCounts {
                input_tokens: count("input_tokens"),
                output_tokens: count("output_tokens"),
                cache_read_tokens: count("cache_read_input_tokens"),
                cache_write_tokens: count("cache_creation_input_tokens"),
            }
        });
        if model.is_some() || usage.is_some() {
            events.push(Event::MessageInfo {
                message_id: id.clone(),
                model,
                usage,
            });
        }
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    let text = self.texts.entry(id.clone()).or_default();
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(block["text"].as_str().unwrap_or_default());
                    events.push(Event::Message {
                        message_id: id.clone(),
                        text: text.clone(),
                    });
                }
                Some("thinking") => events.push(Event::Thinking {
                    text: block["thinking"].as_str().unwrap_or_default().to_string(),
                    message_id: Some(id.clone()),
                }),
                Some("tool_use") => {
                    let step = block["id"].as_str().unwrap_or_default().to_string();
                    let name = block["name"].as_str().unwrap_or_default();
                    let call = call(name, &block["input"], &id);
                    events.push(step_event(&step, &call, StepStatus::Running));
                    self.calls.insert(step, call);
                }
                _ => events.push(raw(block.clone())),
            }
        }
        events
    }

    fn user(&mut self, line: &Value, subagent: bool) -> Vec<Event> {
        let mut events = Vec::new();
        for block in line["message"]["content"].as_array().into_iter().flatten() {
            let id = block["tool_use_id"].as_str();
            match (
                block["type"].as_str(),
                id.and_then(|id| self.calls.get_mut(id)),
            ) {
                (Some("tool_result"), Some(call)) => {
                    let status = if block["is_error"] == Value::Bool(true) {
                        StepStatus::Failed
                    } else {
                        StepStatus::Completed
                    };
                    call.call.output = Some(result_text(&block["content"]));
                    let path = match call.call.name.as_str() {
                        "Write" | "Edit" => call.call.input["file_path"].as_str(),
                        "NotebookEdit" => call.call.input["notebook_path"].as_str(),
                        _ => None,
                    };
                    let changed = match path {
                        Some(path) if block["is_error"] == Value::Bool(false) => vec![FileChange {
                            path: path.to_string(),
                            kind: FileChangeKind::Modified,
                        }],
                        _ => Vec::new(),
                    };
                    let mut event = step_event(id.unwrap_or_default(), call, status);
                    if let Event::ToolStep { files_changed, .. } = &mut event {
                        *files_changed = changed;
                    }
                    events.push(event);
                }
                (Some("text"), _) if subagent => events.push(Event::UserMessage {
                    text: block["text"].as_str().unwrap_or_default().to_string(),
                }),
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
                self.streamed_block = None;
                Vec::new()
            }
            Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                let id = match &self.streaming {
                    Some(id) => id.clone(),
                    None => {
                        let id = self.next_unnamed();
                        self.streaming = Some(id.clone());
                        self.streamed_block = None;
                        id
                    }
                };
                let block = event["index"].as_u64();
                let mut text = match self.streamed_block.replace(block) {
                    Some(last) if last != block => "\n\n".to_string(),
                    _ => String::new(),
                };
                text.push_str(event["delta"]["text"].as_str().unwrap_or_default());
                vec![Event::MessageDelta {
                    message_id: id,
                    text,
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
        if let Some(parent) = line["parent_tool_use_id"].as_str() {
            let events = match line["type"].as_str() {
                Some("assistant") => self.assistant(&line, true),
                Some("user") => self.user(&line, true),
                _ => vec![raw(line.clone())],
            };
            return events
                .into_iter()
                .map(|event| Event::SubAgentEvent {
                    agent_id: parent.to_string(),
                    event: Box::new(event),
                })
                .collect();
        }
        // A parent that isn't a call id can't name a subagent: the line is kept as it is.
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
                    session_id: self.session_id.clone(),
                    agent: Some(AgentInfo {
                        name: AGENT.into(),
                        version: line["claude_code_version"].as_str().map(str::to_string),
                    }),
                }]
            }
            (Some("system"), Some("status")) if line["status"] == "compacting" => {
                vec![Event::Status {
                    text: "compacting".into(),
                }]
            }
            (Some("system"), Some("compact_boundary")) => vec![Event::Compacted {
                summary: None,
                native_id: line["session_id"].as_str().map(str::to_string),
                boundary_id: line["uuid"].as_str().map(str::to_string),
            }],
            (Some("assistant"), _) => self.assistant(&line, false),
            (Some("user"), _) => self.user(&line, false),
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

/// `value` kept as Claude Code wrote it.
pub(crate) fn raw(value: Value) -> Event {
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
            call: Some(call.call.clone()),
            native_item_id: Some(id.to_string()),
            native_status: None,
        }
    } else {
        Event::ToolStep {
            step_id: id.to_string(),
            kind: call.kind,
            title: call.title.clone(),
            status,
            detail: None,
            files_changed: Vec::new(),
            call: Some(call.call.clone()),
        }
    }
}

/// The title a call to the tool `name` with `input` has as a step, such as `Write notes.txt`.
pub(crate) fn tool_title(name: &str, input: &Value) -> String {
    call(name, input, "").title
}

/// A tool call's kind, title, and call, from Claude Code's tool name and input and the message
/// that made it.
fn call(name: &str, input: &Value, message_id: &str) -> Call {
    let text = |key: &str| input[key].as_str().map(str::to_string);
    let made = ToolCall {
        message_id: Some(message_id.to_string()),
        name: name.to_string(),
        input: input.clone(),
        output: None,
        outcome: None,
    };
    let (kind, subject) = match name {
        "Bash" | "PowerShell" => {
            return Call {
                subagent: false,
                kind: ToolKind::Execute,
                title: text("command").unwrap_or_else(|| name.to_string()),
                call: made,
            };
        }
        "Task" | "Agent" => {
            return Call {
                subagent: true,
                kind: ToolKind::Other,
                title: text("description").unwrap_or_else(|| name.to_string()),
                call: made,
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
        call: made,
    }
}
