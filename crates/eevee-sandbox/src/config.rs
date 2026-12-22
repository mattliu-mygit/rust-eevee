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

use std::path::{Component, Path, PathBuf};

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
/// saves it. Everything else in the file (comments, blank lines, the order of keys, and keys the
/// screen doesn't know) is written back as it was, and a value that changes keeps the comment
/// beside it. Clearing a key keeps the comment lines above it, moving them to the key after it
/// or, for a table's last key, to whatever the file holds next; a product's table that clearing
/// empties goes too, unless it or the cleared key has a comment. Getters return only string
/// values; anything else reads as unset. Its text, as `save` would write it, is its `Display`.
///
/// Several programs may change the file, such as two products' settings screens open at once:
/// a document keeps the changes made to it since it was loaded or last saved, and `save` makes
/// them to the file as it is then, holding a lock on the file's folder while it reads and
/// writes, so a change another program saved meanwhile stays. Of two changes to the same key,
/// the one saved last wins. That holds for a file the document wasn't loaded from too, a
/// [`Document::default`]'s included: a document never replaces what another file holds. Only
/// where no file is, such as when moving a config, does a save write the document's whole
/// text.
#[derive(Clone, Debug, Default)]
pub struct Document {
    document: toml_edit::DocumentMut,
    /// The changes made since the document was loaded or last saved, in order.
    edits: Vec<Edit>,
    /// The file the document was loaded from or last saved to: the path as given, and as
    /// [`same_file_path`] resolves it.
    origin: Option<(PathBuf, PathBuf)>,
}

/// One change to a document, made again to the file as `save` finds it.
#[derive(Clone, Debug)]
enum Edit {
    Default(Option<String>),
    Setting(String, String, Option<String>),
    ProviderCommand(String, Vec<String>),
}

impl Document {
    /// Reads the config file at `path`; a missing file is an empty document, which saving
    /// creates, with its folder.
    pub fn load(path: &Path) -> Result<Document, Error> {
        let origin = Some((path.to_path_buf(), same_file_path(path)));
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !exists(path) => {
                return Ok(Document {
                    origin,
                    ..Document::default()
                });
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
        Ok(Document {
            document,
            edits: Vec::new(),
            origin,
        })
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
        self.document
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
        self.edit(Edit::Default(provider.map(str::to_string)));
        Ok(())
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
        self.edit(Edit::Setting(
            product.to_string(),
            key.to_string(),
            value.map(str::to_string),
        ));
        Ok(())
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
        match command.first() {
            None => {
                return Err(invalid(format!(
                    "{key} can't be empty: it names the program"
                )));
            }
            Some(program) if program.trim().is_empty() => {
                return Err(invalid(format!("{key} names an empty program")));
            }
            Some(_) => {}
        }
        self.edit(Edit::ProviderCommand(name.to_string(), command.to_vec()));
        Ok(())
    }

    /// Makes `edit` to the document, and keeps it for `save` to make to the file.
    fn edit(&mut self, edit: Edit) {
        self.apply(&edit);
        self.edits.push(edit);
    }

    /// Makes `edit`, already checked, to the document.
    fn apply(&mut self, edit: &Edit) {
        match edit {
            Edit::Default(None) => self.clear(None, "default"),
            Edit::Default(Some(provider)) => {
                set(self.document.as_table_mut(), "default", provider.into());
            }
            Edit::Setting(product, key, None) => self.clear(Some(product), key),
            Edit::Setting(product, key, Some(value)) => {
                let root = self.document.as_table_mut();
                set(table(root, product, false), key, value.into());
            }
            Edit::ProviderCommand(name, command) => {
                let value = match command.as_slice() {
                    [program] => toml_edit::Value::from(program.as_str()),
                    words => toml_edit::Value::Array(words.iter().map(String::as_str).collect()),
                };
                let providers = table(self.document.as_table_mut(), "providers", true);
                set(table(providers, name, false), "command", value);
            }
        }
    }

    /// Writes the document to `path`. When `path` is the file it was loaded from or last saved
    /// to, or any file that is there, it makes the changes since it was loaded or last saved to
    /// the file as it is now, and writes that; so a document never replaces a file with what
    /// another file, or none, held, even a [`Document::default`] saved over a config. Only where
    /// no file is, such as when moving a config, does it write its whole text. Paths are told
    /// apart resolved through every link, the folder's included even before the folder exists,
    /// so two spellings of one file are one file. It writes to a temporary file of a name no
    /// other file has, in the same folder, then renames it over the file, so a reader sees the
    /// old file or the new one, never part of one; whatever else is in the folder, such as a
    /// temporary file a crashed save left, is never touched. A lock on the folder, held from the
    /// read to the rename, keeps another save, by this program or another, from writing in
    /// between, so what it saved stays; the document then holds what was written, and `path`
    /// becomes the file it saves its changes to. The lock is the operating system's, so a
    /// program that crashed mid-save holds none. A link at `path` is followed, so the file it
    /// points to changes and the link stays; a link to a file that doesn't exist is refused
    /// rather than replaced. The file keeps its permissions; a new one gets the process's
    /// defaults.
    ///
    /// The folders `path` names are made as it names them, so a path through a `..` reads back
    /// what was saved; one through a link to nowhere, then `..`, is refused. A file at `path`
    /// that can't be read or parsed is refused, saying so and that nothing was written, rather
    /// than replaced with what the user may not have meant to lose: they fix or remove it
    /// first. Anything there that isn't a regular file, or a link to one, such as a folder or a
    /// FIFO, is refused without being opened.
    pub fn save(&mut self, path: &Path) -> Result<(), Error> {
        use std::io::Write;

        let given = path.to_path_buf();
        if std::fs::canonicalize(path).is_err()
            && path
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(invalid(format!(
                "can't write {}: it is a link to {}, which doesn't exist",
                path.display(),
                std::fs::read_link(path)
                    .map(|target| target.display().to_string())
                    .unwrap_or_else(|_| "nothing".into())
            )));
        }
        // The folders as the path names them, so that a `..` after one that wasn't there reads
        // back through the same path, which the operating system resolves only once it is.
        if let Some(folder) = given
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            std::fs::create_dir_all(folder).map_err(|error| {
                invalid(format!(
                    "can't create the folder of {}: {error}",
                    given.display()
                ))
            })?;
        }
        let path = same_file_path(path);
        let own = self
            .origin
            .as_ref()
            .is_some_and(|(raw, at)| *raw == given || *at == path);
        let failed = |what: &str, error: std::io::Error| {
            invalid(format!("can't {what} {}: {error}", path.display()))
        };
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder.to_path_buf(),
            _ => PathBuf::from("."),
        };
        // Unlocked when it closes, on every path.
        let lock =
            std::fs::File::open(&folder).map_err(|error| failed("lock the folder of", error))?;
        lock.lock()
            .map_err(|error| failed("lock the folder of", error))?;
        // Checked without opening it: reading a FIFO would wait for a writer, holding the lock.
        if std::fs::metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
            return Err(invalid(format!(
                "can't write {}: it isn't a regular file, so nothing was written",
                path.display()
            )));
        }
        let mut current = if own || exists(&path) {
            let mut current = Document::load(&path)
                .map_err(|error| invalid(format!("nothing was written: {}", error.message)))?;
            for edit in &self.edits {
                current.apply(edit);
            }
            current
        } else {
            Document {
                document: self.document.clone(),
                ..Document::default()
            }
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut temporary = None;
        let written = (|| {
            let (mut file, at) = new_file(&folder, &name)?;
            let at = temporary.insert(at);
            if let Ok(metadata) = std::fs::metadata(&path) {
                file.set_permissions(metadata.permissions())?;
            }
            file.write_all(current.document.to_string().as_bytes())?;
            file.sync_all()?;
            std::fs::rename(at, &path)
        })();
        if let Err(error) = written {
            // Only the file this save made: another's is never touched.
            if let Some(temporary) = temporary {
                let _ = std::fs::remove_file(temporary);
            }
            return Err(failed("write", error));
        }
        // Resolved now that the file is there, so it matches however it is named next.
        current.origin = Some((given.clone(), same_file_path(&given)));
        drop(lock);
        *self = current;
        Ok(())
    }

    /// Removes `key` from `product`'s table, or from the top level for `None`, keeping the
    /// comment lines above it: they move to the next key in the table, or, after the table's
    /// last key, before the next table the file writes, or to the file's end. A product's table
    /// left empty goes when neither it nor the key had a comment.
    fn clear(&mut self, product: Option<&str>, key: &str) {
        let root = self.document.as_table_mut();
        let section: &mut toml_edit::Table = match product {
            None => root,
            Some(product) => match root.get_mut(product) {
                Some(toml_edit::Item::Table(section)) => section,
                Some(other) => {
                    // An inline table holds no comments to keep.
                    if let Some(section) = other.as_table_like_mut() {
                        section.remove(key);
                    }
                    return;
                }
                None => return,
            },
        };
        if !section.get(key).is_some_and(toml_edit::Item::is_value) {
            section.remove(key);
            return;
        }
        let comment = section
            .key(key)
            .and_then(|key| raw(key.leaf_decor().prefix()))
            .and_then(comment_lines);
        let next = section
            .iter()
            .skip_while(|(name, _)| *name != key)
            .skip(1)
            .find(|(_, item)| item.is_value())
            .map(|(name, _)| name.to_string());
        section.remove(key);
        let Some(comment) = comment else {
            if let Some(product) = product {
                self.drop_if_bare(product);
            }
            return;
        };
        if let Some(next) = next {
            let mut next = section.key_mut(&next).expect("the key is in the table");
            let decor = next.leaf_decor_mut();
            let old = raw(decor.prefix()).unwrap_or_default().to_string();
            decor.set_prefix(comment + &old);
            return;
        }
        let place: Place = product
            .map(|product| vec![(product.to_string(), None)])
            .unwrap_or_default();
        let order = tables_in_order(self.document.as_table());
        let Some(target) = order
            .iter()
            .skip_while(|(at, _)| *at != place)
            .skip(1)
            .find(|(_, written)| *written)
            .map(|(at, _)| at.clone())
        else {
            let old = raw(Some(self.document.trailing())).unwrap_or_default();
            let trailing = comment + old;
            self.document.set_trailing(trailing);
            return;
        };
        let first = !order
            .iter()
            .take_while(|(at, _)| *at != target)
            .any(|(_, written)| *written);
        let table = table_at(self.document.as_table_mut(), &target).expect("the table was found");
        let decor = table.decor_mut();
        let old = raw(decor.prefix())
            .map(str::to_string)
            .unwrap_or_else(|| if first { "" } else { "\n" }.to_string());
        decor.set_prefix(comment + &old);
    }

    /// Removes `product`'s table when it holds nothing and has no comment of its own.
    fn drop_if_bare(&mut self, product: &str) {
        let root = self.document.as_table_mut();
        let Some(toml_edit::Item::Table(section)) = root.get(product) else {
            return;
        };
        let commented = |decor: &toml_edit::Decor| {
            [decor.prefix(), decor.suffix()]
                .into_iter()
                .any(|raw_text| raw(raw_text).is_some_and(|text| text.contains('#')))
        };
        let header = root.key(product).map(toml_edit::Key::leaf_decor);
        if section.is_empty() && !commented(section.decor()) && !header.is_some_and(commented) {
            root.remove(product);
        }
    }
}

impl std::fmt::Display for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.document.fmt(f)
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

/// `path` resolved, to tell whether two paths name the same config file and to lock and write
/// it: absolute, its longest part that exists resolved through every link, and the rest, which
/// doesn't exist yet, joined to it, a `..` there undoing the part before it, as it will once
/// saving creates the folders. A file there is its own path through every link.
fn same_file_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut missing = Vec::new();
    let mut existing = absolute.clone();
    loop {
        if let Ok(mut resolved) = std::fs::canonicalize(&existing) {
            for part in missing.iter().rev() {
                match Path::new(part).components().next() {
                    Some(Component::ParentDir) => {
                        resolved.pop();
                    }
                    Some(Component::CurDir) | None => {}
                    Some(_) => resolved.push(part),
                }
            }
            return resolved;
        }
        let Some(last) = existing.components().next_back() else {
            return absolute;
        };
        missing.push(last.as_os_str().to_os_string());
        if !existing.pop() {
            return absolute;
        }
    }
}

/// The longest file name, in bytes, that macOS and Linux file systems take.
const NAME_MAX: usize = 255;

/// A file made new in `folder` for a save of `name`, and its path: `.<name>.<pid>.<n>.tmp`,
/// with `n` counting up past any name already taken, by a file, a folder, or a link, which it
/// never opens. `name` is cut short as needed to keep the whole within [`NAME_MAX`] bytes.
fn new_file(folder: &Path, name: &str) -> std::io::Result<(std::fs::File, PathBuf)> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut tries = 0;
    loop {
        let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let suffix = format!(".{}.{count}.tmp", std::process::id());
        let mut end = name.len().min(NAME_MAX - 1 - suffix.len());
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let path = folder.join(format!(".{}{suffix}", &name[..end]));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && tries < 10_000 => {
                tries += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// The text of a parsed decoration.
fn raw(text: Option<&toml_edit::RawString>) -> Option<&str> {
    text?.as_str()
}

/// The whole lines of a key's prefix, when they hold a comment: the text up to its last line
/// break, leaving the key's own indentation.
fn comment_lines(prefix: &str) -> Option<String> {
    let end = prefix.rfind('\n')?;
    let lines = &prefix[..=end];
    lines.contains('#').then(|| lines.to_string())
}

/// Where a table is: the keys from the top, each with its index when it is an array of tables.
type Place = Vec<(String, Option<usize>)>;

/// The document's tables in the order it writes them, as `toml_edit` does, each with whether it
/// writes anything there (a header, or for the top level, a value).
fn tables_in_order(root: &toml_edit::Table) -> Vec<(Place, bool)> {
    fn visit(
        table: &toml_edit::Table,
        place: &mut Place,
        array: bool,
        last: &mut isize,
        out: &mut Vec<(isize, Place, bool)>,
    ) {
        if !table.is_dotted() {
            if let Some(position) = table.position() {
                *last = position;
            }
            let written = if place.is_empty() {
                !table.get_values().is_empty()
            } else {
                array || !(table.is_implicit() && table.get_values().is_empty())
            };
            out.push((*last, place.clone(), written));
        }
        for (key, item) in table.iter() {
            match item {
                toml_edit::Item::Table(child) => {
                    place.push((key.to_string(), None));
                    visit(child, place, false, last, out);
                    place.pop();
                }
                toml_edit::Item::ArrayOfTables(children) => {
                    for (index, child) in children.iter().enumerate() {
                        place.push((key.to_string(), Some(index)));
                        visit(child, place, true, last, out);
                        place.pop();
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    visit(root, &mut Vec::new(), false, &mut 0, &mut out);
    out.sort_by_key(|(position, place, _)| (!place.is_empty(), *position));
    out.into_iter()
        .map(|(_, place, written)| (place, written))
        .collect()
}

/// The table at `place`.
fn table_at<'a>(
    root: &'a mut toml_edit::Table,
    place: &[(String, Option<usize>)],
) -> Option<&'a mut toml_edit::Table> {
    let mut table = root;
    for (key, index) in place {
        table = match (table.get_mut(key)?, index) {
            (toml_edit::Item::Table(child), None) => child,
            (toml_edit::Item::ArrayOfTables(children), Some(index)) => children.get_mut(*index)?,
            _ => return None,
        };
    }
    Some(table)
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

/// Sets `key` in `table` to `value`, keeping the comment and spacing around a value it replaces.
fn set(table: &mut dyn toml_edit::TableLike, key: &str, value: toml_edit::Value) {
    match table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = value;
            *old.decor_mut() = decor;
        }
        None => {
            table.insert(key, toml_edit::Item::Value(value));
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
