//! The run spec: everything a product says about one run of an agent CLI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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
    /// The system prompt, replacing the CLI's own (Claude's `--system-prompt`).
    pub system_prompt: Option<String>,
    /// A JSON Schema the run's answer must fit.
    pub answer_schema: Option<serde_json::Value>,
    /// The CLI's session id to continue.
    pub resume: Option<String>,
    pub timeout: Duration,
    /// Where a run's transcript goes: each run gets a folder of its own inside it. Empty means
    /// the workdir's parent.
    pub transcript_dir: PathBuf,
}

impl RunSpec {
    /// Refuses what the spec's placement doesn't allow (level `Full` runs only on a provider),
    /// and any setting the chosen CLI can't enforce, naming the CLI and the setting, rather than
    /// running with a weaker restriction than the spec asks for.
    pub fn check(&self) -> Result<(), Error> {
        if let (Level::Full, Placement::Local) = (self.profile.level, &self.placement) {
            return Err(refused("full needs a provider placement".into()));
        }
        match &self.agent {
            Agent::Claude { options, .. } => check_claude(&self.profile, options, &self.workdir),
            Agent::Codex { options, .. } => {
                check_codex(&self.profile, options, self.resume.is_some(), &self.workdir)
            }
            _ => Ok(()),
        }
    }
}

/// Claude's built-in tools that run commands.
const CLAUDE_COMMAND_TOOLS: [&str; 2] = ["Bash", "PowerShell"];
/// Claude's web search and fetch tools.
pub(crate) const CLAUDE_WEB_TOOLS: [&str; 2] = ["WebFetch", "WebSearch"];

/// The project settings files Claude reads from a workdir's `.claude`.
const CLAUDE_PROJECT_SETTINGS: [&str; 2] = ["settings.json", "settings.local.json"];

fn check_claude(profile: &Profile, options: &ClaudeOptions, workdir: &Path) -> Result<(), Error> {
    let tools = options.tools.as_deref();
    let names = |set: &[&str]| -> Vec<String> {
        tools
            .unwrap_or_default()
            .iter()
            .filter(|tool| set.contains(&tool.as_str()))
            .cloned()
            .collect()
    };
    if profile.level == Level::None && tools.is_some() {
        return Err(refused(
            "claude: level none has no tools, but options.tools names some".into(),
        ));
    }
    if profile.level == Level::ReadOnly && profile.settings == Settings::User {
        return Err(refused(
            "claude can't keep read_only with settings: user: the user's allow rules would \
             approve more than reads"
                .into(),
        ));
    }
    // Auto mode with settings off has no source, and `--setting-sources project` without
    // `--strict-mcp-config` would still load the user's and the workdir's MCP servers.
    if profile.level == Level::Auto && profile.settings == Settings::None {
        return Err(refused(
            "claude can't keep auto with settings: none: the user's and the workdir's MCP \
             servers would still load"
                .into(),
        ));
    }
    // Settings off at a level with tools loads only the workdir's project settings, which must
    // hold none: their allow rules would approve commands and their hooks would run.
    if profile.level != Level::None && profile.settings == Settings::None {
        for file in CLAUDE_PROJECT_SETTINGS {
            let path = workdir.join(".claude").join(file);
            if path.symlink_metadata().is_ok() {
                return Err(refused(format!(
                    "claude can't keep settings: none in a workdir with settings of its own: {} \
                     would load, with its allow rules and hooks",
                    path.display()
                )));
            }
        }
    }
    if let Some(budget) = options.budget_usd
        && !(budget.is_finite() && budget >= 0.0)
    {
        return Err(refused(format!(
            "claude: budget_usd must be a finite amount of at least 0, not {budget}"
        )));
    }
    // Without a list of its own, every level but none and read_only has Claude's default
    // tools, the shell included.
    let commands = match profile.level {
        Level::None => false,
        Level::ReadOnly => !names(&CLAUDE_COMMAND_TOOLS).is_empty(),
        Level::Ask | Level::Auto | Level::Full => {
            tools.is_none() || !names(&CLAUDE_COMMAND_TOOLS).is_empty()
        }
    };
    if commands && !profile.network {
        return Err(refused(format!(
            "claude can't enforce network: false at level {}: its commands can reach the \
             network",
            profile.level.name()
        )));
    }
    let web = names(&CLAUDE_WEB_TOOLS);
    if !profile.web && !web.is_empty() {
        return Err(refused(format!(
            "claude: web: false, but options.tools names {}",
            web.join(", ")
        )));
    }
    Ok(())
}

/// The project config Codex reads from a workdir.
const CODEX_PROJECT_CONFIG: &str = ".codex/config.toml";

fn check_codex(
    profile: &Profile,
    options: &CodexOptions,
    resume: bool,
    workdir: &Path,
) -> Result<(), Error> {
    let settings_user = profile.settings == Settings::User;
    // Settings off ignore only the user's config; a workdir's own would still load.
    let project = workdir.join(CODEX_PROJECT_CONFIG);
    if !settings_user && project.symlink_metadata().is_ok() {
        return Err(refused(format!(
            "codex can't keep settings: none in a workdir with a config of its own: {} would \
             load",
            project.display()
        )));
    }
    // MCP tools run outside Codex's sandbox, and the user's config would load the user's.
    if settings_user && matches!(profile.level, Level::None | Level::ReadOnly) {
        return Err(refused(format!(
            "codex can't keep {} with settings: user: the user's MCP servers would load, and \
             their tools run outside its sandbox",
            profile.level.name()
        )));
    }
    if profile.level == Level::ReadOnly && profile.network {
        return Err(refused(
            "codex can't give network: true at read_only: its read-only sandbox has no network"
                .into(),
        ));
    }
    // An isolated home, where Codex keeps its sessions, is removed when the run ends.
    if !settings_user && profile.keep_session {
        return Err(refused(
            "codex can't keep_session with settings: none: its isolated home, where it keeps \
             sessions, is removed when the run ends"
                .into(),
        ));
    }
    if !settings_user && resume {
        return Err(refused(
            "codex can't resume with settings: none: its isolated home holds no session".into(),
        ));
    }
    if !options.disabled_mcp_servers.is_empty() && !settings_user {
        return Err(refused(
            "codex: disabled_mcp_servers names servers, but settings: none loads none".into(),
        ));
    }
    // Codex reads `-c mcp_servers."x".enabled` as another server, named with the quotes, so a
    // name a dotted path can't hold unquoted would stay on.
    if let Some(name) = options.disabled_mcp_servers.iter().find(|name| {
        name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }) {
        return Err(refused(format!(
            "codex can't turn off the MCP server {name:?}: only names of letters, digits, - and _ \
             can be turned off"
        )));
    }
    if profile.effort == Some(Effort::Max) {
        return Err(refused(
            "codex takes no effort max; its highest is xhigh".into(),
        ));
    }
    Ok(())
}

fn refused(message: String) -> Error {
    Error {
        kind: Kind::Refused,
        message,
    }
}

/// The agent CLI to run, with that CLI's own options. `model` `None` means the CLI's default
/// model.
#[derive(Clone, Debug, PartialEq)]
pub enum Agent {
    Claude {
        model: Option<String>,
        options: ClaudeOptions,
    },
    Codex {
        model: Option<String>,
        options: CodexOptions,
    },
    Devin {
        model: Option<String>,
        options: DevinOptions,
    },
    Cursor {
        model: Option<String>,
        options: CursorOptions,
    },
    /// Any agent that speaks ACP (Agent Client Protocol) over stdio: its command line and the
    /// variables it needs.
    Acp {
        command: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

/// What the agent may do: a level, and the settings every CLI honors in some form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub level: Level,
    pub settings: Settings,
    /// Folders the run may use besides its workdir.
    pub folders: Vec<PathBuf>,
    /// Whether the agent's commands may reach the network.
    pub network: bool,
    /// Whether its web search and fetch tools are on.
    pub web: bool,
    /// The model's reasoning effort; `None` is the CLI's default.
    pub effort: Option<Effort>,
    /// Whether the CLI keeps the session, so a later run can resume it.
    pub keep_session: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// No tools at all.
    None,
    /// Reading tools, plus what the CLI's own options allow by name; everything else is refused
    /// without asking.
    ReadOnly,
    /// Every action waits for an approval.
    Ask,
    /// The CLI's own safe mode; anything it doesn't allow becomes an approval request, or is
    /// refused when nobody can answer.
    Auto,
    /// Everything allowed; refused unless the run is on a provider.
    Full,
}

impl Level {
    /// The level's name as the spec writes it, such as `read_only`.
    pub fn name(self) -> &'static str {
        match self {
            Level::None => "none",
            Level::ReadOnly => "read_only",
            Level::Ask => "ask",
            Level::Auto => "auto",
            Level::Full => "full",
        }
    }
}

/// Whose settings load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settings {
    /// The user's own settings, rules, MCP servers, and plugins.
    User,
    /// None of them: Codex, Devin, and Cursor get an isolated home holding only the stored
    /// login; Claude, which always runs in the user's home, turns them off by flags. At a level
    /// with tools Claude still reads the workdir's own project settings, so a Claude run with
    /// tools needs a workdir without `.claude/settings.json` or `.claude/settings.local.json`
    /// (refused otherwise), and Claude refuses `settings: none` at `auto`. Codex's isolated home,
    /// where it keeps its sessions, goes when the run ends, so Codex refuses `settings: none`
    /// with `keep_session` or `resume`, and in a workdir holding `.codex/config.toml`, which
    /// would still load.
    None,
}

/// The model's reasoning effort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

/// Claude Code's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeOptions {
    /// The built-in tools the run has (`--tools`), replacing the level's list.
    pub tools: Option<Vec<String>>,
    /// Tool rules allowed without asking (`--allowedTools`), such as `Bash(my-tool read *)`.
    pub allowed_tools: Vec<String>,
    /// Tool rules denied (`--disallowedTools`), such as `mcp__chat__*`.
    pub disallowed_tools: Vec<String>,
    /// The run's spending limit in US dollars (`--max-budget-usd`).
    pub budget_usd: Option<f64>,
    /// Turns auto memory off (`CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`).
    pub disable_auto_memory: bool,
    /// Turns the project instructions, `CLAUDE.md`, off (`CLAUDE_CODE_DISABLE_CLAUDE_MDS=1`).
    pub disable_project_instructions: bool,
    /// Streams each message as it is written (`--include-partial-messages`).
    pub partial_messages: bool,
    /// Appended to the command line as given, for a flag eevee doesn't support yet.
    pub extra_args_unchecked: Vec<String>,
}

/// Codex's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexOptions {
    /// MCP servers of the user's config to turn off, by name (`-c mcp_servers.<name>.enabled=false`).
    /// Only with `settings: user`, and only names of letters, digits, `-`, and `_`, which Codex
    /// reads as one server; anything else is refused.
    pub disabled_mcp_servers: Vec<String>,
    /// Lets Codex run outside a Git repository (`--skip-git-repo-check`), as in an empty workdir.
    pub skip_git_repo_check: bool,
    /// Appended to the command line as given, for a flag eevee doesn't support yet.
    pub extra_args_unchecked: Vec<String>,
}

/// Devin's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevinOptions {
    /// Permission rules allowed, in Devin's syntax.
    pub allow: Vec<String>,
    /// Permission rules denied, in Devin's syntax.
    pub deny: Vec<String>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet.
    pub extra_args_unchecked: Vec<String>,
}

/// Cursor's `agent`'s own options. The default adds nothing to the command line or the
/// environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CursorOptions {
    /// Appended to the command line as given, for a flag eevee doesn't support yet.
    pub extra_args_unchecked: Vec<String>,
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
