//! The environment file: a JSON object saying how a repository's environments are made.
//!
//! ```json
//! {"image": "registry.example.com/example-org/tools:1",
//!  "setup": {"steps": [{"uses": "bun"}, {"uses": "go", "where": "all"}]},
//!  "setup_secrets": ["READ_TOKEN",
//!                    {"name": "NPM_TOKEN", "from": "command", "command": ["example-cli", "token"],
//!                     "fix": "sign in with example-cli login"}],
//!  "setup_network": {"mode": "allow", "hosts": ["registry.npmjs.org", "proxy.golang.org"]},
//!  "start": "make db", "teardown": "make db-stop",
//!  "work_network": {"mode": "off"},
//!  "resources": {"cpu": "8", "memory": "16Gi"},
//!  "store": {"lockfiles": ["bun.lock", "services/*/go.sum"], "keep": 2,
//!            "invalidate": ["db/migrations/**"], "archive": [".cache"]}}
//! ```
//!
//! A product makes two kinds of environment from it. The **setup environment** starts from
//! `image`, runs `setup` in its workdir, alone holds `setup_secrets`, and reaches
//! `setup_network`; it is then snapshotted. **Work environments** start from that snapshot, run
//! `start` before the work, reach only the hosts `work_network` lists (an allowlist: it can't be
//! `open`), and are made at `work_resources` when the product runs its work in one shared
//! environment. `teardown` runs in each environment just before the product deletes it.
//! `resources` sizes every environment, 8 CPUs and 16 GiB unless the file says otherwise, and
//! `work_resources` 16 CPUs and 32 GiB, or `resources`' where that is more. Only `image` is
//! required; a network left out is `off`.
//!
//! `setup` is a shell command, or `{"steps": [...]}` (`crate::steps`). `setup_secrets` lists the
//! name of each secret the provider holds, or an object saying how the product makes the value on
//! its own machine (`crate::secrets`). `store` says how the repository's dependency stores are
//! made: a snapshot of the default branch after `store.setup` (the file's `setup` when left out)
//! ran there, rebuilt when a file `lockfiles` matches changes, at most `keep` (2) of them kept;
//! a change to a file `invalidate` matches rules a store out as a hit; `archive` names folders
//! under the workdir kept together as one compressed archive, and `prune` drops from them what no
//! work runs.
//!
//! A product that already shipped files under its own names for the work environments' keys reads
//! them with a [`Format`] naming those keys, so its files parse unchanged.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use eevee_sandbox::types::{Network, Resources};
use serde_json::{Map, Value};

use crate::secrets::{self, SetupSecret};
use crate::steps::{self, Setup};

/// Why an environment file isn't as the module's docs say. The message names the key and what it
/// must be, and never holds a secret's value: the file holds none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub message: String,
}

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Error {
        Error {
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// How a product names the keys that differ between products, and what it keeps out of a store's
/// archives. [`Format::default`] reads `work_network` and `work_resources` and refuses the
/// folders of the layout eevee builds stores in ([`crate::stores::archive_allowed`]).
#[derive(Clone, Debug)]
pub struct Format {
    /// The key of the work environments' network.
    pub work_network: &'static str,
    /// The key of the shared work environment's CPUs and memory.
    pub work_resources: &'static str,
    /// Whether `store.archive` may name this folder, a plain relative path such as
    /// `app/node_modules`: a product refuses the folders its own layout needs left alone, such as
    /// its checkout's `.git`.
    pub archive_allowed: fn(&str) -> bool,
}

impl Default for Format {
    fn default() -> Format {
        Format {
            work_network: "work_network",
            work_resources: "work_resources",
            archive_allowed: crate::stores::archive_allowed,
        }
    }
}

impl Format {
    /// The keys an environment file may hold.
    pub fn keys(&self) -> [&'static str; 10] {
        [
            "image",
            "setup",
            "setup_secrets",
            "setup_network",
            "start",
            "teardown",
            self.work_network,
            "resources",
            self.work_resources,
            "store",
        ]
    }
}

/// An environment file, read.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvironmentFile {
    /// The registry reference every environment starts from.
    pub image: String,
    pub setup: Option<Setup>,
    /// In the file's order: the provider's secrets and the ones the product makes.
    pub setup_secrets: Vec<SetupSecret>,
    pub setup_network: Network,
    pub start: Option<String>,
    pub teardown: Option<String>,
    /// The hosts work environments reach, besides what the product adds (such as its agent's
    /// service).
    pub work_hosts: Vec<String>,
    /// The CPUs and memory of each environment.
    pub resources: Resources,
    /// The CPUs and memory of the environment a product's work steps share.
    pub work_resources: Resources,
    pub store: Option<StoreRecipe>,
}

/// The `store` of an environment file: how the repository's dependency stores are made and when
/// work may start from one.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreRecipe {
    /// What installs the dependencies; the file's setup when the store names none.
    pub setup: Option<Setup>,
    /// Path globs of the files whose change on the default branch makes a new store, such as
    /// lockfiles. At least one.
    pub lockfiles: Vec<String>,
    /// How many stores of the repository stay; at least 1.
    pub keep: usize,
    /// Path globs of files that rule a store out as a hit when they differ from its own, such as
    /// migrations the setup applied.
    pub invalidate: Vec<String>,
    /// Folders under the workdir that the setup fills with many small files, such as
    /// `node_modules`, kept together as one compressed archive
    /// ([`crate::prepare::Layout::archive`]), since a provider restores a snapshot file by file.
    pub archive: Vec<String>,
    /// Whether the build drops from the archived folders what no work runs: source maps,
    /// packages' own tests, and other platforms' binaries.
    pub prune: bool,
    /// A variable the build sets to 1 besides [`crate::stores::VARIABLE`], for a setup written
    /// to test another name, such as one a product set before eevee built stores. It isn't part
    /// of the recipe's key ([`crate::stores::recipe_key`]).
    pub variable: Option<String>,
}

/// How many stores of a repository stay when its store names no keep.
pub const STORE_KEEP: usize = 2;

/// Each environment's resources when the file names none: 8 CPUs, so a repository's tests, which
/// build and run on every core, take minutes rather than tens of them.
pub fn default_resources() -> Resources {
    Resources {
        cpu: "8".into(),
        memory: "16Gi".into(),
    }
}

/// The shared work environment's resources when the file names none: 16 CPUs and 32 GiB, since
/// several steps share it, or `resources`' where that is more.
pub fn default_work_resources() -> Resources {
    Resources {
        cpu: "16".into(),
        memory: "32Gi".into(),
    }
}

impl EnvironmentFile {
    /// Reads the file at path; an error's message starts with the path.
    pub fn read(path: &Path, format: &Format) -> Result<EnvironmentFile, Error> {
        let at = |why: String| Error::new(format!("{}: {why}", path.display()));
        let text = std::fs::read_to_string(path).map_err(|e| at(format!("can't read it: {e}")))?;
        EnvironmentFile::parse(&text, format).map_err(|e| at(e.message))
    }

    /// Reads the file's text.
    pub fn parse(text: &str, format: &Format) -> Result<EnvironmentFile, Error> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| Error::new(format!("it is not JSON: {e}")))?;
        let Some(object) = value.as_object() else {
            return Err(Error::new("it is not a JSON object"));
        };
        let keys = format.keys();
        if let Some(key) = object.keys().find(|k| !keys.contains(&k.as_str())) {
            return Err(Error::new(format!(
                "it holds {key}, which is none of {}",
                keys.join(", ")
            )));
        }
        let Some(image) = command(object, "image")? else {
            return Err(Error::new(
                "it names no image, the registry reference its environments come from",
            ));
        };
        let setup_secrets = match object.get("setup_secrets") {
            None | Some(Value::Null) => vec![],
            Some(Value::Array(entries)) => secrets::parse_all(entries)?,
            Some(_) => return Err(Error::new(secrets::SECRETS)),
        };
        let work_network = format.work_network;
        let work_hosts = match network(object, work_network)? {
            Network::Off => vec![],
            Network::Allow { hosts } => hosts,
            Network::Open => {
                return Err(Error::new(format!(
                    "{work_network} can't be open: a work environment reaches only the hosts {work_network} lists, besides what the product adds"
                )));
            }
        };
        let resources = match object.get("resources") {
            None | Some(Value::Null) => default_resources(),
            Some(v) => self::resources(v).ok_or_else(|| {
                Error::new(r#"resources must be {"cpu": ..., "memory": ...}, Kubernetes quantities such as "8" and "16Gi""#)
            })?,
        };
        let work_resources = match object.get(format.work_resources) {
            None | Some(Value::Null) => at_least(&resources, &default_work_resources()),
            Some(v) => self::resources(v).ok_or_else(|| {
                Error::new(format!(
                    r#"{} must be {{"cpu": ..., "memory": ...}}, Kubernetes quantities such as "16" and "32Gi""#,
                    format.work_resources
                ))
            })?,
        };
        let setup = match object.get("setup") {
            None | Some(Value::Null) => None,
            Some(v) => Some(steps::parse_setup(v, "setup")?),
        };
        let store = match object.get("store") {
            None | Some(Value::Null) => None,
            Some(v) => Some(store(v, format)?),
        };
        let file = EnvironmentFile {
            image,
            setup,
            setup_secrets,
            setup_network: network(object, "setup_network")?,
            start: command(object, "start")?,
            teardown: command(object, "teardown")?,
            work_hosts,
            resources,
            work_resources,
            store,
        };
        file.check_tokens()?;
        Ok(file)
    }

    /// The names of the setup secrets the provider holds.
    pub fn provider_secrets(&self) -> Vec<&str> {
        self.setup_secrets
            .iter()
            .filter(|s| s.is_provider())
            .map(|s| s.name.as_str())
            .collect()
    }

    /// The setup secrets the product makes on its own machine ([`crate::secrets::Minter`]).
    pub fn local_secrets(&self) -> Vec<&SetupSecret> {
        self.setup_secrets
            .iter()
            .filter(|s| !s.is_provider())
            .collect()
    }

    /// The names of every setup secret, which a setup's steps keep from the installs that don't
    /// name them ([`crate::steps::Context::secrets`]).
    pub fn secret_names(&self) -> Vec<String> {
        self.setup_secrets.iter().map(|s| s.name.clone()).collect()
    }

    /// The setup a store build runs: the store's, else the file's.
    pub fn store_setup(&self) -> Option<&Setup> {
        self.store
            .as_ref()
            .and_then(|s| s.setup.as_ref())
            .or(self.setup.as_ref())
    }

    /// Refuses a step whose token names no setup secret.
    fn check_tokens(&self) -> Result<(), Error> {
        let names: BTreeSet<&str> = self.setup_secrets.iter().map(|s| s.name.as_str()).collect();
        let setups = [
            ("setup", self.setup.as_ref()),
            (
                "store.setup",
                self.store.as_ref().and_then(|s| s.setup.as_ref()),
            ),
        ];
        for (key, setup) in setups {
            let Some(Setup::Steps(steps)) = setup else {
                continue;
            };
            for (n, step) in steps.iter().enumerate() {
                if let Some(token) = step.token()
                    && !names.contains(token)
                {
                    return Err(Error::new(format!(
                        "{key}'s step {} takes token {token}, which setup_secrets doesn't list",
                        n + 1
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The command at key: none, or a string that isn't blank.
fn command(object: &Map<String, Value>, key: &str) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(Error::new(format!(
            "{key} must be a command, a string that isn't empty"
        ))),
    }
}

/// The network at key, `off` when left out.
fn network(object: &Map<String, Value>, key: &str) -> Result<Network, Error> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Network::Off),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            Error::new(format!(
                r#"{key} must be {{"mode": "off"}}, {{"mode": "open"}}, or {{"mode": "allow", "hosts": [...]}}: {e}"#
            ))
        }),
    }
}

/// What store must be.
pub(crate) const STORE: &str = r#"store must be {"lockfiles": [...], "setup": ..., "keep": ..., "invalidate": [...], "archive": [...], "prune": ...}: lockfiles a list of path globs such as "services/*/go.sum", at least one; setup, if given, a command or {"steps": [...]}; keep, if given, a whole number of stores of at least 1; invalidate, if given, a list of path globs; archive, if given, a list of folders under the workdir, such as ".cache" or "app/node_modules", each a plain relative path the product allows; prune, if given, true or false; variable, if given, a variable's name the build sets to 1 besides EEVEE_STORE"#;

fn store(value: &Value, format: &Format) -> Result<StoreRecipe, Error> {
    let bad = || Error::new(STORE);
    let object = value.as_object().ok_or_else(bad)?;
    let known = [
        "setup",
        "lockfiles",
        "keep",
        "invalidate",
        "archive",
        "prune",
        "variable",
    ];
    if !object.keys().all(|k| known.contains(&k.as_str())) {
        return Err(bad());
    }
    let globs = |key: &str| -> Option<Vec<String>> {
        match object.get(key) {
            None => Some(vec![]),
            Some(Value::Array(globs)) => globs
                .iter()
                .map(|g| {
                    g.as_str()
                        .filter(|g| !g.trim().is_empty())
                        .map(String::from)
                })
                .collect(),
            Some(_) => None,
        }
    };
    let setup = match object.get("setup") {
        None => None,
        Some(v) => Some(steps::parse_setup(v, "store.setup")?),
    };
    let keep = match object.get("keep") {
        None => STORE_KEEP,
        Some(v) => v.as_u64().filter(|&n| n >= 1).ok_or_else(bad)? as usize,
    };
    let lockfiles = globs("lockfiles")
        .filter(|l| !l.is_empty())
        .ok_or_else(bad)?;
    let archive = globs("archive").ok_or_else(bad)?;
    if !archive
        .iter()
        .all(|p| steps::plain_relative(p) && (format.archive_allowed)(p))
    {
        return Err(bad());
    }
    let prune = match object.get("prune") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(bad)?,
    };
    let variable = match object.get("variable") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|v| secrets::variable_name(v))
                .ok_or_else(bad)?
                .to_string(),
        ),
    };
    Ok(StoreRecipe {
        setup,
        lockfiles,
        keep,
        invalidate: globs("invalidate").ok_or_else(bad)?,
        archive,
        prune,
        variable,
    })
}

/// Whether text is a Kubernetes CPU quantity: whole or decimal CPUs, or millicpus.
fn cpu_form(text: &str) -> bool {
    decimal(text.strip_suffix('m').unwrap_or(text))
}

/// Whether text is a Kubernetes memory quantity: bytes, with an optional decimal or binary suffix.
fn memory_form(text: &str) -> bool {
    let number = ["Ki", "Mi", "Gi", "Ti", "Pi", "k", "M", "G", "T", "P"]
        .iter()
        .find_map(|suffix| text.strip_suffix(suffix))
        .unwrap_or(text);
    decimal(number)
}

/// Whether text is digits, with an optional fraction of digits.
fn decimal(text: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match text.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(text),
    }
}

/// The resources value names, or None unless it holds exactly a CPU and a memory quantity, each
/// more than 0.
fn resources(value: &Value) -> Option<Resources> {
    let object = value.as_object()?;
    if object.len() != 2 {
        return None;
    }
    let quantity = |key: &str, form: fn(&str) -> bool| {
        let text = object.get(key)?.as_str()?;
        let positive = text
            .trim_end_matches(|c: char| c.is_ascii_alphabetic())
            .parse::<f64>()
            .is_ok_and(|n| n > 0.0);
        (form(text) && positive).then(|| text.to_string())
    };
    Some(Resources {
        cpu: quantity("cpu", cpu_form)?,
        memory: quantity("memory", memory_form)?,
    })
}

/// Each of resources' CPUs and memory, or floor's where it is more.
pub fn at_least(resources: &Resources, floor: &Resources) -> Resources {
    let cpus = |q: &str| match q.strip_suffix('m') {
        Some(milli) => milli.parse::<f64>().unwrap_or(0.0) / 1000.0,
        None => q.parse::<f64>().unwrap_or(0.0),
    };
    let bytes = |q: &str| {
        let suffixes: [(&str, f64); 11] = [
            ("Ki", 1024f64),
            ("Mi", 1024f64.powi(2)),
            ("Gi", 1024f64.powi(3)),
            ("Ti", 1024f64.powi(4)),
            ("Pi", 1024f64.powi(5)),
            ("k", 1e3),
            ("M", 1e6),
            ("G", 1e9),
            ("T", 1e12),
            ("P", 1e15),
            ("", 1.0),
        ];
        suffixes
            .iter()
            .find_map(|(suffix, times)| {
                q.strip_suffix(suffix)
                    .and_then(|n| n.parse::<f64>().ok())
                    .map(|n| n * times)
            })
            .unwrap_or(0.0)
    };
    Resources {
        cpu: match cpus(&resources.cpu) > cpus(&floor.cpu) {
            true => resources.cpu.clone(),
            false => floor.cpu.clone(),
        },
        memory: match bytes(&resources.memory) > bytes(&floor.memory) {
            true => resources.memory.clone(),
            false => floor.memory.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::SecretSource;

    fn parse(text: &str) -> Result<EnvironmentFile, Error> {
        EnvironmentFile::parse(text, &Format::default())
    }

    #[test]
    fn an_environment_file_needs_an_image_and_defaults_its_networks_to_off() {
        let env = parse(r#"{"image": "r/i:1"}"#).unwrap();
        assert_eq!(env.image, "r/i:1");
        assert_eq!(env.setup_network, Network::Off);
        assert!(env.work_hosts.is_empty() && env.setup.is_none() && env.start.is_none());
        assert!(env.teardown.is_none() && env.store.is_none());
        let env = parse(
            r#"{"image": "r/i:1", "setup": "make", "setup_secrets": ["T"], "start": "db", "teardown": "stop",
                "setup_network": {"mode": "open"}, "work_network": {"mode": "allow", "hosts": ["pypi.org"]}}"#,
        )
        .unwrap();
        assert_eq!(env.setup, Some(Setup::Script("make".into())));
        assert_eq!(env.provider_secrets(), ["T"]);
        assert_eq!(env.teardown.as_deref(), Some("stop"));
        assert_eq!(env.setup_network, Network::Open);
        assert_eq!(env.work_hosts, ["pypi.org"]);
        for (text, why) in [
            (r#"{"setup": "make"}"#, "names no image"),
            (r#"{"image": "i", "extra": 1}"#, "holds extra"),
            (r#"{"image": "i", "setup": ""}"#, "setup must be"),
            (r#"{"image": "i", "start": 1}"#, "start must be a command"),
            (
                r#"{"image": "i", "work_network": {"mode": "open"}}"#,
                "work_network can't be open",
            ),
            (
                r#"{"image": "i", "setup_network": {"mode": "some"}}"#,
                "setup_network must be",
            ),
            (r#"{"image": "i", "setup_secrets": "T"}"#, "list secrets"),
            (r#"[]"#, "not a JSON object"),
            (r#"{"#, "not JSON"),
        ] {
            let e = parse(text).unwrap_err();
            assert!(e.message.contains(why), "{text}: {}", e.message);
        }
    }

    #[test]
    fn a_format_names_the_work_keys_a_product_already_ships() {
        let format = Format {
            work_network: "job_network",
            work_resources: "job_resources",
            archive_allowed: |p| p != "repo/.git",
        };
        let env = EnvironmentFile::parse(
            r#"{"image": "i", "job_network": {"mode": "allow", "hosts": ["h"]},
                "job_resources": {"cpu": "4", "memory": "8Gi"}}"#,
            &format,
        )
        .unwrap();
        assert_eq!(env.work_hosts, ["h"]);
        assert_eq!(env.work_resources.cpu, "4");
        let e = EnvironmentFile::parse(
            r#"{"image": "i", "work_network": {"mode": "off"}}"#,
            &format,
        )
        .unwrap_err();
        assert!(e.message.contains("holds work_network"), "{}", e.message);
        let e = EnvironmentFile::parse(
            r#"{"image": "i", "job_network": {"mode": "open"}}"#,
            &format,
        )
        .unwrap_err();
        assert!(
            e.message.contains("job_network can't be open"),
            "{}",
            e.message
        );
        let e = EnvironmentFile::parse(
            r#"{"image": "i", "store": {"lockfiles": ["a"], "archive": ["repo/.git"]}}"#,
            &format,
        )
        .unwrap_err();
        assert!(e.message.contains("store must be"), "{}", e.message);
    }

    #[test]
    fn a_store_needs_lockfiles_and_defaults_keep_to_2() {
        let env = parse(r#"{"image": "i", "store": {"lockfiles": ["**/go.sum"]}}"#).unwrap();
        assert_eq!(
            env.store,
            Some(StoreRecipe {
                setup: None,
                lockfiles: vec!["**/go.sum".into()],
                keep: 2,
                invalidate: vec![],
                archive: vec![],
                prune: false,
                variable: None,
            })
        );
        let env = parse(
            r#"{"image": "i", "setup": "make all", "store": {"setup": "make deps", "lockfiles": ["a.lock"], "keep": 3,
                "invalidate": ["db/**"], "archive": [".cache", "app/node_modules"], "prune": true}}"#,
        )
        .unwrap();
        assert_eq!(env.store_setup(), Some(&Setup::Script("make deps".into())));
        let store = env.store.unwrap();
        assert_eq!(
            (store.keep, store.invalidate),
            (3, vec!["db/**".to_string()])
        );
        assert_eq!(store.archive, [".cache", "app/node_modules"]);
        assert!(store.prune);
        let env = parse(
            r#"{"image": "i", "store": {"lockfiles": ["a.lock"], "variable": "EXAMPLE_STORE"}}"#,
        )
        .unwrap();
        assert_eq!(
            env.store.unwrap().variable.as_deref(),
            Some("EXAMPLE_STORE")
        );
        for store in [
            r#"{}"#,
            r#"{"lockfiles": []}"#,
            r#"{"lockfiles": "a.lock"}"#,
            r#"{"lockfiles": [""]}"#,
            r#"{"lockfiles": ["a"], "keep": 0}"#,
            r#"{"lockfiles": ["a"], "keep": "2"}"#,
            r#"{"lockfiles": ["a"], "invalidate": [1]}"#,
            r#"{"lockfiles": ["a"], "volume": true}"#,
            r#"{"lockfiles": ["a"], "archive": ["/abs"]}"#,
            r#"{"lockfiles": ["a"], "archive": ["app/../x"]}"#,
            r#"{"lockfiles": ["a"], "archive": ["."]}"#,
            r#"{"lockfiles": ["a"], "archive": ["app/"]}"#,
            r#"{"lockfiles": ["a"], "prune": "yes"}"#,
            r#"{"lockfiles": ["a"], "variable": "1X"}"#,
            r#"{"lockfiles": ["a"], "variable": true}"#,
            r#""a""#,
        ] {
            let e = parse(&format!(r#"{{"image": "i", "store": {store}}}"#)).unwrap_err();
            assert!(
                e.message.contains("store must be"),
                "{store}: {}",
                e.message
            );
        }
        let e = parse(r#"{"image": "i", "store": {"lockfiles": ["a"], "setup": ""}}"#).unwrap_err();
        assert!(e.message.contains("store.setup must be"), "{}", e.message);
    }

    #[test]
    fn a_steps_token_must_name_a_setup_secret() {
        let env = parse(
            r#"{"image": "i", "setup_secrets": [{"name": "T", "from": "env", "variable": "V"}],
                "setup": {"steps": [{"uses": "npm", "token": "T"}]}}"#,
        )
        .unwrap();
        assert_eq!(env.local_secrets()[0].name, "T");
        assert!(matches!(
            env.local_secrets()[0].source,
            SecretSource::Env { .. }
        ));
        for text in [
            r#"{"image": "i", "setup": {"steps": [{"uses": "npm", "token": "T"}]}}"#,
            r#"{"image": "i", "setup_secrets": ["U"], "store": {"lockfiles": ["a"], "setup": {"steps": [{"uses": "npm", "token": "T"}]}}}"#,
        ] {
            let e = parse(text).unwrap_err();
            assert!(
                e.message
                    .contains("takes token T, which setup_secrets doesn't list"),
                "{}",
                e.message
            );
        }
    }

    #[test]
    fn work_resources_default_to_16_cpus_and_32_gib_or_the_larger_resources() {
        let env = parse(r#"{"image": "i"}"#).unwrap();
        assert_eq!(env.work_resources, default_work_resources());
        let env = parse(r#"{"image": "i", "resources": {"cpu": "32", "memory": "64Gi"}}"#).unwrap();
        assert_eq!(
            (
                env.work_resources.cpu.as_str(),
                env.work_resources.memory.as_str()
            ),
            ("32", "64Gi")
        );
        let env =
            parse(r#"{"image": "i", "resources": {"cpu": "24000m", "memory": "8Gi"}}"#).unwrap();
        assert_eq!(
            (
                env.work_resources.cpu.as_str(),
                env.work_resources.memory.as_str()
            ),
            ("24000m", "32Gi")
        );
        let env = parse(
            r#"{"image": "i", "resources": {"cpu": "32", "memory": "64Gi"}, "work_resources": {"cpu": "4", "memory": "8Gi"}}"#,
        )
        .unwrap();
        assert_eq!(
            (
                env.work_resources.cpu.as_str(),
                env.work_resources.memory.as_str()
            ),
            ("4", "8Gi")
        );
        let e = parse(r#"{"image": "i", "work_resources": {"cpu": "4"}}"#).unwrap_err();
        assert!(
            e.message.contains("work_resources must be"),
            "{}",
            e.message
        );
    }

    #[test]
    fn resources_default_to_8_cpus_and_16_gib_and_take_the_files_own() {
        let env = parse(r#"{"image": "i"}"#).unwrap();
        assert_eq!(env.resources, default_resources());
        let env =
            parse(r#"{"image": "i", "resources": {"cpu": "2.5", "memory": "512Mi"}}"#).unwrap();
        assert_eq!(
            env.resources,
            Resources {
                cpu: "2.5".into(),
                memory: "512Mi".into()
            }
        );
        let env = parse(r#"{"image": "i", "resources": {"cpu": "500m", "memory": "4G"}}"#).unwrap();
        assert_eq!(env.resources.cpu, "500m");
        for resources in [
            r#""8""#,
            r#"{"cpu": "8"}"#,
            r#"{"memory": "16Gi"}"#,
            r#"{"cpu": 8, "memory": "16Gi"}"#,
            r#"{"cpu": "eight", "memory": "16Gi"}"#,
            r#"{"cpu": "0", "memory": "16Gi"}"#,
            r#"{"cpu": "8.", "memory": "16Gi"}"#,
            r#"{"cpu": "8", "memory": "16 GiB"}"#,
            r#"{"cpu": "8", "memory": "16Gi", "gpu": "1"}"#,
        ] {
            let e = parse(&format!(r#"{{"image": "i", "resources": {resources}}}"#)).unwrap_err();
            assert!(
                e.message.contains(
                    r#"resources must be {"cpu": ..., "memory": ...}, Kubernetes quantities such as "8" and "16Gi""#
                ),
                "{resources}: {}",
                e.message
            );
        }
    }
}
