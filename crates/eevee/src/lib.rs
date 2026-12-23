//! eevee's agent layer: runs coding-agent CLIs (Claude Code, Codex, Devin, Cursor's `agent`, or
//! any ACP agent) on top of `eevee-sandbox`, the same way for every product that runs them.
//!
//! A run is described by a [`spec::RunSpec`]: the agent and its own options, a profile (a level
//! from `none` to `full` and the settings every CLI honors), the workdir, where the run happens,
//! the login, and what the product adds. [`spec::RunSpec::check`] refuses any spec a CLI can't
//! enforce, naming the CLI and the setting, rather than running it with a weaker restriction. A
//! running agent reports what it does as [`events::Event`]s (`events-v1`), the same for every
//! CLI and both modes below; [`atif::from_events`] turns a run's events into an ATIF trajectory.
//!
//! There are two entry points:
//!
//! - [`once::run_once`] runs an agent once in its print mode (`claude -p`, `codex exec`,
//!   `devin -p`, Cursor's `agent -p`) until it answers, and returns an [`once::Outcome`]: the
//!   answer, the structured answer when the spec gives a JSON Schema, the CLI's session id, the
//!   transcript files, and usage. Nobody answers approvals, so it runs levels `none`,
//!   `read_only`, `auto`, and `full` (on a provider; on this machine Devin's only, with
//!   `allow_full_locally`).
//! - [`session::Session`] keeps an agent up for turn after turn over its long-lived protocol
//!   (Claude's stream-json control protocol, `codex app-server`, or ACP for Devin, Cursor, and
//!   custom agents). Each [`session::Turn`] streams events; approvals and questions wait for
//!   [`session::Turn::respond`], and a turn can be steered or interrupted. Sessions run levels
//!   `ask`, `auto`, and `full`.
//!
//! Both are blocking: they start the CLI as a process on this machine, in a process group of its
//! own, with a minimal environment ([`crate::env`]) and, for Codex, Devin, and Cursor without the
//! user's settings, an isolated home linking only the CLI's stored login ([`crate::home`]);
//! Claude never gets one, and runs in the user's home with its settings turned off by flags.
//! Every path out of a run stops that group and every process group below it, such as a command
//! the agent detached with `setsid`. Both also run in a provider's environment
//! ([`spec::Placement::Provider`]), signing in from a provider secret, with a home of the
//! environment's own; what they read back comes only through a redaction there that removes the
//! login, and the environment is deleted on every path.
//!
//! # Examples
//!
//! `README.md`'s "Running an agent" shows a one-shot run, a session at level `ask`, and Codex
//! sessions sharing one app-server; its examples are checked with the crate's doc tests.

pub mod archive;
pub mod atif;
mod cli;
pub mod env;
pub mod error;
pub mod events;
#[cfg(feature = "fake")]
pub mod fake;
pub mod home;
pub mod models;
pub mod once;
mod provider;
pub mod registry;
pub mod session;
pub mod spec;
mod streams;
/// Users in a provider's environment: eevee's agent user (uid [`user::AGENT_ID`]), and what a
/// product needs to run its own commands there as a user of its own, such as the repository's
/// code beside an agent whose login the environment holds: [`user::as_user`] runs a command as
/// that user, and [`user::apart_check`], run as root, checks it can't read root's or the agent
/// user's processes' variables or files ([`user::apart_refusal`] says why when it can), or,
/// with [`user::apart_check_among`], those of the product's other users too; [`user::stop_user`]
/// stops what such a user left running.
pub mod user {
    pub use crate::provider::user::{
        AGENT_ID, apart_check, apart_check_among, apart_refusal, as_user, stop_user,
    };
}
#[doc(hidden)]
pub mod timing;
pub mod version;

/// The repository's README, whose Rust examples are checked with the crate's doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct ReadmeExamples;
