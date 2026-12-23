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
//!   eevee session between messages and writes what the agent says back to the store.
//!
//! - The product's own tools ([`tools`]), which the agent calls without asking, are served
//!   over MCP from the product's binary, with a built-in `propose` that points the user at one
//!   of the page's buttons. A read-only command preset ([`reads`]) and a base deny list
//!   ([`deny`]) set what else runs without asking and what never runs, around the chat's level.
//!
//! Like the rest of eevee, it is blocking and runs no async runtime.

pub mod actions;
pub mod deny;
pub mod format;
pub mod host;
pub mod reads;
pub mod store;
pub mod tools;

use std::fmt;
use std::io::Read;
use std::str::FromStr;
use std::time::Duration;

use std::collections::BTreeMap;

use eevee::spec::{Agent, Level, McpServer, RunSpec};
use serde::{Deserialize, Serialize};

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

/// What turns a chat's settings into its session's spec ([`ChatConfig::spec`]).
pub type MakeSpec =
    dyn Fn(&ChatId, &serde_json::Value) -> std::result::Result<RunSpec, String> + Send + Sync;

/// What the product's host runs its chats with.
pub struct ChatConfig {
    /// Turns a chat's settings, the JSON the product gave [`actions::new_chat`], into the spec
    /// of the session the chat runs on; an `Err` ends the chat's turn failed with its message.
    /// The host sets the spec's `resume` itself, from the session id the store keeps.
    pub spec: Box<MakeSpec>,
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
    /// The server of the product's tools, which every chat's agent gets, and calls without
    /// asking ([`ChatConfig::session_spec`]).
    pub tools: Option<tools::ToolServer>,
    /// Whether the agent runs the read-only command preset ([`reads`]) without asking.
    pub reads: bool,
    /// The base deny list, with the product's places ([`deny`]), which the agent is refused at
    /// every level.
    pub deny: Option<deny::Places>,
}

impl ChatConfig {
    /// A config running `spec`'s sessions one chat at a time, polling the store every 250 ms,
    /// with a 50 ms tick, and no tools, reads, or deny list.
    pub fn new(
        spec: impl Fn(&ChatId, &serde_json::Value) -> std::result::Result<RunSpec, String>
        + Send
        + Sync
        + 'static,
    ) -> ChatConfig {
        ChatConfig {
            spec: Box::new(spec),
            concurrency: 1,
            poll: Duration::from_millis(250),
            tick: Duration::from_millis(50),
            tools: None,
            reads: false,
            deny: None,
        }
    }

    /// The spec `chat`'s session runs: [`ChatConfig::spec`]'s, with the product's tool server,
    /// the read-only preset, and the deny list added, as each CLI takes them:
    ///
    /// | | Tools | Reads | Deny list |
    /// | --- | --- | --- | --- |
    /// | Claude | `--mcp-config`, allowed as `mcp__<name>` | `--allowedTools` | `--disallowedTools` |
    /// | Devin | ACP's `mcpServers`, allowed as `mcp__<name>__*` | allow rules | reject rules |
    /// | Codex | the thread's config, approved (`approved_mcp_servers`) | none: its sandbox decides | none: its sandbox, at `ask` and `auto`; refused at `full` |
    /// | Cursor, other ACP agents | ACP's `mcpServers`, each call following the level | none | refused |
    ///
    /// The tool server gets the chat's id in [`tools::CHAT_VAR`]. Reads a CLI can't take are
    /// left out, which only means it asks more; a deny list a CLI can't take refuses the
    /// session, as does a server name other than letters, digits, `-`, and `_`, or one the
    /// spec's servers already use.
    pub fn session_spec(
        &self,
        chat: &ChatId,
        settings: &serde_json::Value,
    ) -> std::result::Result<RunSpec, String> {
        let mut spec = (self.spec)(chat, settings)?;
        let server = self.tools.as_ref().map(|server| &server.name);
        if let Some(server) = &self.tools {
            let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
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
        let workdir = spec.workdir.clone();
        match &mut spec.agent {
            Agent::Claude { options, .. } => {
                options
                    .allowed_tools
                    .extend(server.map(|n| format!("mcp__{n}")));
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
                options.allow.extend(server.map(|n| format!("mcp__{n}__*")));
                if self.reads {
                    options.allow.extend(reads::devin());
                }
                if let Some(places) = &self.deny {
                    options.reject.extend(deny::devin(places, &workdir)?);
                }
            }
            // Codex has no rules by tool, command, or path. Its sandbox keeps the agent's
            // writes in the workdir at `ask` and `auto`, which the TDD takes as its deny list;
            // at `full` nothing would hold it.
            Agent::Codex { options, .. } => {
                options.approved_mcp_servers.extend(server.cloned());
                if self.deny.is_some() && spec.profile.level == Level::Full {
                    return Err("codex: at level full nothing would refuse the chat's deny list; run it at \
                         ask or auto"
                        .into());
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
    use serde_json::json;
    use std::path::PathBuf;

    /// A config whose chats run `agent` at `level`, with the tool server `chat`, the reads, and
    /// the deny list of a state folder that doesn't exist.
    fn config(agent: Agent, level: Level) -> ChatConfig {
        let mut config = ChatConfig::new(move |_: &ChatId, _: &serde_json::Value| {
            Ok(RunSpec {
                agent: agent.clone(),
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
            })
        });
        config.tools = Some(tools::ToolServer {
            name: "chat".into(),
            command: vec!["/bin/plugin".into(), "mcp".into()],
        });
        config.reads = true;
        config.deny = Some(deny::Places {
            plugin_state: PathBuf::from("/nonexistent-state"),
            writable: Vec::new(),
        });
        config
    }

    fn has(rules: &[String], rule: &str) -> bool {
        rules.iter().any(|r| r == rule)
    }

    #[test]
    fn claude_gets_the_server_allowed_the_reads_and_the_deny_list() {
        let chat = ChatId::new().unwrap();
        let config = config(
            Agent::Claude {
                model: None,
                options: ClaudeOptions {
                    allowed_tools: vec!["Bash(make *)".into()],
                    ..ClaudeOptions::default()
                },
            },
            Level::Ask,
        );
        let spec = config.session_spec(&chat, &json!({})).unwrap();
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
    }

    #[test]
    fn devin_gets_the_server_allowed_the_reads_and_the_deny_list_as_reject_rules() {
        let chat = ChatId::new().unwrap();
        let agent = Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        };
        let spec = config(agent, Level::Ask)
            .session_spec(&chat, &json!({}))
            .unwrap();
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
    fn codex_relies_on_its_sandbox_but_at_full_and_takes_the_server_to_eevee() {
        let chat = ChatId::new().unwrap();
        let codex = Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        };
        let spec = config(codex.clone(), Level::Auto)
            .session_spec(&chat, &json!({}))
            .unwrap();
        // No rules to add; eevee's Codex session puts the server in its thread's config,
        // approved, so its tools run without asking.
        let Agent::Codex { options, .. } = &spec.agent else {
            panic!("{:?}", spec.agent);
        };
        assert_eq!(options.approved_mcp_servers, ["chat"]);
        assert_eq!(spec.additions.mcp_servers[0].name, "chat");
        spec.check().unwrap();
        let refused = config(codex.clone(), Level::Full).session_spec(&chat, &json!({}));
        assert!(refused.unwrap_err().contains("codex: at level full"));
        let mut no_deny = config(codex, Level::Full);
        no_deny.deny = None;
        assert!(no_deny.session_spec(&chat, &json!({})).is_ok());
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
            let mut config = config(agent, Level::Ask);
            let refused = config.session_spec(&chat, &json!({})).unwrap_err();
            assert!(refused.contains("deny"), "{refused}");
            config.deny = None;
            let spec = config.session_spec(&chat, &json!({})).unwrap();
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
        let mut config = config(claude, Level::Ask);
        for name in ["", "my tools", "a__b(", "x/y"] {
            config.tools.as_mut().unwrap().name = name.into();
            let refused = config.session_spec(&chat, &json!({})).unwrap_err();
            assert!(refused.contains("isn't letters"), "{refused}");
        }
        config.tools.as_mut().unwrap().name = "chat".into();
        let spec = config.spec;
        config.spec = Box::new(move |chat, settings| {
            let mut made = spec(chat, settings)?;
            made.additions.mcp_servers.push(McpServer {
                name: "chat".into(),
                command: vec!["other".into()],
                env: BTreeMap::new(),
            });
            Ok(made)
        });
        let refused = config.session_spec(&chat, &json!({})).unwrap_err();
        assert!(
            refused.contains("already has an MCP server named chat"),
            "{refused}"
        );
    }

    #[test]
    fn without_tools_reads_or_deny_the_spec_is_the_products() {
        let chat = ChatId::new().unwrap();
        let claude = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        let mut config = config(claude.clone(), Level::Ask);
        (config.tools, config.reads, config.deny) = (None, false, None);
        let spec = config.session_spec(&chat, &json!({})).unwrap();
        assert_eq!(spec.agent, claude);
        assert!(spec.additions.mcp_servers.is_empty());
    }
}
