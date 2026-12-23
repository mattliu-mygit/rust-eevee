//! eevee's chat layer: one way for every product to keep a conversation with an agent on an
//! eevee [`eevee::session::Session`], instead of each product building its own.
//!
//! Three parts run in the product's own processes:
//!
//! - The product's actions call [`actions`]: [`actions::new_chat`] makes a chat holding the
//!   product's own settings (a JSON value, such as which CLI and model it runs) and, if the
//!   product gives one, its context, a line saying what the chat is for, which the text
//!   confirming each answer names,
//!   [`actions::send`] adds the user's message, or queues it while a turn runs,
//!   [`actions::steer`], [`actions::stop`], and the `queue_*` actions change the running turn
//!   and the queue, [`actions::answer_text`] and [`actions::answer_apply`] answer the agent's
//!   approvals and questions once the user has confirmed the answer, and [`actions::read`]
//!   returns the chat in the format its page renders ([`format::Chat`],
//!   `bindings/chat-format.ts`).
//! - A [`store::Store`] keeps every chat. [`store::FileStore`] keeps them as files in the
//!   product's state folder; a product with its own database implements the trait over its
//!   tables. The store is the only place a chat lives: actions and the host share nothing else.
//! - [`host::run`], on a thread of the product's long-lived process, polls the store, claims each
//!   chat with a message waiting, and runs it on a thread of its own, which keeps the chat's
//!   eevee session between messages and writes what the agent says back to the store. The host
//!   takes only what holds for every chat ([`Host`]: how many run at once, how often it polls);
//!   the product's [`Product`] gives each chat's session its own [`Plan`] as it opens (its spec,
//!   tools, how long it lives, what it says) and hears when it closes.
//!
//! - The product's own tools ([`tools`]), which the agent calls without asking, are served
//!   over MCP from the product's binary, with a built-in `propose` that points the user at one
//!   of the page's buttons. A read-only command preset ([`reads`]) and a base deny list
//!   ([`deny`]) set what else runs without asking and what never runs, around the chat's level.
//!   Every session's environment marks the chat's agent ([`AGENT_VAR`]), so a product's
//!   confirmed action can refuse a run the agent started ([`started_by_agent`]).
//!
//! - The user chooses each chat's AI, model, and effort on the page ([`choice`]), from the lists
//!   [`choices`] reads from each CLI and keeps; [`actions::choices`] returns a list and
//!   [`actions::choose`] changes a chat's model and effort, which its next message runs with.
//!   The product's [`Product::open`] makes the spec run the choice with [`choice::apply`].
//!
//! Like the rest of eevee, it is blocking and runs no async runtime.

pub mod actions;
pub mod choice;
pub mod choices;
pub mod deny;
pub mod format;
pub mod host;
pub mod reads;
pub mod store;
pub mod tools;

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use std::collections::BTreeMap;

use eevee::spec::{Agent, Level, McpServer, RunSpec};
use serde::{Deserialize, Serialize};

/// The variable the host sets to the chat's id in every chat session's environment
/// ([`Plan::session_spec`]), which the agent's CLI passes on to the commands the agent
/// runs, so a product's command can tell it was started by a chat's agent
/// ([`started_by_agent`]).
pub const AGENT_VAR: &str = "EEVEE_CHAT_AGENT";

/// Whether a chat's agent started this process, directly or through its commands: whether
/// [`AGENT_VAR`] is set. A product's confirmed action (`--print`, then `--expect <fingerprint>`)
/// refuses `--expect` when it is, since the user confirms such an action on the page, and an
/// agent whose shell commands run without asking, such as one at `full`, could otherwise run it
/// from its shell, confirming it itself.
///
/// It stops an agent that runs the command by mistake or because a prompt-injected text told it
/// to, as most would. It isn't a boundary: an agent can unset the variable first, and Codex leaves
/// it out of its commands when the user's Codex config narrows `shell_environment_policy`
/// (`inherit = "core"` or `"none"`, or an `include_only` without it). At `full` the boundary is
/// the deny list ([`Plan::deny`]).
pub fn started_by_agent() -> bool {
    std::env::var_os(AGENT_VAR).is_some()
}

/// A chat's id: 128 random bits as 32 lowercase hex digits. It names the chat's folder in a
/// [`store::FileStore`], so [`ChatId::from_str`] takes nothing else, such as a path.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChatId(String);

impl ChatId {
    /// A new random id.
    pub fn new() -> Result<ChatId> {
        Ok(ChatId(random_hex(16)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ChatId {
    type Err = Error;

    /// Refused unless `text` is 32 lowercase hex digits.
    fn from_str(text: &str) -> Result<ChatId> {
        let hex = text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if text.len() != 32 || !hex {
            return Err(Error::refused(format!("{text:?} isn't a chat id")));
        }
        Ok(ChatId(text.to_string()))
    }
}

impl fmt::Display for ChatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One run of [`host::run`]: 128 random bits as hex, new each run. A chat's claim names the host
/// run that holds it, and the store refuses another run's writes to the chat's turn
/// ([`store::Change::Host`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostId(String);

impl HostId {
    /// A new random id.
    pub fn new() -> Result<HostId> {
        Ok(HostId(random_hex(16)?))
    }
}

/// A product's chats: what each chat's session opens with ([`Product::open`]), and what the
/// product does once it closes ([`Product::closed`]). The host ([`host::run`]) calls both on the
/// chat's own thread, so one chat's slow `open` holds up no other chat.
pub trait Product: Send + Sync {
    /// The chat's session is about to open: at its first turn, at a turn after the session
    /// closed, or again, with [`Opening::resume_failed`], once the stored session couldn't be
    /// resumed. Returns what the session opens with; an `Err` ends the turn failed with its
    /// message, and the chat keeps its stored session id, so its next message tries to resume
    /// that session again.
    fn open(&self, opening: &Opening) -> std::result::Result<Plan, String>;

    /// The chat's session has closed, `why` saying how, its agent stopped. The host calls it
    /// once for each span that starts with an `open` returning a [`Plan`], before it gives up
    /// the chat: when the session that plan, or a retry's, opened ends, or when none opened,
    /// such as when the agent couldn't start (then [`Closed::Failed`]). An `open` that returned
    /// `Err` with no plan before it in the span gets none: what it set up is its own to undo.
    /// The product lets go here what its plan's session needed, such as a daemon or a folder.
    fn closed(&self, _chat: &ChatId, _why: Closed) {}
}

/// What the host tells [`Product::open`].
pub struct Opening<'a> {
    pub chat: &'a ChatId,
    /// The product's settings, as [`actions::new_chat`] got them and [`actions::choose`]
    /// changed them: the chat's choice of AI, model, and effort, which [`choice::apply`] makes
    /// the spec run, beside the product's own keys.
    pub settings: &'a serde_json::Value,
    /// Whether the host resumes the chat's stored session with the plan, rather than starting
    /// a new one.
    pub resuming: bool,
    /// Why the stored session couldn't be resumed, when the host calls `open` again for a new
    /// session: such as a session its CLI no longer has, or, on a provider, the provider's
    /// error (`eevee::error::Kind::Sandbox`) or a time limit (`Timeout`). The plan then
    /// starts a new session, with a note saying the earlier messages are gone, so a product
    /// whose failure may pass returns `Err` instead, which fails only this message and keeps
    /// the stored session for the next. A CLI that isn't installed fails the turn without this
    /// call.
    pub resume_failed: Option<&'a eevee::error::Error>,
    /// The working folder of the session's last turn ([`store::Head::workdir`]).
    pub last_workdir: Option<&'a Path>,
    /// Shows the user `text` while `open` runs, such as "Rebuilding the environment (2 of 5)",
    /// as a note after the user's message, which each call replaces and which stays once the
    /// session has opened.
    pub progress: &'a dyn Fn(&str),
}

/// What a chat's session opens with ([`Product::open`]): its spec, what the host adds to it
/// ([`Plan::session_spec`]), how long the session lives, and what the product says as it opens.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The session's spec. The host sets its `resume` from the session id the store keeps.
    pub spec: RunSpec,
    /// The servers of the product's tools, which the agent calls without asking.
    pub tools: Vec<tools::ToolServer>,
    /// Whether the agent runs the read-only command preset ([`reads`]) without asking.
    pub reads: bool,
    /// The base deny list, with the product's places ([`deny`]), which the agent is refused at
    /// every level.
    pub deny: Option<deny::Places>,
    /// How long the session lives once its turns end.
    pub keep: Keep,
    /// Whether a turn the user stopped closes the session ([`Closed::Stopped`]) rather than
    /// keeping it as [`Plan::keep`] says, such as a session on a provider whose environment
    /// should go now. A steer isn't a stop.
    pub close_on_stop: bool,
    /// A line the agent reads before the user's message of the turn that opens the session,
    /// such as "Your earlier edits to the checkouts didn't carry over". The chat neither shows
    /// nor keeps it: the user's item holds the message alone.
    pub agent_note: Option<String>,
    /// Notes the chat shows the user as the session opens, in order, such as "Started the
    /// browser.": each a note item of the turn, after the user's message.
    pub notes: Vec<String>,
    /// The folder of the model lists ([`choices`]) the chat's choice ([`choice`]) is made from:
    /// a turn of the session that fails with an error naming the chosen model drops the AI's
    /// list there ([`choices::forget`]), so the page's next read lists the models again.
    pub choices: Option<PathBuf>,
}

/// How long a chat's session lives once a turn ends ([`Plan::keep`]). However long, it closes
/// when the host stops, or gives the chat's place to another chat waiting while it is idle
/// ([`Host::concurrency`]), and after a turn that failed; the next message opens it again,
/// resuming the session id the store keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Closes once a turn ends with no message waiting: for a product whose agent must not run
    /// between requests, such as a Devin session holding the user's settings in a folder the
    /// product removes once a request ends. Claude Code runs only for each turn anyway.
    UntilTurnEnds,
    /// Closes once no turn has run for this long.
    UntilIdle(Duration),
    /// Stays open between turns, so an agent that runs one process for its session (Devin's,
    /// Cursor's) isn't started and loaded again for each message.
    WhileHostRuns,
}

/// How a chat's session closed ([`Product::closed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Closed {
    /// A turn ended with no message waiting, and the plan keeps the session
    /// [`Keep::UntilTurnEnds`].
    TurnEnded,
    /// The user stopped the session's last turn, and the plan keeps the session
    /// [`Keep::UntilTurnEnds`] or closes it on a stop ([`Plan::close_on_stop`]).
    Stopped,
    /// No turn ran for the plan's [`Keep::UntilIdle`] time.
    Idle,
    /// The host gave the chat's place to another chat waiting ([`Host::concurrency`]).
    Displaced,
    /// The host stopped, or another host took the chat.
    HostStopped,
    /// The store no longer has the chat, such as one the product deleted.
    Gone,
    /// The chat's settings changed since the session opened, such as its model
    /// ([`actions::choose`]): the next turn opens the session again with them, resuming it.
    Rechosen,
    /// The session failed: its turn failed or couldn't start, no session opened, or the store
    /// failed.
    Failed,
}

/// What a host runs every chat with; what differs between chats is each one's [`Plan`].
#[derive(Clone, Debug)]
pub struct Host {
    /// How many chats the host runs at once, each holding its session (at least 1). Another
    /// chat with a message waiting waits until a running one ends its turn and gives up its
    /// session.
    pub concurrency: usize,
    /// How often the host checks the store for changes ([`store::Store::changes`]), so a
    /// message waits up to this long for its turn to start: add a wake signal on top of the
    /// polling if a delay people notice ever traces back to it.
    pub poll: Duration,
    /// How long a chat's thread waits for the agent's next event before it checks whether the
    /// host is stopping, and the longest the agent's text waits before it is written to the
    /// store.
    pub tick: Duration,
}

impl Default for Host {
    /// One chat at a time, polling the store every 250 ms, with a 50 ms tick.
    fn default() -> Host {
        Host {
            concurrency: 1,
            poll: Duration::from_millis(250),
            tick: Duration::from_millis(50),
        }
    }
}

impl Plan {
    /// A plan opening `spec` with no tools, reads, deny list, or notes, kept while the host
    /// runs.
    pub fn new(spec: RunSpec) -> Plan {
        Plan {
            spec,
            tools: Vec::new(),
            reads: false,
            deny: None,
            keep: Keep::WhileHostRuns,
            close_on_stop: false,
            agent_note: None,
            notes: Vec::new(),
            choices: None,
        }
    }

    /// The spec `chat`'s session opens with: the plan's, with its tool servers, the read-only
    /// preset, and the deny list added, as each CLI takes them:
    ///
    /// | | Tools | Reads | Deny list |
    /// | --- | --- | --- | --- |
    /// | Claude | `--mcp-config`, allowed as `mcp__<name>` | `--allowedTools` | `--disallowedTools` |
    /// | Devin | ACP's `mcpServers`, allowed as `mcp__<name>__*` | allow rules | reject rules |
    /// | Codex | the thread's config, approved (`approved_mcp_servers`) | none: its sandbox decides | none: Codex asks at `ask`, and its sandbox holds at `auto` with `profile.network` off; refused otherwise |
    /// | Cursor, other ACP agents | ACP's `mcpServers`, each call following the level | none | refused |
    ///
    /// Each tool server gets the chat's id in [`tools::CHAT_VAR`]. Reads a CLI can't take are
    /// left out, which only means it asks more; a deny list a CLI can't take refuses the
    /// session, as does a server name other than letters, digits, `-`, and `_`, or one another
    /// server already uses. Every CLI's environment gets the chat's id in [`AGENT_VAR`],
    /// replacing any the plan's spec set. With the deny list, a folder of `profile.folders`
    /// that holds, is, or lies in the product's state folder refuses the session too, as does
    /// a workdir that holds or is it, or lies in it outside the deny list's writable entries
    /// ([`deny`] says why).
    pub fn session_spec(&self, chat: &ChatId) -> std::result::Result<RunSpec, String> {
        let mut spec = self.spec.clone();
        (spec.additions.env).insert(AGENT_VAR.to_string(), chat.to_string());
        let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        for server in &self.tools {
            if server.name.is_empty() || !server.name.bytes().all(plain) {
                return Err(format!(
                    "the tool server's name {:?} isn't letters, digits, - and _",
                    server.name
                ));
            }
            if (spec.additions.mcp_servers.iter()).any(|s| s.name == server.name) {
                return Err(format!(
                    "the spec already has an MCP server named {}",
                    server.name
                ));
            }
            spec.additions.mcp_servers.push(McpServer {
                name: server.name.clone(),
                command: server.command.clone(),
                env: BTreeMap::from([(tools::CHAT_VAR.to_string(), chat.to_string())]),
            });
        }
        if let Some(places) = &self.deny {
            places.check_folders(&spec.profile.folders)?;
            places.check_workdir(&spec.workdir)?;
        }
        let names = self.tools.iter().map(|server| &server.name);
        let workdir = spec.workdir.clone();
        let (level, network) = (spec.profile.level, spec.profile.network);
        match &mut spec.agent {
            Agent::Claude { options, .. } => {
                options
                    .allowed_tools
                    .extend(names.map(|n| format!("mcp__{n}")));
                if self.reads {
                    options.allowed_tools.extend(reads::claude());
                }
                if let Some(places) = &self.deny {
                    options
                        .disallowed_tools
                        .extend(deny::claude(places, &workdir)?);
                }
            }
            Agent::Devin { options, .. } => {
                options.allow.extend(names.map(|n| format!("mcp__{n}__*")));
                if self.reads {
                    options.allow.extend(reads::devin());
                }
                if let Some(places) = &self.deny {
                    options.reject.extend(deny::devin(places, &workdir)?);
                }
            }
            // Codex has no rules by tool, command, or path: only its own asking at `ask`, or
            // its sandbox at `auto` with the network off, stops what the deny list is for.
            Agent::Codex { options, .. } => {
                options.approved_mcp_servers.extend(names.cloned());
                let unheld = match level {
                    Level::Full => Some("at level full"),
                    Level::Auto if network => Some("at level auto with profile.network on"),
                    _ => None,
                };
                if let (Some(unheld), Some(_)) = (unheld, &self.deny) {
                    return Err(format!(
                        "codex: {unheld}, commands such as `git push` and `ssh` run without \
                         asking, so nothing would refuse the chat's deny list; run it at ask, or \
                         at auto with profile.network false"
                    ));
                }
            }
            Agent::Cursor { .. } | Agent::Acp { .. } if self.deny.is_some() => {
                return Err(
                    "cursor and other ACP agents take no deny rules from eevee, so a chat \
                     with the deny list can't run on them"
                        .into(),
                );
            }
            Agent::Cursor { .. } | Agent::Acp { .. } => {}
        }
        Ok(spec)
    }
}

/// A failed chat operation: its kind and a message for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
}

/// What kind of failure an [`Error`] is. New kinds may come, so a `match` on it needs a `_` arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// No chat has that id.
    NotFound,
    /// The chat's rules don't allow it now, such as editing a queued message already sent, or
    /// the input isn't valid.
    Refused,
    /// The store failed, such as a file that can't be written; the message says why.
    Failed,
}

impl Error {
    pub fn new(kind: Kind, message: String) -> Error {
        Error { kind, message }
    }

    pub fn not_found(message: String) -> Error {
        Error::new(Kind::NotFound, message)
    }

    pub fn refused(message: String) -> Error {
        Error::new(Kind::Refused, message)
    }

    pub fn failed(message: String) -> Error {
        Error::new(Kind::Failed, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// `bytes` random bytes from `/dev/urandom`, as lowercase hex.
fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut buffer))
        .map_err(|e| Error::failed(format!("can't read /dev/urandom: {e}")))?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

/// Milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eevee::spec::{
        Additions, ClaudeOptions, CodexOptions, CursorOptions, DevinOptions, Login, Placement,
        Profile, Settings,
    };
    use std::path::PathBuf;

    /// A plan running `agent` at `level`, with the tool server `chat`, the reads, and the deny
    /// list of a state folder that doesn't exist.
    fn plan(agent: Agent, level: Level) -> Plan {
        let mut plan = Plan::new(RunSpec {
            agent,
            profile: Profile {
                level,
                settings: Settings::User,
                folders: Vec::new(),
                network: true,
                web: true,
                effort: None,
                keep_session: true,
            },
            workdir: PathBuf::from("/work"),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions::default(),
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(60),
            transcript_dir: PathBuf::from("/transcript"),
            allow_full_locally: false,
            parent_env: None,
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        });
        plan.tools = vec![tools::ToolServer {
            name: "chat".into(),
            command: vec!["/bin/plugin".into(), "mcp".into()],
        }];
        plan.reads = true;
        plan.deny = Some(deny::Places {
            plugin_state: PathBuf::from("/nonexistent-state"),
            writable: Vec::new(),
        });
        plan
    }

    fn has(rules: &[String], rule: &str) -> bool {
        rules.iter().any(|r| r == rule)
    }

    #[test]
    fn claude_gets_the_server_allowed_the_reads_and_the_deny_list() {
        let chat = ChatId::new().unwrap();
        let plan = plan(
            Agent::Claude {
                model: None,
                options: ClaudeOptions {
                    allowed_tools: vec!["Bash(make *)".into()],
                    ..ClaudeOptions::default()
                },
            },
            Level::Ask,
        );
        let spec = plan.session_spec(&chat).unwrap();
        let Agent::Claude { options, .. } = &spec.agent else {
            panic!("{spec:?}");
        };
        let allowed = &options.allowed_tools;
        for rule in [
            "Bash(make *)",
            "mcp__chat",
            "Bash(du *)",
            "Bash(git branch)",
        ] {
            assert!(has(allowed, rule), "no {rule} in {allowed:?}");
        }
        let denied = &options.disallowed_tools;
        for rule in [
            "Bash(sudo *)",
            "Edit(~/.ssh/**)",
            "Edit(//nonexistent-state/chats/**)",
        ] {
            assert!(has(denied, rule), "no {rule} in {denied:?}");
        }
        assert_eq!(
            spec.additions.mcp_servers,
            [McpServer {
                name: "chat".into(),
                command: vec!["/bin/plugin".into(), "mcp".into()],
                env: BTreeMap::from([(tools::CHAT_VAR.into(), chat.to_string())]),
            }]
        );
        assert_eq!(spec.additions.env[AGENT_VAR], chat.to_string());
    }

    #[test]
    fn devin_gets_the_server_allowed_the_reads_and_the_deny_list_as_reject_rules() {
        let chat = ChatId::new().unwrap();
        let agent = Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        };
        let spec = plan(agent, Level::Ask).session_spec(&chat).unwrap();
        let Agent::Devin { options, .. } = &spec.agent else {
            panic!("{spec:?}");
        };
        for rule in ["mcp__chat__*", "Exec(du)", "ExecExact(git branch)"] {
            assert!(
                has(&options.allow, rule),
                "no {rule} in {:?}",
                options.allow
            );
        }
        for rule in [
            "Exec(sudo)",
            "Write(/nonexistent-state/chats/**)",
            "Write(/work/.devin/**)",
        ] {
            assert!(
                has(&options.reject, rule),
                "no {rule} in {:?}",
                options.reject
            );
        }
        assert!(options.deny.is_empty());
        assert_eq!(spec.additions.mcp_servers.len(), 1);
        // eevee takes them: the reject rules are all ones its hook evaluates.
        spec.check().unwrap();
    }

    #[test]
    fn each_tool_server_is_added_and_allowed() {
        let chat = ChatId::new().unwrap();
        let server = |name: &str| tools::ToolServer {
            name: name.into(),
            command: vec![format!("/bin/{name}")],
        };
        let claude = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        let codex = Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        };
        for agent in [claude, codex] {
            let mut plan = plan(agent, Level::Ask);
            plan.tools = vec![server("one"), server("two")];
            let spec = plan.session_spec(&chat).unwrap();
            let names: Vec<&str> = (spec.additions.mcp_servers.iter())
                .map(|s| s.name.as_str())
                .collect();
            assert_eq!(names, ["one", "two"]);
            match &spec.agent {
                Agent::Claude { options, .. } => {
                    assert!(has(&options.allowed_tools, "mcp__one"));
                    assert!(has(&options.allowed_tools, "mcp__two"));
                }
                Agent::Codex { options, .. } => {
                    assert_eq!(options.approved_mcp_servers, ["one", "two"]);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn codex_takes_the_deny_list_only_where_it_asks_or_its_sandbox_holds() {
        let chat = ChatId::new().unwrap();
        let codex = Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        };
        let spec = plan(codex.clone(), Level::Ask).session_spec(&chat).unwrap();
        // No rules to add; eevee's Codex session puts the server in its thread's config,
        // approved, so its tools run without asking.
        let Agent::Codex { options, .. } = &spec.agent else {
            panic!("{:?}", spec.agent);
        };
        assert_eq!(options.approved_mcp_servers, ["chat"]);
        assert_eq!(spec.additions.mcp_servers[0].name, "chat");
        spec.check().unwrap();
        for (level, network, refused) in [
            (Level::Ask, true, None),
            (Level::Auto, false, None),
            (
                Level::Auto,
                true,
                Some("codex: at level auto with profile.network on"),
            ),
            (Level::Full, false, Some("codex: at level full")),
            (Level::Full, true, Some("codex: at level full")),
        ] {
            let mut plan = plan(codex.clone(), level);
            plan.spec.profile.network = network;
            let made = plan.session_spec(&chat);
            match refused {
                None => assert!(made.is_ok(), "{level:?} {network}: {made:?}"),
                Some(why) => {
                    let refused = made.unwrap_err();
                    assert!(refused.contains(why), "{refused}");
                    assert!(refused.contains("profile.network false"), "{refused}");
                }
            }
            plan.deny = None;
            assert!(plan.session_spec(&chat).is_ok());
        }
    }

    #[test]
    fn with_the_deny_list_a_folder_keeps_clear_of_the_state_folder() {
        let chat = ChatId::new().unwrap();
        let claude = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        let folders = |folder: &str| {
            let mut plan = plan(claude.clone(), Level::Ask);
            plan.spec.profile.folders = vec![PathBuf::from("/data"), PathBuf::from(folder)];
            plan
        };
        for folder in [
            "/nonexistent-state",
            "/nonexistent-state/",
            "/nonexistent-state/chats",
            "/nonexistent-state/work/c1",
            "/",
        ] {
            let refused = folders(folder).session_spec(&chat).unwrap_err();
            assert!(
                refused.contains("holds, is, or lies in"),
                "{folder}: {refused}"
            );
        }
        for folder in ["data", "/data/../nonexistent-state"] {
            let refused = folders(folder).session_spec(&chat).unwrap_err();
            assert!(refused.contains("without `..`"), "{folder}: {refused}");
        }
        for folder in ["/nonexistent-state-2", "/data/nonexistent-state"] {
            assert!(folders(folder).session_spec(&chat).is_ok());
        }
        let mut plan = folders("/nonexistent-state/chats");
        plan.deny = None;
        assert!(plan.session_spec(&chat).is_ok());
    }

    #[test]
    fn with_the_deny_list_the_workdir_keeps_clear_of_the_state_folder_but_its_writable_entries() {
        let chat = ChatId::new().unwrap();
        let codex = Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        };
        let workdir = |workdir: &str| {
            let mut plan = plan(codex.clone(), Level::Auto);
            plan.spec.profile.network = false;
            plan.spec.workdir = PathBuf::from(workdir);
            plan.deny = Some(deny::Places {
                plugin_state: PathBuf::from("/home/user/.local/state/product"),
                writable: vec!["work".into()],
            });
            plan
        };
        for refused in [
            "/home/user",
            "/home/user/.local/state/product",
            "/home/user/.local/state/product/",
            "/home/user/.local/state/product/chats",
            "/home/user/.local/state/product/locks/x",
            "/",
        ] {
            let why = workdir(refused).session_spec(&chat).unwrap_err();
            assert!(
                why.contains("workdir:") && why.contains("holds, is, or lies in"),
                "{refused}: {why}"
            );
        }
        let why = (workdir("/home/user/.local/state/product/work/../chats"))
            .session_spec(&chat)
            .unwrap_err();
        assert!(why.contains("without `..`"), "{why}");
        for accepted in [
            "/home/user/.local/state/product/work/x",
            "/home/user/.local/state/product/work",
            "/home/user/project",
            "/home/user/.local/state/product-2",
        ] {
            let made = workdir(accepted).session_spec(&chat);
            assert!(made.is_ok(), "{accepted}: {made:?}");
        }
        let mut plan = workdir("/home/user");
        plan.deny = None;
        assert!(plan.session_spec(&chat).is_ok());
    }

    #[test]
    fn cursor_and_acp_agents_are_refused_the_deny_list() {
        let chat = ChatId::new().unwrap();
        for agent in [
            Agent::Cursor {
                model: None,
                options: CursorOptions::default(),
            },
            Agent::Acp {
                command: vec!["agent".into()],
                env: BTreeMap::new(),
            },
        ] {
            let mut plan = plan(agent, Level::Ask);
            let refused = plan.session_spec(&chat).unwrap_err();
            assert!(refused.contains("deny"), "{refused}");
            plan.deny = None;
            let spec = plan.session_spec(&chat).unwrap();
            assert_eq!(spec.additions.mcp_servers.len(), 1);
        }
    }

    #[test]
    fn a_server_name_that_isnt_plain_or_is_taken_is_refused() {
        let chat = ChatId::new().unwrap();
        let claude = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        let mut plan = plan(claude, Level::Ask);
        for name in ["", "my tools", "a__b(", "x/y"] {
            plan.tools[0].name = name.into();
            let refused = plan.session_spec(&chat).unwrap_err();
            assert!(refused.contains("isn't letters"), "{refused}");
        }
        plan.tools[0].name = "chat".into();
        // Taken by the spec's own server, or by another of the plan's.
        let mut taken = plan.clone();
        taken.spec.additions.mcp_servers.push(McpServer {
            name: "chat".into(),
            command: vec!["other".into()],
            env: BTreeMap::new(),
        });
        let mut twice = plan.clone();
        twice.tools.push(plan.tools[0].clone());
        for plan in [taken, twice] {
            let refused = plan.session_spec(&chat).unwrap_err();
            assert!(
                refused.contains("already has an MCP server named chat"),
                "{refused}"
            );
        }
    }

    #[test]
    fn without_tools_reads_or_deny_the_spec_is_the_products_but_for_the_agent_variable() {
        let chat = ChatId::new().unwrap();
        let claude = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        let mut plan = plan(claude.clone(), Level::Ask);
        (plan.spec.additions.env).insert(AGENT_VAR.into(), "the product's".into());
        (plan.tools, plan.reads, plan.deny) = (Vec::new(), false, None);
        let spec = plan.session_spec(&chat).unwrap();
        assert_eq!(spec.agent, claude);
        assert!(spec.additions.mcp_servers.is_empty());
        // But for the variable marking the agent's environment, the host's.
        assert_eq!(
            spec.additions.env,
            BTreeMap::from([(AGENT_VAR.into(), chat.to_string())])
        );
    }
}
