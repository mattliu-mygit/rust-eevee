//! Runs in a provider's environment ([`crate::spec::Placement::Provider`]): a cloud sandbox, or
//! any program that serves `eevee-sandbox`'s contract, rather than a process on this machine.
//!
//! A CLI there signs in from a provider secret ([`crate::spec::Login::Secret`]): the provider
//! resolves the secret named by [`crate::registry::Cli::secret`] when it creates the
//! environment, so its value never reaches eevee. Claude and Cursor read their variable
//! themselves; Codex and Devin read a file, which [`crate::registry::Cli::login_script`] writes
//! from the variable. Each environment may reach only its CLI's hosts
//! ([`crate::registry::Cli::hosts`]) and the spec's `additions.hosts`.

pub(crate) mod bridge;
mod full;
pub(crate) mod login;
pub(crate) mod redact;
pub(crate) mod run;
pub(crate) mod session;
mod staged;
pub(crate) mod user;
