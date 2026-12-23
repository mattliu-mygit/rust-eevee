//! What a CLI's command line says the same way in `run_once` and in a session, built once:
//! Claude's tools, folders, rules, budget, system prompt, and extra arguments, and its
//! variables ([`claude`]); Codex's `-c` settings of its sandbox, MCP servers, web search, and
//! effort ([`codex`]); and Devin's ACP command line ([`devin`]). Each caller keeps what is its
//! own: `once/<cli>.rs` the print mode's flags and files, `session/<cli>.rs` the session's.

pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod devin;
