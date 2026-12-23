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
//! settings of its own (`.claude/settings.json` or `.claude/settings.local.json`) is refused
//! (`spec::check`'s rules for `run_once`), since this form loads them. At `auto` and `full`, `settings: none` loads those project
//! settings too, and no MCP server (`--strict-mcp-config`): it runs only on a provider, whose
//! fresh home holds nothing of the user's. `read_only` with `settings: user`, and `auto` with
//! `settings: none` on this machine, are refused ([`crate::spec::RunSpec::check`]).

use super::CommandLine;
use crate::cli::claude::{Rules, WEB_TOOLS, effort_value};
use crate::error::Error;
use crate::spec::{ClaudeOptions, Level, RunSpec, Settings};

/// Claude's print-mode command line for `spec`: its level's and settings' flags, then the tail a
/// session's shares (`cli/claude.rs`), with the session, persistence, and answer schema flags
/// before its system prompt.
pub(crate) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &ClaudeOptions,
) -> Result<CommandLine, Error> {
    let profile = &spec.profile;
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
    let mut rules = Rules::of(options);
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
                default.extend(WEB_TOOLS);
                rules.allow_web();
            }
            let tools = match &options.tools {
                Some(tools) => tools.join(","),
                None => default.join(","),
            };
            args.extend([
                "--strict-mcp-config".into(),
                "--tools".into(),
                tools,
                "--permission-mode".into(),
                "dontAsk".into(),
            ]);
        }
        Level::Auto | Level::Full => {
            rules.tools(&mut args, options, profile);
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
        Level::Ask => unreachable!("run_once refuses level ask"),
    }
    match (profile.level, profile.settings) {
        (Level::None, Settings::None) => {
            args.extend(["--safe-mode", "--no-chrome"].map(String::from));
        }
        (Level::None, Settings::User) => {
            args.extend(["--setting-sources", "user"].map(String::from));
        }
        (_, Settings::None) => {
            args.extend(["--setting-sources", "project"].map(String::from));
        }
        (_, Settings::User) => {}
    }
    rules.push(&mut args, profile, options);
    if let Some(session) = &spec.resume {
        args.push(format!("--resume={session}"));
    }
    if !profile.keep_session {
        args.push("--no-session-persistence".into());
    }
    if let Some(schema) = &spec.answer_schema {
        let compact = serde_json::to_string(schema)
            .map_err(|e| Error::refused(format!("answer_schema can't be written as JSON: {e}")))?;
        args.extend(["--json-schema".into(), compact]);
    }
    crate::cli::claude::end(&mut args, spec, options);
    Ok(CommandLine {
        args,
        env: crate::cli::claude::env(options),
        ..CommandLine::default()
    })
}
