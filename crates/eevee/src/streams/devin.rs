//! Devin's run read into events. `devin -p` prints only its answer, so its events come from the
//! session it exports (`--export`, ATIF), read once the CLI exits:
//!
//! - The run's turn is the steps after the export's last `user` step (a resumed session's export
//!   holds the turns before it too); `system` steps are Devin's own prompt and are left out.
//! - Each `agent` step is one message (`step-<id>`): its model and counts, its reasoning as
//!   thinking, its text, and each of its tool calls a step, completed with the result its
//!   observation holds, or failed when it has none or Devin rejected the call.
//! - The turn's usage is its agent steps' counts: ATIF's `prompt_tokens` counts cache reads
//!   (`cached_tokens`) and writes (`extra.cache_creation_input_tokens`), which eevee's input
//!   doesn't. Devin reports its cost in its own units (ACUs), not dollars.
//! - The session id, and Devin's name and version, are the export's.
//!
//! What Devin prints is kept as the raw transcript and, unless the run's prompt names an answer
//! file, is the answer. Any other step is kept as [`Event::Raw`].

use std::path::PathBuf;

use serde_json::Value;

use super::{Finished, Stream};
use crate::events::{
    AgentInfo, EndReason, Event, FileChange, FileChangeKind, StepStatus, TokenCounts, ToolCall,
    ToolKind,
};
use crate::once::Usage;

const SOURCE: &str = "devin";

/// How a tool result Devin refused starts.
const REJECTED: [&str; 3] = [
    "Tool execution was rejected",
    "Unknown tool",
    "Permission denied",
];

pub(crate) struct DevinStream {
    /// The file `--export` names.
    export: PathBuf,
    /// Whether what Devin prints is the answer, rather than a file its prompt names.
    answer_printed: bool,
    printed: String,
    session_id: Option<String>,
    finished: Option<Finished>,
}

impl DevinStream {
    pub(crate) fn new(export: PathBuf, answer_printed: bool) -> DevinStream {
        DevinStream {
            export,
            answer_printed,
            printed: String::new(),
            session_id: None,
            finished: None,
        }
    }
}

impl Stream for DevinStream {
    fn line(&mut self, line: &str) -> Vec<Event> {
        self.printed.push_str(line);
        self.printed.push('\n');
        Vec::new()
    }

    fn exited(&mut self, success: bool) -> Vec<Event> {
        let export: Option<Value> = std::fs::read_to_string(&self.export)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        self.session_id = export
            .as_ref()
            .and_then(|e| e["session_id"].as_str())
            .map(str::to_string);
        let agent = export.as_ref().and_then(|e| {
            Some(AgentInfo {
                name: e["agent"]["name"].as_str()?.to_string(),
                version: e["agent"]["version"].as_str().map(str::to_string),
            })
        });
        let mut events = vec![Event::TurnStarted {
            turn_id: "turn-1".into(),
            session_id: self.session_id.clone(),
            agent,
        }];
        let usage = export.as_ref().and_then(|e| turn(e, &mut events));
        if let Some(usage) = &usage {
            events.push(Event::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                cost_usd: None,
            });
        }
        let end = if success {
            EndReason::Completed
        } else {
            EndReason::Failed
        };
        events.push(Event::TurnEnded {
            reason: end,
            error: None,
        });
        let answer = if self.answer_printed {
            self.printed.trim().to_string()
        } else {
            String::new()
        };
        self.finished = Some(Finished {
            answer,
            structured: None,
            usage,
            end,
            error: None,
        });
        events
    }

    fn session_id(&self) -> Option<String> {
        self.session_id.clone()
    }

    fn result(&self) -> Option<&Finished> {
        self.finished.as_ref()
    }
}

/// Adds the export's last turn's events to `events`, and returns its usage, when its steps
/// report any.
fn turn(export: &Value, events: &mut Vec<Event>) -> Option<Usage> {
    let steps = export["steps"].as_array()?;
    let start = steps
        .iter()
        .rposition(|step| step["source"] == "user")
        .map_or(0, |at| at + 1);
    let mut usage: Option<Usage> = None;
    for step in &steps[start..] {
        match step["source"].as_str() {
            Some("system") => {}
            Some("agent") => {
                let counts = step
                    .get("metrics")
                    .filter(|m| m.is_object())
                    .map(|metrics| {
                        let count = |value: &Value| value.as_u64().unwrap_or(0);
                        let prompt = count(&metrics["prompt_tokens"]);
                        let cached = count(&metrics["cached_tokens"]);
                        let written = count(&metrics["extra"]["cache_creation_input_tokens"]);
                        TokenCounts {
                            input_tokens: prompt.saturating_sub(cached.saturating_add(written)),
                            output_tokens: count(&metrics["completion_tokens"]),
                            cache_read_tokens: cached,
                            cache_write_tokens: written,
                        }
                    });
                if let Some(counts) = &counts {
                    let total = usage.get_or_insert(Usage {
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        cost_usd: None,
                    });
                    total.input_tokens = total.input_tokens.saturating_add(counts.input_tokens);
                    total.output_tokens = total.output_tokens.saturating_add(counts.output_tokens);
                    total.cache_read_tokens = total
                        .cache_read_tokens
                        .saturating_add(counts.cache_read_tokens);
                    total.cache_write_tokens = total
                        .cache_write_tokens
                        .saturating_add(counts.cache_write_tokens);
                }
                agent_step(step, counts, events);
            }
            _ => events.push(Event::Raw {
                source: SOURCE.into(),
                value: step.clone(),
            }),
        }
    }
    usage
}

fn agent_step(step: &Value, usage: Option<TokenCounts>, events: &mut Vec<Event>) {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let message_id = match &step["step_id"] {
        Value::String(id) => format!("step-{id}"),
        id => format!("step-{id}"),
    };
    let model = step["model_name"].as_str().map(str::to_string);
    if model.is_some() || usage.is_some() {
        events.push(Event::MessageInfo {
            message_id: message_id.clone(),
            model,
            usage,
        });
    }
    let reasoning = text(&step["reasoning_content"]);
    if !reasoning.is_empty() {
        events.push(Event::Thinking {
            text: reasoning,
            message_id: Some(message_id.clone()),
        });
    }
    let message = text(&step["message"]);
    if !message.is_empty() {
        events.push(Event::Message {
            message_id: message_id.clone(),
            text: message,
        });
    }
    let results = step["observation"]["results"].as_array();
    for call in step["tool_calls"].as_array().into_iter().flatten() {
        let id = text(&call["tool_call_id"]);
        let found = results
            .into_iter()
            .flatten()
            .find(|result| result["source_call_id"].as_str() == Some(id.as_str()));
        let result = found.map(|result| text(&result["content"]));
        let status = match &result {
            Some(content) if !REJECTED.iter().any(|r| content.starts_with(r)) => {
                StepStatus::Completed
            }
            _ => StepStatus::Failed,
        };
        let name = text(&call["function_name"]);
        let arguments = &call["arguments"];
        let argument = |key: &str| arguments[key].as_str().map(str::to_string);
        let (kind, title) = match name.as_str() {
            "exec" => (ToolKind::Execute, argument("command")),
            "read" => (ToolKind::Read, argument("file_path")),
            "edit" | "write" => (ToolKind::Edit, argument("file_path")),
            "grep" | "find_file_by_name" => (ToolKind::Search, argument("pattern")),
            "webfetch" => (ToolKind::Fetch, argument("url")),
            "web_search" => (ToolKind::Fetch, argument("query")),
            "todo_write" => (ToolKind::Think, None),
            "mcp_call_tool" => (
                ToolKind::Other,
                Some(format!(
                    "mcp__{}__{}",
                    text(&arguments["server_name"]),
                    text(&arguments["tool_name"])
                )),
            ),
            "skill" => (
                ToolKind::Other,
                argument("skill").map(|skill| format!("skill {skill}")),
            ),
            _ => (ToolKind::Other, None),
        };
        let files_changed = match (name.as_str(), argument("file_path")) {
            ("write", Some(path)) => vec![FileChange {
                path,
                kind: if result
                    .as_deref()
                    .is_some_and(|c| c.starts_with("File created"))
                {
                    FileChangeKind::Added
                } else {
                    FileChangeKind::Modified
                },
            }],
            ("edit", Some(path)) => vec![FileChange {
                path,
                kind: FileChangeKind::Modified,
            }],
            _ => Vec::new(),
        };
        events.push(Event::ToolStep {
            step_id: id,
            kind,
            title: title.clone().unwrap_or_else(|| name.clone()),
            status,
            detail: None,
            files_changed,
            call: Some(ToolCall {
                message_id: Some(message_id.clone()),
                name,
                input: arguments.clone(),
                output: result,
                outcome: found
                    .and_then(|result| result.get("extra"))
                    .filter(|extra| !extra.is_null())
                    .cloned(),
            }),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huge_token_counts_in_an_export_saturate() {
        let dir = std::env::temp_dir().join(format!("eevee-devin-counts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let export = dir.join("export.json");
        let step = |id: u64| {
            serde_json::json!({"step_id": id, "source": "agent", "message": "hi",
                "metrics": {"prompt_tokens": u64::MAX, "completion_tokens": u64::MAX,
                            "cached_tokens": u64::MAX,
                            "extra": {"cache_creation_input_tokens": 1}}})
        };
        let doc = serde_json::json!({"session_id": "s", "agent": {"name": "devin"},
            "steps": [{"step_id": 0, "source": "user", "message": "go"}, step(1), step(2)]});
        std::fs::write(&export, doc.to_string()).unwrap();
        let events = DevinStream::new(export, true).exited(true);
        let _ = std::fs::remove_dir_all(&dir);
        let counts = events.iter().rev().find_map(|event| match event {
            Event::Usage {
                output_tokens,
                cache_read_tokens,
                ..
            } => Some((*output_tokens, *cache_read_tokens)),
            _ => None,
        });
        assert_eq!(counts, Some((u64::MAX, u64::MAX)), "{events:?}");
    }
}
