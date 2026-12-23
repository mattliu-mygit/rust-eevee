//! Claude's command line as `run_once` (`claude -p`, `once/claude.rs`) and a session
//! (`claude --print --input-format stream-json`, `session/claude.rs`) both end it, after each
//! one's level and settings flags: the run's tools (`--tools` when
//! [`ClaudeOptions::tools`] names some; else Claude's default tools, the web ones denied
//! without `web`), its folders (`--add-dir`), its rules (`--allowedTools`, `--disallowedTools`),
//! its budget (`--max-budget-usd`), its system prompt (`--system-prompt`, Claude's own when it
//! is empty), and the product's extra arguments; and the variables that turn its auto memory
//! and project instructions off.

use std::collections::BTreeMap;

use crate::error::Error;
use crate::spec::{ClaudeOptions, Effort, Profile, RunSpec};

/// Claude's web search and fetch tools.
pub(crate) const WEB_TOOLS: [&str; 2] = ["WebFetch", "WebSearch"];

/// The rules of the run that `--allowedTools` and `--disallowedTools` give Claude: the
/// options' own, and those the level and the web setting add.
pub(crate) struct Rules {
    allowed: Vec<String>,
    disallowed: Vec<String>,
}

impl Rules {
    /// The options' own rules.
    pub(crate) fn of(options: &ClaudeOptions) -> Rules {
        Rules {
            allowed: options.allowed_tools.clone(),
            disallowed: options.disallowed_tools.clone(),
        }
    }

    /// Allows the web tools by name, so `run_once`'s `read_only`, where nobody approves a call,
    /// still runs them with `web` on.
    pub(crate) fn allow_web(&mut self) {
        self.allowed.extend(WEB_TOOLS.map(String::from));
    }

    /// The run's tools: `--tools` with those [`ClaudeOptions::tools`] names; without, Claude's
    /// default tools, the web ones denied when `web` is off.
    pub(crate) fn tools(
        &mut self,
        args: &mut Vec<String>,
        options: &ClaudeOptions,
        profile: &Profile,
    ) {
        match &options.tools {
            Some(tools) => args.extend(["--tools".into(), tools.join(",")]),
            None if !profile.web => self.disallowed.extend(WEB_TOOLS.map(String::from)),
            None => {}
        }
    }

    /// The profile's folders (`--add-dir`), the rules (`--allowedTools`, `--disallowedTools`),
    /// and the options' budget (`--max-budget-usd`).
    pub(crate) fn push(self, args: &mut Vec<String>, profile: &Profile, options: &ClaudeOptions) {
        if !profile.folders.is_empty() {
            args.push("--add-dir".into());
            args.extend(profile.folders.iter().map(|f| f.display().to_string()));
        }
        if !self.allowed.is_empty() {
            args.push("--allowedTools".into());
            args.extend(self.allowed);
        }
        if !self.disallowed.is_empty() {
            args.push("--disallowedTools".into());
            args.extend(self.disallowed);
        }
        if let Some(budget) = options.budget_usd {
            args.extend(["--max-budget-usd".into(), budget.to_string()]);
        }
    }
}

/// The end of the command line: the system prompt (an empty one leaves Claude's own), then the
/// product's extra arguments.
pub(crate) fn end(args: &mut Vec<String>, spec: &RunSpec, options: &ClaudeOptions) {
    if let Some(system) = spec.system_prompt.as_ref().filter(|s| !s.is_empty()) {
        args.push(format!("--system-prompt={system}"));
    }
    args.extend(options.extra_args_unchecked.iter().cloned());
}

/// The variables the options set: auto memory and project instructions (`CLAUDE.md`) off.
pub(crate) fn env(options: &ClaudeOptions) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if options.disable_auto_memory {
        env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    }
    if options.disable_project_instructions {
        env.insert("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into());
    }
    env
}

/// The value Claude's `--effort` (and a session's `CLAUDE_CODE_EFFORT_LEVEL`) takes for
/// `effort`; Claude Code 2.1.314 takes all but `minimal` and `ultra`, which
/// [`crate::spec::RunSpec::check`] refuses, as a session's turn does.
pub(crate) fn effort_value(effort: Effort) -> Result<&'static str, Error> {
    Ok(match effort {
        Effort::Minimal => {
            return Err(Error::refused(
                "claude takes no effort minimal; its lowest is low",
            ));
        }
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
        Effort::Max => "max",
        Effort::Ultra => {
            return Err(Error::refused(
                "claude takes no effort ultra; its highest is max",
            ));
        }
    })
}
