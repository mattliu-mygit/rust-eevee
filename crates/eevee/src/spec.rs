//! The run spec: everything a product says about one run of an agent CLI.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::error::{Error, Kind};

/// One run: which agent, how much it may do, where it runs, and what the product adds.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpec {
    pub agent: Agent,
    pub profile: Profile,
    /// The folder the run starts in.
    pub workdir: PathBuf,
    pub placement: Placement,
    pub login: Login,
    pub additions: Additions,
    /// A JSON Schema the run's answer must fit.
    pub answer_schema: Option<serde_json::Value>,
    /// The CLI's session id to continue.
    pub resume: Option<String>,
    pub timeout: Duration,
}

impl RunSpec {
    /// Refuses what the spec's placement doesn't allow: level `Full` runs only on a provider.
    pub fn check(&self) -> Result<(), Error> {
        match (self.profile.level, &self.placement) {
            (Level::Full, Placement::Local) => Err(Error {
                kind: Kind::Refused,
                message: "full needs a provider placement".into(),
            }),
            _ => Ok(()),
        }
    }
}

/// The agent CLI to run. `model` `None` means the CLI's default model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude {
        model: Option<String>,
    },
    Codex {
        model: Option<String>,
    },
    Devin {
        model: Option<String>,
    },
    Cursor {
        model: Option<String>,
    },
    /// Any agent that speaks ACP (Agent Client Protocol) over stdio: its command line and the
    /// variables it needs.
    Acp {
        command: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

/// What the agent may do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub level: Level,
    /// Load the user's own settings, MCP servers, and plugins; otherwise the run gets an isolated
    /// home holding only the stored login.
    pub user_setup: bool,
    /// Extra denials on top of the level's, in the CLI's own rule syntax.
    pub deny: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// No tools at all.
    None,
    /// Every action waits for an approval.
    Ask,
    /// The CLI's own safe mode; anything it doesn't allow becomes an approval request.
    Auto,
    /// Everything allowed; refused unless the run is on a provider.
    Full,
}

/// Where the run happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// A process on this machine.
    Local,
}

/// Which login the CLI uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Login {
    /// The CLI's login stored on this machine.
    Stored,
}

/// What the product adds to the run's minimal environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Additions {
    /// Variables set for the CLI, on top of the platform essentials and the login's.
    pub env: BTreeMap<String, String>,
    /// Files written before the run: path, contents, and Unix mode (such as `0o644`).
    pub files: Vec<(PathBuf, Vec<u8>, u32)>,
    pub mcp_servers: Vec<McpServer>,
}

/// An MCP server the agent may use: its name, command line, and variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
}
