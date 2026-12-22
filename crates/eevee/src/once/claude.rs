//! Claude Code's print-mode command line (`claude -p`) for a run spec.
//!
//! Every run streams (`--output-format stream-json --verbose`) and takes its prompt on stdin.
//! The levels:
//!
//! - `none`: no tools (`--tools ""`), no MCP servers (`--strict-mcp-config`), no skills or
//!   commands (`--disable-slash-commands`).
//! - `read_only`: the reading tools (`Read,Grep,Glob`, and `WebFetch,WebSearch` when `web` is
//!   on), or the list in [`ClaudeOptions::tools`]; no MCP servers; `dontAsk`, which refuses any
//!   call that would wait for an approval, so the shell runs only what
//!   [`ClaudeOptions::allowed_tools`] names (and the web tools, allowed by name when `web` is on)
//!   and Claude Code's own read-only commands.
//! - `auto`: auto mode, where Claude's classifier approves the calls it judges safe, and nobody
//!   answers the rest (`--permission-prompts none`), so they are refused. With `web` off, the
//!   web tools are denied.
//! - `full`: every call allowed (`--dangerously-skip-permissions`), with the tools and web rules
//!   `auto` gets; only on a provider ([`crate::spec::Placement::Provider`]), even with
//!   `allow_full_locally`.
//! - `ask` needs someone to answer approvals, which a one-shot run hasn't, and is refused.
//!
//! `settings: user` loads the user's own settings: only those at level `none`
//! (`--setting-sources user`), and everything the user's own session in the workdir would load
//! at `auto`. `settings: none` at level `none` is safe mode (every customization off, Chrome
//! too); at `read_only` it loads only the workdir's project settings
//! (`--setting-sources project`), so no allow rule of the user's approves a command while a
//! product can still give the run skills in the workdir's `.claude/skills`; a workdir holding
//! settings of its own (`.claude/settings.json` or `.claude/settings.local.json`) is refused here,
//! since this form loads them. At `auto` and `full`, `settings: none` loads those project
//! settings too, and no MCP server (`--strict-mcp-config`): it runs only on a provider, whose
//! fresh home holds nothing of the user's. `read_only` with `settings: user`, and `auto` with
//! `settings: none` on this machine, are refused ([`crate::spec::RunSpec::check`]).

use std::collections::BTreeMap;
use std::path::Path;

use super::CommandLine;
use crate::error::{Error, Kind};
use crate::spec::{
    CLAUDE_WEB_TOOLS, ClaudeOptions, Effort, Level, Placement, RunSpec, Settings, project_config,
};

pub(crate) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &ClaudeOptions,
) -> Result<CommandLine, Error> {
    let profile = &spec.profile;
    let on_provider = matches!(spec.placement, Placement::Provider(_));
    if options.context_budget.is_some() {
        return Err(refused(
            "claude: run_once takes no context_budget; a session's auto-compaction window \
             needs a session",
        ));
    }
    if options.session_id.is_some() {
        return Err(refused(
            "claude: run_once takes no session_id; only a session opens one under its id",
        ));
    }
    if options.report_settings {
        return Err(refused(
            "claude: run_once takes no report_settings; only a session's turns read Claude's \
             settings",
        ));
    }
    let mut args: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"]
        .map(String::from)
        .to_vec();
    if options.partial_messages {
        args.push("--include-partial-messages".into());
    }
    if let Some(model) = model {
        args.push(format!("--model={model}"));
    }
    if let Some(effort) = profile.effort {
        args.extend(["--effort".into(), effort_value(effort)?.into()]);
    }

    let tools = |default: Vec<&str>| -> String {
        match &options.tools {
            Some(tools) => tools.join(","),
            None => default.join(","),
        }
    };
    let mut allowed = options.allowed_tools.clone();
    let mut disallowed = options.disallowed_tools.clone();
    match profile.level {
        Level::None => {
            args.extend(
                [
                    "--tools",
                    "",
                    "--strict-mcp-config",
                    "--disable-slash-commands",
                ]
                .map(String::from),
            );
        }
        Level::ReadOnly => {
            let mut default = vec!["Read", "Grep", "Glob"];
            if profile.web {
                default.extend(CLAUDE_WEB_TOOLS);
                allowed.extend(CLAUDE_WEB_TOOLS.map(String::from));
            }
            args.extend([
                "--strict-mcp-config".into(),
                "--tools".into(),
                tools(default),
                "--permission-mode".into(),
                "dontAsk".into(),
            ]);
        }
        Level::Auto | Level::Full => {
            if profile.level == Level::Full && !on_provider {
                return Err(refused(
                    "claude: run_once runs level full only on a provider, even with \
                     allow_full_locally",
                ));
            }
            if let Some(tools) = &options.tools {
                args.extend(["--tools".into(), tools.join(",")]);
            } else if !profile.web {
                disallowed.extend(CLAUDE_WEB_TOOLS.map(String::from));
            }
            match profile.level {
                Level::Auto => args.extend(
                    ["--permission-mode", "auto", "--permission-prompts", "none"].map(String::from),
                ),
                _ => args.push("--dangerously-skip-permissions".into()),
            }
            // Settings off on a provider load no MCP server, as at read_only.
            if profile.settings == Settings::None {
                args.push("--strict-mcp-config".into());
            }
        }
        Level::Ask => {
            return Err(refused(
                "claude: level ask needs someone to answer approvals, which run_once hasn't; \
                 use a session",
            ));
        }
    }
    match (profile.level, profile.settings) {
        (Level::None, Settings::None) => {
            args.extend(["--safe-mode", "--no-chrome"].map(String::from));
        }
        (Level::None, Settings::User) => {
            args.extend(["--setting-sources", "user"].map(String::from));
        }
        (_, Settings::None) => {
            refuse_project_settings(&spec.workdir)?;
            args.extend(["--setting-sources", "project"].map(String::from));
        }
        (_, Settings::User) => {}
    }
    if !profile.folders.is_empty() {
        args.push("--add-dir".into());
        args.extend(profile.folders.iter().map(|f| f.display().to_string()));
    }
    if !allowed.is_empty() {
        args.push("--allowedTools".into());
        args.extend(allowed);
    }
    if !disallowed.is_empty() {
        args.push("--disallowedTools".into());
        args.extend(disallowed);
    }
    if let Some(budget) = options.budget_usd {
        args.extend(["--max-budget-usd".into(), budget.to_string()]);
    }
    if let Some(session) = &spec.resume {
        args.push(format!("--resume={session}"));
    }
    if !profile.keep_session {
        args.push("--no-session-persistence".into());
    }
    if let Some(schema) = &spec.answer_schema {
        let compact = serde_json::to_string(schema).map_err(|e| {
            Error::new(
                Kind::Refused,
                format!("answer_schema can't be written as JSON: {e}"),
            )
        })?;
        args.extend(["--json-schema".into(), compact]);
    }
    // An empty system prompt leaves Claude's own.
    if let Some(system) = spec.system_prompt.as_ref().filter(|s| !s.is_empty()) {
        args.push(format!("--system-prompt={system}"));
    }
    args.extend(options.extra_args_unchecked.iter().cloned());

    let mut env = BTreeMap::new();
    if options.disable_auto_memory {
        env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    }
    if options.disable_project_instructions {
        env.insert("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into());
    }
    Ok(CommandLine {
        args,
        env,
        ..CommandLine::default()
    })
}

/// The project settings files Claude reads from a workdir's `.claude`.
const PROJECT_SETTINGS: [&str; 2] = ["settings.json", "settings.local.json"];

/// Refuses a workdir holding project settings of its own, which `--setting-sources project`
/// would load: their allow rules would approve commands and their hooks would run.
fn refuse_project_settings(workdir: &Path) -> Result<(), Error> {
    for file in PROJECT_SETTINGS {
        if let Some(found) = project_config(workdir, &format!(".claude/{file}")) {
            return Err(Error::new(
                Kind::Refused,
                format!(
                    "claude can't keep settings: none in a workdir with settings of its own: \
                     {found}, with its allow rules and hooks"
                ),
            ));
        }
    }
    Ok(())
}

/// The value Claude's `--effort` takes for `effort`; Claude Code 2.1.314 takes all but
/// `minimal` and `ultra`, which [`crate::spec::RunSpec::check`] refuses.
pub(crate) fn effort_value(effort: Effort) -> Result<&'static str, Error> {
    Ok(match effort {
        Effort::Minimal => {
            return Err(refused("claude takes no effort minimal; its lowest is low"));
        }
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
        Effort::Max => "max",
        Effort::Ultra => {
            return Err(refused("claude takes no effort ultra; its highest is max"));
        }
    })
}

fn refused(message: &str) -> Error {
    Error::new(Kind::Refused, message.into())
}
