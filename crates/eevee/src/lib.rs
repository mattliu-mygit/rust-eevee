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
//! the agent detached with `setsid`. `run_once` also runs in a provider's environment
//! ([`spec::Placement::Provider`]), signing in from a provider secret, with a home of the
//! environment's own; what it reads back comes only through a step there that removes the login,
//! and the environment is deleted on every path.
//!
//! # A one-shot run
//!
//! A tool-less Claude call that must answer with JSON fitting a schema:
//!
//! ```no_run
//! use std::sync::atomic::AtomicBool;
//! use std::time::Duration;
//!
//! use eevee::once::run_once;
//! use eevee::spec::{
//!     Additions, Agent, ClaudeOptions, Level, Login, Placement, Profile, RunSpec, Settings,
//! };
//! use serde_json::json;
//!
//! # fn main() -> Result<(), eevee::error::Error> {
//! let spec = RunSpec {
//!     agent: Agent::Claude {
//!         model: Some("sonnet".into()),
//!         options: ClaudeOptions::default(),
//!     },
//!     profile: Profile {
//!         level: Level::None,
//!         settings: Settings::None,
//!         folders: Vec::new(),
//!         network: false,
//!         web: false,
//!         effort: None,
//!         keep_session: false,
//!     },
//!     workdir: "/tmp/rate/work".into(),
//!     placement: Placement::Local,
//!     login: Login::Stored,
//!     additions: Additions::default(),
//!     system_prompt: Some("You rate test runs.".into()),
//!     answer_schema: Some(json!({
//!         "type": "object",
//!         "properties": {"score": {"type": "number"}},
//!         "required": ["score"],
//!     })),
//!     resume: None,
//!     timeout: Duration::from_secs(300),
//!     transcript_dir: "/tmp/rate/transcripts".into(),
//!     allow_full_locally: false,
//!     parent_env: None,
//!     before: Vec::new(),
//!     services: Vec::new(),
//!     after: Vec::new(),
//! };
//! let cancel = AtomicBool::new(false);
//! let outcome = run_once(&spec, "Rate this run: 12 passed.", &cancel, None)?;
//! println!("{:?}", outcome.structured);
//! # Ok(())
//! # }
//! ```
//!
//! # A session
//!
//! A Claude session at level `ask`, where a person approves what the agent wants to run:
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use eevee::events::{ApprovalKind, Event};
//! use eevee::session::{Answer, Session};
//! use eevee::spec::{
//!     Additions, Agent, ClaudeOptions, Level, Login, Placement, Profile, RunSpec, Settings,
//! };
//!
//! # fn main() -> Result<(), eevee::error::Error> {
//! let spec = RunSpec {
//!     agent: Agent::Claude {
//!         model: None,
//!         options: ClaudeOptions::default(),
//!     },
//!     profile: Profile {
//!         level: Level::Ask,
//!         settings: Settings::User,
//!         folders: Vec::new(),
//!         network: true,
//!         web: true,
//!         effort: None,
//!         keep_session: true,
//!     },
//!     workdir: "/tmp/project".into(),
//!     placement: Placement::Local,
//!     login: Login::Stored,
//!     additions: Additions::default(),
//!     system_prompt: None,
//!     answer_schema: None,
//!     resume: None,
//!     timeout: Duration::from_secs(1800),
//!     transcript_dir: "/tmp/transcripts".into(),
//!     allow_full_locally: false,
//!     parent_env: None,
//!     before: Vec::new(),
//!     services: Vec::new(),
//!     after: Vec::new(),
//! };
//! let session = Session::start(&spec)?;
//! let turn = session.turn("Make the failing test pass.")?;
//! for event in turn.events() {
//!     match event {
//!         Event::MessageDelta { text, .. } => print!("{text}"),
//!         // A product shows the request and sends the person's choice; this one allows it once.
//!         Event::ApprovalRequested {
//!             request_id,
//!             options,
//!             ..
//!         } => {
//!             let answer = match options.iter().find(|o| o.kind == ApprovalKind::AllowOnce) {
//!                 Some(allow) => Answer::Option(allow.option_id.clone()),
//!                 None => Answer::Cancel,
//!             };
//!             turn.respond(&request_id, answer)?;
//!         }
//!         // This product shows no questions, so it cancels them rather than leave the turn
//!         // waiting for an answer.
//!         Event::QuestionAsked { request_id, .. } => turn.respond(&request_id, Answer::Cancel)?,
//!         _ => {}
//!     }
//! }
//! // The loop ends once the turn, and any turn a steer started after it, has ended.
//! println!("ended: {:?}", turn.wait()?);
//! let id = session.id().to_string(); // Session::resume takes it later.
//! session.stop()?;
//! # let _ = id;
//! # Ok(())
//! # }
//! ```

pub mod archive;
pub mod atif;
mod cli;
pub mod env;
pub mod error;
pub mod events;
#[cfg(feature = "fake")]
pub mod fake;
pub mod home;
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
