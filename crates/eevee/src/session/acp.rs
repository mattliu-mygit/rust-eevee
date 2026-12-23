//! The Agent Client Protocol (ACP) as a session speaks it: JSON-RPC 2.0, one JSON object per
//! line on the agent's stdin and stdout. This file parses messages, reads the modes a session
//! offers, turns `session/update`s into events, and builds the answers to the requests the user
//! answers. [`super`] drives the agent with them.
//!
//! The messages, as `devin acp` sends them (→ client to agent, ← agent to client):
//!
//! ```text
//! → initialize {protocolVersion: 1, clientCapabilities}   ← {agentCapabilities: {loadSession},
//!                                                             authMethods, agentInfo}
//! → session/new {cwd, mcpServers}                         ← {sessionId, modes, configOptions}
//! → session/load {sessionId, cwd, mcpServers}             ← {modes?, configOptions?}, after
//!                                                             replaying the history as updates
//! → session/set_mode {sessionId, modeId}, or session/set_config_option {sessionId, configId, value}
//! → session/prompt {sessionId, prompt: [{type: "text", text}]}   ← {stopReason, usage?}
//! ← session/update {sessionId, update: {sessionUpdate: ..., ...}}   (notifications)
//! ← session/request_permission {toolCall, options: [{optionId, name, kind}]}   (a request)
//! → {outcome: {outcome: "selected", optionId}} or {outcome: {outcome: "cancelled"}}
//! → session/cancel {sessionId}                                      (a notification)
//! ← _cognition.ai/connection_retry {sessionId, attempt, maxAttempts, isStreamRetry}
//!                                                                   (a notification)
//! ```
//!
//! Devin sends `_cognition.ai/connection_retry` when it lost its connection to the model and
//! sends its request again, as Devin 3000.11.234 does 240 s into a stream that went silent
//! (attempt 0, `isStreamRetry` true) and for each try after (attempt 1 of 3, ...): the message
//! it was writing then streams again from its start. So the message being written starts over
//! ([`Updates::retry`]) rather than gluing the cut text to the retried one.
//!
//! Cursor's `agent acp` adds, from Cursor's docs: `authenticate {methodId: "cursor_login"}` when
//! opening a session fails for want of a login and `initialize` listed that method; and two
//! requests the user answers, `cursor/ask_question` (multiple-choice questions) and
//! `cursor/create_plan` (a plan to approve or reject), whose params and answers are guesses in
//! ACP's outcome style ([`Pending::answer`]). Every other request the agent makes, such as
//! `fs/read_text_file`, gets JSON-RPC's "method not found": the client offers no files or
//! terminals. Requests are told apart by their id's JSON type as well as its value
//! ([`request_key`]), so `7` and `"7"` are two requests; one reusing the id of a request still
//! waiting gets JSON-RPC's "invalid request", and the earlier one keeps waiting.
//!
//! A permission request's operation is Devin's permission rule (`_meta`'s
//! `cognition.ai/permissionRule`), else the title of the call an earlier update told; its scope
//! is the file that call touches, and its particulars a command's (Devin's `editableCommand`,
//! else the call's) or an edit's or deletion's, as the source reads them. Cursor's questions
//! take text answers, one per question, not [`Answer::Answers`].

use std::collections::HashMap;

use serde_json::{Value, json};

use super::Answer;
use crate::events::{
    ApprovalKind, ApprovalOption, EndReason, Event, FileChange, FileChangeKind, Question,
    QuestionOption, StepStatus, TokenCounts, ToolCall, ToolKind,
};

pub(crate) const PROTOCOL_VERSION: i64 = 1;
/// JSON-RPC's "method not found".
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC's "invalid request".
pub(crate) const INVALID_REQUEST: i64 = -32600;
/// Cursor's login, which `authenticate` names.
pub(crate) const CURSOR_LOGIN: &str = "cursor_login";
const PERMISSION: &str = "session/request_permission";
const ASK_QUESTION: &str = "cursor/ask_question";
const CREATE_PLAN: &str = "cursor/create_plan";
/// The source of the [`Event::Raw`]s a session keeps.
pub(crate) const SOURCE: &str = "acp";
/// Where Devin names the tool behind a tool call.
const TOOL_NAME_META: &str = "cognition.ai/inferenceToolName";
/// Devin's notification that it sends its request to the model again.
pub(crate) const CONNECTION_RETRY: &str = "_cognition.ai/connection_retry";

/// One message from the agent.
#[derive(Debug, PartialEq)]
pub(crate) enum Incoming {
    /// The answer to one of the client's requests: its result, or its error.
    Response {
        id: Value,
        outcome: Result<Value, Value>,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

/// One line from the agent, or `None` when it isn't a JSON-RPC message.
pub(crate) fn parse_line(line: &str) -> Option<Incoming> {
    let message: Value = serde_json::from_str(line).ok()?;
    let object = message.as_object()?;
    let id = object.get("id").filter(|id| !id.is_null()).cloned();
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match (object.get("method").and_then(Value::as_str), id) {
        (Some(method), Some(id)) => Some(Incoming::Request {
            id,
            method: method.to_string(),
            params,
        }),
        (Some(method), None) => Some(Incoming::Notification {
            method: method.to_string(),
            params,
        }),
        (None, Some(id)) => {
            let outcome = match object.get("error") {
                Some(error) => Err(error.clone()),
                None => Ok(object.get("result").cloned().unwrap_or(Value::Null)),
            };
            Some(Incoming::Response { id, outcome })
        }
        (None, None) => None,
    }
}

/// A JSON-RPC error's message, else its JSON.
pub(crate) fn error_text(error: &Value) -> String {
    error["message"]
        .as_str()
        .map_or_else(|| error.to_string(), str::to_string)
}

/// A request id as text, by its JSON type as well as its value, so `7` and `"7"` stay apart:
/// `string:<id>` or `number:<id>`, as Codex's are, and any other id as `json:<its JSON>`.
pub(crate) fn request_key(id: &Value) -> String {
    match id {
        Value::String(text) => format!("string:{text}"),
        Value::Number(number) => format!("number:{number}"),
        other => format!("json:{other}"),
    }
}

/// The answer to a request the user or the turn's end left unanswered.
pub(crate) fn cancelled() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

/// The login method to `authenticate` with when opening a session fails for want of one:
/// Cursor's, when `initialize`'s result lists it.
pub(crate) fn login_method(initialized: &Value) -> Option<&'static str> {
    [
        &initialized["authMethods"],
        &initialized["agentCapabilities"]["authMethods"],
    ]
    .into_iter()
    .filter_map(Value::as_array)
    .flatten()
    .any(|method| method["id"] == CURSOR_LOGIN || method["methodId"] == CURSOR_LOGIN)
    .then_some(CURSOR_LOGIN)
}

/// Whether an error opening a session says the agent wants a login, as ACP's `auth_required`
/// ("Authentication required") does.
pub(crate) fn needs_login(error: &str) -> bool {
    let lower = error.to_lowercase();
    ["auth", "login", "logged in", "sign in"]
        .iter()
        .any(|words| lower.contains(words))
}

/// The modes a session offers and the one it is in, from `session/new`'s or `session/load`'s
/// result: its `modes`, else its `mode` config option.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Modes {
    pub offered: Vec<String>,
    pub current: Option<String>,
    /// Whether the result had `modes`, which `session/set_mode` sets; else only a config option,
    /// which `session/set_config_option` sets.
    pub listed: bool,
}

pub(crate) fn modes(result: &Value) -> Modes {
    if let Some(available) = result["modes"]["availableModes"].as_array() {
        return Modes {
            offered: available
                .iter()
                .filter_map(|mode| mode["id"].as_str().map(str::to_string))
                .collect(),
            current: result["modes"]["currentModeId"]
                .as_str()
                .map(str::to_string),
            listed: true,
        };
    }
    let option = result["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["id"] == "mode");
    match option {
        Some(option) => Modes {
            offered: option["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["value"].as_str().map(str::to_string))
                .collect(),
            current: option["currentValue"].as_str().map(str::to_string),
            listed: false,
        },
        None => Modes::default(),
    }
}

/// A config option's current value in a session's configuration, such as `model`: Devin splits
/// `--model <name>` into a model, a thought level, and a speed.
pub(crate) fn config_value(configuration: &Value, id: &str) -> Option<String> {
    configuration["configOptions"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)?["currentValue"]
        .as_str()
        .map(str::to_string)
}

/// Whether a session's configuration offers `value` for the config option `id`.
pub(crate) fn offers(configuration: &Value, id: &str, value: &str) -> bool {
    offered(configuration, id).any(|offered| offered == value)
}

/// The values a session's configuration offers for the config option `id`, in its order.
pub(crate) fn offered<'a>(configuration: &'a Value, id: &str) -> impl Iterator<Item = &'a str> {
    (configuration["configOptions"]
        .as_array()
        .into_iter()
        .flatten())
    .filter(move |option| option["id"] == id)
    .flat_map(|option| option["options"].as_array().into_iter().flatten())
    .filter_map(|value| value["value"].as_str())
}

/// How a prompt's response ends its turn: `end_turn` (or none) completed, `cancelled`
/// interrupted, any other stop reason (such as `max_tokens` or `refusal`) failed.
pub(crate) fn stop_reason(result: &Value) -> (EndReason, Option<String>) {
    match result["stopReason"].as_str() {
        None | Some("end_turn") => (EndReason::Completed, None),
        Some("cancelled") => (EndReason::Interrupted, None),
        Some(reason) => (
            EndReason::Failed,
            Some(format!("the agent stopped its turn: {reason}")),
        ),
    }
}

/// The turn's usage a prompt's response reports (ACP's `usage`), as an [`Event::Usage`] whose
/// input leaves out cache reads.
pub(crate) fn usage(result: &Value) -> Option<Event> {
    let usage = result.get("usage").filter(|u| u.is_object())?;
    let count = |key: &str| usage[key].as_u64().unwrap_or(0);
    let cache_read = count("cachedReadTokens");
    Some(Event::Usage {
        tokens: TokenCounts {
            input_tokens: count("inputTokens").saturating_sub(cache_read),
            output_tokens: count("outputTokens"),
            cache_read_tokens: cache_read,
            cache_write_tokens: count("cachedWriteTokens"),
        },
        cost_usd: None,
    })
}

/// A request waiting for the user's answer: its JSON-RPC id and what it asks.
#[derive(Debug)]
pub(crate) struct Pending {
    pub rpc_id: Value,
    asked: Asked,
}

#[derive(Debug)]
enum Asked {
    /// A permission request: the options' ids.
    Permission(Vec<String>),
    /// Cursor's questions.
    Questions(Vec<AskedQuestion>),
    /// Cursor's plan, approved or rejected.
    Plan,
}

/// One of Cursor's questions: its id, and its options' ids and labels.
#[derive(Debug)]
struct AskedQuestion {
    id: Option<String>,
    options: Vec<(String, String)>,
}

/// The ids a plan's options carry.
const APPROVE: &str = "approve";
const REJECT: &str = "reject";

impl Pending {
    /// The result that answers the request with `answer`, or why `answer` doesn't fit it.
    pub(crate) fn answer(&self, answer: &Answer) -> Result<Value, String> {
        match (&self.asked, answer) {
            (_, Answer::Cancel) => Ok(cancelled()),
            (Asked::Permission(options), Answer::Option(id)) => {
                if options.contains(id) {
                    Ok(json!({"outcome": {"outcome": "selected", "optionId": id}}))
                } else {
                    Err(format!(
                        "{id} isn't one of the request's options: {}",
                        options.join(", ")
                    ))
                }
            }
            (Asked::Plan, Answer::Option(id)) => match id.as_str() {
                APPROVE => Ok(json!({"outcome": {"outcome": "accepted"}})),
                REJECT => Ok(json!({"outcome": {"outcome": "rejected"}})),
                _ => Err(format!(
                    "{id} isn't one of the plan's options: approve, reject"
                )),
            },
            (Asked::Questions(questions), Answer::Text(texts)) => {
                if texts.is_empty() || texts.len() > questions.len() {
                    return Err(format!(
                        "the request asks {} questions, and the answer answers {}",
                        questions.len(),
                        texts.len()
                    ));
                }
                // Fewer answers answer the first questions. An option's id wins over another's
                // label that reads the same.
                let mut answers = Vec::new();
                for (question, text) in questions.iter().zip(texts) {
                    let options = &question.options;
                    let chosen = options
                        .iter()
                        .find(|(id, _)| id == text)
                        .or_else(|| options.iter().find(|(_, label)| label == text))
                        .map(|(id, _)| id)
                        .ok_or_else(|| format!("{text} isn't one of the question's options"))?;
                    answers.push(json!({"questionId": question.id,
                                        "selectedOptionIds": [chosen]}));
                }
                Ok(json!({"outcome": {"outcome": "answered", "answers": answers}}))
            }
            (Asked::Questions(_), _) => {
                Err("a question is answered with text, one per question".into())
            }
            (Asked::Permission(_) | Asked::Plan, _) => {
                Err("an approval is answered with one of its options".into())
            }
        }
    }
}

/// The first text among `object`'s `keys`.
fn first_text(object: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| object[*key].as_str())
        .map(str::to_string)
}

/// A tool call as `tool_call` and `tool_call_update` have told it so far.
#[derive(Debug, Default)]
struct Tool {
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    name: Option<String>,
    input: Option<Value>,
    output: Option<Value>,
    content: Option<String>,
    locations: Vec<String>,
    /// The files its diffs change: path, and whether the file is new.
    diffs: Vec<(String, bool)>,
}

/// The arguments a step's detail comes from, first found first.
const DETAIL_ARGS: [&str; 7] = [
    "command",
    "path",
    "file_path",
    "pattern",
    "query",
    "url",
    "abs_path",
];

/// What a call's input says it acts on, for people: its command, path, pattern, query, or URL.
fn detail_of(input: &Value) -> Option<String> {
    DETAIL_ARGS.iter().find_map(|key| match &input[*key] {
        Value::String(text) => Some(text.clone()),
        Value::Array(words) => words
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
            .map(|words| words.join(" ")),
        _ => None,
    })
}

impl Tool {
    fn merge(&mut self, update: &Value) {
        let text = |key: &str| update[key].as_str().map(str::to_string);
        if let Some(title) = text("title") {
            self.title = Some(title);
        }
        if let Some(kind) = text("kind") {
            self.kind = Some(kind);
        }
        if let Some(status) = text("status") {
            self.status = Some(status);
        }
        if let Some(name) = update["_meta"][TOOL_NAME_META].as_str() {
            self.name = Some(name.to_string());
        }
        if let Some(input) = update.get("rawInput").filter(|v| !v.is_null()) {
            self.input = Some(input.clone());
        }
        if let Some(output) = update.get("rawOutput").filter(|v| !v.is_null()) {
            self.output = Some(output.clone());
        }
        if let Some(content) = update["content"].as_array() {
            let texts: Vec<&str> = content
                .iter()
                .filter(|c| c["type"] == "content")
                .filter_map(|c| c["content"]["text"].as_str())
                .collect();
            if !texts.is_empty() {
                self.content = Some(texts.join("\n"));
            }
            self.diffs = content
                .iter()
                .filter(|c| c["type"] == "diff")
                .filter_map(|c| {
                    let path = c["path"].as_str()?;
                    Some((path.to_string(), c["oldText"].is_null()))
                })
                .collect();
        }
        if let Some(locations) = update["locations"].as_array() {
            self.locations = locations
                .iter()
                .filter_map(|l| l["path"].as_str().map(str::to_string))
                .collect();
        }
    }

    fn detail(&self) -> Option<String> {
        self.input
            .as_ref()
            .and_then(detail_of)
            .or_else(|| self.locations.first().cloned())
    }

    fn step(&self, id: &str) -> Event {
        let status = match self.status.as_deref() {
            Some("in_progress") => StepStatus::Running,
            Some("completed") => StepStatus::Completed,
            Some("failed") => StepStatus::Failed,
            _ => StepStatus::Pending,
        };
        let kind = self.kind.as_deref().unwrap_or("other");
        let tool_kind = match kind {
            "read" => ToolKind::Read,
            "edit" | "delete" | "move" => ToolKind::Edit,
            "search" => ToolKind::Search,
            "execute" => ToolKind::Execute,
            "fetch" => ToolKind::Fetch,
            "think" => ToolKind::Think,
            _ => ToolKind::Other,
        };
        let files_changed = if status == StepStatus::Completed {
            let mut changes: Vec<FileChange> = self
                .diffs
                .iter()
                .map(|(path, new)| FileChange {
                    path: path.clone(),
                    kind: if *new {
                        FileChangeKind::Added
                    } else {
                        FileChangeKind::Modified
                    },
                })
                .collect();
            let located = match kind {
                "delete" => Some(FileChangeKind::Deleted),
                "move" => Some(FileChangeKind::Renamed),
                _ => None,
            };
            if let (Some(change), true) = (located, changes.is_empty()) {
                changes.extend(self.locations.iter().map(|path| FileChange {
                    path: path.clone(),
                    kind: change,
                }));
            }
            changes
        } else {
            Vec::new()
        };
        let title = self.title.clone().unwrap_or_else(|| "Tool call".into());
        let output = self
            .content
            .clone()
            .or_else(|| self.output.as_ref()?.as_str().map(str::to_string));
        Event::ToolStep {
            step_id: id.to_string(),
            kind: tool_kind,
            title: title.clone(),
            status,
            detail: self.detail(),
            files_changed,
            call: Some(ToolCall {
                message_id: None,
                name: self.name.clone().unwrap_or(title),
                input: self.input.clone().unwrap_or_else(|| json!({})),
                output,
                outcome: self.output.clone().filter(|output| !output.is_string()),
            }),
        }
    }
}

/// A session's updates read into events: the message being written, the thought being thought,
/// and each tool call so far.
#[derive(Default)]
pub(crate) struct Updates {
    /// Messages so far in the session, which number them.
    messages: u32,
    /// The message being written: its id and text so far.
    open: Option<(String, String)>,
    /// Thought chunks not yet sent.
    thought: Option<String>,
    tools: HashMap<String, Tool>,
    /// Whether the turn had a `usage_update`, which says the context's size better than the
    /// prompt's `usage` can.
    sized: bool,
    /// The context's size the prompt's `usage` says, sent as the turn ends unless the turn had
    /// a `usage_update` ([`Updates::prompt_usage`]).
    unsized_end: Option<u64>,
}

impl Updates {
    /// The events a `session/update`'s params say:
    ///
    /// - `agent_message_chunk` text: an [`Event::MessageDelta`] of the message being written;
    ///   the message's [`Event::Message`] follows when a tool call, a request, or the turn's end
    ///   closes it.
    /// - `agent_thought_chunk` text: joined into one [`Event::Thinking`], sent before the next
    ///   update of another kind.
    /// - `tool_call` and `tool_call_update`: the call's [`Event::ToolStep`] as told so far, its
    ///   `call` from `rawInput` and `rawOutput` (the output's text from the call's content).
    /// - `plan`: an [`Event::Status`] listing the plan's entries.
    /// - `usage_update` with a whole `used`: an [`Event::ContextSize`] of `used` tokens in a
    ///   window of `size`.
    /// - Anything else, such as the user's message replayed, or mode and command updates: an
    ///   [`Event::Raw`].
    pub(crate) fn update(&mut self, params: &Value) -> Vec<Event> {
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        let text = update["content"]["text"]
            .as_str()
            .filter(|_| update["content"]["type"] == "text");
        if let ("agent_thought_chunk", Some(text)) = (kind, text) {
            self.thought.get_or_insert_with(String::new).push_str(text);
            return Vec::new();
        }
        let mut events = self.thought();
        match (kind, text) {
            ("agent_message_chunk", Some(text)) => {
                let (id, held) = self.open.get_or_insert_with(|| {
                    self.messages += 1;
                    (format!("message-{}", self.messages), String::new())
                });
                held.push_str(text);
                events.push(Event::MessageDelta {
                    message_id: id.clone(),
                    text: text.to_string(),
                });
            }
            ("tool_call" | "tool_call_update", _) if update["toolCallId"].is_string() => {
                events.extend(self.close());
                let id = update["toolCallId"].as_str().unwrap_or_default();
                let tool = self.tools.entry(id.to_string()).or_default();
                tool.merge(update);
                events.push(tool.step(id));
            }
            ("plan", _) => {
                let entries: Vec<String> = update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| {
                        format!(
                            "- [{}] {}",
                            entry["status"].as_str().unwrap_or("pending"),
                            entry["content"].as_str().unwrap_or_default()
                        )
                    })
                    .collect();
                events.push(Event::Status {
                    text: format!("Plan:\n{}", entries.join("\n")),
                });
            }
            ("usage_update", _) if update["used"].is_u64() => {
                self.sized = true;
                events.push(Event::ContextSize {
                    used_tokens: update["used"].as_u64().unwrap_or_default(),
                    window_tokens: update["size"].as_u64(),
                });
            }
            _ => events.push(raw(update.clone())),
        }
        events
    }

    /// Devin's connection retry ([`CONNECTION_RETRY`]), whose `params` say which try it is: the
    /// message being written starts over, so an empty [`Event::Message`] replaces its text so
    /// far, and its deltas come again under the same id; a thought not yet sent goes too, as it
    /// streams again. An [`Event::Status`] says the agent tries again.
    pub(crate) fn retry(&mut self, params: &Value) -> Vec<Event> {
        self.thought = None;
        let mut events = Vec::new();
        if let Some((id, held)) = &mut self.open {
            held.clear();
            events.push(Event::Message {
                message_id: id.clone(),
                text: String::new(),
            });
        }
        let attempt = match (params["attempt"].as_u64(), params["maxAttempts"].as_u64()) {
            (Some(n), Some(of)) if n > 0 => format!(" (attempt {n} of {of})"),
            _ => String::new(),
        };
        events.push(Event::Status {
            text: format!("Lost the connection to the model; the agent tries again{attempt}."),
        });
        events
    }

    /// An event the agent said outside `session/update`, kept as it said it.
    pub(crate) fn other(&mut self, value: Value) -> Vec<Event> {
        let mut events = self.thought();
        events.push(raw(value));
        events
    }

    /// What closes before a request the user answers: the thought and the message.
    pub(crate) fn interrupted(&mut self) -> Vec<Event> {
        let mut events = self.thought();
        events.extend(self.close());
        events
    }

    /// The events the turn's end closes: the thought and the message being written, then the
    /// context's size the prompt's `usage` said ([`Updates::prompt_usage`]). Tool calls are
    /// forgotten.
    pub(crate) fn finish(&mut self) -> Vec<Event> {
        self.tools.clear();
        self.sized = false;
        let mut events = self.interrupted();
        events.extend(self.unsized_end.take().map(|used| Event::ContextSize {
            used_tokens: used,
            window_tokens: None,
        }));
        events
    }

    /// Notes the prompt's `result`, which ends the turn: when no `usage_update` said the
    /// context's size, its `usage`'s input, cache reads included, is the size [`Updates::finish`]
    /// sends, with no window. It counts every model call of the turn, so a turn of several
    /// calls reads larger than its context.
    pub(crate) fn prompt_usage(&mut self, result: &Value) {
        let input = result["usage"]["inputTokens"].as_u64();
        self.unsized_end = input.filter(|_| !self.sized);
    }

    fn thought(&mut self) -> Vec<Event> {
        self.thought
            .take()
            .map(|text| Event::Thinking {
                text,
                message_id: None,
            })
            .into_iter()
            .collect()
    }

    fn close(&mut self) -> Option<Event> {
        self.open
            .take()
            .map(|(message_id, text)| Event::Message { message_id, text })
    }

    /// A request the user answers, with `method` and `params`, as the event that asks and what
    /// waits for the answer; `None` for a request the user doesn't answer, or a question none of
    /// whose options eevee could read.
    pub(crate) fn asked(
        &mut self,
        rpc_id: &Value,
        method: &str,
        params: &Value,
    ) -> Option<(Event, Pending)> {
        let request_id = request_key(rpc_id);
        let (event, asked) = match method {
            PERMISSION => self.permission(request_id, params),
            ASK_QUESTION => question(request_id, params)?,
            CREATE_PLAN => plan(request_id, params),
            _ => return None,
        };
        Some((
            event,
            Pending {
                rpc_id: rpc_id.clone(),
                asked,
            },
        ))
    }

    /// A permission request: titled by its tool call, or the call an earlier update told, with
    /// the options whose kind ACP names; an option of another kind can't be chosen.
    fn permission(&self, request_id: String, params: &Value) -> (Event, Asked) {
        let call = &params["toolCall"];
        let told = call["toolCallId"]
            .as_str()
            .and_then(|id| self.tools.get(id));
        let options: Vec<ApprovalOption> = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| {
                let option_id = option["optionId"].as_str()?;
                let kind = match option["kind"].as_str()? {
                    "allow_once" => ApprovalKind::AllowOnce,
                    "allow_always" => ApprovalKind::AllowAlways,
                    "reject_once" => ApprovalKind::RejectOnce,
                    "reject_always" => ApprovalKind::RejectAlways,
                    _ => return None,
                };
                Some(ApprovalOption {
                    option_id: option_id.to_string(),
                    label: option["name"].as_str().unwrap_or(option_id).to_string(),
                    kind,
                })
            })
            .collect();
        // An empty title is none: the call an earlier update told may name it.
        let title = call["title"]
            .as_str()
            .filter(|title| !title.is_empty())
            .map(str::to_string)
            .or_else(|| {
                told.and_then(|tool| tool.title.clone())
                    .filter(|title| !title.is_empty())
            })
            .unwrap_or_else(|| "The agent asks for permission".into());
        let detail = call
            .get("rawInput")
            .and_then(detail_of)
            .or_else(|| told.and_then(Tool::detail));
        // The operation, scope, and particulars, as the source reads them from Devin's
        // permission rule and editable command, and the call an earlier update told.
        let meta = &call["_meta"];
        let input = told.and_then(|tool| tool.input.as_ref());
        let command = meta["cognition.ai/editableCommand"]
            .as_str()
            .or_else(|| input.and_then(|input| input["command"].as_str()))
            .map(str::to_string);
        let path = told.and_then(|tool| {
            tool.locations.first().cloned().or_else(|| {
                tool.input.as_ref()?["file_path"]
                    .as_str()
                    .map(str::to_string)
            })
        });
        let kind = told
            .and_then(|tool| tool.kind.as_deref())
            .unwrap_or("other");
        let details = match (kind, &command, &path) {
            ("execute", Some(command), _) => {
                json!({"kind": "commandExecution", "command": command, "cwd": null})
            }
            // A move's destination isn't kept, so it gets no file change rather than an update.
            (kind @ ("edit" | "delete"), _, Some(path)) => json!({"kind": "fileChange",
                "changes": [{"path": path, "change": if kind == "delete" {
                    json!({"kind": "delete"})
                } else {
                    json!({"kind": "update", "move_path": null})
                }}],
                "grant_root": null, "reason": null}),
            _ => Value::Null,
        };
        let operation = meta["cognition.ai/permissionRule"]
            .as_str()
            .map(str::to_string)
            .or_else(|| told.and_then(|tool| tool.title.clone()))
            .filter(|operation| !operation.is_empty());
        let ids = options.iter().map(|o| o.option_id.clone()).collect();
        (
            Event::ApprovalRequested {
                request_id,
                title,
                detail,
                options,
                plan: None,
                operation,
                scope: path,
                details,
            },
            Asked::Permission(ids),
        )
    }
}

fn raw(value: Value) -> Event {
    crate::streams::raw(SOURCE, value)
}

/// A `cursor/ask_question` request. Guessed shape: `{toolCallId, title, questions: [{id, prompt,
/// options: [{id, label}], allowMultiple}]}`, or one question's fields at the top. The first
/// question's text falls back to the request's `title`. `None` when the first question has no
/// options eevee could read, which nobody could answer; a later question without any is kept
/// with none, and an answer can leave it out (fewer answers answer the first questions).
fn question(request_id: String, params: &Value) -> Option<(Event, Asked)> {
    let list: Vec<&Value> = match params["questions"].as_array() {
        Some(list) => list.iter().collect(),
        None => vec![params],
    };
    let mut questions = Vec::new();
    let mut asked = Vec::new();
    for (index, item) in list.into_iter().enumerate() {
        let options: Vec<(String, String)> = item["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| {
                let id = first_text(option, &["id", "optionId", "value"])?;
                let label =
                    first_text(option, &["label", "name", "title"]).unwrap_or_else(|| id.clone());
                Some((id, label))
            })
            .collect();
        if index == 0 && options.is_empty() {
            return None;
        }
        let mut text = first_text(item, &["prompt", "question", "title"]);
        if index == 0 {
            text = text.or_else(|| first_text(params, &["title"]));
        }
        questions.push(Question {
            id: first_text(item, &["id"]).unwrap_or_else(|| index.to_string()),
            question: text.unwrap_or_default(),
            options: options
                .iter()
                .map(|(id, label)| QuestionOption {
                    option_id: id.clone(),
                    label: label.clone(),
                })
                .collect(),
            multiple: item["allowMultiple"] == true || item["allow_multiple"] == true,
        });
        asked.push(AskedQuestion {
            id: first_text(item, &["id"]),
            options,
        });
    }
    if questions.is_empty() {
        return None;
    }
    Some((
        Event::QuestionAsked {
            request_id,
            questions,
        },
        Asked::Questions(asked),
    ))
}

/// A `cursor/create_plan` request. Guessed shape: `{toolCallId, name, overview, plan
/// (Markdown), todos: [{content}]}`. It offers approve and reject, and its event's `plan` holds
/// the plan's text (empty when the request has none), which says it is a plan.
fn plan(request_id: String, params: &Value) -> (Event, Asked) {
    let mut parts: Vec<String> = ["overview", "plan", "content", "text"]
        .iter()
        .filter_map(|key| params[*key].as_str())
        .filter(|part| !part.trim().is_empty())
        .map(str::to_string)
        .collect();
    let todos: Vec<String> = params["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|todo| {
            todo.as_str()
                .map(str::to_string)
                .or_else(|| first_text(todo, &["content", "title", "text"]))
        })
        .map(|todo| format!("- {todo}"))
        .collect();
    if !todos.is_empty() {
        parts.push(todos.join("\n"));
    }
    let option = |id: &str, label: &str, kind| ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    };
    (
        Event::ApprovalRequested {
            request_id,
            title: first_text(params, &["name", "title"])
                .unwrap_or_else(|| "The agent proposes a plan".into()),
            detail: None,
            options: vec![
                option(APPROVE, "Approve", ApprovalKind::AllowOnce),
                option(REJECT, "Reject", ApprovalKind::RejectOnce),
            ],
            plan: Some(parts.join("\n\n")),
            operation: None,
            scope: None,
            details: Value::Null,
        },
        Asked::Plan,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_parse_as_requests_notifications_and_responses() {
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{}}"#),
            Some(Incoming::Request {
                id: json!(7),
                method: "fs/read_text_file".into(),
                params: json!({}),
            })
        );
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","method":"_vendor/ping"}"#),
            Some(Incoming::Notification {
                method: "_vendor/ping".into(),
                params: Value::Null,
            })
        );
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"boom"}}"#),
            Some(Incoming::Response {
                id: json!(2),
                outcome: Err(json!({"code": -32603, "message": "boom"})),
            })
        );
        assert_eq!(parse_line("Starting..."), None);
        assert_eq!(parse_line(r#"{"jsonrpc":"2.0"}"#), None);
        assert_eq!(error_text(&json!({"message": "boom"})), "boom");
        assert_eq!(request_key(&json!(101)), "number:101");
        assert_eq!(request_key(&json!("r-1")), "string:r-1");
        assert_eq!(request_key(&json!("101")), "string:101");
        assert_eq!(request_key(&json!(null)), "json:null");
    }

    #[test]
    fn modes_come_from_the_modes_list_or_the_mode_config_option() {
        let listed =
            json!({"modes": {"currentModeId": "a", "availableModes": [{"id": "a"}, {"id": "b"}]}});
        assert_eq!(
            modes(&listed),
            Modes {
                offered: vec!["a".into(), "b".into()],
                current: Some("a".into()),
                listed: true,
            }
        );
        let config = json!({"configOptions": [{"id": "mode", "currentValue": "b",
                                               "options": [{"value": "a"}, {"value": "b"}]}]});
        assert_eq!(
            modes(&config),
            Modes {
                offered: vec!["a".into(), "b".into()],
                current: Some("b".into()),
                listed: false,
            }
        );
        assert_eq!(modes(&Value::Null), Modes::default());
        assert_eq!(config_value(&config, "mode").as_deref(), Some("b"));
        assert!(offers(&config, "mode", "a") && !offers(&config, "mode", "c"));
    }

    #[test]
    fn only_an_agent_listing_cursor_login_is_signed_in_when_it_asks() {
        assert_eq!(
            login_method(&json!({"authMethods": [{"id": "cursor_login"}]})),
            Some(CURSOR_LOGIN)
        );
        assert_eq!(
            login_method(&json!({"authMethods": [{"id": "browser"}]})),
            None
        );
        assert!(needs_login("session/new failed: Authentication required"));
        assert!(!needs_login("no such session"));
    }

    #[test]
    fn stop_reasons_and_usage() {
        assert_eq!(
            stop_reason(&json!({"stopReason": "end_turn"})),
            (EndReason::Completed, None)
        );
        assert_eq!(
            stop_reason(&json!({"stopReason": "cancelled"})),
            (EndReason::Interrupted, None)
        );
        assert_eq!(
            stop_reason(&json!({"stopReason": "max_tokens"})),
            (
                EndReason::Failed,
                Some("the agent stopped its turn: max_tokens".into())
            )
        );
        assert_eq!(usage(&json!({"stopReason": "end_turn"})), None);
    }

    #[test]
    fn a_usage_update_says_the_contexts_size_else_the_prompts_usage_does() {
        let params = |update: Value| json!({"sessionId": "s", "update": update});
        let result = json!({"stopReason": "end_turn", "usage": {
            "totalTokens": 9_500, "inputTokens": 9_000, "outputTokens": 500,
            "cachedReadTokens": 8_000}});
        let mut updates = Updates::default();
        let events = updates.update(&params(json!({
            "sessionUpdate": "usage_update", "used": 53_000, "size": 1_000_000,
            "cost": {"amount": 0.04, "currency": "USD"}})));
        let sized = Event::ContextSize {
            used_tokens: 53_000,
            window_tokens: Some(1_000_000),
        };
        assert_eq!(events, [sized]);
        updates.prompt_usage(&result);
        assert_eq!(updates.finish(), []);

        // The next turn has no usage_update: its prompt's input, cache reads included, with no
        // window, once the turn's message has closed.
        updates.update(&params(json!({"sessionUpdate": "agent_message_chunk",
                                      "content": {"type": "text", "text": "Hi."}})));
        updates.prompt_usage(&result);
        assert_eq!(
            updates.finish(),
            [
                Event::Message {
                    message_id: "message-1".into(),
                    text: "Hi.".into(),
                },
                Event::ContextSize {
                    used_tokens: 9_000,
                    window_tokens: None,
                },
            ]
        );
        // A prompt with no usage says nothing; neither does a usage_update without `used`.
        updates.prompt_usage(&json!({"stopReason": "end_turn"}));
        assert_eq!(updates.finish(), []);
        let odd = json!({"sessionUpdate": "usage_update", "size": 10});
        assert_eq!(
            updates.update(&params(odd.clone())),
            [Event::Raw {
                source: "acp".into(),
                value: odd,
            }]
        );
    }

    #[test]
    fn a_files_diff_and_a_deletion_are_files_changed_once_completed() {
        let mut updates = Updates::default();
        let params = |update: Value| json!({"sessionId": "s", "update": update});
        let events = updates.update(&params(json!({
            "sessionUpdate": "tool_call", "toolCallId": "e", "title": "Edit", "kind": "edit",
            "status": "in_progress",
            "content": [{"type": "diff", "path": "/w/a.txt", "oldText": null, "newText": "x"},
                        {"type": "diff", "path": "/w/b.txt", "oldText": "y", "newText": "x"}]})));
        let Event::ToolStep { files_changed, .. } = &events[0] else {
            panic!("{events:?}")
        };
        assert!(files_changed.is_empty());
        let events = updates.update(&params(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "e", "status": "completed"}),
        ));
        let Event::ToolStep {
            files_changed,
            kind,
            ..
        } = &events[0]
        else {
            panic!("{events:?}")
        };
        assert_eq!(*kind, ToolKind::Edit);
        assert_eq!(
            files_changed,
            &[
                FileChange {
                    path: "/w/a.txt".into(),
                    kind: FileChangeKind::Added
                },
                FileChange {
                    path: "/w/b.txt".into(),
                    kind: FileChangeKind::Modified
                },
            ]
        );
        let events = updates.update(&params(json!({
            "sessionUpdate": "tool_call", "toolCallId": "d", "title": "Delete", "kind": "delete",
            "status": "completed", "locations": [{"path": "/w/c.txt"}]})));
        let Event::ToolStep {
            files_changed,
            detail,
            ..
        } = &events[0]
        else {
            panic!("{events:?}")
        };
        assert_eq!(detail.as_deref(), Some("/w/c.txt"));
        assert_eq!(
            files_changed,
            &[FileChange {
                path: "/w/c.txt".into(),
                kind: FileChangeKind::Deleted
            }]
        );
    }

    #[test]
    fn an_option_of_a_kind_acp_doesnt_name_cant_be_chosen() {
        let mut updates = Updates::default();
        let (event, pending) = updates
            .asked(
                &json!(5),
                PERMISSION,
                &json!({"toolCall": {"toolCallId": "c", "title": "Run"},
                        "options": [{"optionId": "ok", "kind": "allow_once"},
                                    {"optionId": "odd", "name": "Odd", "kind": "sometimes"}]}),
            )
            .unwrap();
        let Event::ApprovalRequested { options, title, .. } = event else {
            panic!("{event:?}")
        };
        assert_eq!(title, "Run");
        assert_eq!(
            options,
            [ApprovalOption {
                option_id: "ok".into(),
                label: "ok".into(),
                kind: ApprovalKind::AllowOnce,
            }]
        );
        assert!(pending.answer(&Answer::Option("odd".into())).is_err());
        assert_eq!(pending.answer(&Answer::Cancel), Ok(cancelled()));
        // A question without options nobody could answer.
        assert!(
            updates
                .asked(&json!(6), ASK_QUESTION, &json!({"question": "Why?"}))
                .is_none()
        );
        assert!(
            updates
                .asked(&json!(7), "fs/read_text_file", &json!({}))
                .is_none()
        );
    }

    #[test]
    fn a_cursor_question_names_its_options_ids_and_takes_ids_labels_or_fewer_answers() {
        let mut updates = Updates::default();
        let params = json!({"questions": [
            {"id": "q1", "prompt": "Which split?",
             "options": [{"id": "dev", "label": "Dev"}, {"id": "test"}]},
            {"id": "q2", "prompt": "Which judge?", "options": [{"id": "j1", "label": "One"}]},
        ]});
        let (event, pending) = updates.asked(&json!(9), ASK_QUESTION, &params).unwrap();
        let Event::QuestionAsked { questions, .. } = event else {
            panic!("{event:?}")
        };
        let option = |option_id: &str, label: &str| QuestionOption {
            option_id: option_id.into(),
            label: label.into(),
        };
        assert_eq!(
            questions[0].options,
            [option("dev", "Dev"), option("test", "test")]
        );
        let answered = |texts: &[&str]| {
            pending.answer(&Answer::Text(texts.iter().map(|t| t.to_string()).collect()))
        };
        let both = json!({"outcome": {"outcome": "answered", "answers": [
            {"questionId": "q1", "selectedOptionIds": ["dev"]},
            {"questionId": "q2", "selectedOptionIds": ["j1"]}]}});
        assert_eq!(answered(&["dev", "j1"]), Ok(both.clone()));
        assert_eq!(answered(&["Dev", "One"]), Ok(both));
        // Fewer answers answer the first questions; none, or more than asked, are refused.
        assert_eq!(
            answered(&["dev"]),
            Ok(json!({"outcome": {"outcome": "answered", "answers": [
                {"questionId": "q1", "selectedOptionIds": ["dev"]}]}}))
        );
        assert!(answered(&[]).is_err());
        assert!(answered(&["dev", "j1", "x"]).is_err());
    }

    #[test]
    fn a_cursor_plan_is_an_approval_whose_plan_holds_its_text() {
        let mut updates = Updates::default();
        let (event, pending) = updates
            .asked(
                &json!(3),
                CREATE_PLAN,
                &json!({"name": "Ship", "overview": "Two steps.", "todos": [{"content": "Build"}]}),
            )
            .unwrap();
        let Event::ApprovalRequested {
            title,
            detail,
            plan,
            ..
        } = event
        else {
            panic!("{event:?}")
        };
        assert_eq!(
            (title.as_str(), detail, plan.as_deref()),
            ("Ship", None, Some("Two steps.\n\n- Build"))
        );
        assert_eq!(
            pending.answer(&Answer::Option("reject".into())),
            Ok(json!({"outcome": {"outcome": "rejected"}}))
        );
        // A plan without text still says it is one.
        let (event, _) = updates.asked(&json!(4), CREATE_PLAN, &json!({})).unwrap();
        assert!(
            matches!(event, Event::ApprovalRequested { plan: Some(text), .. } if text.is_empty())
        );
        // A permission request is no plan.
        let (event, _) = updates
            .asked(
                &json!(5),
                PERMISSION,
                &json!({"toolCall": {"toolCallId": "c"}}),
            )
            .unwrap();
        assert!(matches!(event, Event::ApprovalRequested { plan: None, .. }));
    }

    #[test]
    fn only_the_first_question_needs_options_and_its_text_falls_back_to_the_title() {
        let mut updates = Updates::default();
        let params = json!({"title": "Pick a split", "questions": [
            {"id": "q1", "options": [{"id": "dev", "label": "Dev"}]},
            {"id": "q2", "prompt": "Anything else?"},
        ]});
        let (event, pending) = updates.asked(&json!(1), ASK_QUESTION, &params).unwrap();
        let Event::QuestionAsked { questions, .. } = event else {
            panic!("{event:?}")
        };
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].question, "Pick a split");
        assert_eq!(
            (questions[1].question.as_str(), questions[1].options.len()),
            ("Anything else?", 0)
        );
        // The first question answered alone; the later one has nothing to choose.
        assert!(pending.answer(&Answer::Text(vec!["dev".into()])).is_ok());
        assert!(
            pending
                .answer(&Answer::Text(vec!["dev".into(), "x".into()]))
                .is_err()
        );
        // Without options on the first question, nobody could answer it.
        let first_bare = json!({"questions": [
            {"id": "q1", "prompt": "Why?"},
            {"id": "q2", "prompt": "Which?", "options": [{"id": "a"}]},
        ]});
        assert!(
            updates
                .asked(&json!(2), ASK_QUESTION, &first_bare)
                .is_none()
        );
        // A question's own text wins over the request's title.
        let own = json!({"title": "T", "question": "Go on?", "options": [{"optionId": "yes"}]});
        let (event, _) = updates.asked(&json!(3), ASK_QUESTION, &own).unwrap();
        assert!(
            matches!(&event, Event::QuestionAsked { questions, .. } if questions[0].question == "Go on?")
        );
    }

    #[test]
    fn a_permission_with_an_empty_title_takes_its_calls_title_else_a_default() {
        let mut updates = Updates::default();
        updates.update(&json!({"sessionId": "s", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Run gh api",
            "kind": "execute", "status": "pending"}}));
        let title = |updates: &mut Updates, call: Value| {
            let options = json!([{"optionId": "allow", "kind": "allow_once"}]);
            let params = json!({"toolCall": call, "options": options});
            match updates.asked(&json!(1), PERMISSION, &params).unwrap().0 {
                Event::ApprovalRequested { title, .. } => title,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            title(&mut updates, json!({"toolCallId": "c1", "title": ""})),
            "Run gh api"
        );
        assert_eq!(
            title(&mut updates, json!({"toolCallId": "c1"})),
            "Run gh api"
        );
        assert_eq!(
            title(&mut updates, json!({"toolCallId": "c1", "title": "Own"})),
            "Own"
        );
        assert_eq!(
            title(&mut updates, json!({"toolCallId": "c9", "title": ""})),
            "The agent asks for permission"
        );
    }
    #[test]
    fn an_option_id_that_is_another_options_label_picks_by_id() {
        let mut updates = Updates::default();
        let params = json!({"questions": [{"id": "q1", "prompt": "How many workers?",
            "options": [{"id": "a", "label": "2"}, {"id": "2", "label": "Two hundred"}]}]});
        let (_, pending) = updates.asked(&json!(9), ASK_QUESTION, &params).unwrap();
        let chosen = |text: &str| {
            pending
                .answer(&Answer::Text(vec![text.into()]))
                .map(|answer| answer["outcome"]["answers"][0]["selectedOptionIds"].clone())
        };
        assert_eq!(chosen("2"), Ok(json!(["2"])), "an id wins over a label");
        assert_eq!(chosen("Two hundred"), Ok(json!(["2"])));
        assert_eq!(chosen("a"), Ok(json!(["a"])));
    }
}
