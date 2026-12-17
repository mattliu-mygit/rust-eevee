//! The providers installed on this machine: each in a folder of its own, named after the
//! provider, with its manifest, `provider.json`, at the top, as
//! `schema/provider-manifest-v1.json` describes it.
//!
//! Installing (downloading an archive, checking its SHA-256, unpacking it in a staging folder, and
//! moving it into place) is the product's; this module finds the folders and reads them.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use crate::error::{Error, ErrorKind};

/// The variable naming the folder providers are installed in, instead of the default one.
pub const PROVIDERS_VARIABLE: &str = "EEVEE_PROVIDERS_HOME";

/// The manifest's file name, at the top of a provider's folder.
pub const MANIFEST: &str = "provider.json";

/// The manifest schema, `schema/provider-manifest-v1.json`.
static SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!("../../../schema/provider-manifest-v1.json"))
        .expect("the manifest schema is JSON");
    jsonschema::validator_for(&schema).expect("the manifest schema is a JSON Schema")
});

/// A provider installed in a folder, as its manifest describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct InstalledProvider {
    /// Its name in the config's `[providers.<name>]` table, and its folder's name.
    pub name: String,
    /// The name people see.
    pub title: String,
    /// Its own version, `MAJOR.MINOR.PATCH`.
    pub version: String,
    /// The contract versions it speaks.
    pub contract_versions: Vec<u32>,
    /// The program, as an absolute path in its folder, and its leading arguments; the caller adds
    /// `serve`, `check`, or `set-key`.
    pub command: Vec<String>,
    /// A JSON Schema of the options it reads: its config table without `command`.
    pub options_schema: Value,
    /// Whether it needs an API key stored with `<command> set-key`.
    pub needs_key: bool,
    /// Its folder.
    pub folder: PathBuf,
}

/// The manifest's fields, once the schema has accepted it.
#[derive(Deserialize)]
struct Manifest {
    name: String,
    title: String,
    version: String,
    contract_versions: Vec<u32>,
    command: Vec<String>,
    options: Value,
    needs_key: bool,
}

/// The folder providers are installed in: `$EEVEE_PROVIDERS_HOME` when set and not empty, else
/// `~/.local/share/eevee` (relative to the working folder when `HOME` isn't set).
pub fn providers_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(PROVIDERS_VARIABLE).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
    home.map(PathBuf::from)
        .unwrap_or_default()
        .join(".local/share/eevee")
}

/// The providers installed in `dir`, by name. Folders whose names start with `.`, such as a
/// staging folder, are left out, and so are links, a link to a folder included (an install is a
/// real folder), any folder [`read`] refuses, and any whose manifest names a provider other than
/// the folder's name; a missing `dir` holds none.
pub fn list(dir: &Path) -> Vec<InstalledProvider> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut providers: Vec<InstalledProvider> = entries
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| read(&entry.path()).ok())
        .filter(|provider| provider.folder.file_name() == Some(provider.name.as_ref()))
        .collect();
    providers.sort_by(|a, b| a.name.cmp(&b.name));
    providers
}

/// Reads the provider in `folder` from its `provider.json`. It is refused when the manifest is
/// missing, isn't JSON, or doesn't fit the schema (the message names each problem's place), and
/// when it is named `local`, which the config reserves for a product's own code path. The folder
/// may have any name, such as a staging folder's before it is moved into place. Whether it
/// speaks a contract version the caller speaks is the caller's to check.
pub fn read(folder: &Path) -> Result<InstalledProvider, Error> {
    let path = folder.join(MANIFEST);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| invalid(format!("can't read {}: {error}", path.display())))?;
    let json: Value = serde_json::from_str(&text)
        .map_err(|error| invalid(format!("can't parse {}: {error}", path.display())))?;
    let problems: Vec<String> = SCHEMA
        .iter_errors(&json)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    if !problems.is_empty() {
        return Err(invalid(format!(
            "{} doesn't fit the provider manifest schema: {}",
            path.display(),
            problems.join("; ")
        )));
    }
    let manifest: Manifest = serde_json::from_value(json)
        .map_err(|error| invalid(format!("can't read {}: {error}", path.display())))?;
    if manifest.name == "local" {
        return Err(invalid(format!(
            "{} names the provider `local`, which is reserved for a product's own code path",
            path.display()
        )));
    }
    let folder = std::path::absolute(folder)
        .map_err(|error| invalid(format!("can't resolve {}: {error}", folder.display())))?;
    let mut command = manifest.command;
    command[0] = folder.join(&command[0]).to_string_lossy().into_owned();
    Ok(InstalledProvider {
        name: manifest.name,
        title: manifest.title,
        version: manifest.version,
        contract_versions: manifest.contract_versions,
        command,
        options_schema: manifest.options,
        needs_key: manifest.needs_key,
        folder,
    })
}

fn invalid(message: String) -> Error {
    Error {
        kind: ErrorKind::Invalid,
        message,
        retry_after_seconds: None,
    }
}
