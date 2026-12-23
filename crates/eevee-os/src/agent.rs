//! The mark an agent's environment carries, so a product's confirmed action can tell that an agent
//! started it.

/// The variable every agent's environment holds, which the agent's CLI passes on to the commands
/// the agent runs, so a product's command can tell it was started by an agent
/// ([`started_by_agent`]). eevee-chat sets it to the chat's id in every chat session's
/// environment; a product that runs an agent outside a chat, such as a review's, sets it too.
pub const AGENT_VAR: &str = "EEVEE_CHAT_AGENT";

/// Whether an agent started this process, directly or through its commands: whether
/// [`AGENT_VAR`] is set. A product's confirmed action (`--print`, then `--expect <fingerprint>`)
/// refuses `--expect` when it is, since the user confirms such an action on the page, and an
/// agent whose shell commands run without asking, such as one at `full`, could otherwise run it
/// from its shell, confirming it itself.
///
/// It stops an agent that runs the command by mistake or because a prompt-injected text told it
/// to, as most would. It isn't a boundary: an agent can unset the variable first, and Codex leaves
/// it out of its commands when the user's Codex config narrows `shell_environment_policy`
/// (`inherit = "core"` or `"none"`, or an `include_only` without it). At `full` the boundary is
/// the agent's deny list (eevee-chat's `deny`).
pub fn started_by_agent() -> bool {
    std::env::var_os(AGENT_VAR).is_some()
}
