//! Environment files: how a repository's sandboxes are made, read and checked, with the setup
//! secrets a product makes on its own machine and the setup script built-in steps turn into.
//!
//! - [`file`](mod@file): the environment file's format ([`EnvironmentFile`]): image, setup, secrets,
//!   networks, start and teardown, resources, and the dependency store recipe.
//! - [`secrets`]: where each setup secret's value comes from (a command, the macOS Keychain, a
//!   variable, a file) and [`Minter`], which makes the values in memory.
//! - [`steps`]: `{"steps": [...]}` setups and the script they run as ([`Setup::script`]).
//!
//! Everything here blocks; nothing starts an async runtime.
//!
//! ```
//! use eevee_env::{Changes, Context, EnvironmentFile, Format, Minter};
//!
//! let file = EnvironmentFile::parse(
//!     r#"{"image": "registry.example.com/example-org/tools:1",
//!         "setup": {"steps": [{"uses": "bun", "token": "NPM_TOKEN"}, {"uses": "go"}]},
//!         "setup_secrets": [{"name": "NPM_TOKEN", "from": "env", "variable": "EXAMPLE_NPM_TOKEN"}],
//!         "setup_network": {"mode": "allow", "hosts": ["registry.npmjs.org", "proxy.golang.org"]}}"#,
//!     &Format::default(),
//! )?;
//! let minting = Minter::default().mint(&file.setup_secrets);
//! for failure in &minting.failures {
//!     eprintln!("{failure}");
//! }
//! let context = Context::new("repo", "/workspace")?
//!     .changes(Changes::Files(vec!["web/src/app.ts".into()]))
//!     .secrets(file.secret_names())
//!     .settings_file("/workspace/.setup-env")?;
//! let script = file.setup.as_ref().unwrap().script(&context);
//! assert!(script.contains("bun install --frozen-lockfile"));
//! # Ok::<(), eevee_env::Error>(())
//! ```

pub mod file;
pub mod secrets;
pub mod steps;

pub use file::{EnvironmentFile, Error, Format, StoreRecipe};
pub use secrets::{Minted, Minter, Minting, SecretSource, SecretValue, SetupSecret};
pub use steps::{Changes, Context, Install, Setup, Step, Tool, Where};
