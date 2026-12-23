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

use eevee_os::settings::Settings;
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
        let command = command(name, provider.get("command")).map_err(|p| self.invalid(p))?;
        Ok(Some(ProviderSpec {
            name: name.clone(),
            command,
            options: options(provider),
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

    /// The number `key` in `product`'s table, such as `[stores] budget_gb`, or `None` when it
    /// isn't set; an integer reads as its value.
    pub fn number(&self, product: &str, key: &str) -> Result<Option<f64>, Error> {
        match self.section(product)?.and_then(|section| section.get(key)) {
            None => Ok(None),
            Some(Value::Float(value)) => Ok(Some(*value)),
            Some(Value::Integer(value)) => Ok(Some(*value as f64)),
            Some(_) => Err(self.invalid(format!("{product}.{key} must be a number"))),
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

    /// The command a job on the provider `name` runs it with (`serve` is added by the caller), as
    /// [`Config::provider_for`] reads it from `[providers.<name>] command`: a program, or a
    /// program and its leading arguments, each with a leading `~/`, or a bare `~`, read as
    /// `$HOME`. `None` when there is no `[providers.<name>]` table; a table whose command isn't
    /// a program or a non-empty array of strings is invalid, as it is when a job names it.
    pub fn provider_command(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        provider_command(&self.table, name).map_err(|problem| self.invalid(problem))
    }

    /// The options a job on the provider `name` initializes it with, as [`Config::provider_for`]
    /// gives them: its `[providers.<name>]` table without `command`, as JSON, dates and times as
    /// their TOML text. `None` when there is no such table.
    pub fn provider_options(&self, name: &str) -> Result<Option<Json>, Error> {
        provider_options(&self.table, name).map_err(|problem| self.invalid(problem))
    }

    /// The names of the `[providers.<name>]` tables, in the file's order, whether or not their
    /// command is one a job could run.
    pub fn provider_names(&self) -> Result<Vec<String>, Error> {
        provider_names(&self.table).map_err(|problem| self.invalid(problem))
    }

    /// The `[providers]` table, if there is one.
    fn providers(&self) -> Result<Option<&Table>, Error> {
        providers(&self.table).map_err(|problem| self.invalid(problem))
    }

    fn invalid(&self, problem: String) -> Error {
        invalid(format!("{}: {problem}", self.path.display()))
    }
}

/// The `[providers]` table in `table`, if there is one; the problem when it isn't a table.
fn providers(table: &Table) -> Result<Option<&Table>, String> {
    match table.get("providers") {
        None => Ok(None),
        Some(Value::Table(providers)) => Ok(Some(providers)),
        Some(_) => Err("[providers] must be a table".to_string()),
    }
}

/// The command of the provider `name` in the config `table`, as [`Config::provider_command`]
/// reads it; the problem, without the file's path, when it is malformed.
fn provider_command(table: &Table, name: &str) -> Result<Option<Vec<String>>, String> {
    match providers(table)?.and_then(|providers| providers.get(name)) {
        Some(Value::Table(provider)) => command(name, provider.get("command")).map(Some),
        _ => Ok(None),
    }
}

/// The options of the provider `name` in the config `table`, as [`Config::provider_options`]
/// reads them; the problem, without the file's path, when `[providers]` isn't a table.
fn provider_options(table: &Table, name: &str) -> Result<Option<Json>, String> {
    Ok(
        match providers(table)?.and_then(|providers| providers.get(name)) {
            Some(Value::Table(provider)) => Some(options(provider)),
            _ => None,
        },
    )
}

/// The names of the `[providers.<name>]` tables in the config `table`, in the file's order.
fn provider_names(table: &Table) -> Result<Vec<String>, String> {
    Ok(providers(table)?
        .into_iter()
        .flatten()
        .filter(|(_, provider)| provider.is_table())
        .map(|(name, _)| name.clone())
        .collect())
}

/// A provider's table without its `command`, as JSON: the options `initialize` gives it.
fn options(provider: &Table) -> Json {
    Json::Object(
        provider
            .iter()
            .filter(|(key, _)| key.as_str() != "command")
            .map(|(key, value)| (key.clone(), json(value)))
            .collect(),
    )
}

/// A provider's `command`: a program, or a program and its arguments, with `~` expanded; the
/// problem, without the file's path, when it is neither.
fn command(name: &str, command: Option<&Value>) -> Result<Vec<String>, String> {
    let bad =
        || format!("providers.{name}.command must be a program or a non-empty array of strings");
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
                format!("providers.{name}.command starts with `~` but HOME is not set")
            })
        })
        .collect()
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
/// saves it, keeping what the file already says ([`eevee_os::settings`]). Everything else in the
/// file (comments, blank lines, the order of keys, and keys the screen doesn't know) is written
/// back as it was, and a value that changes keeps the comment beside it. Clearing a key keeps the
/// comment lines above it, moving them to the key after it or, for a table's last key, to
/// whatever the file holds next; a product's table that clearing empties goes too, unless it or
/// the cleared key has a comment. Getters return only string values; anything else reads as
/// unset. Its text, as `save` would write it, is its `Display`.
///
/// Several programs may change the file, such as two products' settings screens open at once:
/// a document keeps the changes made to it since it was loaded or last saved, and `save` makes
/// them to the file as it is then, so a change another program saved meanwhile stays. Of two
/// changes to the same key, the one saved last wins. That holds for a file the document wasn't
/// loaded from too, a [`Document::default`]'s included: a document never replaces what another
/// file holds. Only where no file is, such as when moving a config, does a save write the
/// document's whole text.
#[derive(Clone, Debug, Default)]
pub struct Document {
    settings: Settings,
}

impl Document {
    /// Reads the config file at `path`; a missing file is an empty document, which saving
    /// creates, with its folder.
    pub fn load(path: &Path) -> Result<Document, Error> {
        let settings = Settings::read(path).map_err(|error| invalid(error.to_string()))?;
        Ok(Document { settings })
    }

    /// The top-level `default`: the provider a job runs on when nothing else names one.
    pub fn default_provider(&self) -> Option<String> {
        string(self.settings.json().get("default"))
    }

    /// The provider `product`'s own table names for `job`, not counting either `default`.
    pub fn job(&self, product: &str, job: &str) -> Option<String> {
        self.setting(product, job)
    }

    /// The string `key` in `product`'s table, such as an image a product reads.
    pub fn setting(&self, product: &str, key: &str) -> Option<String> {
        string(self.settings.json().get(product)?.get(key))
    }

    /// The command a job on the provider `name` would run it with, read from the document,
    /// unsaved changes included, exactly as [`Config::provider_command`] reads the file:
    /// `None` without a `[providers.<name>]` table, and an error when its command is malformed.
    pub fn provider_command(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        provider_command(&self.parsed()?, name).map_err(invalid)
    }

    /// The options a job on the provider `name` would initialize it with, read from the
    /// document, unsaved changes included, exactly as [`Config::provider_options`] reads the
    /// file: `None` without a `[providers.<name>]` table.
    pub fn provider_options(&self, name: &str) -> Result<Option<Json>, Error> {
        provider_options(&self.parsed()?, name).map_err(invalid)
    }

    /// The names of the document's `[providers.<name>]` tables, unsaved changes included, as
    /// [`Config::provider_names`] reads the file: in the document's order, a table added since
    /// it was loaded after those it had.
    pub fn provider_names(&self) -> Result<Vec<String>, Error> {
        provider_names(&self.parsed()?).map_err(invalid)
    }

    /// The document as the reader parses it.
    fn parsed(&self) -> Result<Table, Error> {
        self.settings
            .to_string()
            .parse()
            .map_err(|error: toml::de::Error| {
                invalid(format!(
                    "can't read the config: {}",
                    error.to_string().trim_end()
                ))
            })
    }

    /// Sets the top-level `default`, or removes it for `None`. A value holding a control
    /// character, such as a line break or a tab, is refused, and the document is left as it was.
    /// An empty or blank name is refused too.
    pub fn set_default(&mut self, provider: Option<&str>) -> Result<(), Error> {
        if let Some(provider) = provider {
            plain("default", provider)?;
            named("default", provider)?;
        }
        self.set(&["default"], provider.map_or(Json::Null, Json::from))
    }

    /// Sets the provider `product`'s `job` runs on, or removes the job's key for `None`, so the
    /// job falls back to the defaults. A value holding a control character, or an empty or blank
    /// one, is refused, as for [`Document::set_setting`].
    pub fn set_job(
        &mut self,
        product: &str,
        job: &str,
        provider: Option<&str>,
    ) -> Result<(), Error> {
        if let Some(provider) = provider {
            named(&format!("{product}.{job}"), provider)?;
        }
        self.set_setting(product, job, provider)
    }

    /// Sets the string `key` in `product`'s table, or removes it for `None`. A missing table is
    /// added at the end of the file; a `product` key that isn't a table, which no reader accepts,
    /// is replaced by one. A value holding a control character is refused, as are an empty
    /// product or key, and the product `providers` or `default`, which aren't a product's table.
    pub fn set_setting(
        &mut self,
        product: &str,
        key: &str,
        value: Option<&str>,
    ) -> Result<(), Error> {
        if product.is_empty() || key.is_empty() {
            let empty = if product.is_empty() { "product" } else { "key" };
            return Err(invalid(format!("a setting's {empty} can't be empty")));
        }
        if matches!(product, "providers" | "default") {
            return Err(invalid(format!(
                "`{product}` isn't a product: [{product}] is the config's own"
            )));
        }
        if let Some(value) = value {
            plain(&format!("{product}.{key}"), value)?;
        }
        self.set(&[product, key], value.map_or(Json::Null, Json::from))
    }

    /// Sets `[providers.<name>] command`, keeping the rest of the provider's table: a string for
    /// a program alone, an array for a program and its leading arguments. An empty command, an
    /// empty or blank program, a word holding a control character, an empty or blank name, and
    /// the name `local`, which is the product's own code path, are refused.
    pub fn set_provider_command(&mut self, name: &str, command: &[String]) -> Result<(), Error> {
        plain("a provider's name", name)?;
        named("a provider", name)?;
        if name == LOCAL {
            return Err(invalid(format!(
                "[providers.{LOCAL}] can't be a provider: `{LOCAL}` is reserved for the \
                 product's own code path"
            )));
        }
        let key = format!("providers.{name}.command");
        for word in command {
            plain(&key, word)?;
        }
        let value = match command {
            [] => {
                return Err(invalid(format!(
                    "{key} can't be empty: it names the program"
                )));
            }
            [program, ..] if program.trim().is_empty() => {
                return Err(invalid(format!("{key} names an empty program")));
            }
            [program] => Json::from(program.as_str()),
            words => Json::from(words),
        };
        self.set(&["providers", name, "command"], value)
    }

    /// Sets `key` to `value`, already checked, in the document.
    fn set(&mut self, key: &[&str], value: Json) -> Result<(), Error> {
        self.settings.set(key, &value).map_err(invalid)
    }

    /// Writes the document to `path`, as [`Settings::save`] does: when `path` is the file it was
    /// loaded from or last saved to, or any file that is there, it makes the changes since it was
    /// loaded or last saved to the file as it is now, and writes that, under a lock on the
    /// file's folder; so a document never replaces a file with what another file, or none, held,
    /// even a [`Document::default`] saved over a config. Only where no file is, such as when
    /// moving a config, does it write its whole text. The document then holds what was written,
    /// and `path` becomes the file it saves its changes to. A link at `path` is followed; a link
    /// to a file that doesn't exist, a file that can't be read or parsed, and anything that
    /// isn't a regular file are refused, saying so, and nothing is written.
    pub fn save(&mut self, path: &Path) -> Result<(), Error> {
        self.settings
            .save(path, |_| Ok(()))
            .map_err(|error| invalid(error.to_string()))
    }
}

impl std::fmt::Display for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.settings.fmt(f)
    }
}

/// Refuses `value` for `key` when it holds a control character, naming the key, never the value.
fn plain(key: &str, value: &str) -> Result<(), Error> {
    if value.chars().any(char::is_control) {
        return Err(invalid(format!(
            "the value for {key} holds a control character, such as a line break or a tab, \
             which the config doesn't take"
        )));
    }
    Ok(())
}

/// Refuses an empty `value`, or one of only spaces, for `what`, which names a provider.
fn named(what: &str, value: &str) -> Result<(), Error> {
    if value.trim().is_empty() {
        return Err(invalid(format!("{what} can't be an empty name")));
    }
    Ok(())
}

/// The string in `value`, if it holds one.
fn string(value: Option<&Json>) -> Option<String> {
    value?.as_str().map(str::to_string)
}

fn invalid(message: String) -> Error {
    Error {
        kind: ErrorKind::Invalid,
        message,
        retry_after_seconds: None,
    }
}
