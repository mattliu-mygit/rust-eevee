//! Cursor's `agent` `stream-json` read into events.
//!
//! - `system`/`init` starts a turn and names the session. `user` echoes the prompt, which says
//!   nothing new, so it gives no event.
//! - `thinking` comes as `delta`s whose text joins into one [`Event::Thinking`] at `completed`
//!   (or before the next line of another kind).
//! - `assistant` lines are messages, each whole, numbered in order (`message-1`, …); a message
//!   of several text blocks has one per line.
//! - `tool_call` lines carry one `<kind>ToolCall` each, with its `args`, and once `completed`
//!   its `result`: a step that is running when `started`, and completed when its result says
//!   `success`, else failed. The kind says what the step is (a read, a search, an edit, a shell
//!   command, a web search, a plan, or something else) and its arguments its title. Its call is
//!   named by the kind, with the `args` as input, and once completed the result's `success`
//!   content as output (else the result's JSON).
//! - `result` is the run's answer, its usage (whose input count leaves out cache reads already),
//!   and its end: failed when `is_error`, with its text as the error.
//!
//! Anything else is kept as [`Event::Raw`].

use serde_json::Value;

use super::{Finished, Stream, result_text};
use crate::events::{
    AgentInfo, EndReason, Event, FileChange, FileChangeKind, StepStatus, ToolCall, ToolKind,
};
use crate::once::Usage;

const SOURCE: &str = "cursor";
/// Cursor's `agent` name in transcripts.
const AGENT: &str = "cursor-agent";

/// The arguments a step's title comes from, first found first: what a search looks for comes
/// before the folder it looks in.
const TITLE_ARGS: [&str; 7] = [
    "command",
    "pattern",
    "globPattern",
    "searchTerm",
    "query",
    "url",
    "path",
];

#[derive(Default)]
pub(crate) struct CursorStream {
    turns: u32,
    messages: u32,
    session_id: Option<String>,
    /// Thinking deltas not yet sent.
    thinking: Option<String>,
    finished: Option<Finished>,
}

impl CursorStream {
    pub(crate) fn new() -> CursorStream {
        CursorStream::default()
    }

    fn thought(&mut self) -> Option<Event> {
        self.thinking.take().map(|text| Event::Thinking {
            text,
            message_id: None,
        })
    }

    fn tool_call(&mut self, line: &Value, completed: bool) -> Vec<Event> {
        let Some((key, call)) = line["tool_call"]
            .as_object()
            .and_then(|calls| calls.iter().find(|(key, _)| key.ends_with("ToolCall")))
        else {
            return vec![raw(line.clone())];
        };
        let name = key.strip_suffix("ToolCall").unwrap_or(key);
        let args = &call["args"];
        let text = |key: &str| args[key].as_str().filter(|t| !t.is_empty());
        let kind = match name {
            "read" | "readLints" | "readTodos" => ToolKind::Read,
            "grep" | "semSearch" | "glob" | "ls" => ToolKind::Search,
            "edit" | "write" | "delete" => ToolKind::Edit,
            "shell" | "writeShellStdin" | "await" => ToolKind::Execute,
            "webSearch" | "webFetch" | "fetch" => ToolKind::Fetch,
            "updateTodos" | "createPlan" | "createGoal" | "updateGoal" => ToolKind::Think,
            _ => ToolKind::Other,
        };
        let title = match name {
            "mcp" => format!(
                "mcp__{}__{}",
                text("providerIdentifier").unwrap_or_default(),
                text("toolName").unwrap_or_default()
            ),
            _ => TITLE_ARGS
                .iter()
                .find_map(|key| text(key))
                .unwrap_or(name)
                .to_string(),
        };
        let files_changed = match (name, text("path")) {
            ("edit" | "write", Some(path)) => vec![FileChange {
                path: path.to_string(),
                kind: FileChangeKind::Modified,
            }],
            ("delete", Some(path)) => vec![FileChange {
                path: path.to_string(),
                kind: FileChangeKind::Deleted,
            }],
            _ => Vec::new(),
        };
        let status = if !completed {
            StepStatus::Running
        } else if call["result"]["success"].is_null() {
            StepStatus::Failed
        } else {
            StepStatus::Completed
        };
        let result = &call["result"];
        let output = completed.then(|| match &result["success"]["content"] {
            Value::String(text) => text.clone(),
            _ => result_text(result),
        });
        vec![Event::ToolStep {
            step_id: line["call_id"].as_str().unwrap_or_default().to_string(),
            kind,
            title,
            status,
            detail: None,
            files_changed,
            call: Some(ToolCall {
                message_id: None,
                name: name.to_string(),
                input: args.clone(),
                output,
                outcome: None,
            }),
        }]
    }

    fn result(&mut self, line: &Value) -> Vec<Event> {
        let count = |key: &str| line["usage"][key].as_u64().unwrap_or(0);
        let usage = line["usage"].is_object().then(|| Usage {
            input_tokens: count("inputTokens"),
            output_tokens: count("outputTokens"),
            cache_read_tokens: count("cacheReadTokens"),
            cache_write_tokens: count("cacheWriteTokens"),
            cost_usd: None,
        });
        let answer = line["result"].as_str().unwrap_or_default().to_string();
        let failed = line["is_error"] == Value::Bool(true)
            || line["subtype"].as_str().is_some_and(|s| s != "success");
        let (end, error) = if failed {
            let error = Some(answer.trim())
                .filter(|text| !text.is_empty())
                .or(line["subtype"].as_str())
                .unwrap_or("failed")
                .to_string();
            (EndReason::Failed, Some(error))
        } else {
            (EndReason::Completed, None)
        };
        let mut events = Vec::new();
        if let Some(usage) = &usage {
            events.push(Event::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                cost_usd: None,
            });
        }
        events.push(Event::TurnEnded {
            reason: end,
            error: error.clone(),
        });
        self.finished = Some(Finished {
            answer,
            structured: None,
            usage,
            end,
            error,
        });
        events
    }
}

impl Stream for CursorStream {
    fn line(&mut self, text: &str) -> Vec<Event> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            return self
                .thought()
                .into_iter()
                .chain([raw(Value::String(text.to_string()))])
                .collect();
        };
        let kind = (line["type"].as_str(), line["subtype"].as_str());
        if let (Some("thinking"), Some("delta")) = kind {
            self.thinking
                .get_or_insert_with(String::new)
                .push_str(line["text"].as_str().unwrap_or_default());
            return Vec::new();
        }
        let mut events: Vec<Event> = self.thought().into_iter().collect();
        events.extend(match kind {
            (Some("thinking"), Some("completed")) => Vec::new(),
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
                        version: None,
                    }),
                }]
            }
            (Some("user"), _) => Vec::new(),
            (Some("assistant"), _) => {
                self.messages += 1;
                vec![Event::Message {
                    message_id: format!("message-{}", self.messages),
                    text: message_text(&line["message"]["content"]),
                }]
            }
            (Some("tool_call"), Some("started")) => self.tool_call(&line, false),
            (Some("tool_call"), Some("completed")) => self.tool_call(&line, true),
            (Some("result"), _) => self.result(&line),
            _ => vec![raw(line)],
        });
        events
    }

    fn session_id(&self) -> Option<String> {
        self.session_id.clone()
    }

    fn result(&self) -> Option<&Finished> {
        self.finished.as_ref()
    }

    fn exited(&mut self, _success: bool) -> Vec<Event> {
        // Thinking cut off by the end of the stream.
        self.thought().into_iter().collect()
    }
}

/// A message's text: its content when that is text, else the text of each of its blocks, one per
/// line.
fn message_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn raw(value: Value) -> Event {
    Event::Raw {
        source: SOURCE.into(),
        value,
    }
}
