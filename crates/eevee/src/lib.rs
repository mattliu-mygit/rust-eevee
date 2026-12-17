//! eevee's agent layer: runs coding-agent CLIs (Claude Code, Codex, Devin, Cursor's `agent`, or
//! any ACP agent) on top of `eevee-sandbox`. A run is described by a [`spec::RunSpec`]; a running
//! agent reports what it does as [`events::Event`]s (`events-v1`).

pub mod env;
pub mod error;
pub mod events;
pub mod home;
pub mod registry;
pub mod spec;
