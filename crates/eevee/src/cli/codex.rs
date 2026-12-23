//! The settings Codex takes as config (`-c <key>=<value>`) the same way in `run_once`
//! (`codex exec`, `once/codex.rs`) and a session (`codex app-server`, `session/codex.rs`): the
//! workspace-write sandbox's network (`sandbox_workspace_write.network_access`) and writable
//! folders (`sandbox_workspace_write.writable_roots`, a JSON list, which TOML reads), the MCP
//! servers [`CodexOptions::disabled_mcp_servers`] turns off (`mcp_servers.<name>.enabled=false`),
//! and web search (`web_search="disabled"` without `web`, `"live"` with `web` and `settings:
//! none`, and the user's config's with `settings: user`); and an effort's name.

use serde_json::json;

use crate::spec::{CodexOptions, Effort, Profile, Settings};

/// Whether the workspace-write sandbox's commands reach the network.
pub(crate) fn network_access(profile: &Profile) -> String {
    format!("sandbox_workspace_write.network_access={}", profile.network)
}

/// The profile's folders, which the workspace-write sandbox's commands may write; `None` for
/// none.
pub(crate) fn writable_roots(profile: &Profile) -> Option<String> {
    (!profile.folders.is_empty()).then(|| {
        format!(
            "sandbox_workspace_write.writable_roots={}",
            json!(profile.folders)
        )
    })
}

/// The MCP servers the options turn off, each its own setting.
pub(crate) fn servers_off(options: &CodexOptions) -> impl Iterator<Item = String> + '_ {
    (options.disabled_mcp_servers.iter()).map(|name| format!("mcp_servers.{name}.enabled=false"))
}

/// Web search as `web` and the settings say; `None` leaves it to the user's config.
pub(crate) fn web_search(profile: &Profile) -> Option<String> {
    match (profile.web, profile.settings) {
        (false, _) => Some("web_search=\"disabled\"".into()),
        (true, Settings::None) => Some("web_search=\"live\"".into()),
        (true, Settings::User) => None,
    }
}

/// Codex's name for `effort`, which `run_once` sends as `model_reasoning_effort` unchecked,
/// having no model list to ask, and a session with a turn once the thread's model lists it
/// (`session/codex.rs`).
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
