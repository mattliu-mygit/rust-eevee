//! Codex's `app-server` as a session speaks it: one `codex app-server` process per session,
//! JSON-RPC objects one per line on its stdin and stdout, without a `jsonrpc` field, as the
//! session it is ported from writes them (→ client to Codex, ← Codex to client):
//!
//! ```text
//! → {method: "initialize", id: 0, params: {clientInfo: {name, title, version}}}
//!                                                       ← {id: 0, result: {userAgent, ...}}
//! → {method: "initialized", params: {}}
//! → {method: "thread/start", id, params: {cwd, approvalPolicy, sandbox, [ephemeral], [config]}}
//!   or {method: "thread/resume", id, params: {threadId, cwd, approvalPolicy, sandbox, [config]}}
//!                                                       ← {id, result: {thread: {id, ...}, ...}}
//! → {method: "model/list", id, params: {includeHidden: true, limit: 100, cursor}}, each page,
//!   before a turn that sends an effort         ← {id, result: {data: [...], nextCursor}}
//! → {method: "turn/start", id, params: {threadId, input: [{type: "text", text}], [effort]}}
//!                       ← turn/started, then {id, result: {turn: {id}}}, the turn's items, ...,
//!                         turn/completed {threadId, turn: {id, status, error}}
//! → {method: "turn/steer", id, params: {threadId, expectedTurnId, input}}
//! → {method: "turn/interrupt", id, params: {threadId, turnId}}
//! ← {method: "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" |
//!    "item/permissions/requestApproval" | "item/tool/requestUserInput" |
//!    "mcpServer/elicitation/request", id, params}
//!                                                       → {id, result} or {id, error}
//! ```
//!
//! On a provider the app-server runs in the session's environment, as the agent's own user, its
//! output through the redactor, its thread's `cwd` the folder it started in there.
//!
//! The session's app-server runs from [`open`] until the session stops, every turn on it; or,
//! as the source runs one app-server for all of its sessions, many sessions share one
//! ([`CodexServer`], `session/codex_server.rs`), each a thread on it, opened as above but for
//! `initialize`, which the server sent once. Its command line is `codex app-server`, with `-c model=<JSON string>`
//! as the source passes the model, and the shared settings as `run_once` maps them onto Codex's
//! config: the workspace-write sandbox's network (`sandbox_workspace_write.network_access`,
//! always said at `ask` and `auto`) and writable folders, web search (`web_search="disabled"`
//! without `web`; `"live"` with `web` and `settings: none`), and
//! [`CodexOptions::disabled_mcp_servers`]. The product's MCP servers
//! ([`crate::spec::Additions::mcp_servers`]) go in the thread's `config` instead, with
//! `thread/start` and `thread/resume`, so each thread on a shared app-server has its own: one key
//! per server, `mcp_servers.<name>` = `{command, args, env}` (the first word of the server's
//! command, the rest, and its variables), a dotted path of Codex's config as `-c` takes one, which
//! replaces a server of the user's by that name whole. A name other than letters, digits, `-`,
//! and `_`, which a dotted path can't hold unquoted, a server with no command, and one
//! `disabled_mcp_servers` also names are refused. Codex asks before a server's tool call as its
//! approval policy says, unless [`CodexOptions::approved_mcp_servers`] names the server, whose
//! table then has `default_tools_approval_mode = "approve"`, with which Codex calls its tools
//! without asking (a name not among the spec's servers is refused). At `ask` (`untrusted`)
//! Codex 0.162.1 asks before the tool call of a server it doesn't approve, a server of the
//! user's config included, with `mcpServer/elicitation/request`, which eevee takes as an
//! approval (below). The thread's policy is per level:
//!
//! | Level  | `approvalPolicy` | `sandbox`            |
//! | ------ | ---------------- | -------------------- |
//! | `ask`  | `untrusted`      | `workspace-write`    |
//! | `auto` | `on-request`     | `workspace-write`    |
//! | `full` | `never`          | `danger-full-access` |
//!
//! `auto` is the source's own (every session it starts or resumes): commands and edits run in
//! the workspace-write sandbox, and Codex asks before what the sandbox doesn't allow. `ask` asks
//! before anything but the reads Codex trusts, workspace edits included. `full` (only with
//! [`crate::spec::RunSpec::allow_full_locally`] on this machine) asks for nothing and has no
//! sandbox. Levels `none` and `read_only` have no session yet. `settings: none` runs in an
//! isolated home (Codex's own, holding its login, outside the run's), where no config of the
//! user's loads. Unlike `run_once`'s `codex exec`, the app-server gets no `--ignore-user-config`
//! or `--ignore-rules`: it relies on the isolated `CODEX_HOME` alone, which holds no config or
//! rules of the user's. `keep_session: false` starts an `ephemeral` thread. Effort goes with each
//! `turn/start`, as the source sends it: the turn's own ([`super::TurnOptions`]), else the
//! spec's; since Codex may keep a turn's effort for the turns after it, a turn naming none after
//! one that sent one is refused when the spec names none, a carried session's across its pauses
//! too; a session resumed by id ([`super::Session::resume`]) can't know what an earlier
//! session's turns sent, so a product that names efforts per turn names one in the spec too, or
//! on every turn. Codex takes an effort its model doesn't list without an error, so before a
//! turn that sends one eevee reads `model/list` as [`CodexServer::models`] does (the source
//! reads it before each turn too) and refuses the effort unless the list holds the thread's
//! model, as `thread/start` or `thread/resume` named it, once, with that effort; a list that
//! can't be read fails the turn with its error, and a thread whose model Codex didn't name is
//! `Protocol`. Nothing is sent then, and a turn naming no effort still runs. The same holds on a
//! shared app-server and on a provider, where [`super::Session::codex_models`] reads the list
//! from the session's own app-server. A turn's context budget can only be
//! the thread's own: the source reloads the thread (`thread/unsubscribe`, then `thread/resume`
//! with the new config) to change it, which waits for a shared app-server here; a new thread's first prompt opens with the system
//! prompt, as `run_once` gives Codex one. [`CodexOptions::context_budget`] goes in the thread's
//! config (`model_auto_compact_token_limit`) on Codex 0.153.4, as the source sets it, through
//! Codex's last tested version, whose config schema still has the key; it is refused on any
//! other version, as the source refuses it, since a Codex whose config lacks the key could
//! ignore it.
//!
//! A turn's notifications for the session's thread and the turn Codex named (`turn/started`, or
//! `turn/start`'s result, which [`super::Session::turn`] waits for) become events; those of other
//! threads and turns are left in the transcript. Messages stream (`item/agentMessage/delta`) and
//! end with their item; a completed reasoning item is [`Event::Thinking`]; a context compaction
//! item is a status, then [`Event::Compacted`], naming its thread and keyed as the source keys
//! it (`[turnId, itemId]` as JSON); commands, file changes, MCP and dynamic tool
//! calls, web searches, and other items are tool steps, titled as the source titles them;
//! `thread/tokenUsage/updated`'s per-call counts add up to the turn's [`Event::Usage`]; an
//! `error` notification is a status. Deltas their items repeat (reasoning, command output,
//! file-change output), the turn's own echoed prompt, `thread/status/changed`, and the
//! deprecated `thread/compacted` are left out, as the source leaves them out; anything else is
//! [`Event::Raw`].
//!
//! Sub-agents are threads of their own. A thread Codex starts whose parent is the session's
//! thread or one of its sub-agents (`thread/started` with `parentThreadId`), each receiver of a
//! `spawnAgent` call (`collabAgentToolCall`), and the agent a `subAgentActivity` item names, is
//! a sub-agent of the turn: the calls and activity are [`Event::SubAgent`]s, keyed by the
//! sub-agent's thread, naming the item that reported them and, for a call, the sub-agent's
//! status as Codex names it (`agentsStates`), and everything on a sub-agent's thread, its turns included, comes as an
//! [`Event::SubAgentEvent`] of that thread; but its approval requests and questions, which the
//! turn's user answers, come top-level, like the session thread's own. A turn's sub-agents are forgotten when the
//! next turn starts, as the source forgets them. When a turn is interrupted, its sub-agents'
//! waiting requests are rejected first; once a turn has ended, its sub-agents' turns still
//! running are interrupted, as the source interrupts them once the turn's owner lets it go.
//! Such an interrupt, and a failed turn's (below), is eevee's own: as in the source, Codex must
//! confirm it within 1 s (by answering it, or ending the turn), or the app-server is stopped and
//! the session closed, since Codex would otherwise go on acting with no turn to bound it; an
//! error answer to it stops Codex too. A user's interrupt, a timeout's, and a stop keep the
//! shared 30 s grace.
//!
//! Each request of Codex's becomes an [`Event::ApprovalRequested`] (request id `string:<id>` or
//! `number:<id>`, as the source keeps the two apart) offering `accept` and `decline`, with the
//! operation, scope (Codex's reason), and particulars the source gives it; an MCP tool call's
//! (below) with its own; or, for user input,
//! an [`Event::QuestionAsked`] whose answers go by question id: text in order, or
//! [`Answer::Answers`], several per question, every question's. Only an
//! `accept` approves: a permissions request is granted exactly the profile it asked for (read
//! as the source reads it, so a field it doesn't know makes the request invalid), for the turn.
//! `decline`, and an explicit cancel, decline; a cancelled question is answered with an error.
//!
//! An `mcpServer/elicitation/request` (`McpServerElicitationRequestParams` of Codex's
//! `app-server generate-json-schema`: `threadId`, `turnId`, `serverName`, and an MCP
//! elicitation by `mode`) is Codex asking before an MCP tool call when it is a `form` whose
//! `_meta.codex_approval_kind` is `mcp_tool_call` and whose `requestedSchema` has no fields,
//! as Codex's own clients tell it apart. Its title is Codex's `message` (`Allow the chat MCP
//! server to run tool "greet"?`), its operation `MCP tool call`, its scope the server's name,
//! and its particulars `{"kind": "mcpToolCall", "server", "tool", "arguments"}` (`_meta`'s
//! `tool_name`, which Codex 0.162.1 doesn't send, and `tool_params`). It offers `accept`
//! (`{action: "accept"}`), `accept_session` and `accept_always` when `_meta.persist` names
//! `session` and `always` (`{action: "accept", _meta: {persist}}`: for the rest of the
//! session, and for good, which Codex records in its config, the user's own with `settings:
//! user`), and `decline` (`{action: "decline"}`: Codex skips the call, telling the model the
//! user rejected it, and the turn goes on), which a cancel answers too. Any other elicitation
//! (a form with fields, a link to open, or another kind of Codex's) is an MCP server asking
//! for input nobody here can give: it is declined at once, and an [`Event::Status`] says so,
//! naming the server; the turn goes on. One Codex ties to no turn (`turnId` null) is refused as
//! any request naming none.
//!
//! Requests a turn's end leaves waiting get JSON-RPC errors, as the source sends them: "Turn
//! completed before a response", "Turn was cancelled", "Owning root was cancelled", "Child turn
//! completed before a response"; a request that comes while the turn is cancelled, or names no
//! running turn, gets one at once. A request eevee doesn't take, or can't read, is refused with
//! an error and fails the turn (`Protocol`), which is then interrupted; a request id Codex uses
//! twice, or a broken message, breaks the protocol: the turn fails and the app-server is stopped,
//! as the source stops it.
//!
//! [`super::Turn::steer`] is Codex's own `turn/steer`: the text goes into the running turn,
//! which goes on, and ends once. [`super::Turn::interrupt`] sends `turn/interrupt` (once
//! Codex has named the turn), and the turn ends interrupted when Codex answers it, or says the
//! turn ended.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::codex_server::{CodexServer, ModelInfo};
use super::{
    Answer, Conn, Done, Link, Pending as Waiting, Reader as AnyReader, SETUP_TIMEOUT, Session,
    State, TurnOptions, Wire, check_options, protocol,
};
use crate::error::{Error, Kind};
use crate::events::{
    AgentInfo, ApprovalKind, ApprovalOption, EndReason, Event, FileChange, FileChangeKind,
    Question, StepStatus, ToolCall, ToolKind, labelled,
};
use crate::once::Transcript;
use crate::registry::Cli;
use crate::spec::{Agent, CodexOptions, Effort, Level, RunSpec, Settings};
use crate::streams::result_text;
use eevee_os::process::GRACE;

/// Codex's name in events.
const AGENT: &str = "codex";
const SOURCE: &str = "codex";
const ACCEPT: &str = "accept";
const DECLINE: &str = "decline";
/// An MCP tool call's approval for the rest of the session, and for good: Codex's `persist`.
const ACCEPT_SESSION: &str = "accept_session";
const ACCEPT_ALWAYS: &str = "accept_always";
/// Codex's request that asks before an MCP server's tool call, or forwards a server's own
/// elicitation.
const ELICITATION: &str = "mcpServer/elicitation/request";
/// The oldest Codex version a context budget is set on, the one the source sets it on; it is set
/// on every version from this one through Codex's last tested one, whose config still has
/// `model_auto_compact_token_limit` and whose `thread/start` and `thread/resume` still take a
/// `config` of overrides (checked in Codex 0.162.1's `app-server generate-json-schema`).
const BUDGET_FROM: &str = "0.153.4";
/// Why a turn naming no effort is refused after a turn that named one, when the spec names none.
pub(super) const KEPT_EFFORT: &str = "codex may keep an earlier turn's effort for the turns after \
                                      it, and the spec names none to send instead: name the \
                                      turn's effort";
/// Why a turn asking for a context budget other than its thread's, `budget`, is refused.
pub(super) fn other_budget(budget: Option<u32>) -> String {
    format!(
        "codex: a turn's context_budget can only be the thread's own ({}); another needs Codex \
         to reload the thread",
        budget.map_or_else(|| "none".to_string(), |b| b.to_string())
    )
}

/// How long Codex has to confirm an interrupt eevee sends on its own (a failed turn's, a
/// sub-agent's once its turn has ended) before the app-server is stopped, as the source stops it.
const CONFIRM: Duration = Duration::from_secs(1);
/// How many answered request ids are remembered, so one used again is caught.
const REMEMBERED: usize = 256;
/// The requests eevee takes.
pub(super) const KNOWN_REQUESTS: [&str; 5] = [
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "item/tool/requestUserInput",
    "item/permissions/requestApproval",
    ELICITATION,
];
/// Notifications whose content their items repeat once completed.
const REPEATED: [&str; 5] = [
    "item/reasoning/summaryTextDelta",
    "item/reasoning/textDelta",
    "item/reasoning/summaryPartAdded",
    "item/commandExecution/outputDelta",
    "item/fileChange/outputDelta",
];
/// The notifications the turn's own handling needs whole.
const RECOGNIZED: [&str; 6] = [
    "turn/started",
    "turn/completed",
    "item/agentMessage/delta",
    "item/started",
    "item/completed",
    "item/fileChange/patchUpdated",
];
/// An item's fields that are its result rather than its call.
const RESULT_FIELDS: [&str; 10] = [
    "id",
    "type",
    "status",
    "aggregatedOutput",
    "exitCode",
    "durationMs",
    "result",
    "error",
    "contentItems",
    "success",
];

/// Refuses what a Codex session can't keep, before anything starts.
pub(super) fn refuse(spec: &RunSpec) -> Result<(), Error> {
    let profile = &spec.profile;
    // `network: false` at full is RunSpec::check's to refuse (`check_codex`).
    let disabled = match &spec.agent {
        Agent::Codex { options, .. } => options.disabled_mcp_servers.as_slice(),
        _ => &[],
    };
    for server in &spec.additions.mcp_servers {
        // The name is a key of the thread's config, a dotted path, as `disabled_mcp_servers`'.
        if server.name.is_empty()
            || !(server.name.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::refused(format!(
                "codex: a session starts only MCP servers named with letters, digits, - and _, \
                 not {:?}",
                server.name
            )));
        }
        if disabled.contains(&server.name) {
            return Err(Error::refused(format!(
                "codex: the MCP server {} is both in additions.mcp_servers and \
                 options.disabled_mcp_servers",
                server.name
            )));
        }
        if server.command.is_empty() {
            return Err(Error::refused(format!(
                "codex: the MCP server {} has no command",
                server.name
            )));
        }
    }
    if spec.resume.is_some() && !profile.keep_session {
        return Err(Error::refused(
            "codex can't resume a thread with keep_session: false: a resumed thread is kept",
        ));
    }
    Ok(())
}

/// The app-server's command line for `spec`.
pub(super) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &CodexOptions,
) -> Vec<String> {
    let profile = &spec.profile;
    let mut args = vec!["app-server".to_string()];
    let mut config = |value: String| args.extend(["-c".into(), value]);
    if let Some(model) = model {
        // A JSON string is a TOML basic string, which `-c` parses.
        config(format!("model={}", Value::String(model.to_string())));
    }
    if matches!(profile.level, Level::Ask | Level::Auto) {
        config(format!(
            "sandbox_workspace_write.network_access={}",
            profile.network
        ));
        if !profile.folders.is_empty() {
            config(format!(
                "sandbox_workspace_write.writable_roots={}",
                json!(profile.folders)
            ));
        }
    }
    for name in &options.disabled_mcp_servers {
        config(format!("mcp_servers.{name}.enabled=false"));
    }
    match (profile.web, profile.settings) {
        (false, _) => config("web_search=\"disabled\"".into()),
        (true, Settings::None) => config("web_search=\"live\"".into()),
        // The user's config decides.
        (true, Settings::User) => {}
    }
    args.extend(options.extra_args_unchecked.iter().cloned());
    args
}

/// The thread's approval policy and sandbox at `level`.
fn policy(level: Level) -> (&'static str, &'static str) {
    match level {
        Level::Ask => ("untrusted", "workspace-write"),
        Level::Full => ("never", "danger-full-access"),
        _ => ("on-request", "workspace-write"),
    }
}

/// Codex's `effort` for `effort`, by Codex's name. A session sends it only when the thread's
/// model lists it ([`super::ModelInfo::supported_efforts`], the module docs say how); `run_once`
/// sends it unchecked, having no model list to ask.
pub(crate) fn effort_value(effort: Effort) -> &'static str {
    match effort {
        Effort::Minimal => "minimal",
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
        Effort::Max => "max",
        Effort::Ultra => "ultra",
    }
}

/// The version in Codex's user agent, such as `0.144.1` in `codex-cli/0.144.1 (...)`.
pub(super) fn version(user_agent: &str) -> Option<String> {
    let mut words = user_agent.split_whitespace();
    let first = words.next()?;
    match first.split_once('/') {
        Some((_, version)) if !version.is_empty() => Some(version.to_string()),
        _ => words.next().map(str::to_string),
    }
}

/// A request of the client's to Codex, from the next id.
fn call(conn: &Conn, method: &str, params: Value) -> Result<Value, Error> {
    conn.request(method, |id| {
        (
            id.to_string(),
            json!({"method": method, "id": id, "params": params}),
        )
    })
}

/// Starts Codex's app-server for `spec` and opens its thread: a new one, or `resume`.
pub(super) fn open(
    spec: &RunSpec,
    resume: Option<&str>,
    resumed: Option<&Transcript>,
) -> Result<Session, Error> {
    let (conn, transcript) = Conn::spawn(spec, Some(Cli::Codex), None, None, resumed)?;
    // From here on, dropping the session stops Codex.
    let mut session = Session::new(Link::Agent(Arc::clone(&conn)), transcript);
    let opened = initialize(&conn)
        .and_then(|user_agent| open_thread(&mut session, spec, resume, &conn, &user_agent));
    match opened {
        Ok(()) => Ok(session),
        Err(error) => Err(error.with_transcript(&session.transcript)),
    }
}

/// Opens `spec`'s thread on the shared app-server `server`: a new one, or `spec.resume`.
pub(super) fn open_on(server: &Arc<CodexServer>, spec: &RunSpec) -> Result<Session, Error> {
    let (conn, transcript) = server.attach(spec)?;
    // From here on, dropping the session lets its thread go.
    let mut session = Session::new(Link::Agent(Arc::clone(&conn)), transcript);
    let user_agent = server.user_agent().to_string();
    let resume = spec.resume.as_deref();
    let opened = resume
        .map(|id| server.claim(id, &conn))
        .transpose()
        .and_then(|_claim| open_thread(&mut session, spec, resume, &conn, &user_agent));
    match opened {
        Ok(()) => Ok(session),
        Err(error) => Err(error.with_transcript(&session.transcript)),
    }
}

/// The thread's `config`, the overrides `thread/start` and `thread/resume` take, each key a
/// dotted path of Codex's config: the context budget, and each of the spec's MCP servers as
/// `mcp_servers.<name>`, its whole table (`command`, `args`, `env`), so a server of the user's
/// by that name is replaced rather than merged, with `default_tools_approval_mode = "approve"`
/// for those [`CodexOptions::approved_mcp_servers`] names. Empty when there are none.
fn thread_config(spec: &RunSpec, options: &CodexOptions) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(tokens) = options.context_budget {
        config.insert("model_auto_compact_token_limit".into(), json!(tokens));
    }
    for server in &spec.additions.mcp_servers {
        let mut table = json!({
            "command": server.command[0],
            "args": server.command[1..],
            "env": server.env,
        });
        if options.approved_mcp_servers.contains(&server.name) {
            table["default_tools_approval_mode"] = json!("approve");
        }
        config.insert(format!("mcp_servers.{}", server.name), table);
    }
    config
}

/// Initializes the app-server `conn` has started: its user agent.
pub(super) fn initialize(conn: &Conn) -> Result<String, Error> {
    let initialized = call(conn, "initialize", initialize_params())?;
    conn.send(json!({"method": "initialized", "params": {}}));
    Ok(initialized["userAgent"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

/// `initialize`'s params, as the source sends them, with eevee's name.
pub(super) fn initialize_params() -> Value {
    json!({"clientInfo": {"name": "eevee", "title": "eevee",
                          "version": env!("CARGO_PKG_VERSION")}})
}

/// Starts or resumes the session's thread on the app-server `conn` talks to, which said it is
/// `user_agent` when initialized.
fn open_thread(
    session: &mut Session,
    spec: &RunSpec,
    resume: Option<&str>,
    conn: &Arc<Conn>,
    user_agent: &str,
) -> Result<(), Error> {
    let Agent::Codex { options, .. } = &spec.agent else {
        unreachable!("a Codex spec");
    };
    let version = version(user_agent);
    let tested = Cli::Codex.last_tested_version();
    if options.context_budget.is_some()
        && !version
            .as_deref()
            .is_some_and(|version| crate::version::within(Cli::Codex, version, BUDGET_FROM, tested))
    {
        return Err(Error::refused(format!(
            "codex: context_budget is set only on Codex {BUDGET_FROM} through {tested}, the \
             versions known to take it; \
             this is {}",
            if user_agent.is_empty() {
                "a Codex that doesn't say its version"
            } else {
                user_agent
            }
        )));
    }
    let (approval, sandbox) = policy(spec.profile.level);
    // The folder Codex started in: on a provider, there.
    let cwd = conn.cwd.display().to_string();
    let mut params = json!({"cwd": cwd, "approvalPolicy": approval, "sandbox": sandbox});
    let config = thread_config(spec, options);
    let opened = match resume {
        Some(id) => {
            params = json!({"threadId": id, "cwd": cwd, "approvalPolicy": approval,
                            "sandbox": sandbox});
            if !config.is_empty() {
                params["config"] = Value::Object(config);
            }
            call(conn, "thread/resume", params).map_err(|e| {
                Error::new(
                    e.kind,
                    format!("codex couldn't resume the thread {id}: {}", e.message),
                )
            })?
        }
        None => {
            if !spec.profile.keep_session {
                params["ephemeral"] = json!(true);
            }
            if !config.is_empty() {
                params["config"] = Value::Object(config);
            }
            call(conn, "thread/start", params)?
        }
    };
    session.id = opened["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| protocol("codex opened a thread without an id".into()))?
        .to_string();
    let mut state = conn.lock();
    state.session_id = session.id.clone();
    state.agent = AgentInfo {
        name: AGENT.into(),
        version,
    };
    let reader = reader(&mut state);
    reader.thread = session.id.clone();
    reader.model = opened["model"]
        .as_str()
        .filter(|model| !model.is_empty() && model.len() <= 256)
        .map(str::to_string);
    reader.effort = spec.profile.effort.map(effort_value);
    reader.budget = options.context_budget;
    if resume.is_none()
        && let Some(system) = spec.system_prompt.as_deref().filter(|s| !s.is_empty())
    {
        reader.system = Some(system.to_string());
    }
    drop(state);
    Ok(())
}

/// Starts a turn of `input` on the session's thread, and waits for Codex to name it
/// (`turn/start`'s result), as the source does before it hands the turn out.
pub(super) fn turn(
    conn: &Arc<Conn>,
    input: &str,
    options: &TurnOptions,
) -> Result<(mpsc::Receiver<Event>, Arc<Done>), Error> {
    check_options(Wire::Codex, AGENT, options)?;
    // Refused for what the session's state refuses first, then for its effort, which takes
    // Codex's model/list, and once more for the state, which may have changed meanwhile.
    let (effort, model) = {
        let mut state = conn.lock();
        let effort = admit(&mut state, options)?;
        (effort, reader(&mut state).model.clone())
    };
    if let Some(effort) = effort {
        check_effort(conn, model.as_deref(), effort)?;
    }
    let (sender, events) = mpsc::channel();
    let done = Arc::new(Done::default());
    let (answered, answer) = mpsc::channel();
    let key = {
        let mut state = conn.lock();
        reader(&mut state).turn_effort = admit(&mut state, options)?;
        let text = match reader(&mut state).system.take() {
            Some(system) => format!("{system}\n\n{input}"),
            None => input.to_string(),
        };
        reader(&mut state).begin();
        let key = state.next_id.to_string();
        state.calls.insert(key.clone(), answered);
        conn.prompt(
            &mut state,
            vec![json!({"type": "text", "text": text})],
            sender,
            Arc::clone(&done),
        );
        key
    };
    match answer.recv_timeout(SETUP_TIMEOUT) {
        Ok(Ok(result)) => conn.codex_started(&done, &result),
        Ok(Err(error)) => {
            let mut state = conn.lock();
            if owns(&state, &done) {
                let why = format!(
                    "codex couldn't start the turn: {}",
                    super::acp::error_text(&error)
                );
                conn.end_turn(
                    &mut state,
                    EndReason::Failed,
                    Some(why.clone()),
                    None,
                    Err(Error::failed(why)),
                );
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let mut state = conn.lock();
            state.calls.remove(&key);
            if owns(&state, &done) {
                conn.codex_fatal(
                    &mut state,
                    Kind::Timeout,
                    format!(
                        "codex didn't answer turn/start within {} s",
                        SETUP_TIMEOUT.as_secs()
                    ),
                );
            }
        }
        // The turn ended meanwhile: Codex exited, or the session stopped.
        Err(mpsc::RecvTimeoutError::Disconnected) => {}
    }
    Ok((events, done))
}

/// What the session's state refuses a turn with `options` for (stopped, closed, a turn
/// running, another context budget, or no effort after one Codex may keep), else the effort the
/// turn sends: its own, else the spec's.
fn admit(state: &mut State, options: &TurnOptions) -> Result<Option<&'static str>, Error> {
    if state.stopped {
        return Err(Error::refused("the session has stopped"));
    }
    if let Some(why) = &state.closed {
        return Err(Error::failed(why.clone()));
    }
    if state.turn.is_some() {
        return Err(Error::refused(
            "a turn is running; interrupt or steer it, or wait for it to end",
        ));
    }
    let thread = reader(state);
    if let Some(tokens) = options.context_budget
        && thread.budget != Some(tokens)
    {
        return Err(Error::refused(other_budget(thread.budget)));
    }
    let effort = options.effort.map(effort_value).or(thread.effort);
    if effort.is_none() && thread.sent_effort {
        return Err(Error::refused(KEPT_EFFORT));
    }
    Ok(effort)
}

/// Refuses `effort` unless Codex's `model/list` lists it for the thread's model `model`, since
/// Codex takes an effort its model doesn't list without an error. A list that can't be read
/// fails with its own error, saying the effort couldn't be checked; a thread whose model Codex
/// didn't name is `Protocol`; a model the list doesn't hold, or holds twice, is refused.
fn check_effort(conn: &Conn, model: Option<&str>, effort: &str) -> Result<(), Error> {
    let Some(model) = model else {
        return Err(protocol(format!(
            "codex opened the thread without naming its model, so the effort {effort} can't be \
             checked against model/list"
        )));
    };
    let models = models(conn).map_err(|error| unchecked(effort, error))?;
    check_listed(
        &models,
        model,
        effort,
        "the thread's",
        "send the turn without one",
    )
}

/// `error`, why `model/list` couldn't be had, saying the effort `effort` couldn't be checked.
pub(crate) fn unchecked(effort: &str, error: Error) -> Error {
    Error::new(
        error.kind,
        format!(
            "codex: the effort {effort} can't be checked against model/list: {}",
            error.message
        ),
    )
}

/// Refuses `effort` unless `models`, `model/list`'s, lists `model` once, with that effort, for
/// a session's turn ([`check_effort`]) and a one-shot run (`crate::once::run_once_on`). `whose`
/// says whose model it is ("the thread's"), and `without` how to go on unchecked. A model listed
/// twice is `Protocol`.
pub(crate) fn check_listed(
    models: &[ModelInfo],
    model: &str,
    effort: &str,
    whose: &str,
    without: &str,
) -> Result<(), Error> {
    let mut listed = models.iter().filter(|info| info.id == model);
    match (listed.next(), listed.next()) {
        (Some(info), None) if info.supported_efforts.iter().any(|known| known == effort) => Ok(()),
        (Some(info), None) => Err(Error::refused(format!(
            "codex: the model {model} takes the efforts {}, not {effort}",
            match info.supported_efforts.join(", ") {
                none if none.is_empty() => "none listed".to_string(),
                listed => listed,
            }
        ))),
        (None, _) => Err(Error::refused(format!(
            "codex: model/list doesn't list {whose} model {model}, so the effort {effort} can't \
             be checked; {without}"
        ))),
        (Some(_), Some(_)) => Err(protocol(format!(
            "codex's model/list lists the model {model} more than once"
        ))),
    }
}

/// The models the app-server `conn` talks to offers, as [`CodexServer::models`] reads them.
pub(super) fn models(conn: &Conn) -> Result<Vec<ModelInfo>, Error> {
    super::codex_server::read_models(|params| call(conn, "model/list", params))
}

/// Whether the running turn is the one `done` ends.
fn owns(state: &State, done: &Arc<Done>) -> bool {
    state
        .turn
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(&active.done, done))
}

/// The `turn/start` request sending `input` (text blocks, as Codex takes them) as turn `id`.
pub(super) fn turn_start(state: &mut State, id: i64, input: Vec<Value>) -> Value {
    let reader = reader(state);
    let mut params = json!({"threadId": reader.thread, "input": input});
    if let Some(effort) = reader.turn_effort {
        params["effort"] = json!(effort);
        reader.sent_effort = true;
    }
    json!({"method": "turn/start", "id": id, "params": params})
}

fn reader(state: &mut State) -> &mut Reader {
    match &mut state.reader {
        AnyReader::Codex(reader) => reader,
        _ => unreachable!("a Codex line on another session"),
    }
}

/// What a Codex session keeps between its lines: its thread, and the running turn's state.
#[derive(Default)]
pub(crate) struct Reader {
    /// The session's thread.
    thread: String,
    /// The thread's model, as `thread/start` or `thread/resume` named it; `None` when it named
    /// none, so no effort can be checked against its model's.
    model: Option<String>,
    /// The spec's effort, sent with every turn that names none of its own.
    effort: Option<&'static str>,
    /// The effort the running turn's `turn/start` sends.
    turn_effort: Option<&'static str>,
    /// Whether a `turn/start` has sent an effort, which Codex may keep for the turns after it.
    sent_effort: bool,
    /// The thread's context budget (`model_auto_compact_token_limit`), the spec's.
    budget: Option<u32>,
    /// What a new thread's first prompt opens with.
    system: Option<String>,
    /// The running turn's id, once Codex has named it.
    turn_id: Option<String>,
    /// The key of the running turn's `turn/interrupt`, once sent.
    interrupt: Option<String>,
    /// Messages streamed but not yet completed, in the order they started.
    streamed: Vec<(String, String)>,
    /// The turn's usage, its model calls' summed.
    usage: Option<[u64; 4]>,
    /// File changes Codex reported, by thread and item, which its approvals name.
    changes: HashMap<(String, String), Vec<Value>>,
    /// The turn's sub-agents, by thread.
    children: HashMap<String, Child>,
    /// The `subAgentActivity` items already reported.
    activities: HashSet<String>,
    /// The last error Codex reported in the turn.
    last_error: Option<String>,
    /// The request ids Codex used lately.
    seen: VecDeque<String>,
    /// Interrupts eevee sent on its own that Codex hasn't confirmed yet; kept across turns.
    confirming: Vec<Confirming>,
    /// A session on a shared app-server stopped while Codex hadn't named its turn: the key of
    /// that turn's `turn/start`, whose answer names the turn to interrupt, by when, and how long
    /// that was.
    starting: Option<(String, Instant, Duration)>,
}

/// An interrupt Codex must confirm by its deadline: its answer, or the turn's `turn/completed`.
struct Confirming {
    /// The interrupt request's key; `None` when the turn had no id to interrupt.
    key: Option<String>,
    thread: String,
    turn: Option<String>,
    deadline: Instant,
    /// How long Codex had, for the error.
    within: Duration,
}

/// A sub-agent's thread: whose it is, and its turn.
struct Child {
    /// Its turn, and whether that has ended.
    turn: Option<(String, bool)>,
}

impl Reader {
    /// Forgets the last turn's state as a new turn starts.
    fn begin(&mut self) {
        self.turn_id = None;
        self.interrupt = None;
        self.streamed.clear();
        self.usage = None;
        self.changes.clear();
        self.children.clear();
        self.activities.clear();
        self.last_error = None;
    }

    /// The final messages of the messages the turn's end cut off.
    pub(super) fn finish(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.streamed)
            .into_iter()
            .filter(|(_, text)| !text.is_empty())
            .map(|(message_id, text)| Event::Message { message_id, text })
            .collect()
    }

    /// The turn's usage, once Codex has said any.
    fn take_usage(&mut self) -> Option<Event> {
        self.usage
            .take()
            .map(|[input, cached, output, write]| Event::Usage {
                input_tokens: input.saturating_sub(cached),
                output_tokens: output,
                cache_read_tokens: cached,
                cache_write_tokens: write,
                cost_usd: None,
            })
    }

    /// Whether `thread` is the session's thread or one of the turn's sub-agents.
    fn knows(&self, thread: &str) -> bool {
        thread == self.thread || self.children.contains_key(thread)
    }

    /// Takes `thread` as a sub-agent of the turn; false when it already was one, or is the
    /// session's own thread.
    fn adopt(&mut self, thread: &str) -> bool {
        if self.knows(thread) {
            return false;
        }
        self.children
            .insert(thread.to_string(), Child { turn: None });
        true
    }
}

/// A request of Codex's waiting for the user's answer.
#[derive(Debug)]
pub(crate) struct Pending {
    /// The request's id as Codex wrote it.
    id: Value,
    kind: Asked,
    /// The sub-agent thread that asked, if not the session's.
    child: Option<String>,
    /// The turn it belongs to.
    turn: String,
}

#[derive(Debug)]
enum Asked {
    Approval,
    Permissions(Value),
    Input(Vec<String>),
    /// An MCP tool call's approval, and whether Codex offered to keep it for the session and
    /// for good.
    McpTool {
        session: bool,
        always: bool,
    },
}

impl Pending {
    /// The message that answers the request with `answer`, or why `answer` doesn't fit it.
    pub(super) fn reply(&self, answer: &Answer) -> Result<Value, String> {
        let result = match (&self.kind, answer) {
            (Asked::Approval, Answer::Option(option)) if option == ACCEPT => {
                json!({"decision": "accept"})
            }
            (Asked::Approval, Answer::Option(option)) if option == DECLINE => {
                json!({"decision": "decline"})
            }
            (Asked::Approval, Answer::Cancel) => json!({"decision": "decline"}),
            (Asked::Permissions(requested), Answer::Option(option)) if option == ACCEPT => {
                json!({"permissions": requested, "scope": "turn"})
            }
            (Asked::Permissions(_), Answer::Option(option)) if option == DECLINE => {
                json!({"permissions": {}, "scope": "turn"})
            }
            (Asked::Permissions(_), Answer::Cancel) => json!({"permissions": {}, "scope": "turn"}),
            (Asked::McpTool { session, always }, Answer::Option(option)) => {
                match (option.as_str(), session, always) {
                    (ACCEPT, _, _) => json!({"action": "accept"}),
                    (ACCEPT_SESSION, true, _) => {
                        json!({"action": "accept", "_meta": {"persist": "session"}})
                    }
                    (ACCEPT_ALWAYS, _, true) => {
                        json!({"action": "accept", "_meta": {"persist": "always"}})
                    }
                    (DECLINE, _, _) => json!({"action": "decline"}),
                    _ => {
                        let offered = mcp_options(*session, *always);
                        let ids: Vec<&str> = offered.iter().map(|o| o.option_id.as_str()).collect();
                        return Err(format!(
                            "the request offers {}, not {option}",
                            ids.join(", ")
                        ));
                    }
                }
            }
            (Asked::McpTool { .. }, Answer::Cancel) => json!({"action": "decline"}),
            (Asked::Approval | Asked::Permissions(_), Answer::Option(option)) => {
                return Err(format!(
                    "the request offers {ACCEPT} and {DECLINE}, not {option}"
                ));
            }
            (Asked::Approval | Asked::Permissions(_) | Asked::McpTool { .. }, Answer::Text(_)) => {
                return Err("an approval takes one of its options, not text".into());
            }
            (Asked::Input(_), Answer::Cancel) => {
                return Ok(self.rejected("The user cancelled the request"));
            }
            (
                Asked::Approval | Asked::Permissions(_) | Asked::McpTool { .. },
                Answer::Answers(_),
            ) => {
                return Err("an approval takes one of its options, not answers".into());
            }
            (Asked::Input(_), Answer::Option(_)) => {
                return Err("questions take text answers, one per question".into());
            }
            // As the source answers them: every question's, by its id.
            (Asked::Input(ids), Answer::Answers(given)) => {
                if given.len() != ids.len() || ids.iter().any(|id| !given.contains_key(id)) {
                    return Err(format!(
                        "the request asks the questions {}; the answers name others",
                        ids.join(", ")
                    ));
                }
                let answers: Map<String, Value> = given
                    .iter()
                    .map(|(id, texts)| (id.clone(), json!({"answers": texts})))
                    .collect();
                json!({"answers": answers})
            }
            (Asked::Input(ids), Answer::Text(texts)) => {
                if texts.is_empty() || texts.len() > ids.len() {
                    return Err(format!(
                        "the request asks {} questions, and {} answers came",
                        ids.len(),
                        texts.len()
                    ));
                }
                // Fewer answers answer the first questions.
                if texts.iter().any(|text| text.trim().is_empty()) {
                    return Err("an answer can't be empty".into());
                }
                let answers: Map<String, Value> = ids
                    .iter()
                    .zip(texts)
                    .map(|(id, text)| (id.clone(), json!({"answers": [text]})))
                    .collect();
                json!({"answers": answers})
            }
        };
        Ok(json!({"id": self.id, "result": result}))
    }

    /// The error that answers the request when nobody did: the turn was cancelled, or, for a
    /// sub-agent's, the turn that owns it.
    pub(super) fn cancelled(&self) -> Value {
        self.rejected(if self.child.is_some() {
            "Owning root was cancelled"
        } else {
            "Turn was cancelled"
        })
    }

    fn rejected(&self, message: &str) -> Value {
        rejection(&self.id, -32004, message)
    }
}

pub(super) fn rejection(id: &Value, code: i64, message: &str) -> Value {
    json!({"id": id, "error": {"code": code, "message": message}})
}

/// A request id as the source keys it: `string:<id>` or `number:<id>`; `None` for one that is
/// neither.
pub(super) fn request_key(id: &Value) -> Option<String> {
    match id {
        Value::String(text) => Some(format!("string:{text}")),
        Value::Number(number) => number.as_i64().map(|n| format!("number:{n}")),
        _ => None,
    }
}

impl Conn {
    /// One line Codex wrote.
    pub(super) fn codex_line(&self, state: &mut State, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            if state.turn.is_some() && !text.trim().is_empty() {
                state.emit(raw(Value::String(text.to_string())));
            }
            return;
        };
        let method = message["method"].as_str().map(str::to_string);
        let has_id = message.get("id").is_some();
        match method {
            Some(method) if has_id || KNOWN_REQUESTS.contains(&method.as_str()) => {
                self.codex_request(state, &method, &message);
            }
            Some(method) => {
                let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                self.codex_notification(state, &method, &params);
            }
            None if has_id => self.codex_response(state, &message),
            None => {
                if state.turn.is_some() {
                    state.emit(raw(message));
                }
            }
        }
    }

    /// An answer to one of the client's requests: a call's, or the turn's interrupt's.
    fn codex_response(&self, state: &mut State, message: &Value) {
        let id = &message["id"];
        let key = id.as_str().map_or_else(|| id.to_string(), str::to_string);
        let outcome = match message.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        if let Some(sender) = state.calls.remove(&key) {
            let _ = sender.send(outcome);
            return;
        }
        if let Some((_, _, within)) = reader(state)
            .starting
            .take_if(|(starting, _, _)| *starting == key)
        {
            // A stopped session's turn, named now: it is interrupted, within the stop's grace.
            if let Ok(result) = outcome
                && let Some(turn) = result["turn"]["id"].as_str().filter(|id| !id.is_empty())
            {
                let thread = reader(state).thread.clone();
                self.interrupt_confirmed(state, thread, Some(turn.to_string()), within);
            }
            return;
        }
        let confirming = &mut reader(state).confirming;
        if let Some(at) = confirming
            .iter()
            .position(|c| c.key.as_deref() == Some(&key))
        {
            let confirmed = confirming.remove(at);
            if let Err(error) = outcome {
                let why = format!(
                    "codex refused to interrupt {}'s turn: {}",
                    confirmed.thread,
                    super::acp::error_text(&error)
                );
                self.codex_stop(state, Kind::Protocol, why);
            }
            return;
        }
        if state.turn.is_none() || reader(state).interrupt.as_deref() != Some(key.as_str()) {
            return;
        }
        reader(state).interrupt = None;
        match outcome {
            // Codex took the interrupt: the turn is over, as the source ends it.
            Ok(_) => {
                self.reject_root(state, "Turn was cancelled");
                let usage = reader(state).take_usage();
                self.turn_over(state, EndReason::Interrupted, None, usage);
            }
            Err(error) => self.codex_fatal(
                state,
                Kind::Protocol,
                format!(
                    "codex refused to interrupt the turn: {}",
                    super::acp::error_text(&error)
                ),
            ),
        }
    }

    /// Codex named the turn in `turn/start`'s `result`: the turn `done` ends, if it still runs.
    fn codex_started(&self, done: &Arc<Done>, result: &Value) {
        let mut state = self.lock();
        if !owns(&state, done) {
            return;
        }
        let Some(id) = result["turn"]["id"].as_str().filter(|id| !id.is_empty()) else {
            self.codex_fatal(
                &mut state,
                Kind::Protocol,
                "codex started a turn without an id".into(),
            );
            return;
        };
        match reader(&mut state).turn_id.clone() {
            Some(named) if named != id => {
                self.codex_fatal(
                    &mut state,
                    Kind::Protocol,
                    format!("codex named the turn {named}, then {id}"),
                );
                return;
            }
            Some(_) => {}
            None => reader(&mut state).turn_id = Some(id.to_string()),
        }
        self.interrupt_if_cancelled(&mut state);
    }

    /// Sends the running turn's `turn/interrupt` once it was cancelled and Codex has named it.
    fn interrupt_if_cancelled(&self, state: &mut State) {
        let cancelled = state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_some());
        let codex = reader(state);
        if !cancelled || codex.interrupt.is_some() {
            return;
        }
        let Some(turn) = codex.turn_id.clone() else {
            return;
        };
        let thread = codex.thread.clone();
        let id = state.next_id;
        state.next_id += 1;
        reader(state).interrupt = Some(id.to_string());
        self.send(json!({"method": "turn/interrupt", "id": id,
                         "params": {"threadId": thread, "turnId": turn}}));
    }

    /// Cancels the running turn once: its sub-agents' waiting requests rejected, then
    /// `turn/interrupt` (once Codex has named the turn), then its own requests rejected.
    pub(super) fn codex_cancel(&self, state: &mut State) {
        let Some(active) = state.turn.as_mut() else {
            return;
        };
        if active.cancelled_at.is_some() {
            return;
        }
        active.cancelled_at = Some(std::time::Instant::now());
        let keys: Vec<String> = active
            .pending
            .iter()
            .filter(|(_, p)| matches!(p, Waiting::Codex(p) if p.child.is_some()))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(asked) = active.pending.remove(&key) {
                self.send(asked.cancelled());
            }
        }
        self.interrupt_if_cancelled(state);
        self.reject_root(state, "Turn was cancelled");
    }

    /// Rejects the running turn's own waiting requests with `message`.
    fn reject_root(&self, state: &mut State, message: &str) {
        let Some(active) = state.turn.as_mut() else {
            return;
        };
        let keys: Vec<String> = active
            .pending
            .iter()
            .filter(|(_, p)| matches!(p, Waiting::Codex(p) if p.child.is_none()))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(Waiting::Codex(asked)) = active.pending.remove(&key) {
                self.send(asked.rejected(message));
            }
        }
    }

    /// Once a turn has ended: interrupts its sub-agents' turns still running, as the source
    /// does once the turn's owner lets it go.
    pub(super) fn codex_turn_closed(&self, state: &mut State) {
        let reader = reader(state);
        let mut running: Vec<(String, String)> = Vec::new();
        for (thread, child) in reader.children.iter_mut() {
            if let Some((turn, ended)) = &mut child.turn
                && !*ended
            {
                *ended = true;
                running.push((thread.clone(), turn.clone()));
            }
        }
        reader.interrupt = None;
        running.sort();
        for (thread, turn) in running {
            self.interrupt_confirmed(state, thread, Some(turn), CONFIRM);
        }
    }

    /// Sends `turn/interrupt` for `thread`'s `turn` on eevee's own account, which Codex must
    /// confirm within `within` ([`CONFIRM`], or a stop's grace) or be stopped
    /// ([`Conn::codex_overdue`]); with no turn to name, Codex is stopped once the time is up.
    fn interrupt_confirmed(
        &self,
        state: &mut State,
        thread: String,
        turn: Option<String>,
        within: Duration,
    ) {
        let key = turn.as_ref().map(|turn| {
            let id = state.next_id;
            state.next_id += 1;
            self.send(json!({"method": "turn/interrupt", "id": id,
                             "params": {"threadId": thread, "turnId": turn}}));
            id.to_string()
        });
        reader(state).confirming.push(Confirming {
            key,
            thread,
            turn,
            deadline: Instant::now() + within,
            within,
        });
    }

    /// Whether an interrupt eevee sent on its own went unconfirmed past [`CONFIRM`]: Codex may
    /// still be acting with no turn to bound it, so it is stopped and the session closed, as the
    /// source stops its app-server. Called by the session's watcher.
    pub(super) fn codex_overdue(&self, state: &mut State) -> bool {
        if state.closed.is_some() {
            return false;
        }
        let now = Instant::now();
        let codex = reader(state);
        if let Some((_, deadline, within)) = &codex.starting
            && now >= *deadline
        {
            let why = format!(
                "codex didn't name the stopped session's turn on {} within {} s, so eevee \
                 stopped it",
                codex.thread,
                within.as_secs_f64()
            );
            self.codex_stop(state, Kind::Protocol, why);
            return true;
        }
        let Some(late) = codex
            .confirming
            .iter()
            .find(|c| now >= c.deadline)
            .map(|c| (c.thread.clone(), c.turn.clone(), c.within))
        else {
            return false;
        };
        let why = match late {
            (thread, Some(turn), within) => format!(
                "codex didn't confirm the interrupt of {thread}'s turn {turn} within {} s, so \
                 eevee stopped it",
                within.as_secs_f64()
            ),
            (thread, None, within) => format!(
                "codex didn't name {thread}'s failed turn within {} s, so eevee stopped it",
                within.as_secs_f64()
            ),
        };
        self.codex_stop(state, Kind::Protocol, why);
        true
    }

    /// A session on a shared app-server stops, which leaves Codex running: its running turn is
    /// interrupted, as the source interrupts a turn its owner drops, and Codex must end it within
    /// the cancel's grace, or the app-server is stopped ([`Conn::codex_overdue`]); a turn Codex
    /// hasn't named yet is interrupted once `turn/start`'s answer names it. Its sub-agents'
    /// turns are interrupted as the turn's end closes it ([`Conn::codex_turn_closed`]). Called
    /// before the stop ends the turn; nothing on a session's own app-server, which the stop
    /// stops.
    pub(super) fn codex_stopping(&self, state: &mut State) {
        if !self.process.shared() {
            return;
        }
        let Some(prompt) = state.turn.as_ref().map(|active| active.prompt_id) else {
            return;
        };
        let within = super::cancel_grace();
        let codex = reader(state);
        let thread = codex.thread.clone();
        match (codex.turn_id.clone(), codex.interrupt.take()) {
            // Interrupted already: its answer, or the turn's end, confirms it.
            (Some(turn), Some(key)) => codex.confirming.push(Confirming {
                key: Some(key),
                thread,
                turn: Some(turn),
                deadline: Instant::now() + within,
                within,
            }),
            (Some(turn), None) => self.interrupt_confirmed(state, thread, Some(turn), within),
            (None, _) => {
                codex.starting = Some((prompt.to_string(), Instant::now() + within, within));
            }
        }
    }

    /// Whether a stopped session still waits for Codex to confirm an interrupt it sent, so its
    /// shared app-server keeps it until Codex has, or stops once the time is up.
    pub(super) fn codex_lingers(&self) -> bool {
        let mut state = self.lock();
        let open = state.closed.is_none();
        let codex = reader(&mut state);
        open && (!codex.confirming.is_empty() || codex.starting.is_some())
    }

    /// Whether `thread` is the session's thread or one of its turn's sub-agents, so a shared
    /// app-server's lines about it are the session's.
    pub(super) fn codex_knows(&self, thread: &str) -> bool {
        let mut state = self.lock();
        !thread.is_empty() && reader(&mut state).knows(thread)
    }

    /// Codex confirmed the interrupt of `thread`'s `turn` by ending it.
    fn codex_confirmed(&self, state: &mut State, thread: &str, turn: &str) {
        reader(state)
            .confirming
            .retain(|c| !(c.thread == thread && c.turn.as_deref() == Some(turn)));
    }

    /// Codex broke its protocol: the turn fails, and Codex is stopped, as the source stops it
    /// (once what was written to it has gone).
    fn codex_fatal(&self, state: &mut State, kind: Kind, why: String) {
        state.closed = Some(why.clone());
        state.calls.clear();
        // Nobody answers the requests still waiting: Codex is going.
        if let Some(active) = state.turn.as_mut() {
            active.pending.clear();
        }
        self.end_turn(
            state,
            EndReason::Failed,
            Some(why.clone()),
            None,
            Err(Error::new(kind, why)),
        );
        // Closing its stdin lets the writer finish what is queued; then Codex is stopped.
        self.process.close_stdin();
        let me = self.me.clone();
        std::thread::spawn(move || {
            std::thread::sleep(GRACE);
            let Some(conn) = me.upgrade() else {
                return;
            };
            // Held across the signal: a stop sets `stopped` under it before stopping Codex.
            let state = conn.lock();
            if !state.stopped && !conn.process.exited() {
                conn.process.kill();
            }
        });
    }

    /// Stops Codex at once and closes the session, `why`: a running turn fails with `kind`.
    fn codex_stop(&self, state: &mut State, kind: Kind, why: String) {
        state.closed = Some(why.clone());
        state.calls.clear();
        reader(state).confirming.clear();
        reader(state).starting = None;
        if let Some(active) = state.turn.as_mut() {
            active.pending.clear();
        }
        self.end_turn(
            state,
            EndReason::Failed,
            Some(why.clone()),
            None,
            Err(Error::new(kind, why)),
        );
        self.process.close_stdin();
        self.process.kill();
    }

    /// The turn fails because of a request or item it can't take, `why`; Codex's turn is
    /// interrupted, as the source's owner interrupts a turn whose stream failed.
    fn codex_turn_failed(&self, state: &mut State, why: String) {
        if state.turn.is_none() {
            return;
        }
        if let Some(active) = state.turn.as_mut() {
            active.cancelled_at.get_or_insert_with(Instant::now);
        }
        let (thread, turn) = {
            let codex = reader(state);
            (codex.thread.clone(), codex.turn_id.clone())
        };
        self.interrupt_confirmed(state, thread, turn, CONFIRM);
        self.end_turn(
            state,
            EndReason::Failed,
            Some(why.clone()),
            None,
            Err(protocol(why)),
        );
    }

    /// A request of Codex's: one the user answers waits for [`super::Turn::respond`]; any other
    /// is answered with an error at once, as the source answers it.
    fn codex_request(&self, state: &mut State, method: &str, message: &Value) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let Some(key) = request_key(&id) else {
            self.send(rejection(&Value::Null, -32600, "Invalid request"));
            return;
        };
        let waiting = state
            .turn
            .as_ref()
            .is_some_and(|active| active.pending.contains_key(&key));
        if waiting {
            self.send(rejection(&id, -32600, "Duplicate server request ID"));
            self.codex_fatal(
                state,
                Kind::Protocol,
                format!("codex sent the request id {key} twice"),
            );
            return;
        }
        if reader(state).seen.contains(&key) {
            self.codex_fatal(
                state,
                Kind::Protocol,
                format!("codex used the request id {key} again after it was answered"),
            );
            return;
        }
        let seen = &mut reader(state).seen;
        if seen.len() == REMEMBERED {
            seen.pop_front();
        }
        seen.push_back(key.clone());
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let thread = params["threadId"].as_str().unwrap_or_default().to_string();
        let turn = params["turnId"].as_str().unwrap_or_default().to_string();
        if !KNOWN_REQUESTS.contains(&method) {
            self.send(rejection(&id, -32601, "Unsupported server request"));
            let ours = state.turn.is_some()
                && thread == reader(state).thread
                && reader(state).turn_id.as_deref() == Some(turn.as_str());
            if ours {
                state.emit(raw(message.clone()));
                self.codex_turn_failed(
                    state,
                    format!("codex sent a request eevee doesn't take: {method}"),
                );
            }
            return;
        }
        if thread.is_empty() || turn.is_empty() {
            self.send(rejection(&id, -32602, "Missing request owner"));
            return;
        }
        let child = (thread != reader(state).thread).then(|| thread.clone());
        let active = state.turn.is_some()
            && match &child {
                None => reader(state).turn_id.as_deref() == Some(turn.as_str()),
                Some(child) => reader(state)
                    .children
                    .get(child)
                    .and_then(|c| c.turn.as_ref())
                    .is_some_and(|(id, ended)| *id == turn && !ended),
            };
        if !active {
            self.send(rejection(&id, -32003, "Request owner is not active"));
            return;
        }
        if state
            .turn
            .as_ref()
            .is_some_and(|active| active.cancelled_at.is_some())
        {
            self.send(rejection(&id, -32004, "Turn is being cancelled"));
            return;
        }
        if method == ELICITATION
            && let Some(what) = not_a_tool_approval(&params)
        {
            // Nobody can answer a form or a link here: decline it, which the server sees as the
            // user's no, rather than leave the turn waiting.
            self.send(json!({"id": id, "result": {"action": "decline"}}));
            let server = params["serverName"].as_str().unwrap_or("unnamed");
            let mut text = format!(
                "Declined the {server} MCP server's request, {what}, which eevee can't answer"
            );
            if let Some(message) = params["message"].as_str().filter(|m| !m.is_empty()) {
                text.push_str(&format!(": {message}"));
            }
            state.emit(Event::Status { text });
            return;
        }
        let parsed = asked(method, &params, &key, reader(state), &thread);
        let (event, kind) = match parsed {
            Ok(parsed) => parsed,
            Err(why) => {
                self.send(rejection(&id, -32602, "Invalid request payload"));
                self.codex_turn_failed(state, format!("codex sent an invalid {method}: {why}"));
                return;
            }
        };
        // A sub-agent's request is the turn's to answer, so it comes top-level, where a product
        // that leaves sub-agents' events aside still sees it; `child` keeps who asked.
        state.turn.as_mut().expect("active").pending.insert(
            key,
            Waiting::Codex(Pending {
                id,
                kind,
                child,
                turn,
            }),
        );
        state.emit(event);
    }

    /// A notification of Codex's: the running turn's events, or nothing outside a turn.
    fn codex_notification(&self, state: &mut State, method: &str, params: &Value) {
        if method == "turn/completed"
            && let (Some(thread), Some(turn)) =
                (params["threadId"].as_str(), params["turn"]["id"].as_str())
        {
            self.codex_confirmed(state, thread, turn);
        }
        if state.turn.is_none() || matches!(method, "thread/compacted" | "thread/status/changed") {
            return;
        }
        if method == "thread/started" {
            self.codex_thread_started(state, params);
            return;
        }
        let Some(thread) = params["threadId"].as_str().map(str::to_string) else {
            if RECOGNIZED.contains(&method) {
                self.codex_fatal(
                    state,
                    Kind::Protocol,
                    format!("codex sent {method} without a thread"),
                );
            } else {
                state.emit(raw(json!({"method": method, "params": params})));
            }
            return;
        };
        if thread == reader(state).thread {
            self.codex_root(state, method, params);
        } else if reader(state).children.contains_key(&thread) {
            self.codex_child(state, &thread, method, params);
        }
    }

    /// A thread Codex started: a sub-agent of the turn when its parent is the session's thread
    /// or one of the turn's sub-agents.
    fn codex_thread_started(&self, state: &mut State, params: &Value) {
        let thread = &params["thread"];
        let (Some(id), Some(parent)) = (thread["id"].as_str(), thread["parentThreadId"].as_str())
        else {
            return;
        };
        let reader = reader(state);
        if !reader.knows(parent) || !reader.adopt(id) {
            return;
        }
        let event = Event::SubAgent {
            agent_id: id.to_string(),
            title: "sub-agent".into(),
            status: StepStatus::Running,
            call: None,
            native_item_id: None,
            native_status: None,
        };
        let event = if parent == reader.thread {
            event
        } else {
            sub(parent, event)
        };
        state.emit(event);
    }

    /// A notification on the session's thread.
    fn codex_root(&self, state: &mut State, method: &str, params: &Value) {
        if method == "turn/started" {
            let Some(id) = params["turn"]["id"].as_str().filter(|id| !id.is_empty()) else {
                self.codex_fatal(
                    state,
                    Kind::Protocol,
                    "codex started a turn without an id".into(),
                );
                return;
            };
            match reader(state).turn_id.clone() {
                Some(named) if named != id => {
                    self.codex_fatal(
                        state,
                        Kind::Protocol,
                        format!("codex named the turn {named}, then {id}"),
                    );
                }
                Some(_) => {}
                None => {
                    reader(state).turn_id = Some(id.to_string());
                    self.interrupt_if_cancelled(state);
                }
            }
            return;
        }
        let turn = if method == "turn/completed" {
            params["turn"]["id"].as_str()
        } else {
            params["turnId"].as_str()
        };
        let Some(turn) = turn else {
            if RECOGNIZED.contains(&method) {
                self.codex_fatal(
                    state,
                    Kind::Protocol,
                    format!("codex sent {method} without a turn"),
                );
            } else {
                state.emit(raw(json!({"method": method, "params": params})));
            }
            return;
        };
        // Another turn's, such as one that ended before.
        if reader(state).turn_id.as_deref() != Some(turn) {
            return;
        }
        let thread = reader(state).thread.clone();
        match method {
            "turn/completed" => self.codex_completed(state, params),
            "thread/tokenUsage/updated" => {
                let last = &params["tokenUsage"]["last"];
                let count = |key: &str| last[key].as_u64().unwrap_or(0);
                let add = [
                    count("inputTokens"),
                    count("cachedInputTokens"),
                    count("outputTokens"),
                    count("cacheWriteInputTokens"),
                ];
                let usage = reader(state).usage.get_or_insert([0; 4]);
                for (total, more) in usage.iter_mut().zip(add) {
                    *total = total.saturating_add(more);
                }
            }
            "error" => {
                let text = params["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                reader(state).last_error = Some(text.clone());
                state.emit(Event::Status { text });
            }
            _ => match item_events(reader(state), &thread, method, params) {
                Ok(events) => state.emit_all(events),
                Err(why) => {
                    self.codex_turn_failed(state, format!("codex sent an invalid {method}: {why}"))
                }
            },
        }
    }

    /// `turn/completed` for the running turn: its end, as Codex says it.
    fn codex_completed(&self, state: &mut State, params: &Value) {
        let turn = &params["turn"];
        let (reason, error) = match turn["status"].as_str() {
            Some("completed") => (EndReason::Completed, None),
            Some("interrupted") => (EndReason::Interrupted, None),
            Some("failed") => {
                let why = turn["error"]["message"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .or_else(|| reader(state).last_error.clone())
                    .unwrap_or_else(|| "the turn failed".into());
                (EndReason::Failed, Some(why))
            }
            other => {
                self.codex_fatal(
                    state,
                    Kind::Protocol,
                    format!("codex ended the turn with the status {other:?}"),
                );
                return;
            }
        };
        self.reject_root(state, "Turn completed before a response");
        let usage = reader(state).take_usage();
        self.turn_over(state, reason, error, usage);
    }

    /// A notification on one of the turn's sub-agents' threads, `thread`.
    fn codex_child(&self, state: &mut State, thread: &str, method: &str, params: &Value) {
        let wrap = |events: Vec<Event>| -> Vec<Event> {
            events.into_iter().map(|e| sub(thread, e)).collect()
        };
        if method == "turn/started" {
            let Some(id) = params["turn"]["id"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let child = reader(state).children.get_mut(thread).expect("a sub-agent");
            if child
                .turn
                .as_ref()
                .is_some_and(|(turn, ended)| turn == id && !ended)
            {
                return;
            }
            child.turn = Some((id.to_string(), false));
            let agent = state.agent_info();
            state.emit(sub(
                thread,
                Event::TurnStarted {
                    turn_id: id.to_string(),
                    session_id: Some(thread.to_string()),
                    agent: Some(agent),
                },
            ));
            return;
        }
        let turn = if method == "turn/completed" {
            params["turn"]["id"].as_str()
        } else {
            params["turnId"].as_str()
        };
        let Some(turn) = turn else {
            state.emit(sub(
                thread,
                raw(json!({"method": method, "params": params})),
            ));
            return;
        };
        let live = reader(state)
            .children
            .get(thread)
            .and_then(|c| c.turn.as_ref())
            .is_some_and(|(id, ended)| id == turn && !ended);
        if !live {
            return;
        }
        if method == "turn/completed" {
            let (reason, error) = match params["turn"]["status"].as_str() {
                Some("completed") => (EndReason::Completed, None),
                Some("interrupted") => (EndReason::Interrupted, None),
                Some("failed") => (
                    EndReason::Failed,
                    Some(
                        params["turn"]["error"]["message"]
                            .as_str()
                            .unwrap_or("the sub-agent's turn failed")
                            .to_string(),
                    ),
                ),
                other => {
                    self.codex_fatal(
                        state,
                        Kind::Protocol,
                        format!("codex ended a sub-agent's turn with the status {other:?}"),
                    );
                    return;
                }
            };
            if let Some(child) = reader(state).children.get_mut(thread) {
                child.turn = Some((turn.to_string(), true));
            }
            if let Some(active) = state.turn.as_mut() {
                let keys: Vec<String> = active
                    .pending
                    .iter()
                    .filter(|(_, p)| {
                        matches!(p, Waiting::Codex(p)
                        if p.child.as_deref() == Some(thread) && p.turn == turn)
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in keys {
                    if let Some(Waiting::Codex(asked)) = active.pending.remove(&key) {
                        self.send(asked.rejected("Child turn completed before a response"));
                    }
                }
            }
            state.emit(sub(thread, Event::TurnEnded { reason, error }));
            return;
        }
        match item_events(reader(state), thread, method, params) {
            Ok(events) => {
                let events = wrap(events);
                state.emit_all(events);
            }
            Err(why) => self.codex_turn_failed(
                state,
                format!("codex sent an invalid {method} for a sub-agent: {why}"),
            ),
        }
    }
}

/// The events an item notification on `thread` says: `item/started`, `item/completed`, a
/// message delta, a file change's patch; anything else is [`Event::Raw`].
fn item_events(
    reader: &mut Reader,
    thread: &str,
    method: &str,
    params: &Value,
) -> Result<Vec<Event>, String> {
    let root = thread == reader.thread;
    match method {
        "item/agentMessage/delta" => {
            let text = string(params, "delta")?;
            let id = string(params, "itemId")?;
            if root {
                match reader.streamed.iter_mut().find(|(m, _)| *m == id) {
                    Some((_, streamed)) => streamed.push_str(&text),
                    None => reader.streamed.push((id.clone(), text.clone())),
                }
            }
            Ok(vec![Event::MessageDelta {
                message_id: id,
                text,
            }])
        }
        "item/fileChange/patchUpdated" => {
            let id = string(params, "itemId")?;
            let changes = file_changes(&params["changes"])?;
            reader.changes.insert((thread.to_string(), id), changes);
            Ok(Vec::new())
        }
        "item/started" | "item/completed" => {
            item(reader, thread, params, method == "item/completed")
        }
        _ if REPEATED.contains(&method) => Ok(Vec::new()),
        _ => Ok(vec![raw(json!({"method": method, "params": params}))]),
    }
}

/// The events one item says, started or `completed`, on `thread`.
fn item(
    reader: &mut Reader,
    thread: &str,
    params: &Value,
    completed: bool,
) -> Result<Vec<Event>, String> {
    let item = &params["item"];
    let id = string(item, "id")?;
    let kind = string(item, "type")?;
    let root = thread == reader.thread;
    Ok(match kind.as_str() {
        "agentMessage" => {
            reader.streamed.retain(|(m, _)| *m != id);
            if completed {
                vec![Event::Message {
                    message_id: id,
                    text: item["text"].as_str().unwrap_or_default().to_string(),
                }]
            } else {
                Vec::new()
            }
        }
        // The turn's own prompt, echoed; a sub-agent's is what it was asked.
        "userMessage" if root || completed => Vec::new(),
        "userMessage" => vec![Event::UserMessage {
            text: texts(&item["content"]),
        }],
        "reasoning" => {
            let mut text = lines(&item["summary"]);
            if text.is_empty() {
                text = lines(&item["content"]);
            }
            if completed && !text.is_empty() {
                vec![Event::Thinking {
                    text,
                    message_id: None,
                }]
            } else {
                Vec::new()
            }
        }
        // Keyed as the source keys it: the thread, and the turn and item as JSON.
        "contextCompaction" if completed => vec![Event::Compacted {
            summary: None,
            native_id: Some(thread.to_string()),
            boundary_id: params["turnId"]
                .as_str()
                .map(|turn| json!([turn, id]).to_string()),
        }],
        "contextCompaction" => vec![Event::Status {
            text: "compacting".into(),
        }],
        "collabAgentToolCall" => collab(reader, thread, item)?,
        "subAgentActivity" => {
            let agent = string(item, "agentThreadId")?;
            let path = string(item, "agentPath")?;
            let status = match string(item, "kind")?.as_str() {
                "started" | "interacted" => StepStatus::Running,
                "completed" => StepStatus::Completed,
                "interrupted" => StepStatus::Failed,
                other => return Err(format!("a sub-agent activity of kind {other}")),
            };
            if agent == reader.thread {
                return Err("a sub-agent activity names the session's own thread".into());
            }
            reader.adopt(&agent);
            if !reader.activities.insert(id.clone()) {
                return Ok(Vec::new());
            }
            vec![Event::SubAgent {
                agent_id: agent,
                title: path,
                status,
                call: None,
                native_item_id: Some(id),
                native_status: None,
            }]
        }
        _ => {
            if kind == "fileChange" {
                let changes = file_changes(&item["changes"])?;
                reader
                    .changes
                    .insert((thread.to_string(), id.clone()), changes);
            }
            vec![step(item, &id, &kind, completed)]
        }
    })
}

/// A `collabAgentToolCall` on `thread`: one [`Event::SubAgent`] for each agent it names, which a
/// `spawnAgent` call makes sub-agents of the turn.
fn collab(reader: &mut Reader, thread: &str, item: &Value) -> Result<Vec<Event>, String> {
    let id = string(item, "id")?;
    let sender = string(item, "senderThreadId")?;
    if sender != thread {
        return Err(format!(
            "a call sent from {sender} reported on the thread {thread}"
        ));
    }
    let tool = string(item, "tool")?;
    let receivers: Vec<String> = item["receiverThreadIds"]
        .as_array()
        .ok_or("a call without receiverThreadIds")?
        .iter()
        .map(|id| {
            id.as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .ok_or_else(|| "a receiver without an id".to_string())
        })
        .collect::<Result<_, _>>()?;
    let mut input = item.as_object().cloned().unwrap_or_default();
    input.retain(|key, _| !RESULT_FIELDS.contains(&key.as_str()) && key != "agentsStates");
    let title = item["prompt"]
        .as_str()
        .filter(|p| !p.is_empty())
        .unwrap_or(&tool)
        .to_string();
    let mut events = Vec::new();
    for receiver in receivers {
        if receiver == reader.thread || receiver == thread {
            return Err(format!("a call names {receiver} as its own sub-agent"));
        }
        if tool == "spawnAgent" {
            reader.adopt(&receiver);
        }
        let native_status = item["agentsStates"][&receiver]["status"].as_str();
        let status = match native_status {
            Some("pendingInit" | "running") => StepStatus::Running,
            Some("completed" | "shutdown") => StepStatus::Completed,
            Some("interrupted" | "errored" | "notFound") => StepStatus::Failed,
            _ => match item["status"].as_str() {
                Some("completed") => StepStatus::Completed,
                Some("failed") => StepStatus::Failed,
                _ => StepStatus::Running,
            },
        };
        events.push(Event::SubAgent {
            agent_id: receiver,
            title: title.clone(),
            status,
            call: Some(ToolCall {
                message_id: None,
                name: tool.clone(),
                input: Value::Object(input.clone()),
                output: None,
                outcome: None,
            }),
            native_item_id: Some(id.clone()),
            native_status: native_status.map(str::to_string),
        });
    }
    Ok(events)
}

/// A tool item as a step, titled as the source titles it.
fn step(item: &Value, id: &str, kind: &str, completed: bool) -> Event {
    let label = |prefix: &str, value: Option<&str>| match value.filter(|v| !v.is_empty()) {
        Some(value) => format!("{prefix} {value}"),
        None => prefix.to_string(),
    };
    let mut files_changed = Vec::new();
    let (tool, title) = match kind {
        "commandExecution" => {
            let actions = item["commandActions"].as_array();
            let action = actions.filter(|a| a.len() == 1).map(|a| &a[0]);
            let path = action.and_then(|a| a["path"].as_str());
            match action.and_then(|a| a["type"].as_str()) {
                Some("read") => (ToolKind::Read, label("Read", path)),
                Some("listFiles") => (ToolKind::Read, label("List files", path)),
                Some("search") if action.is_some_and(|a| a["query"].is_string()) => (
                    ToolKind::Search,
                    format!(
                        "Search \"{}\"",
                        action.and_then(|a| a["query"].as_str()).unwrap_or_default()
                    ),
                ),
                _ => (ToolKind::Execute, label("Run", item["command"].as_str())),
            }
        }
        "fileChange" => {
            let changes = item["changes"].as_array().cloned().unwrap_or_default();
            files_changed = changes
                .iter()
                .map(|change| FileChange {
                    path: change["path"].as_str().unwrap_or_default().to_string(),
                    kind: change_kind(change),
                })
                .collect();
            let title = match changes.as_slice() {
                [change] => label(change_action(change), change["path"].as_str()),
                _ => "Change files".into(),
            };
            (ToolKind::Edit, title)
        }
        "mcpToolCall" | "dynamicToolCall" => {
            (ToolKind::Other, label("Tool", item["tool"].as_str()))
        }
        "webSearch" => {
            let action = &item["action"];
            let title = match action["type"].as_str() {
                Some("openPage") => label("Open", action["url"].as_str()),
                Some("findInPage") => label("Find", action["pattern"].as_str()),
                _ => label("Search", item["query"].as_str()),
            };
            (ToolKind::Fetch, title)
        }
        other => (ToolKind::Other, label("Tool", Some(other))),
    };
    let status = if !completed {
        StepStatus::Running
    } else {
        let failed = matches!(
            item["status"].as_str(),
            Some("failed" | "declined" | "interrupted")
        ) || item["exitCode"].as_i64().is_some_and(|code| code != 0)
            || item["success"] == json!(false)
            || item["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty());
        if failed {
            StepStatus::Failed
        } else {
            StepStatus::Completed
        }
    };
    let mut input = item.as_object().cloned().unwrap_or_default();
    input.retain(|key, _| !RESULT_FIELDS.contains(&key.as_str()));
    let output = completed.then(|| {
        ["aggregatedOutput", "result", "error", "contentItems"]
            .iter()
            .find_map(|key| item.get(*key).filter(|v| !v.is_null()))
            .map(|value| match value.get("content") {
                Some(content) if content.is_array() => result_text(content),
                _ => result_text(value),
            })
            .unwrap_or_default()
    });
    let outcome: Map<String, Value> = ["status", "exitCode", "durationMs", "success"]
        .iter()
        .filter_map(|key| Some((key.to_string(), item.get(*key)?.clone())))
        .filter(|(_, value)| !value.is_null())
        .collect();
    Event::ToolStep {
        step_id: id.to_string(),
        kind: tool,
        title,
        status,
        detail: None,
        files_changed,
        call: Some(ToolCall {
            message_id: None,
            name: kind.to_string(),
            input: Value::Object(input),
            output,
            outcome: (completed && !outcome.is_empty()).then_some(Value::Object(outcome)),
        }),
    }
}

/// A file change of Codex's as the source keeps it in an approval's particulars: its path, and
/// `add`, `delete`, or `update` with the path it moves to.
fn change_detail(change: &Value) -> Value {
    let kind = &change["kind"];
    let detail = match kind["type"].as_str() {
        Some("add") => json!({"kind": "add"}),
        Some("delete") => json!({"kind": "delete"}),
        _ => json!({"kind": "update", "move_path": kind["move_path"].as_str()}),
    };
    json!({"path": change["path"], "change": detail})
}

fn change_kind(change: &Value) -> FileChangeKind {
    match change["kind"]["type"].as_str() {
        Some("add") => FileChangeKind::Added,
        Some("delete") => FileChangeKind::Deleted,
        Some("update") if change["kind"]["move_path"].is_string() => FileChangeKind::Renamed,
        _ => FileChangeKind::Modified,
    }
}

fn change_action(change: &Value) -> &'static str {
    match change["kind"]["type"].as_str() {
        Some("add") => "Add",
        Some("delete") => "Delete",
        Some("update") => "Update",
        _ => "Change",
    }
}

/// A file change's changes as its approval names them, read as the source reads them: each
/// with its path and a kind of `add`, `delete`, or `update` (with an optional `move_path`).
fn file_changes(value: &Value) -> Result<Vec<Value>, String> {
    value
        .as_array()
        .ok_or("file changes that aren't a list")?
        .iter()
        .map(|change| {
            let path = string(change, "path")?;
            let kind = &change["kind"];
            match kind["type"].as_str() {
                Some("add" | "delete") => {}
                Some("update") if kind["move_path"].is_null() || kind["move_path"].is_string() => {}
                _ => return Err(format!("a change to {path} of an unknown kind")),
            }
            Ok(json!({"path": path, "kind": kind}))
        })
        .collect()
}

/// The request `method` as the user sees it, with what its answer needs; or why it can't be
/// read.
fn asked(
    method: &str,
    params: &Value,
    key: &str,
    reader: &Reader,
    thread: &str,
) -> Result<(Event, Asked), String> {
    let option = |id: &str, label: &str, kind| ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    };
    let options = vec![
        option(ACCEPT, "Allow", ApprovalKind::AllowOnce),
        option(DECLINE, "Deny", ApprovalKind::RejectOnce),
    ];
    let reason = optional(params, "reason")?;
    // The request's operation and particulars as the source names them; its scope is the
    // reason Codex gives.
    let approval = |title: String,
                    detail: Map<String, Value>,
                    operation: &str,
                    details: Value,
                    kind: Asked| {
        (
            Event::ApprovalRequested {
                request_id: key.to_string(),
                title,
                detail: serde_json::to_string_pretty(&Value::Object(detail)).ok(),
                options: options.clone(),
                plan: None,
                operation: Some(operation.to_string()),
                scope: reason.clone(),
                details,
            },
            kind,
        )
    };
    match method {
        "item/commandExecution/requestApproval" => {
            string(params, "itemId")?;
            number(params, "startedAtMs")?;
            let command = optional(params, "command")?;
            let cwd = optional(params, "cwd")?;
            let context = params
                .get("networkApprovalContext")
                .filter(|c| !c.is_null());
            let title = match (context, params.get("kind").map(Value::as_str)) {
                (Some(context), _) => format!(
                    "Allow network access to {} ({})",
                    string(context, "host")?,
                    string(context, "protocol")?
                ),
                (None, None | Some(Some("command"))) => match &command {
                    Some(command) => format!("Run {command}"),
                    None => "Run a command".into(),
                },
                (None, Some(Some("writeStdin"))) => match &command {
                    Some(command) => format!("Send input to the running command {command}"),
                    None => "Send input to a running command".into(),
                },
                (None, _) => return Err("a command approval of an unknown kind".into()),
            };
            let mut detail = Map::new();
            for (name, value) in [("command", &command), ("cwd", &cwd), ("reason", &reason)] {
                if let Some(value) = value {
                    detail.insert(name.into(), json!(value));
                }
            }
            let (operation, details) = match context {
                Some(context) => (
                    "network access",
                    json!({"kind": "networkAccess", "host": string(context, "host")?,
                           "protocol": string(context, "protocol")?, "command": command,
                           "cwd": cwd}),
                ),
                None if params["kind"] == "writeStdin" => (
                    "input to a running command",
                    json!({"kind": "commandExecution", "command": command, "cwd": cwd}),
                ),
                None => (
                    "command execution",
                    json!({"kind": "commandExecution", "command": command, "cwd": cwd}),
                ),
            };
            if let Some(context) = context {
                detail.insert("networkApprovalContext".into(), context.clone());
            }
            Ok(approval(title, detail, operation, details, Asked::Approval))
        }
        "item/fileChange/requestApproval" => {
            let item = string(params, "itemId")?;
            number(params, "startedAtMs")?;
            let changes = reader
                .changes
                .get(&(thread.to_string(), item.clone()))
                .ok_or_else(|| format!("a file change {item} Codex didn't report"))?;
            let title = match changes.as_slice() {
                [change] => format!(
                    "{} {}",
                    change_action(change),
                    change["path"].as_str().unwrap_or_default()
                ),
                _ => "Change files".into(),
            };
            let grant_root = optional(params, "grantRoot")?;
            let details = json!({"kind": "fileChange",
                "changes": changes.iter().map(change_detail).collect::<Vec<_>>(),
                "grant_root": grant_root, "reason": reason});
            let mut detail = Map::new();
            detail.insert("changes".into(), json!(changes));
            if let Some(root) = grant_root {
                detail.insert("grantRoot".into(), json!(root));
            }
            if let Some(reason) = &reason {
                detail.insert("reason".into(), json!(reason));
            }
            Ok(approval(
                title,
                detail,
                "file change",
                details,
                Asked::Approval,
            ))
        }
        "item/permissions/requestApproval" => {
            string(params, "itemId")?;
            number(params, "startedAtMs")?;
            let requested: PermissionProfile =
                serde_json::from_value(params.get("permissions").cloned().unwrap_or(Value::Null))
                    .map_err(|e| format!("permissions eevee can't read: {e}"))?;
            if requested
                .file_system
                .as_ref()
                .and_then(|f| f.glob_scan_max_depth)
                == Some(0)
            {
                return Err("permissions with a glob scan depth of 0".into());
            }
            let requested = serde_json::to_value(&requested).map_err(|e| e.to_string())?;
            let cwd = string(params, "cwd")?;
            let title = match &reason {
                Some(reason) => format!("Grant permissions: {reason}"),
                None => "Grant permissions".into(),
            };
            let details =
                json!({"kind": "permissionProfile", "cwd": cwd, "profile": requested.clone()});
            let mut detail = Map::new();
            detail.insert("permissions".into(), requested.clone());
            detail.insert("cwd".into(), json!(cwd));
            Ok(approval(
                title,
                detail,
                "permission request",
                details,
                Asked::Permissions(requested),
            ))
        }
        ELICITATION => {
            let server = string(params, "serverName")?;
            let message = string(params, "message")?;
            let meta = &params["_meta"];
            let tool = optional(meta, "tool_name")?;
            let arguments = meta.get("tool_params").filter(|a| !a.is_null());
            if arguments.is_some_and(|a| !a.is_object()) {
                return Err("tool_params that aren't an object".into());
            }
            let persist = |mode: &str| match &meta["persist"] {
                Value::String(text) => text == mode,
                Value::Array(modes) => modes.iter().any(|m| m == mode),
                _ => false,
            };
            let (session, always) = (persist("session"), persist("always"));
            let mut detail = Map::new();
            detail.insert("server".into(), json!(server));
            if let Some(tool) = &tool {
                detail.insert("tool".into(), json!(tool));
            }
            if let Some(arguments) = arguments {
                detail.insert("arguments".into(), arguments.clone());
            }
            Ok((
                Event::ApprovalRequested {
                    request_id: key.to_string(),
                    // Codex's own words, which name the server and the tool.
                    title: message,
                    detail: serde_json::to_string_pretty(&Value::Object(detail)).ok(),
                    options: mcp_options(session, always),
                    plan: None,
                    operation: Some("MCP tool call".into()),
                    scope: Some(server.clone()),
                    details: json!({"kind": "mcpToolCall", "server": server, "tool": tool,
                                    "arguments": arguments}),
                },
                Asked::McpTool { session, always },
            ))
        }
        "item/tool/requestUserInput" => {
            string(params, "itemId")?;
            let (questions, ids) = user_input(params)?;
            Ok((
                Event::QuestionAsked {
                    request_id: key.to_string(),
                    questions,
                },
                Asked::Input(ids),
            ))
        }
        other => Err(format!("an unknown request {other}")),
    }
}

/// What an elicitation is when it isn't Codex asking before an MCP tool call, which eevee takes
/// as an approval: a form with fields, a link, or a request of another kind; `None` for the
/// approval, which Codex marks `codex_approval_kind = "mcp_tool_call"` and sends as a form
/// with no fields, as its own clients tell them apart.
fn not_a_tool_approval(params: &Value) -> Option<String> {
    let mode = params["mode"].as_str().unwrap_or_default();
    let kind = params["_meta"]["codex_approval_kind"].as_str();
    let schema = &params["requestedSchema"];
    let fields = schema["properties"].as_object().map(Map::len);
    match (mode, kind) {
        ("url", _) => Some("a link to open".into()),
        ("form", Some("mcp_tool_call")) if schema["type"] == "object" && fields == Some(0) => None,
        ("form" | "openai/form" | "openaiForm", Some(kind)) if kind != "mcp_tool_call" => {
            Some(format!("a {kind} request"))
        }
        ("form" | "openai/form" | "openaiForm", _) => Some("a form asking for input".into()),
        _ => Some(format!("of an unknown mode {mode:?}")),
    }
}

/// The options of an MCP tool call's approval: once, for the session and for good when Codex
/// offers them, and not at all.
fn mcp_options(session: bool, always: bool) -> Vec<ApprovalOption> {
    let option = |id: &str, label: &str, kind| ApprovalOption {
        option_id: id.into(),
        label: label.into(),
        kind,
    };
    let mut options = vec![option(ACCEPT, "Allow", ApprovalKind::AllowOnce)];
    if session {
        options.push(option(
            ACCEPT_SESSION,
            "Allow for this session",
            ApprovalKind::AllowAlways,
        ));
    }
    if always {
        options.push(option(
            ACCEPT_ALWAYS,
            "Always allow",
            ApprovalKind::AllowAlways,
        ));
    }
    options.push(option(DECLINE, "Deny", ApprovalKind::RejectOnce));
    options
}

/// A user-input request's questions, read as the source reads them, and their ids.
fn user_input(params: &Value) -> Result<(Vec<Question>, Vec<String>), String> {
    let list = params["questions"]
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or("a request without questions")?;
    let mut questions = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for raw in list {
        let id = string(raw, "id")?;
        if ids.contains(&id) {
            return Err(format!("the question id {id} twice"));
        }
        string(raw, "header")?;
        let question = string(raw, "question")?;
        let options = match raw.get("options") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(options)) => options
                .iter()
                .map(|option| {
                    string(option, "description")?;
                    string(option, "label")
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("options that aren't a list".into()),
        };
        for flag in ["isOther", "isSecret"] {
            if raw.get(flag).is_some_and(|v| !v.is_boolean()) {
                return Err(format!("{flag} that isn't true or false"));
            }
        }
        ids.push(id.clone());
        questions.push(Question {
            id,
            question,
            options: labelled(options),
            multiple: false,
        });
    }
    if params
        .get("autoResolutionMs")
        .is_some_and(|v| !v.is_null() && !v.is_u64())
    {
        return Err("an autoResolutionMs that isn't a count".into());
    }
    Ok((questions, ids))
}

/// The permissions a request asks for, read as the source reads them: a field it doesn't know
/// makes the request unreadable, so a grant is never more than this.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PermissionProfile {
    #[serde(skip_serializing_if = "Option::is_none")]
    file_system: Option<FileSystemPermissions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<NetworkPermissions>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileSystemPermissions {
    #[serde(skip_serializing_if = "Option::is_none")]
    entries: Option<Vec<FileSystemEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    glob_scan_max_depth: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    write: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileSystemEntry {
    access: FileSystemAccess,
    path: FileSystemPath,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum FileSystemAccess {
    Read,
    Write,
    Deny,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type", deny_unknown_fields)]
enum FileSystemPath {
    Path { path: String },
    GlobPattern { pattern: String },
    Special { value: SpecialPath },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
enum SpecialPath {
    Root,
    Minimal,
    ProjectRoots {
        #[serde(skip_serializing_if = "Option::is_none")]
        subpath: Option<String>,
    },
    Tmpdir,
    SlashTmp,
    Unknown {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        subpath: Option<String>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NetworkPermissions {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
}

/// `value`'s non-empty string field `key`.
fn string(value: &Value, key: &str) -> Result<String, String> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("no {key}"))
}

/// `value`'s field `key`, a string when present.
fn optional(value: &Value, key: &str) -> Result<Option<String>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("a {key} that isn't text")),
    }
}

fn number(value: &Value, key: &str) -> Result<i64, String> {
    value[key].as_i64().ok_or_else(|| format!("no {key}"))
}

/// A list of strings as lines between paragraphs.
fn lines(value: &Value) -> String {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The text parts of a message's content, joined by line.
fn texts(value: &Value) -> String {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn sub(agent_id: &str, event: Event) -> Event {
    Event::SubAgentEvent {
        agent_id: agent_id.to_string(),
        event: Box::new(event),
    }
}

fn raw(value: Value) -> Event {
    Event::Raw {
        source: SOURCE.into(),
        value,
    }
}

impl Conn {
    /// Steers the running turn `done` ends with `text`: Codex's `turn/steer`, which adds it to
    /// the turn as it runs. Refused once the turn has ended or is being cancelled; the error
    /// Codex gives when it doesn't take it.
    pub(super) fn codex_steer(&self, done: &Arc<Done>, text: &str) -> Result<(), Error> {
        let (thread, turn) = {
            let mut state = self.lock();
            let Some(active) = state.turn.as_ref().filter(|a| Arc::ptr_eq(&a.done, done)) else {
                return Err(Error::refused(
                    "the turn has ended; start the next one with Session::turn",
                ));
            };
            if active.timed_out {
                return Err(Error::refused(format!(
                    "the turn timed out after {}s and is ending; start the next one with \
                     Session::turn once it has",
                    self.timeout.as_secs_f64()
                )));
            }
            if active.cancelled_at.is_some() {
                return Err(Error::refused(
                    "the turn is being interrupted; start the next one with Session::turn once \
                     it has ended",
                ));
            }
            let reader = reader(&mut state);
            let Some(turn) = reader.turn_id.clone() else {
                return Err(Error::refused("codex hasn't named the turn yet"));
            };
            (reader.thread.clone(), turn)
        };
        call(
            self,
            "turn/steer",
            json!({"threadId": thread, "expectedTurnId": turn,
                   "input": [{"type": "text", "text": text}]}),
        )
        .map(|_| ())
    }
}
