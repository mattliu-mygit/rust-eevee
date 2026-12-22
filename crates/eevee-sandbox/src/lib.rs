//! eevee's sandbox layer, the provider contract: the messages a client and a provider exchange over JSON-RPC,
//! as `docs/contract.md` describes them and `schema/contract-v1.json` validates them, and the
//! client products use to start a provider and call it.

pub mod client;
pub mod config;
pub mod error;
#[cfg(feature = "fake")]
pub mod fake;
pub mod installed;
pub mod parts;
pub mod spawn;
pub mod types;
