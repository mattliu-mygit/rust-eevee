//! The execution provider contract: the messages a client and a provider exchange over JSON-RPC,
//! as `docs/contract.md` describes them and `schema/contract-v1.json` validates them.

pub mod error;
#[cfg(feature = "fake")]
pub mod fake;
pub mod types;
