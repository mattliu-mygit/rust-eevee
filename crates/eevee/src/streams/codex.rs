//! Codex's `--json` stream read into events.
//!
//! - `thread.started` names the session; `turn.started` starts a turn.
//! - `item.started`, `item.updated`, and `item.completed` carry one item each, whole: a message
//!   (`agent_message`, once completed), reasoning (thinking), a shell command, a file change, an
//!   MCP tool call, or a web search, each a step whose status follows the item's.
//! - `turn.completed` is the turn's usage (its input count less its cache reads, which Codex
//!   counts among them) and its end; its answer is its last message.
//!   `turn.failed` ends it with its error. A top-level `error`, such as a reconnect, is status
//!   text, and the error a failed run reports when nothing later says why.
//!
//! Anything else, such as a to-do list, is kept as [`Event::Raw`].

use serde_json::Value;

use super::{Finished, Stream};
use crate::events::{EndReason, Event, FileChange, FileChangeKind, StepStatus, ToolKind};
use crate::once::Usage;

const SOURCE: &str = "codex";

#[derive(Default)]
pub(crate) struct CodexStream {
    turns: u32,
    session_id: Option<String>,
    /// The last message, the answer when the turn completes.
    last_message: Option<String>,
    /// The last top-level error, for a failed turn that names none.
    last_error: Option<String>,
    finished: Option<Finished>,
}

impl CodexStream {
    pub(crate) fn new() -> CodexStream {
        CodexStream::default()
    }

    fn item(&mut self, line: &Value, phase: &str) -> Vec<Event> {
        let item = &line["item"];
        let text = |key: &str| item[key].as_str().unwrap_or_default().to_string();
        let id = text("id");
        let completed = phase == "item.completed";
        let status = if !completed {
            StepStatus::Running
        } else if matches!(item["status"].as_str(), Some("failed" | "declined"))
            || item["exit_code"].as_i64().is_some_and(|code| code != 0)
        {
            StepStatus::Failed
        } else {
            StepStatus::Completed
        };
        let step =
            |kind: ToolKind, title: String, files_changed: Vec<FileChange>| Event::ToolStep {
                step_id: id.clone(),
                kind,
                title,
                status,
                detail: None,
                files_changed,
            };
        match item["type"].as_str() {
            Some("agent_message") if completed => {
                let message = text("text");
                self.last_message = Some(message.clone());
                vec![Event::Message {
                    message_id: id.clone(),
                    text: message,
                }]
            }
            Some("reasoning") if completed => vec![Event::Thinking { text: text("text") }],
            Some("command_execution") => vec![step(
                ToolKind::Execute,
                unwrapped(&text("command")),
                Vec::new(),
            )],
            Some("file_change") => {
                let changes: Vec<FileChange> = item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|change| FileChange {
                        path: change["path"].as_str().unwrap_or_default().to_string(),
                        kind: match change["kind"].as_str() {
                            Some("add") => FileChangeKind::Added,
                            Some("delete") => FileChangeKind::Deleted,
                            _ => FileChangeKind::Modified,
                        },
                    })
                    .collect();
                let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
                let title = format!("Edit {}", paths.join(", "));
                vec![step(ToolKind::Edit, title, changes)]
            }
            Some("mcp_tool_call") => vec![step(
                ToolKind::Other,
                format!("mcp__{}__{}", text("server"), text("tool")),
                Vec::new(),
            )],
            Some("web_search") => {
                let query = text("query");
                let title = if query.is_empty() {
                    "web search".to_string()
                } else {
                    query
                };
                vec![step(ToolKind::Fetch, title, Vec::new())]
            }
            _ => vec![raw(line.clone())],
        }
    }

    fn completed(&mut self, line: &Value) -> Vec<Event> {
        let count = |key: &str| line["usage"][key].as_u64().unwrap_or(0);
        // Codex counts its cache reads among its input tokens; eevee's input excludes them.
        let usage = line["usage"].is_object().then(|| Usage {
            input_tokens: count("input_tokens").saturating_sub(count("cached_input_tokens")),
            output_tokens: count("output_tokens"),
            cache_read_tokens: count("cached_input_tokens"),
            cache_write_tokens: count("cache_write_input_tokens"),
            cost_usd: None,
        });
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
            reason: EndReason::Completed,
            error: None,
        });
        self.finished = Some(Finished {
            answer: self.last_message.clone().unwrap_or_default(),
            structured: None,
            usage,
            end: EndReason::Completed,
            error: None,
        });
        events
    }

    fn failed(&mut self, line: &Value) -> Vec<Event> {
        let error = line["error"]["message"]
            .as_str()
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or_else(|| self.last_error.clone())
            .unwrap_or_else(|| "turn failed".into());
        self.finished = Some(Finished {
            answer: self.last_message.clone().unwrap_or_default(),
            structured: None,
            usage: None,
            end: EndReason::Failed,
            error: Some(error.clone()),
        });
        vec![Event::TurnEnded {
            reason: EndReason::Failed,
            error: Some(error),
        }]
    }
}

impl Stream for CodexStream {
    fn line(&mut self, text: &str) -> Vec<Event> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            return vec![raw(Value::String(text.to_string()))];
        };
        match line["type"].as_str() {
            Some("thread.started") => {
                match line["thread_id"].as_str() {
                    Some(id) => self.session_id = Some(id.to_string()),
                    None => return vec![raw(line)],
                }
                Vec::new()
            }
            Some("turn.started") => {
                self.turns += 1;
                vec![Event::TurnStarted {
                    turn_id: format!("turn-{}", self.turns),
                }]
            }
            Some(phase @ ("item.started" | "item.updated" | "item.completed")) => {
                let phase = phase.to_string();
                self.item(&line, &phase)
            }
            Some("turn.completed") => self.completed(&line),
            Some("turn.failed") => self.failed(&line),
            Some("error") => {
                let message = line["message"].as_str().unwrap_or_default().to_string();
                self.last_error = Some(message.clone());
                vec![Event::Status { text: message }]
            }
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

/// A shell command as the run wrote it, without the shell Codex runs it in: `cat calc.py` for
/// `/bin/zsh -lc 'cat calc.py'`.
fn unwrapped(command: &str) -> String {
    let Some((_, inner)) = command.split_once(" -lc ") else {
        return command.to_string();
    };
    let quoted = |q: char| inner.len() >= 2 && inner.starts_with(q) && inner.ends_with(q);
    if quoted('\'') {
        inner[1..inner.len() - 1].replace("'\\''", "'")
    } else if quoted('"') {
        inner[1..inner.len() - 1].replace("\\\"", "\"")
    } else {
        inner.to_string()
    }
}
