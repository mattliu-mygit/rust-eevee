//! The run spec: everything a product says about one run of an agent CLI. Its checks, which
//! refuse what a CLI can't keep, are in `spec/check.rs`.

pub(crate) mod check;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eevee_sandbox::client::Provider;

use crate::registry::Cli;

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
    /// A JSON Schema the run's answer must fit. Claude and Codex are given it; Devin and Cursor
    /// have no way to take one, so eevee only checks their answer against it, and the product's
    /// prompt must tell them what to answer.
    pub answer_schema: Option<serde_json::Value>,
    /// The CLI's session id to continue.
    pub resume: Option<String>,
    /// How long the run, or each session turn, may take; a run's includes its CLI's version
    /// check (`<cli> --version`, when not cached), while a session's start, not a turn, has the
    /// check's own limit ([`crate::version::TIMEOUT`]). One too far off to add to the clock,
    /// such as `Duration::MAX`, is no deadline. On a provider it covers only the CLI's command,
    /// and the setup before it has [`ProviderPlacement::setup_timeout`]; the environment must
    /// be allowed to live both plus 5 minutes.
    pub timeout: Duration,
    /// Where a run's transcript goes: each run gets a folder of its own inside it. Empty means
    /// the workdir's parent, which [`RunSpec::check`] then needs to be outside the workdir: the
    /// workdir an absolute path without `..`, and not `/`.
    pub transcript_dir: PathBuf,
    /// Lets level `full` run on this machine ([`Placement::Local`]), which is otherwise refused.
    /// A product sets it only from an explicit setting of the user's, never by default.
    pub allow_full_locally: bool,
    /// The environment the run is filtered from, in place of this process's: `None` is this
    /// process's environment. eevee keeps only the platform essentials and the login variables
    /// of it, as from its own, and its `HOME` names the user's home for everything eevee reads
    /// there: the stored logins an isolated home links (Codex's in its `CODEX_HOME` when this
    /// sets one), the home Claude and a run with `settings: user` get, Devin's and Cursor's user
    /// settings, and on a provider the servers Devin's stored login names. With it set, nothing of this process's environment or home
    /// reaches the run, in `run_once`, sessions, and provider runs. A `HOME` missing or empty
    /// names `/`, as for this process. eevee's own temporary folders, such as isolated homes,
    /// still go in this process's temporary folder.
    pub parent_env: Option<BTreeMap<String, String>>,
    /// Shell commands run in a provider's environment, in order, before the CLI, such as one
    /// installing what the agent's tests need: each as `sh -c <command>` in the folder the CLI
    /// starts in there, with the run's environment (its home, `additions.env`, and what the CLI's
    /// command line sets) minus the login's variable. They run after the run's files are put
    /// and its socket bridges listen, and count against the run's setup timeout
    /// ([`ProviderPlacement::setup_timeout`]) and honour its cancel. Nothing a command starts
    /// outlives it: when it ends, eevee stops every process still in its session, such as one
    /// it left in the background, and only then runs the next command or the check below; so
    /// a service the agent needs, such as a database, goes in [`RunSpec::services`] instead (a
    /// process that leaves the session, as a daemon does with `setsid`, isn't stopped). A
    /// command that left processes running doesn't fail the run: an
    /// [`crate::events::Event::Status`] names it and says they were stopped. What they leave
    /// can't loosen the run: after them, eevee checks the folder the CLI starts in, as it does
    /// a start folder in the snapshot
    /// ([`ProviderPlacement::start_in`]), and refuses the run ([`Kind::Refused`](crate::error::Kind::Refused)) at the project
    /// config the CLI would load there, a link, an answer file already there, or, for a CLI
    /// that needs one, a workdir no longer empty. Their output goes to a file there, never
    /// streamed back; one that exits non-zero fails the run with [`Kind::Failed`](crate::error::Kind::Failed), quoting the last 4 KiB of their output as the
    /// redaction prints it. A provider's `no_response` or `quota` on one is retried in a new
    /// environment, as for the other steps before the CLI starts. On this machine
    /// they are refused: run them before `run_once` instead.
    pub before: Vec<String>,
    /// Shell commands that start services the agent needs for the whole run, such as the
    /// database a repository's tests use, run in a provider's environment after the before
    /// commands, in order: each as `sh -c <command>` in the run's workdir there, with the same
    /// environment as a before command (no login variable), as a command of its own that eevee
    /// keeps running until the run ends, when it is stopped with the environment. A command
    /// starts its service and returns, leaving it running in the background, such as
    /// `(postgres -D "$PGDATA" &) && until pg_isready -q; do sleep 0.2; done`; eevee waits
    /// for each to return before starting the next, so a command that waits until its service
    /// is ready makes the run wait too. What it leaves running is kept, unlike a before
    /// command's. Their output goes to a file there, never streamed back; one that exits
    /// non-zero fails the run with [`Kind::Failed`](crate::error::Kind::Failed), quoting the last 4 KiB of the services'
    /// output as the redaction prints it. They count against the run's setup timeout
    /// ([`ProviderPlacement::setup_timeout`]): one that hasn't returned by then ends the run as
    /// its setup's timeout. On this machine they are refused: start them before `run_once`.
    ///
    /// The start check (see [`RunSpec::before`]) runs once every service's command has
    /// returned, and again just before the CLI's command starts. A service still runs code the
    /// product chose (for a review, the repository's own scripts) while the CLI runs, and could
    /// write project config the CLI loads after either check: a product puts in `services`
    /// only what it accepts that risk for. On the fake provider (macOS), stopping a service
    /// stops only its command's process group: a process that leaves it, as a daemon does,
    /// runs on there until it exits; a real provider's delete ends it.
    pub services: Vec<String>,
    /// Shell commands run in a provider's environment, in order, once the CLI has exited, such
    /// as one packing what the agent changed into a file named in
    /// [`ProviderPlacement::outputs`]: each as `sh -c <command>` in the folder the CLI started
    /// in, with the same environment as a before command (no login variable), in a session of
    /// its own whose processes are all stopped when it ends. They run before the CLI's output
    /// and the outputs are read back, so what they write comes back through the redaction like
    /// the CLI's own files. They share the run's [`RunSpec::timeout`] with the CLI's command
    /// and honour its cancel; a CLI that timed out or was cancelled runs none, and commands
    /// that run out of that time fail the run with [`Kind::Timeout`](crate::error::Kind::Timeout) at
    /// [`crate::error::Stage::Readback`], saying so. Their output goes to a file there, never
    /// streamed back; one that exits non-zero fails the run with
    /// [`Kind::Failed`](crate::error::Kind::Failed) at [`crate::error::Stage::Readback`], naming it and quoting the last
    /// 4 KiB of their output as the redaction prints it, and is never retried, as the CLI has
    /// acted. On this machine they are refused: run them after `run_once`. A session with
    /// session carry runs them before each save instead, as its agent's user, within the
    /// session's `timeout` (see [`SessionCarry`]); one without carry refuses them.
    pub after: Vec<String>,
}

/// The variables that say where a CLI keeps its login, settings, and sessions: an isolated
/// home sets `HOME` (and Codex's `CODEX_HOME`) and leaves the others unset, so any of them in
/// `additions.env` would point the CLI back at the user's files. [`RunSpec::check`] refuses
/// them there for Codex, Devin, and Cursor with `settings: none`; a product passing its own
/// environment on takes them out first.
pub const ISOLATED_HOME_ENV: [&str; 5] = [
    "HOME",
    "CODEX_HOME",
    "DEVIN_SESSIONS_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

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
    /// variables it needs. It runs only as a session, in its own default mode whatever the
    /// level, and eevee can enforce none of the shared settings on it, so [`RunSpec::check`]
    /// refuses any that would need turning something off: it needs `settings: user`,
    /// `network: true`, `web: true`, no `folders`, no `effort`, and `keep_session: true`.
    Acp {
        command: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

impl Agent {
    /// The CLI it runs; `None` for a custom ACP command.
    pub(crate) fn cli(&self) -> Option<Cli> {
        match self {
            Agent::Claude { .. } => Some(Cli::Claude),
            Agent::Codex { .. } => Some(Cli::Codex),
            Agent::Devin { .. } => Some(Cli::Devin),
            Agent::Cursor { .. } => Some(Cli::Cursor),
            Agent::Acp { .. } => None,
        }
    }

    /// Its model, as the spec names it; `None` for the CLI's default, and for a custom ACP
    /// command, which has none of eevee's.
    pub(crate) fn model(&self) -> Option<&str> {
        match self {
            Agent::Claude { model, .. }
            | Agent::Codex { model, .. }
            | Agent::Devin { model, .. }
            | Agent::Cursor { model, .. } => model.as_deref(),
            Agent::Acp { .. } => None,
        }
    }
}

/// What the agent may do: a level, and the settings every CLI honors in some form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub level: Level,
    pub settings: Settings,
    /// Folders the run may use besides its workdir: Claude's `--add-dir`, Codex's writable
    /// roots at `auto` (`--add-dir`); Devin and Cursor have no flag for them and refuse any. On
    /// a provider each must be a plain absolute path in the snapshot
    /// ([`SNAPSHOT_FOLDER`], with [`ProviderPlacement::from_snapshot`]) or at or under a
    /// mount's `at`, such as a folder of findings the run writes.
    pub folders: Vec<PathBuf>,
    /// Whether the agent's commands, and the tools of the MCP servers it loads, may reach the
    /// network.
    pub network: bool,
    /// Whether its web search and fetch tools are on.
    pub web: bool,
    /// The model's reasoning effort; `None` is the CLI's default.
    pub effort: Option<Effort>,
    /// Whether the CLI keeps the session, so a later run can resume it. Devin keeps every
    /// session, so without this eevee deletes the one the run's export names; a Devin run with
    /// `settings: user` stopped before it exported anything names none, and its session is left
    /// in the store.
    pub keep_session: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// No tools at all.
    None,
    /// Reading tools, plus what the CLI's own options allow by name; everything else is refused
    /// without asking.
    ReadOnly,
    /// A person approves what the agent's default mode doesn't run on its own: commands and
    /// anything outside the workspace always, and on Claude and Codex workspace edits too (Devin's
    /// and Cursor's default modes edit the workspace without asking). Sessions only.
    Ask,
    /// The CLI's own safe mode; anything it doesn't allow becomes an approval request, or is
    /// refused when nobody can answer.
    Auto,
    /// Everything allowed. Runs on a provider (Claude, Codex, and Devin; Cursor has no such
    /// mode); on this machine only Devin's, and only with [`RunSpec::allow_full_locally`].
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
    /// login; Claude, which always runs in the user's home here, turns them off by flags. On a
    /// provider every CLI runs in a fresh home of the environment's own. A Claude `run_once` at
    /// a level with tools still loads the workdir's own project
    /// settings (`--setting-sources project`, so a product can give it skills), so it needs a
    /// workdir without `.claude/settings.json` or `.claude/settings.local.json` (refused
    /// otherwise); a Claude session loads no settings files (`--setting-sources=`) and starts in
    /// any workdir. Claude refuses `settings: none` at `auto` on this machine; on a provider,
    /// where the user's MCP servers don't exist, it runs `auto` and `full` with none
    /// (`--strict-mcp-config`). Codex's isolated home, where it keeps its sessions, goes when
    /// the run ends, so Codex refuses `settings: none` with `keep_session` or `resume`, and in a
    /// workdir holding `.codex/config.toml`, which would still load. Devin runs
    /// `settings: none` on this machine only at level `none`, which needs an empty workdir; on a
    /// provider, whose home holds nothing of the user's, at every level `run_once` runs, with
    /// no other tool's config imported. Below `full` it refuses a workdir holding its own
    /// `.devin` config, which would load whatever `--config` says. At `full` that config loads:
    /// Devin already runs every call but those the run's deny rules name, which a project's
    /// allow rules don't override, so it has nothing to loosen; its rules, skills, hooks, and
    /// MCP servers load, the hooks and stdio servers running as commands the deny rules don't
    /// bind, and a server that needs a host the environment doesn't reach fails to connect
    /// while the run goes on (README's "Levels on a provider"). It refuses `keep_session`,
    /// `resume`, or a `sessions_dir`. Cursor runs level
    /// `none` only with `settings: none`, in an empty workdir with no project config of
    /// Cursor's or Claude's between it and its repository's root, and refuses it with `keep_session` or `resume`; its other level, `ask`
    /// (a session), runs only with the user's settings and `keep_session`, since its chat stays
    /// in the user's home. A custom ACP agent runs only with the user's settings.
    None,
}

/// The model's reasoning effort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    /// Codex's lowest; only Codex takes it.
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    /// Claude's highest, and Codex's `max` on the models whose efforts list it.
    Max,
    /// Codex's `ultra`, on the models whose efforts list it ([`crate::session::ModelInfo`],
    /// which a Codex session and `once::run_once_on` check); only Codex takes it.
    Ultra,
}

/// Claude Code's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeOptions {
    /// Tool rules allowed without asking (`--allowedTools`), such as `Bash(my-tool read *)`;
    /// an empty rule, or one with whitespace around it, is refused.
    pub allowed_tools: Vec<String>,
    /// Tool rules denied (`--disallowedTools`), such as `mcp__chat__*`; an empty rule, or one
    /// with whitespace around it, is refused.
    pub disallowed_tools: Vec<String>,
    /// The run's spending limit in US dollars (`--max-budget-usd`).
    pub budget_usd: Option<f64>,
    /// Turns auto memory off (`CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`).
    pub disable_auto_memory: bool,
    /// Turns the project instructions, `CLAUDE.md`, off (`CLAUDE_CODE_DISABLE_CLAUDE_MDS=1`).
    pub disable_project_instructions: bool,
    /// Streams each message as it is written (`--include-partial-messages`).
    pub partial_messages: bool,
    /// The context window auto-compaction keeps a session within, in tokens: 200 000, 300 000,
    /// 400 000, or 500 000, as the source offers (`--settings` turning auto-compaction on with
    /// that window, and the variables that would turn it off cleared). Sessions only; `run_once`
    /// refuses it, since no print-mode run uses it.
    pub context_budget: Option<u32>,
    /// Reads Claude's settings (`get_settings`) before each turn's message, so
    /// [`crate::session::Session::claude_settings`] reports the model and effort Claude applied.
    /// Off, a turn asks only when its own [`crate::session::TurnOptions`] need checking, and
    /// `claude_settings` stays `None`. Sessions only; `run_once` refuses it.
    pub report_settings: bool,
    /// A new session's id (`--session-id`), in place of one eevee makes: a lowercase UUID, such
    /// as `0b1d6c56-4f2a-4c3e-9a51-2f7e8d9c0a1b`. Claude saves a session only once a message is
    /// sent to it, so a product that stopped a session before its first message opens it again
    /// under the id it already keeps. Anything else, or one with `resume`, is refused. Sessions
    /// only; `run_once` refuses it.
    pub session_id: Option<String>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Codex's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexOptions {
    /// MCP servers of the user's config to turn off, by name (`-c mcp_servers.<name>.enabled=false`).
    /// Only with `settings: user`, and only names of letters, digits, `-`, and `_`, which Codex
    /// reads as one server; anything else is refused.
    pub disabled_mcp_servers: Vec<String>,
    /// The product's MCP servers ([`Additions::mcp_servers`]), by name, whose tools Codex calls
    /// without asking: each one's table in the thread's config gets
    /// `default_tools_approval_mode = "approve"`. Without it, Codex at `ask` asks before each of
    /// the server's tool calls with a request eevee doesn't take yet, which fails the turn. A name that isn't one of
    /// `additions.mcp_servers` is refused, so it is refused in `run_once`, which starts none.
    pub approved_mcp_servers: Vec<String>,
    /// Lets Codex run outside a Git repository (`--skip-git-repo-check`), as in an empty workdir.
    /// `run_once` only: a session's app-server doesn't check for a repository.
    pub skip_git_repo_check: bool,
    /// The context window auto-compaction keeps a session within, in tokens: 200 000, 300 000,
    /// 400 000, or 500 000, as the source offers (the thread's
    /// `model_auto_compact_token_limit`). Sessions only, and only on Codex 0.153.4, the version
    /// the source sets it on, through Codex's last tested version
    /// ([`crate::registry::Cli::last_tested_version`]); `run_once` refuses it.
    pub context_budget: Option<u32>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Devin's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevinOptions {
    /// Permission rules allowed without asking, in Devin's syntax, such as `Exec(gh pr view)`:
    /// at `read_only` the only ones (the user's own allow rules are dropped), at `auto` and
    /// `full` (which gets the same config as `auto`) added to the user's, and in a session at
    /// any level added to the user's. An empty rule, or one with whitespace around it, is
    /// refused.
    pub allow: Vec<String>,
    /// Permission rules denied, in Devin's syntax, such as `mcp__chat__*`, added to the user's;
    /// an empty rule, or one with whitespace around it, is refused. A call a deny rule names
    /// ends the agent's whole turn, with no answer; use [`DevinOptions::reject`] for the rules
    /// it can take.
    pub deny: Vec<String>,
    /// Rules whose calls are rejected while the turn goes on: `Exec(prefix)`, `Write(glob)`
    /// (which binds the `write` and `edit` tools), and `Read(glob)`, matched as Devin matches its
    /// deny rules. eevee writes them as a `PreToolUse` hook (`perl`, with its base modules) in the
    /// run's config, running a file beside it (`exec perl '<folder>/devin-reject.pl'`, the
    /// command Devin shows when the hook rejects a call), which tells the agent the call isn't
    /// allowed, naming the rule, so it skips
    /// the call and goes on, where a deny rule would end the turn. Devin runs hooks before its
    /// deny rules; the rules are added to [`DevinOptions::deny`] too, which stops what the hook
    /// lets through, such as every call when the hook can't run, by ending the turn. A command
    /// is rejected when any command in it starts with the rule's words: each of a list or
    /// pipeline (`a && pkill x`), of a substitution (`$(pkill x)`), and of `sh -c '...'`, with
    /// or without the words that run another command before it and their options (`sudo -u root`,
    /// `env`, `timeout 5`, `NAME=value`); a heredoc's body is text, such as a commit message's,
    /// but for an unquoted one's `$(...)`.
    /// A path is a tool's own path argument, or a file its patch names (`apply_patch`'s `*** Update
    /// File: <path>`), never a shell command's paths, matched
    /// with `~` expanded, relative to the workdir, and with links resolved. Any other form, or
    /// one empty inside its parentheses, is refused, as is an empty rule or one with whitespace
    /// around it.
    pub reject: Vec<String>,
    /// The file the prompt asks Devin to write its answer to, relative to the workdir or
    /// absolute: its text is the run's answer, and the run has none without it. `None`: what
    /// Devin prints is the answer. Devin has no flag for an answer file, so the prompt must name
    /// it, and say what to write: eevee doesn't give Devin the answer schema. A file that already
    /// exists when the run starts is refused, since it could become the run's answer. On a
    /// provider an absolute one is a path in the environment, read back through the redaction
    /// like [`ProviderPlacement::outputs`], and refused, as they are, in the run's folder or
    /// where a mount puts something. One holding `..`, relative or absolute, is refused
    /// everywhere.
    pub answer_file: Option<PathBuf>,
    /// Where Devin keeps the run's session (`DEVIN_SESSIONS_DIR`: its session store at
    /// `<dir>/cli/sessions.db`, the login and plugins staying where they are); `None` is the
    /// home's own store. Only with `settings: user`. A run that doesn't keep its session deletes
    /// it from there when its export names it; one stopped before exporting leaves it.
    pub sessions_dir: Option<PathBuf>,
    /// The context size, in tokens, at which Devin compacts its conversation, 50 000 to
    /// 1 000 000: `agent.compaction_threshold_tokens` in the config eevee gives Devin
    /// (`--config`), replacing the user's own with `settings: user`. `None` keeps the user's
    /// value, or Devin's default, which follows the model's context window. Level `none`, a
    /// single answer with no tools, refuses it.
    pub context_budget: Option<u32>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Cursor's `agent`'s own options. The default adds nothing to the command line or the
/// environment. Cursor runs level `none` with `settings: none`, and in a session level `ask`
/// with the user's settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CursorOptions {
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Where the run happens. More placements may come, so a `match` on it needs a `_` arm.
// One placement per run: its size costs nothing, and boxing it would make every product box it.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Placement {
    /// A process on this machine.
    Local,
    /// An environment a provider creates for the run, which is deleted when the run ends. Runs
    /// with [`Login::Secret`]; sessions there run Devin, Claude, or Codex.
    Provider(ProviderPlacement),
}

/// A provider's environment: the started provider, the image the environment comes from, the
/// labels it carries, and its resources.
///
/// eevee deletes the environment when its run ends, on every path. A provider that can't answer
/// that delete, such as one whose process died mid-run, leaves the environment until its
/// lifetime ends (its `setup_timeout` plus the run's timeout plus 5 minutes), when the provider
/// ends it; a product sweeps
/// such environments by their labels (`list`, then `delete`), so give each run labels a sweep
/// can find, such as the product's name.
#[derive(Clone)]
pub struct ProviderPlacement {
    /// The provider, started by the product, which may share it between runs.
    pub provider: Arc<Provider>,
    /// A registry reference holding the CLI, such as `registry.example.com/agents:1`.
    pub image: String,
    /// The environment's labels, such as the product and the job, so a product can list and
    /// clean up its environments. Each must fit the contract's label rule
    /// ([`eevee_sandbox::types::labels_problem`]); [`RunSpec::check`] refuses one that doesn't.
    pub labels: BTreeMap<String, String>,
    /// CPU as a Kubernetes quantity, such as `"2"`.
    pub cpu: String,
    /// Memory as a Kubernetes quantity, such as `"4Gi"`.
    pub memory: String,
    /// Paths in the workdir, relative to it, that arrive in the environment read-only, such as
    /// inputs a `full` run must not change: their files without write bits and their folders
    /// 0555, by the modes in the put's tar. Each must be a regular file, a folder, or a link in
    /// the workdir, as a plain relative path through no link; [`RunSpec::check`] refuses one
    /// that isn't. Modes are a guard, not a wall: a command running as root ignores them, and
    /// the files' owner, usually the agent's user, can `chmod` them back. A listed file's folder
    /// stays writable, so the file can be removed or replaced; list the folder to keep it. A
    /// listed link is locked only as a link: what it points to keeps its own mode.
    pub read_only: Vec<PathBuf>,
    /// Files and folders of this machine put at absolute paths in the environment, outside the
    /// workdir, such as inputs a product's prompt names by absolute path. See [`Mount`].
    pub mounts: Vec<Mount>,
    /// Absolute paths of files the CLI may write in the environment, outside the run's folder,
    /// which come back redacted in [`crate::once::Outcome::outputs`], read only through the
    /// redaction, as every output is: each must end up a plain file or missing, and a link or a
    /// folder there fails the run. [`RunSpec::check`] refuses a path that isn't absolute, holds
    /// `..`, is in the run's folder (`/tmp/eevee-run-…`), that a mount puts, or that is a folder
    /// above a mount. A session with session carry reads them back at each save, into
    /// [`SessionCarry::outputs`]; one without carry reads them back once, at
    /// [`crate::session::Session::finish`], into [`crate::session::Finished::outputs`], in the
    /// product's own environment ([`ProviderPlacement::environment`]), and refuses them
    /// elsewhere.
    pub outputs: Vec<PathBuf>,
    /// A snapshot (`eevee_sandbox`'s `snapshot`) the environment is created from: the provider
    /// restores its files into [`SNAPSHOT_FOLDER`], the environment's workdir, so the snapshot
    /// of a setup environment whose workdir was that folder finds each file, and each absolute
    /// path in them, where the setup left it. The CLI starts in the run's own workdir, which
    /// holds the local workdir's contents, unless [`ProviderPlacement::start_in`] names a
    /// folder of the snapshot; a prompt names the snapshot's files by their paths there. A
    /// provider without snapshots refuses it before anything is created.
    pub from_snapshot: Option<String>,
    /// An environment the product already made from `from_snapshot` and keeps, which the run uses
    /// instead of creating its own, so several runs, and the product's own commands, can share
    /// one restore of a snapshot. `None` creates one. Make it from `from_snapshot`, with
    /// [`SNAPSHOT_FOLDER`] as its workdir, reaching the CLI's hosts
    /// ([`crate::registry::Cli::hosts`]) and `additions.hosts`, with the CLI's login secret
    /// ([`crate::registry::Cli::secret`]) and [`ProviderPlacement::secrets`], and delete it once
    /// its runs end. Its
    /// network, secrets, image, and resources are the request's it was made with, not each run's:
    /// make one per CLI and per set of hosts, and give each run there the request's
    /// [`ProviderPlacement::secrets`], which its redaction replaces. A run there names, in `NO_PROXY`, the hosts that
    /// request allows (README's "Hosts"), so one made with other hosts sends those through a
    /// proxy that refuses them.
    ///
    /// Runs there take turns: two at once that name the same output or mount would take each
    /// other's for their own.
    ///
    /// eevee neither creates nor deletes it, and never retries a run in another environment; a
    /// provider error before the CLI's command is retried in the same one, where what a before
    /// command already did stays, so give such a run only before commands that can run twice.
    ///
    /// When the run ends eevee removes:
    /// - the run's folder (`/tmp/eevee-run-…`), the login's file with it;
    /// - the outputs and mounts the run made, the CLI's own outputs (Devin's answer file) too.
    ///
    /// The run is refused when:
    /// - an output, or an answer file, is already there outside the snapshot's folder (an earlier
    ///   run's whose removal failed; inside it, such a leftover can't be told from the snapshot's
    ///   own file, and comes back as the run's output);
    /// - a mount would go over a file or folder already there;
    /// - [`RunSpec::check`]: there is no `from_snapshot`, a session is carried (`session`), whose
    ///   folder is the same in every run and which pauses by deleting its environment, a mount is
    ///   in the snapshot's folder, or there are `services`, which only an environment's delete
    ///   stops.
    ///
    /// A [`crate::session::Session`] without carry may run there too: it never pauses, its
    /// after commands run and its outputs come back once, at
    /// [`crate::session::Session::finish`], and its end stops every process of its agent's user
    /// (uid 10001) there, so sessions and runs there take turns too. Its setup gives that user
    /// the snapshot's folder, which it keeps owning afterwards.
    ///
    /// What stays: what the CLI left running, as what the product's own commands start, until the
    /// product deletes the environment, which can change the snapshot's folder after a later run's
    /// start check, so share one only between runs the product trusts alike. The environment
    /// holds the CLI's login secret, which the provider gives every command there as a variable:
    /// eevee's own commands run without it, and the product's own should too
    /// (`env -u <secret>`), as they may run a repository's code.
    pub environment: Option<String>,
    /// How long the run's setup may take before its CLI starts: creating the environment,
    /// writing the login, putting the run's files and mounts, starting the socket bridges,
    /// running the before commands, starting the services, and the start checks, across every
    /// attempt, not counting the waits between them.
    /// The run's [`RunSpec::timeout`] then covers only the CLI's command, so a slow image pull
    /// never eats into the agent's time, and a run ends by `setup_timeout` plus `timeout` (and
    /// the waits between attempts, the redaction, and the delete). A setup that runs past it
    /// ends the run as [`crate::error::Kind::Timeout`] at [`crate::error::Stage::Setup`],
    /// saying so. The environment lives both
    /// plus 5 minutes. [`DEFAULT_SETUP_TIMEOUT`] is 10 minutes.
    pub setup_timeout: Duration,
    /// Where the CLI starts, and the before commands and services run, instead of the run's
    /// own workdir: a
    /// folder in the snapshot ([`SNAPSHOT_FOLDER`] or one in it), such as a checkout's, so a
    /// level that writes, such as `auto`, writes there. `None` starts in the run's own workdir,
    /// which holds the local workdir's contents. [`RunSpec::check`] refuses one that isn't a
    /// plain absolute path at or under [`SNAPSHOT_FOLDER`], one without `from_snapshot`, and one
    /// for Devin at `none` or `read_only`, or Cursor, which need an empty folder to start in.
    ///
    /// The snapshot's files are on the provider, where eevee's checks of the local workdir
    /// can't see them, so eevee checks the start folder in the environment, just before the
    /// CLI's command, after the before commands and the services: it refuses the run ([`Kind::Refused`](crate::error::Kind::Refused)) when
    /// the start folder is missing or isn't a plain folder, when any folder from it up to
    /// [`SNAPSHOT_FOLDER`] is a link, when project config the CLI loads at the run's level and
    /// that would loosen the run is in any of them (Claude's `.claude/settings.json` and
    /// `.claude/settings.local.json` for a `run_once` at the levels with tools, never for a
    /// session, which loads no settings files, unless it has `extra_args_unchecked`; Codex's
    /// `.codex/config.toml`; Devin's `.devin/` below `full`, which at the levels with tools
    /// imports no other tool's config), or when Devin's answer file is there already. Devin at `full` starts in a
    /// checkout holding its own `.devin/`, which loads: it already runs every call but those the
    /// run's deny rules name, which a project's allow rules don't override, so the repository's
    /// hooks and MCP servers start as its scripts would, and one that needs a host the
    /// environment doesn't reach, as in a review's environment without network, fails while the
    /// run goes on ([`Settings::None`]). That check reads only the step's exit
    /// code. What it doesn't cover stays the product's: instructions the CLI reads from the
    /// snapshot (`CLAUDE.md`, `AGENTS.md`) and anything a folder of `profile.folders` holds.
    pub start_in: Option<PathBuf>,
    /// Carries the CLI's session across runs, each in an environment of its own: `None` keeps
    /// nothing, and `resume` and `keep_session` are refused on a provider. See
    /// [`SessionCarry`].
    pub session: Option<SessionCarry>,
    /// How long a [`crate::session::Session`] with session carry (`session`) may sit between
    /// turns before it pauses: eevee stops its agent, saves its session to the carry's
    /// archive, and deletes its environment, and the next turn starts a new one from that
    /// archive. `None` is [`DEFAULT_IDLE`]. A session pauses too, between turns, when less than
    /// its turn `timeout` and 5 minutes of its environment's lifetime is left. Unused without
    /// `session`, and by `run_once`.
    pub idle: Option<Duration>,
    /// Names of more provider secrets the environment gets besides the CLI's login
    /// ([`crate::registry::Cli::secret`]), such as `GH_TOKEN` for an agent that pushes its
    /// branch; empty for none. The create request names them with the login and the provider
    /// resolves each, so their values never reach eevee: not in a command's arguments or
    /// variables, a file eevee puts, or a message. A name the provider can't resolve fails the
    /// create (`invalid`, naming it), and the run fails with nothing left behind.
    ///
    /// Every command there gets them as variables of the same names, as the provider gives
    /// every command its secrets: the CLI, at every level, and the before commands, services,
    /// and after commands, which run without only the login's. The redaction and a session's
    /// line redactor replace their values as they do the login's in everything they read back:
    /// the CLI's output, a session's stream, the outputs, and the commands' logs; and a carried
    /// session holding one fails its save, as one holding the login does. The redaction's limits are the login's: a value under 8
    /// characters, or one written in another form, passes.
    ///
    /// Refused before anything is created: a name that isn't a variable name (letters, digits,
    /// and `_`, not starting with a digit), the CLI's own secret, a name given twice, and one
    /// the run's variables set ([`Additions::env`], or eevee's own, such as `HOME` and the dead
    /// proxy's), which the provider would refuse.
    ///
    /// In the product's own environment ([`ProviderPlacement::environment`]) the secrets are
    /// those of the request it was made with, as its login is, and every command there has them
    /// whatever a run names. The redaction replaces only the values of the secrets the run names,
    /// so each run there names every secret that request named: one it leaves out comes back in
    /// the clear wherever the CLI prints it.
    pub secrets: Vec<String>,
}

/// The usual [`ProviderPlacement::idle`]: 15 minutes.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(15 * 60);

/// A CLI's session carried across provider runs as an archive on this machine, so a
/// conversation can go on one message per environment, with nothing left on the provider in
/// between. Before the CLI starts, eevee puts the files of `restore`, when given, in the run's
/// home; after it, and after the after commands, eevee reads the CLI's session files back
/// through the redaction and writes them to `save` as a new archive (a gzip tar; replaced
/// whole, never partly), which [`crate::once::Outcome::session_archive`] then names. It does
/// so whenever the CLI exited and its session was read back whole, even when the run then
/// fails, as the CLI's own store would keep the turn; an archive that can't be written sends
/// an [`crate::events::Event::Status`] instead and names none. `save` may be `restore`.
///
/// The session files are the CLI's own, relative to the run's home (Codex's `CODEX_HOME`):
/// Claude's `.claude/projects`, Codex's `sessions`, and Devin's session store
/// (`.local/share/devin/cli/sessions.db` and its `-wal`, and `summaries`). Never the login:
/// none of them holds the login's file, a restore refuses an archive holding anything else
/// (the login's file, a link, a path with `..`), and a session holding the login's value, or a
/// value of it the redaction would replace, fails the run ([`Kind::Unreadable`](crate::error::Kind::Unreadable)) with no
/// archive, as the session can't be redacted without breaking it. A session the next run
/// couldn't restore fails the run too, saying so: one over 256 MiB as a tar. The next run puts
/// the restored session in parts of its own, after its other files, so one put's 64 MiB doesn't
/// bound it, and unpacks it with the image's `cat` and `tar`. Cursor's can't carry, and is
/// refused.
///
/// With it the run's folder in the environment is the same in every run,
/// `/tmp/eevee-run-session`, so the session's own record of its home and workdir (Claude's
/// project folder, Codex's and Devin's working folder) names the same paths in the next run;
/// give each run of one conversation the same `start_in` too. The run must keep its session
/// (`keep_session: true`), and a run that resumes one must restore it.
///
/// A [`crate::session::Session`] saves at each checkpoint, pause, and stop instead. Before each
/// save it runs the spec's after commands, as the agent's user, and reads the placement's
/// `outputs` back with the session into `outputs`, so a product can carry what the agent left
/// outside the session, such as its edits, across a pause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCarry {
    /// The archive an earlier run saved, put in this run's home before the CLI starts.
    pub restore: Option<PathBuf>,
    /// Where this run's archive goes, once the CLI and the after commands have ended and the
    /// session was read back whole.
    pub save: PathBuf,
    /// For a session: the folder on this machine each save writes the placement's `outputs`
    /// into, each by its file name, replacing it, and removing it when the environment had none.
    /// It must exist, and the outputs' file names must differ. `None` for a run, whose outputs
    /// come back in [`crate::once::Outcome::outputs`], and for a session without outputs.
    pub outputs: Option<PathBuf>,
}

/// The usual [`ProviderPlacement::setup_timeout`]: 10 minutes.
pub const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Where a run from a snapshot ([`ProviderPlacement::from_snapshot`]) finds the snapshot's
/// files: the environment's workdir, which the provider restores the snapshot into. A setup
/// environment whose snapshot a run starts from uses it as its workdir, and keeps everything a
/// run needs, caches included, in it: a snapshot holds only its environment's workdir.
pub const SNAPSHOT_FOLDER: &str = "/workspace";

/// A file or folder of this machine (`local`) put at the absolute path `at` in a provider's
/// environment, after the run's other files, before the CLI starts. A folder's contents go as
/// the workdir's do: folders, files, and links kept as links, each with its own mode. The
/// placement's mounts go together as one tar of at most 256 MiB, put in parts of one put's 64
/// MiB each and unpacked at `/` by one of eevee's steps with the image's `cat` and `tar`,
/// keeping each entry's mode, as a provider's put does; a larger one is refused before
/// anything is created. With `read_only` they arrive read-only by the modes in that tar, as
/// [`ProviderPlacement::read_only`] inputs do: files without write bits, folders 0555 (set after
/// their contents), with the same limits: modes are a guard, not a wall. Folders above `at`
/// that don't exist there are made with the environment's default mode. [`RunSpec::check`]
/// refuses an `at` that isn't absolute, holds `..`, is `/` or a folder holding the run's
/// folder, or is in it (`/tmp/eevee-run-…`); two mounts where one's `at` is at or under the
/// other's; and a `local` that is missing or isn't a file or a folder (a link to one is put as
/// what it points to).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub local: PathBuf,
    pub at: PathBuf,
    pub read_only: bool,
}

/// Two placements are equal when they name the same started provider (the same `Arc`) and the
/// same image, labels, resources, read-only inputs, mounts, outputs, snapshot, environment, setup
/// timeout, start folder, session carry, idle time, and secrets.
impl PartialEq for ProviderPlacement {
    fn eq(&self, other: &ProviderPlacement) -> bool {
        Arc::ptr_eq(&self.provider, &other.provider)
            && self.image == other.image
            && self.labels == other.labels
            && self.cpu == other.cpu
            && self.memory == other.memory
            && self.read_only == other.read_only
            && self.mounts == other.mounts
            && self.outputs == other.outputs
            && self.from_snapshot == other.from_snapshot
            && self.environment == other.environment
            && self.setup_timeout == other.setup_timeout
            && self.start_in == other.start_in
            && self.session == other.session
            && self.idle == other.idle
            && self.secrets == other.secrets
    }
}

impl Eq for ProviderPlacement {}

/// Shows the provider by its process id, since a started provider has nothing else to show.
impl fmt::Debug for ProviderPlacement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderPlacement")
            .field("provider_pid", &self.provider.pid())
            .field("image", &self.image)
            .field("labels", &self.labels)
            .field("cpu", &self.cpu)
            .field("memory", &self.memory)
            .field("read_only", &self.read_only)
            .field("mounts", &self.mounts)
            .field("outputs", &self.outputs)
            .field("from_snapshot", &self.from_snapshot)
            .field("environment", &self.environment)
            .field("setup_timeout", &self.setup_timeout)
            .field("start_in", &self.start_in)
            .field("session", &self.session)
            .field("idle", &self.idle)
            .field("secrets", &self.secrets)
            .finish()
    }
}

/// Which login the CLI uses. More logins may come, so a `match` on it needs a `_` arm.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Login {
    /// The CLI's login stored on this machine. Only with [`Placement::Local`].
    Stored,
    /// The provider secret the CLI's [`crate::registry::Cli::secret`] names, which the provider
    /// resolves when it creates the environment, so its value never reaches eevee: Claude and
    /// Cursor read their variable themselves, and Codex's and Devin's login file is written from
    /// it ([`crate::registry::Cli::login_script`]). Only with [`Placement::Provider`].
    Secret,
}

/// What the product adds to the run's minimal environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Additions {
    /// Variables set for the CLI, on top of the platform essentials and the login's. In an
    /// isolated home (Codex, Devin, and Cursor with `settings: none`) a variable saying where
    /// the CLI keeps its files (`HOME`, `CODEX_HOME`, `DEVIN_SESSIONS_DIR`, `XDG_CONFIG_HOME`,
    /// `XDG_DATA_HOME`) is refused, since it would undo the isolation.
    pub env: BTreeMap<String, String>,
    pub mcp_servers: Vec<McpServer>,
    /// Hosts a provider's environment may reach besides its CLI's own
    /// ([`crate::registry::Cli::hosts`]), such as a package registry: plain host names, such as
    /// `pypi.org`, which a provider placement refuses otherwise. A run on this machine has
    /// no allowlist, so it ignores them, which is never weaker: a product keeps one `Additions`
    /// for both placements.
    pub hosts: Vec<String>,
    /// Unix sockets of this machine the CLI reaches in a provider's environment, such as a
    /// local service the product runs for the agent. See [`SocketBridge`]. On this machine a
    /// bridge does nothing: the product points its own variable at `local_path` there, and at
    /// `env_path` on a provider.
    pub sockets: Vec<SocketBridge>,
}

/// A Unix socket at `env_path` in a provider's environment that carries each connection made
/// to it to a new connection to the socket `local_path` on this machine, and back.
///
/// eevee runs a relay there (a `perl` script using only core modules,
/// `crate::provider::bridge`'s `RELAY_SCRIPT`) as one long-running command, without the
/// login's variable, which listens at `env_path` and multiplexes every connection over that
/// command's stdin and stdout; on this machine eevee connects to `local_path`, and only to it,
/// for each. Bytes go both ways as they come, in frames of at most 64 KiB, with at most 256
/// KiB unacknowledged per connection each way, so one slow connection holds up no other; at
/// most 32 connections are open at once, and one more is closed as it comes. A connection
/// `local_path` refuses is closed. A `local_path` too long for a socket's address (about 104
/// bytes on macOS) is connected to through a short link in a folder of eevee's own in `/tmp`,
/// removed when the bridges end. Every connection here closes, and the relay ends, when the
/// CLI ends, the run is cancelled, or it times out. A relay that ends before the CLI starts,
/// such as during the before commands, fails the run, and the CLI doesn't run.
///
/// What the agent sends through a bridge reaches `local_path` as it sent it: it is the
/// agent's, as anything it sends to a host it may reach, and may hold the login, which a CLI
/// that reads its login from its variable has; a product treats it as untrusted input. eevee
/// keeps none of it: not in an event, a transcript, or an error.
///
/// [`RunSpec::check`] refuses, on a provider, an `env_path` that isn't a plain absolute path
/// spelled plainly (no `//`, `/./`, or `/` at its end), is over 108 bytes (Linux's limit for a
/// socket's path), is or holds the run's folder (`/tmp/eevee-run-…`), or appears twice or
/// above or under another bridge's, and a `local_path` that isn't absolute; more than 32
/// bridges in one run; and an `env_path` where the relay's socket would stand in the way: at, above, or under one of
/// [`ProviderPlacement::outputs`] or Devin's answer file ([`DevinOptions::answer_file`]), at
/// or above a mount's `at`, or at something a folder mount puts.
///
/// A relay that can't listen fails the run before the CLI starts ([`Kind::Failed`](crate::error::Kind::Failed)), naming
/// the `env_path` and the relay's exit code; exit 127 is an image without `perl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketBridge {
    pub env_path: String,
    pub local_path: PathBuf,
}

/// An MCP server the agent may use: its name, command line, and variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
}
