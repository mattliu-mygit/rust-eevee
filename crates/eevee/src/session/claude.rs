//! Claude Code's interactive print mode as a session speaks it: one `claude` process per session,
//! JSON objects one per line on its stdin and stdout, as the session it is ported from runs it
//! (→ client to Claude, ← Claude to client):
//!
//! ```text
//! → {type: "control_request", request_id, request: {subtype: "initialize", hooks: null,
//!    forwardSubagentText: true}}                       ← {type: "control_response",
//!                                                         response: {subtype: "success", request_id, response}}
//! → {type: "user", message: {role: "user", content}, parent_tool_use_id: null, session_id}
//! ← the turn's stream-json lines (system, stream_event, assistant, user, ...), then its result
//! ← {type: "control_request", request_id, request: {subtype: "can_use_tool", tool_name, input,
//!    tool_use_id, ...}}                                → {type: "control_response", response:
//!                                                         {subtype: "success", request_id, response:
//!                                                         {behavior: "allow", updatedInput} or
//!                                                         {behavior: "deny", message}}}
//! → {type: "control_request", request_id, request: {subtype: "interrupt"}}
//! ```
//!
//! The command line is the source's: `--print --input-format stream-json --output-format
//! stream-json --verbose [--include-partial-messages] --no-chrome --permission-mode <mode>
//! --permission-prompt-tool stdio`, then the settings, `--session-id=<id>` for a new session (a
//! UUID eevee makes) or `--resume=<id>`, and `--model`. The levels:
//!
//! - `ask`: `--permission-mode default`, which asks before commands, anything outside the
//!   workspace, and workspace edits.
//! - `auto`: `--permission-mode auto`, Claude's auto mode, where its classifier runs the calls
//!   it judges safe; what it asks about comes to the person answering, unlike `run_once`'s auto,
//!   where nobody can (`--permission-prompts none`).
//! - `full` (only with [`crate::spec::RunSpec::allow_full_locally`] on this machine):
//!   `--permission-mode bypassPermissions --allow-dangerously-skip-permissions`, as Claude's SDK
//!   passes it.
//!
//! `settings: none` is the source's form: no setting sources (`--setting-sources=`) and only
//! the spec's MCP servers (`--strict-mcp-config --mcp-config <json>`), so it loads no settings
//! files, a workdir's own `.claude/settings.json` included, and starts in any workdir (unlike
//! `run_once`'s `--setting-sources project`); `settings: user` loads the
//! user's settings, with the spec's MCP servers added. Effort goes in `CLAUDE_CODE_EFFORT_LEVEL`,
//! as the source sets it (`--effort` can persist as the user's preference); the other shared
//! settings and [`ClaudeOptions`] map as in `run_once`.
//!
//! Each `can_use_tool` prompt becomes an [`Event::ApprovalRequested`] offering `allow` (allowing
//! the call's input as it was) and `deny`; `AskUserQuestion`'s becomes an
//! [`Event::QuestionAsked`], whose text answers go in the tool's input (`answers`, by question)
//! as an allowing answer. A multi-select question, which one answer per question can't answer,
//! is denied at once, as the source does. Anything that isn't an allowing answer, a cancel, a
//! turn's end, or an interrupt included, denies. Other control requests get an error. The turn's
//! lines become events as `run_once` reads them ([`ClaudeStream`]); its `result` ends it,
//! interrupted when Claude says it aborted.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::{Answer, Conn, Pending as Waiting, Reader as AnyReader, Session, State, failed};
use crate::error::{Error, Kind};
use crate::events::{AgentInfo, ApprovalKind, ApprovalOption, EndReason, Event, Question};
use crate::once::CommandLine;
use crate::once::claude::effort_value;
use crate::registry::Cli;
use crate::spec::{CLAUDE_WEB_TOOLS, ClaudeOptions, Level, RunSpec, Settings};
use crate::streams::Stream;
use crate::streams::claude::{AGENT, ClaudeStream, raw, tool_title};

/// What answers a denied permission prompt, as the source words it.
const DENIED: &str = "User denied; do not retry";
/// What answers a question eevee's answers can't hold.
const UNANSWERABLE: &str =
    "eevee supports single-select questions and free text. Please ask single-select questions.";
const ALLOW: &str = "allow";
const DENY: &str = "deny";

/// The session Claude opens: a new one, with an id eevee made, or one it resumes.
pub(super) enum Opening {
    New(String),
    Resume(String),
}

impl Opening {
    fn id(&self) -> &str {
        match self {
            Opening::New(id) | Opening::Resume(id) => id,
        }
    }
}

/// Starts Claude on `spec`, opening a new session or resuming `resume`, and initializes it.
pub(super) fn open(spec: &RunSpec, resume: Option<&str>) -> Result<Session, Error> {
    let opening = match resume {
        Some(id) => Opening::Resume(id.to_string()),
        None => Opening::New(new_session_id()?),
    };
    let (conn, transcript) = Conn::spawn(spec, Some(Cli::Claude), Some(&opening))?;
    // From here on, dropping the session stops Claude.
    let session = Session {
        conn: Arc::clone(&conn),
        id: opening.id().to_string(),
        transcript,
    };
    {
        let mut state = conn.lock();
        state.session_id = session.id.clone();
        state.agent = AgentInfo {
            name: AGENT.into(),
            version: None,
        };
    }
    conn.request("initialize", |id| {
        control_request(
            format!("initialize-{id}"),
            json!({"subtype": "initialize", "hooks": null, "forwardSubagentText": true}),
        )
    })
    .map_err(|e| match &opening {
        Opening::Resume(id) => Error {
            kind: e.kind,
            message: format!("claude couldn't resume the session {id}: {}", e.message),
        },
        Opening::New(_) => e,
    })?;
    Ok(session)
}

/// Claude's command line and the variables it adds for `spec`, opening `opening`.
pub(super) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &ClaudeOptions,
    opening: &Opening,
) -> Result<CommandLine, Error> {
    let profile = &spec.profile;
    let mut args: Vec<String> = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ]
    .map(String::from)
    .to_vec();
    if options.partial_messages {
        args.push("--include-partial-messages".into());
    }
    args.push("--no-chrome".into());
    let mode: &[&str] = match profile.level {
        Level::Ask => &["--permission-mode", "default"],
        Level::Auto => &["--permission-mode", "auto"],
        Level::Full => &[
            "--permission-mode",
            "bypassPermissions",
            "--allow-dangerously-skip-permissions",
        ],
        Level::None | Level::ReadOnly => {
            return Err(Error {
                kind: Kind::Refused,
                message: format!(
                    "claude: a session has no level {} yet",
                    profile.level.name()
                ),
            });
        }
    };
    args.extend(mode.iter().map(|a| a.to_string()));
    args.extend(["--permission-prompt-tool".into(), "stdio".into()]);
    let servers = mcp_config(spec);
    match profile.settings {
        Settings::None => args.extend([
            "--setting-sources=".into(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            servers,
        ]),
        Settings::User if !spec.additions.mcp_servers.is_empty() => {
            args.extend(["--mcp-config".into(), servers]);
        }
        Settings::User => {}
    }
    args.push(match opening {
        Opening::New(id) => format!("--session-id={id}"),
        Opening::Resume(id) => format!("--resume={id}"),
    });
    if let Some(model) = model {
        args.extend(["--model".into(), model.to_string()]);
    }
    let mut disallowed = options.disallowed_tools.clone();
    match &options.tools {
        Some(tools) => args.extend(["--tools".into(), tools.join(",")]),
        None if !profile.web => disallowed.extend(CLAUDE_WEB_TOOLS.map(String::from)),
        None => {}
    }
    if !profile.folders.is_empty() {
        args.push("--add-dir".into());
        args.extend(profile.folders.iter().map(|f| f.display().to_string()));
    }
    if !options.allowed_tools.is_empty() {
        args.push("--allowedTools".into());
        args.extend(options.allowed_tools.iter().cloned());
    }
    if !disallowed.is_empty() {
        args.push("--disallowedTools".into());
        args.extend(disallowed);
    }
    if let Some(budget) = options.budget_usd {
        args.extend(["--max-budget-usd".into(), budget.to_string()]);
    }
    if !profile.keep_session {
        args.push("--no-session-persistence".into());
    }
    // An empty system prompt leaves Claude's own.
    if let Some(system) = spec.system_prompt.as_ref().filter(|s| !s.is_empty()) {
        args.extend(["--system-prompt".into(), system.clone()]);
    }
    args.extend(options.extra_args_unchecked.iter().cloned());

    let mut env = BTreeMap::new();
    if let Some(effort) = profile.effort {
        env.insert(
            "CLAUDE_CODE_EFFORT_LEVEL".into(),
            effort_value(effort).into(),
        );
    }
    if options.disable_auto_memory {
        env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    }
    if options.disable_project_instructions {
        env.insert("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into());
    }
    Ok(CommandLine {
        args,
        env,
        answer_file: None,
    })
}

/// The spec's MCP servers as `--mcp-config` takes them: `{"mcpServers": {name: {command, args,
/// env}}}`.
fn mcp_config(spec: &RunSpec) -> String {
    let servers: Map<String, Value> = spec
        .additions
        .mcp_servers
        .iter()
        .map(|server| {
            (
                server.name.clone(),
                json!({
                    "command": server.command.first().cloned().unwrap_or_default(),
                    "args": server.command.iter().skip(1).collect::<Vec<_>>(),
                    "env": server.env,
                }),
            )
        })
        .collect();
    json!({"mcpServers": servers}).to_string()
}

/// A new session id: a random (version 4) UUID, which `--session-id` takes.
fn new_session_id() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|e| failed(format!("can't make a session id: {e}")))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// A control request of the client's, named `key`, as `(key, message)`.
fn control_request(key: String, request: Value) -> (String, Value) {
    let message = json!({"type": "control_request", "request_id": key, "request": request});
    (key, message)
}

/// The message that interrupts the running turn, request `id`.
pub(super) fn interrupt(id: i64) -> Value {
    control_request(format!("interrupt-{id}"), json!({"subtype": "interrupt"})).1
}

/// The user message that sends `blocks` to the session `session_id`: one text block's text as
/// it is, as the source sends a prompt, and any other blocks as a list.
pub(super) fn user_message(session_id: &str, blocks: Vec<Value>) -> Value {
    let content = match blocks.as_slice() {
        [block] if block["type"] == "text" && block["text"].is_string() => block["text"].clone(),
        _ => Value::Array(blocks),
    };
    json!({"type": "user", "message": {"role": "user", "content": content},
           "parent_tool_use_id": null, "session_id": session_id})
}

/// A successful control response to Claude's request `request_id`.
fn success(request_id: &str, response: Value) -> Value {
    json!({"type": "control_response",
           "response": {"subtype": "success", "request_id": request_id, "response": response}})
}

/// Reads a session's lines into events, as `run_once` reads them.
#[derive(Default)]
pub(crate) struct Reader {
    stream: ClaudeStream,
}

/// A permission prompt waiting for the user's answer: Claude's request id, the call's input, and
/// the question texts when it asks questions (`AskUserQuestion`).
#[derive(Debug)]
pub(crate) struct Pending {
    request_id: String,
    input: Value,
    questions: Option<Vec<String>>,
}

impl Pending {
    /// The control response that answers the prompt with `answer`, or why `answer` doesn't fit.
    pub(super) fn reply(&self, answer: &Answer) -> Result<Value, String> {
        match (&self.questions, answer) {
            (_, Answer::Cancel) => Ok(self.denied()),
            (None, Answer::Option(id)) if id == ALLOW => Ok(self.allowed(self.input.clone())),
            (None, Answer::Option(id)) if id == DENY => Ok(self.denied()),
            (None, Answer::Option(id)) => Err(format!(
                "{id} isn't one of the request's options: {ALLOW}, {DENY}"
            )),
            (None, Answer::Text(_)) => {
                Err("an approval is answered with one of its options".into())
            }
            (Some(_), Answer::Option(_)) => {
                Err("a question is answered with text, one per question".into())
            }
            (Some(questions), Answer::Text(texts)) => {
                if texts.len() != questions.len() {
                    return Err(format!(
                        "the request asks {} questions, and the answer answers {}",
                        questions.len(),
                        texts.len()
                    ));
                }
                if texts.iter().any(|text| text.trim().is_empty()) {
                    return Err("an answer can't be empty".into());
                }
                let answers: Map<String, Value> = questions
                    .iter()
                    .zip(texts)
                    .map(|(question, text)| (question.clone(), Value::String(text.clone())))
                    .collect();
                let mut input = self.input.clone();
                input["answers"] = Value::Object(answers);
                Ok(self.allowed(input))
            }
        }
    }

    /// The control response that denies the prompt.
    pub(super) fn denied(&self) -> Value {
        success(
            &self.request_id,
            json!({"behavior": "deny", "message": DENIED}),
        )
    }

    fn allowed(&self, input: Value) -> Value {
        success(
            &self.request_id,
            json!({"behavior": "allow", "updatedInput": input}),
        )
    }
}

/// The `can_use_tool` request `request_id` as the user sees it, AskUserQuestion's questions or
/// an approval of the call, with what waits for the answer; or, when nobody can answer it, the
/// denial that answers it now.
fn asked(request_id: &str, request: &Value) -> Result<(Event, Pending), Value> {
    let tool = request["tool_name"].as_str().unwrap_or_default();
    let input = match &request["input"] {
        Value::Object(input) => Value::Object(input.clone()),
        _ => Value::Object(Map::new()),
    };
    if tool == "AskUserQuestion"
        && let Some(questions) = questions(&input)
    {
        let texts: Vec<String> = questions.iter().map(|q| q.question.clone()).collect();
        let distinct = texts.iter().collect::<BTreeSet<_>>().len() == texts.len();
        if !distinct || questions.iter().any(|q| q.multiple) {
            return Err(success(
                request_id,
                json!({"behavior": "deny", "message": UNANSWERABLE}),
            ));
        }
        return Ok((
            Event::QuestionAsked {
                request_id: request_id.to_string(),
                questions,
            },
            Pending {
                request_id: request_id.to_string(),
                input,
                questions: Some(texts),
            },
        ));
    }
    let title = match request["title"].as_str() {
        Some(title) => title.to_string(),
        None if tool.is_empty() => "Claude asks to use a tool".into(),
        None => tool_title(tool, &input),
    };
    let option = |id: &str, label: &str, kind| ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    };
    Ok((
        Event::ApprovalRequested {
            request_id: request_id.to_string(),
            title,
            detail: serde_json::to_string_pretty(&input).ok(),
            options: vec![
                option(ALLOW, "Allow", ApprovalKind::AllowOnce),
                option(DENY, "Deny", ApprovalKind::RejectOnce),
            ],
        },
        Pending {
            request_id: request_id.to_string(),
            input,
            questions: None,
        },
    ))
}

/// AskUserQuestion's questions, when its input holds a list of them, each with its text.
fn questions(input: &Value) -> Option<Vec<Question>> {
    let list = input["questions"]
        .as_array()
        .filter(|list| !list.is_empty())?;
    list.iter()
        .map(|item| {
            let question = item["question"].as_str().filter(|q| !q.trim().is_empty())?;
            Some(Question {
                question: question.to_string(),
                options: item["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| option["label"].as_str().map(str::to_string))
                    .collect(),
                multiple: item["multiSelect"] == true,
            })
        })
        .collect()
}

fn reader(state: &mut State) -> &mut ClaudeStream {
    match &mut state.reader {
        AnyReader::Claude(reader) => &mut reader.stream,
        AnyReader::Acp(_) => unreachable!("a Claude line on an ACP session"),
    }
}

impl Conn {
    /// One line Claude wrote.
    pub(super) fn claude_line(&self, state: &mut State, text: &str) {
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            self.claude_events(state, text);
            return;
        };
        match line["type"].as_str() {
            Some("control_response") => self.claude_response(state, line),
            Some("control_request") => self.claude_request(state, line),
            // Claude withdrew a prompt: it can't be answered any more.
            Some("control_cancel_request") => {
                if let (Some(id), Some(active)) = (line["request_id"].as_str(), state.turn.as_mut())
                {
                    active.pending.remove(id);
                }
                if state.turn.is_some() {
                    state.emit(raw(line));
                }
            }
            Some("result") => self.claude_result(state, text, &line),
            _ => {
                if line["type"] == "system"
                    && line["subtype"] == "init"
                    && let Some(version) = line["claude_code_version"].as_str()
                {
                    state.agent.version = Some(version.to_string());
                }
                self.claude_events(state, text);
            }
        }
    }

    /// The events a line of the turn's stream says, without the stream's own turn start and
    /// end, which the session says; nothing outside a turn.
    fn claude_events(&self, state: &mut State, text: &str) {
        if state.turn.is_none() {
            return;
        }
        let events: Vec<Event> = reader(state)
            .line(text)
            .into_iter()
            .filter(|e| !matches!(e, Event::TurnStarted { .. } | Event::TurnEnded { .. }))
            .collect();
        state.emit_all(events);
    }

    /// The answer to one of the client's control requests: a call's result, or an interrupt's
    /// acknowledgement, which matters only when it failed.
    fn claude_response(&self, state: &mut State, line: Value) {
        let response = &line["response"];
        let succeeded = response["subtype"] == "success";
        match response["request_id"]
            .as_str()
            .and_then(|key| state.calls.remove(key))
        {
            Some(sender) => {
                let outcome = if succeeded {
                    Ok(response.get("response").cloned().unwrap_or(Value::Null))
                } else {
                    let error = response["error"]
                        .as_str()
                        .map_or_else(|| response.to_string(), str::to_string);
                    Err(json!({"message": error}))
                };
                let _ = sender.send(outcome);
            }
            None if !succeeded && state.turn.is_some() => state.emit(raw(line)),
            None => {}
        }
    }

    /// A control request of Claude's: a permission prompt waits for [`super::Turn::respond`],
    /// or is denied when no turn can take it; any other gets an error.
    fn claude_request(&self, state: &mut State, line: Value) {
        let Some(id) = line["request_id"].as_str().map(str::to_string) else {
            if state.turn.is_some() {
                state.emit(raw(line));
            }
            return;
        };
        let request = &line["request"];
        if request["subtype"] != "can_use_tool" {
            self.send(json!({"type": "control_response",
                             "response": {"subtype": "error", "request_id": id,
                                          "error": "Unsupported control request"}}));
            if state.turn.is_some() {
                state.emit(raw(line));
            }
            return;
        }
        let taking = state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_none());
        match asked(&id, request) {
            Ok((_, pending)) if !taking => self.send(pending.denied()),
            Ok((event, pending)) => {
                state
                    .turn
                    .as_mut()
                    .expect("taking")
                    .pending
                    .insert(id, Waiting::Claude(pending));
                state.emit(event);
            }
            Err(reply) => {
                self.send(reply);
                if state.turn.is_some() {
                    state.emit(raw(line));
                }
            }
        }
    }

    /// The turn's result: the turn is over, interrupted when Claude says it aborted, or when it
    /// was cancelled and didn't complete.
    fn claude_result(&self, state: &mut State, text: &str, line: &Value) {
        if state.turn.is_none() {
            return;
        }
        let mut usage = None;
        let (mut reason, mut error) = (EndReason::Completed, None);
        for event in reader(state).line(text) {
            match event {
                Event::Usage { .. } => usage = Some(event),
                Event::TurnEnded {
                    reason: ended,
                    error: why,
                } => (reason, error) = (ended, why),
                other => state.emit(other),
            }
        }
        let cancelled = state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_some());
        let aborted = matches!(
            line["terminal_reason"].as_str(),
            Some("aborted_streaming" | "aborted_tools")
        ) || line["stop_reason"]
            .as_str()
            .is_some_and(|stop| stop.contains("interrupt"));
        let deferred = line["stop_reason"] == "tool_deferred"
            || line["terminal_reason"] == "tool_deferred"
            || line
                .get("deferred_tool_use")
                .is_some_and(|call| !call.is_null());
        let (reason, error) = if aborted || (cancelled && reason != EndReason::Completed) {
            (EndReason::Interrupted, None)
        } else if deferred {
            (
                EndReason::Failed,
                Some("claude deferred a tool call, which a session doesn't take up".into()),
            )
        } else {
            (reason, error)
        };
        self.turn_over(state, reason, error, usage);
    }
}
