//! eevee's agent layer: runs coding-agent CLIs (Claude Code, Codex, Devin, Cursor's `agent`, or
//! any ACP agent) on top of `eevee-sandbox`. A run is described by a [`spec::RunSpec`]; a running
//! agent reports what it does as [`events::Event`]s (`events-v1`). [`once::run_once`] runs an agent
//! once in print mode, [`session::Session`] keeps one up for turn after turn, and
//! [`atif::from_events`] turns a run's events into an ATIF trajectory.

pub mod atif;
pub mod env;
pub mod error;
pub mod events;
pub mod home;
pub mod once;
mod process;
pub mod registry;
pub mod session;
pub mod spec;
mod streams;
