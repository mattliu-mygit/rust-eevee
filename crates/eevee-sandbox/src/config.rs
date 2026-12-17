//! Which provider, if any, runs a product's job, as `~/.config/eevee/config.toml`
//! says:
//!
//! ```toml
//! default = "local"
//!
//! [providers.coreweave]
//! command = "~/.local/share/eevee/coreweave/bin/coreweave-provider"
//! team = "my-forge-team"
//!
//! [example-product]
//! review = "coreweave"
//! ```
//!
//! A job's own setting wins, then its product's `default`, then the top-level `default`. `local`,
//! or no setting at all, means the product's own code path rather than a provider. Settings are
//! checked when a product reads them, so one product's mistake doesn't stop another.
//!
//! [`Config`] reads the file for a product's jobs; [`Document`] changes it for a settings screen,
//! keeping its comments, its layout, and every key the screen doesn't know.

use std::path::{Path, PathBuf};

use serde_json::Value as Json;
use toml::{Table, Value};

use crate::error::{Error, ErrorKind};

/// The variable naming a config file to read instead of the default one.
pub const CONFIG_VARIABLE: &str = "EEVEE_CONFIG";

/// The variable's name before the repository was renamed.
const OLD_CONFIG_VARIABLE: &str = "EXECUTION_PROVIDERS_CONFIG";

/// Where the config file was before the repository was renamed, under `~/.config`.
const OLD_CONFIG: &str = "execution-providers/config.toml";

/// The reserved name for the product's own code path.
const LOCAL: &str = "local";

/// The config file's settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    path: PathBuf,
    table: Table,
}

/// The provider a job runs on: its name, the command that starts it (`serve` is added by the
/// caller), and the rest of its `[providers.<name>]` table.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderSpec {
    pub name: String,
    pub command: Vec<String>,
    pub options: Json,
}

impl Config {
    /// Reads the file `$EEVEE_CONFIG` names, when set and not empty, else
    /// `~/.config/eevee/config.toml`. A missing file means everything runs locally, except that
    /// when the default file is missing but one is left at its old path,
    /// `~/.config/execution-providers/config.toml`, loading fails, naming both paths, rather than
    /// run every job locally without the settings the user wrote. Likewise, the variable's old
    /// name, `EXECUTION_PROVIDERS_CONFIG`, set while `EEVEE_CONFIG` isn't, is an error naming
    /// both, rather than ignored.
    pub fn load() -> Result<Config, Error> {
        let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        if let Some(path) = set(CONFIG_VARIABLE) {
            return Config::load_from(Path::new(&path));
        }
        if set(OLD_CONFIG_VARIABLE).is_some() {
            return Err(invalid(format!(
                "{OLD_CONFIG_VARIABLE} is set, but eevee now reads {CONFIG_VARIABLE} and no longer \
                 reads {OLD_CONFIG_VARIABLE}: rename it to {CONFIG_VARIABLE}"
            )));
        }
        let Some(home) = home() else {
            return Err(invalid(format!(
                "HOME is not set, so the eevee config can't be found; set {CONFIG_VARIABLE}"
            )));
        };
        let base = PathBuf::from(home).join(".config");
        let path = base.join("eevee/config.toml");
        let old = base.join(OLD_CONFIG);
        if !exists(&path) && exists(&old) {
            return Err(invalid(format!(
                "the eevee config is now {}, but there is none there and one is left at its old \
                 path, {}, which eevee no longer reads: move the file to {}",
                path.display(),
                old.display(),
                path.display()
            )));
        }
        Config::load_from(&path)
    }

    /// Reads the config file at `path`. A missing file means everything runs locally; a link
    /// there to a file that is missing is an error, rather than run every job locally.
    pub fn load_from(path: &Path) -> Result<Config, Error> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && exists(path) => {
                return Err(invalid(format!(
                    "{} is a link to {}, which doesn't exist",
                    path.display(),
                    std::fs::read_link(path)
                        .map(|target| target.display().to_string())
                        .unwrap_or_else(|_| "nothing".into())
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Config {
                    path: path.to_path_buf(),
                    table: Table::new(),
                });
            }
            Err(error) => {
                return Err(invalid(format!("can't read {}: {error}", path.display())));
            }
        };
        let table: Table = text.parse().map_err(|error: toml::de::Error| {
            invalid(format!(
                "can't parse {}: {}",
                path.display(),
                error.to_string().trim_end()
            ))
        })?;
        let config = Config {
            path: path.to_path_buf(),
            table,
        };
        if config
            .providers()?
            .is_some_and(|providers| providers.contains_key(LOCAL))
        {
            return Err(config.invalid(format!(
                "[providers.{LOCAL}] can't be a provider: `{LOCAL}` is reserved for the product's own code path"
            )));
        }
        Ok(config)
    }

    /// The file these settings came from, or would have, if it was missing.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The provider that runs `product`'s `job`, or `None` when it runs locally.
    pub fn provider_for(&self, product: &str, job: &str) -> Result<Option<ProviderSpec>, Error> {
        let section = self.section(product)?;
        let setting = [
            section
                .and_then(|s| s.get(job))
                .map(|v| (v, format!("{product}.{job}"))),
            section
                .and_then(|s| s.get("default"))
                .map(|v| (v, format!("{product}.default"))),
            self.table
                .get("default")
                .map(|v| (v, "default".to_string())),
        ]
        .into_iter()
        .flatten()
        .next();
        let Some((value, key)) = setting else {
            return Ok(None);
        };
        let Value::String(name) = value else {
            return Err(self.invalid(format!("{key} must be a provider name, a string")));
        };
        if name == LOCAL {
            return Ok(None);
        }
        let Some(Value::Table(provider)) = self.providers()?.and_then(|p| p.get(name)) else {
            return Err(self.invalid(format!(
                "{key} names provider `{name}`, which has no [providers.{name}] table"
            )));
        };
        let command = self.command(name, provider.get("command"))?;
        let options = provider
            .iter()
            .filter(|(key, _)| key.as_str() != "command")
            .map(|(key, value)| (key.clone(), json(value)))
            .collect();
        Ok(Some(ProviderSpec {
            name: name.clone(),
            command,
            options: Json::Object(options),
        }))
    }

    /// The string `key` in `product`'s table, such as the image `[example-product] tools_image`
    /// names, or `None` when it isn't set.
    pub fn setting(&self, product: &str, key: &str) -> Result<Option<String>, Error> {
        match self.section(product)?.and_then(|section| section.get(key)) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(self.invalid(format!("{product}.{key} must be a string"))),
        }
    }

    /// `product`'s table, if there is one.
    fn section(&self, product: &str) -> Result<Option<&Table>, Error> {
        match self.table.get(product) {
            None => Ok(None),
            Some(Value::Table(section)) => Ok(Some(section)),
            Some(_) => Err(self.invalid(format!("[{product}] must be a table"))),
        }
    }

    /// The `[providers]` table, if there is one.
    fn providers(&self) -> Result<Option<&Table>, Error> {
        match self.table.get("providers") {
            None => Ok(None),
            Some(Value::Table(providers)) => Ok(Some(providers)),
            Some(_) => Err(self.invalid("[providers] must be a table".to_string())),
        }
    }

    /// A provider's `command`: a program, or a program and its arguments, with `~` expanded.
    fn command(&self, name: &str, command: Option<&Value>) -> Result<Vec<String>, Error> {
        let bad = || {
            self.invalid(format!(
                "providers.{name}.command must be a program or a non-empty array of strings"
            ))
        };
        let words: Vec<&str> = match command {
            Some(Value::String(program)) => vec![program],
            Some(Value::Array(words)) if !words.is_empty() => words
                .iter()
                .map(|word| word.as_str().ok_or_else(bad))
                .collect::<Result<_, _>>()?,
            _ => return Err(bad()),
        };
        words
            .into_iter()
            .map(|word| {
                expand_home(word).ok_or_else(|| {
                    self.invalid(format!(
                        "providers.{name}.command starts with `~` but HOME is not set"
                    ))
                })
            })
            .collect()
    }

    fn invalid(&self, problem: String) -> Error {
        invalid(format!("{}: {problem}", self.path.display()))
    }
}

/// `word` with a leading `~/`, or a bare `~`, replaced by `$HOME`; `None` when it needs `$HOME`
/// and that isn't set.
fn expand_home(word: &str) -> Option<String> {
    if word == "~" {
        home()
    } else if let Some(rest) = word.strip_prefix("~/") {
        Some(format!("{}/{rest}", home()?.trim_end_matches('/')))
    } else {
        Some(word.to_string())
    }
}

/// Whether anything is at `path`, a link that leads nowhere included.
fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn home() -> Option<String> {
    std::env::var("HOME").ok().filter(|home| !home.is_empty())
}

/// A TOML value as JSON; dates and times become their TOML text.
fn json(value: &Value) -> Json {
    match value {
        Value::String(s) => Json::String(s.clone()),
        Value::Integer(i) => Json::from(*i),
        Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
        Value::Boolean(b) => Json::Bool(*b),
        Value::Datetime(d) => Json::String(d.to_string()),
        Value::Array(items) => Json::Array(items.iter().map(json).collect()),
        Value::Table(table) => Json::Object(
            table
                .iter()
                .map(|(key, value)| (key.clone(), json(value)))
                .collect(),
        ),
    }
}

/// The config file as text to change: a settings screen loads it, sets the values it shows, and
/// saves it. Everything else in the file (comments, blank lines, the order of keys, and keys the
/// screen doesn't know) is written back as it was, and a value that changes keeps the comment
/// beside it. Getters return only string values; anything else reads as unset.
#[derive(Clone, Debug, Default)]
pub struct Document {
    document: toml_edit::DocumentMut,
}

impl Document {
    /// Reads the config file at `path`; a missing file is an empty document, which saving
    /// creates, with its folder.
    pub fn load(path: &Path) -> Result<Document, Error> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !exists(path) => {
                return Ok(Document::default());
            }
            Err(error) => return Err(invalid(format!("can't read {}: {error}", path.display()))),
        };
        let document = text.parse().map_err(|error: toml_edit::TomlError| {
            invalid(format!(
                "can't parse {}: {}",
                path.display(),
                error.to_string().trim_end()
            ))
        })?;
        Ok(Document { document })
    }

    /// The top-level `default`: the provider a job runs on when nothing else names one.
    pub fn default_provider(&self) -> Option<String> {
        string(self.document.get("default"))
    }

    /// The provider `product`'s own table names for `job`, not counting either `default`.
    pub fn job(&self, product: &str, job: &str) -> Option<String> {
        self.setting(product, job)
    }

    /// The string `key` in `product`'s table, such as an image a product reads.
    pub fn setting(&self, product: &str, key: &str) -> Option<String> {
        let section = self.document.get(product)?.as_table_like()?;
        string(section.get(key))
    }

    /// Sets the top-level `default`, or removes it for `None`.
    pub fn set_default(&mut self, provider: Option<&str>) {
        set(self.document.as_table_mut(), "default", provider);
    }

    /// Sets the provider `product`'s `job` runs on, or removes the job's key for `None`, so the
    /// job falls back to the defaults.
    pub fn set_job(&mut self, product: &str, job: &str, provider: Option<&str>) {
        self.set_setting(product, job, provider);
    }

    /// Sets the string `key` in `product`'s table, or removes it for `None`. A missing table is
    /// added at the end of the file; a `product` key that isn't a table, which no reader accepts,
    /// is replaced by one.
    pub fn set_setting(&mut self, product: &str, key: &str, value: Option<&str>) {
        let root = self.document.as_table_mut();
        if value.is_none() {
            if let Some(section) = root.get_mut(product).and_then(|i| i.as_table_like_mut()) {
                section.remove(key);
            }
            return;
        }
        set(table(root, product, false), key, value);
    }

    /// Sets `[providers.<name>] command`, keeping the rest of the provider's table.
    pub fn set_provider_command(&mut self, name: &str, command: &str) {
        let providers = table(self.document.as_table_mut(), "providers", true);
        set(table(providers, name, false), "command", Some(command));
    }

    /// Writes the document to `path`: to a temporary file in the same folder, then renamed over
    /// it, so a reader sees the old file or the new one, never part of one. A link at `path` is
    /// followed, so the file it points to changes and the link stays. The file keeps its
    /// permissions; a new one gets the process's defaults.
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        use std::io::Write;

        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let failed = |what: &str, error: std::io::Error| {
            invalid(format!("can't {what} {}: {error}", path.display()))
        };
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder.to_path_buf(),
            _ => PathBuf::from("."),
        };
        std::fs::create_dir_all(&folder).map_err(|error| failed("create the folder of", error))?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let temporary = folder.join(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
        let written = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            if let Ok(metadata) = std::fs::metadata(&path) {
                file.set_permissions(metadata.permissions())?;
            }
            file.write_all(self.document.to_string().as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temporary, &path)
        })();
        written.map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            failed("write", error)
        })
    }
}

/// The string in `item`, if it holds one.
fn string(item: Option<&toml_edit::Item>) -> Option<String> {
    item?.as_str().map(str::to_string)
}

/// The table `key` in `parent`, added when missing or not a table; `implicit` leaves out the
/// header of a table that holds only tables, such as `[providers]`.
fn table<'a>(
    parent: &'a mut dyn toml_edit::TableLike,
    key: &str,
    implicit: bool,
) -> &'a mut dyn toml_edit::TableLike {
    let fresh = || {
        let mut table = toml_edit::Table::new();
        table.set_implicit(implicit);
        toml_edit::Item::Table(table)
    };
    let item = parent.entry(key).or_insert_with(fresh);
    if !item.is_table_like() {
        *item = fresh();
    }
    item.as_table_like_mut().expect("a table was just put here")
}

/// Sets the string `key` in `table`, keeping the comment and spacing around a value it replaces,
/// or removes the key for `None`.
fn set(table: &mut dyn toml_edit::TableLike, key: &str, value: Option<&str>) {
    let Some(value) = value else {
        table.remove(key);
        return;
    };
    match table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = toml_edit::Value::from(value);
            *old.decor_mut() = decor;
        }
        None => {
            table.insert(key, toml_edit::value(value));
        }
    }
}

fn invalid(message: String) -> Error {
    Error {
        kind: ErrorKind::Invalid,
        message,
        retry_after_seconds: None,
    }
}
