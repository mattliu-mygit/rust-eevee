//! Environments as folders. Environment `<id>` is `<state>/envs/<id>/`, holding `meta.json` and
//! `root/`, the folder that stands for the environment's `/`. Snapshot `<id>` is
//! `<state>/snapshots/<id>/`, a copy of an environment's `root/<workdir>`, with its labels,
//! creation time, and size in `<state>/snapshots/<id>.json`, written once the copy is whole. A
//! deleted or expired environment's folder moves to `<state>/trash/<id>/` in one rename, and is
//! removed from there.
//! `<state>/unpacking.lock` keeps a `put` and a delete apart, across fake providers sharing the
//! state folder.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};

use super::{error, invalid, provider, unsupported};
use crate::error::{Error, ErrorKind};
use crate::types::{
    Capabilities, CreateRequest, EnvironmentDefinition, EnvironmentId, Listed, ListedSnapshot,
    Network, SnapshotId, labels_problem,
};

/// The most one `put` or `get` tar may hold, decoded.
const TAR_LIMIT: usize = 64 * 1024 * 1024;

/// Where a secret's value comes from: `FAKE_PROVIDER_SECRET_<NAME>` in the provider's environment.
const SECRET_PREFIX: &str = "FAKE_PROVIDER_SECRET_";

pub(super) struct Store {
    envs: PathBuf,
    snapshots: PathBuf,
    trash: PathBuf,
    /// Held across a `create`, so two with one idempotency key can't both create.
    creating: Mutex<()>,
    /// `<state>/unpacking.lock`: locked shared across a `put`'s unpacking, and exclusive across
    /// a move to the trash, so a put still unpacking when its environment is deleted can't make
    /// its folder again, even when another fake provider on the same state folder deletes it.
    /// The lock is the operating system's, so a provider that dies holds none.
    unpacking: PathBuf,
}

/// What `meta.json` holds. Secret values are never written; each command reads them again from
/// the provider's environment.
#[derive(Serialize, Deserialize)]
struct Meta {
    definition: EnvironmentDefinition,
    labels: BTreeMap<String, String>,
    idempotency_key: String,
    deadline_unix_ms: u64,
}

/// What `snapshots/<id>.json` holds.
#[derive(Serialize, Deserialize)]
struct SnapshotMeta {
    labels: BTreeMap<String, String>,
    created_unix_seconds: u64,
    size_bytes: u64,
}

pub(super) struct Environment {
    pub(super) id: EnvironmentId,
    root: PathBuf,
    meta: Meta,
}

impl Store {
    pub(super) fn open(state: &Path) -> io::Result<Store> {
        // Absolute, so `$FAKE_PROVIDER_ROOT` names the same folder from a command's own folder.
        let state = std::path::absolute(state)?;
        let store = Store {
            envs: state.join("envs"),
            snapshots: state.join("snapshots"),
            trash: state.join("trash"),
            creating: Mutex::new(()),
            unpacking: state.join("unpacking.lock"),
        };
        fs::create_dir_all(&store.envs)?;
        fs::create_dir_all(&store.snapshots)?;
        // Folders an earlier provider couldn't remove; nothing runs in them now. The trash
        // folder itself stays: another provider starting on the same state folder may be
        // creating it, or moving an environment into it, at this moment.
        fs::create_dir_all(&store.trash)?;
        if let Ok(entries) = fs::read_dir(&store.trash) {
            for entry in entries.flatten() {
                let _ = remove_all(&entry.path());
            }
        }
        Ok(store)
    }

    pub(super) fn create(
        &self,
        request: &CreateRequest,
        capabilities: &Capabilities,
    ) -> Result<EnvironmentId, Error> {
        if let Some(problem) = labels_problem(&request.labels) {
            return Err(invalid(problem));
        }
        // A retry answers the first environment even when its new definition would be refused.
        let _creating = self.creating.lock().unwrap();
        for found in self.environments()? {
            if found.meta.idempotency_key == request.idempotency_key {
                return Ok(found.id);
            }
        }

        let definition = &request.definition;
        let lifetime = definition.lifetime_seconds;
        if lifetime == 0 || lifetime > capabilities.max_lifetime_seconds {
            return Err(invalid(format!(
                "lifetime_seconds {lifetime} is outside 1 to {}",
                capabilities.max_lifetime_seconds
            )));
        }
        if matches!(definition.network, Network::Allow { .. }) && !capabilities.network_allowlist {
            return Err(unsupported("this provider has no network allowlist"));
        }
        if definition.services.is_some() && !capabilities.services {
            return Err(unsupported("this provider can't run services"));
        }
        if request.from_snapshot.is_some() && !capabilities.snapshots {
            return Err(unsupported("this provider has no snapshots"));
        }
        let workdir = inside(Path::new(""), &definition.workdir)?;
        resolve_secrets(&definition.secrets)?;
        let snapshot = match &request.from_snapshot {
            Some(snapshot) => {
                let folder = self.snapshot_folder(snapshot);
                if !folder.as_ref().is_some_and(|folder| folder.is_dir()) {
                    return Err(error(
                        ErrorKind::NotFound,
                        format!("no snapshot {}", snapshot.0),
                    ));
                }
                folder
            }
            None => None,
        };

        let (id, folder) = new_folder(&self.envs, "env")?;
        let made = (|| {
            let into = folder.join("root").join(&workdir);
            match &snapshot {
                Some(snapshot) => copy_folder(snapshot, &into)?,
                None => fs::create_dir_all(&into)?,
            }
            // A lifetime too long to add to the clock lasts as long as the clock can say.
            let deadline = SystemTime::now()
                .checked_add(Duration::from_secs(lifetime))
                .unwrap_or_else(|| UNIX_EPOCH + Duration::from_millis(u64::MAX));
            let meta = Meta {
                definition: definition.clone(),
                labels: request.labels.clone(),
                idempotency_key: request.idempotency_key.clone(),
                deadline_unix_ms: deadline.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64,
            };
            fs::write(folder.join("meta.json"), serde_json::to_vec(&meta)?)
        })();
        if let Err(e) = made {
            let _ = fs::remove_dir_all(&folder);
            return Err(provider(format!(
                "can't make the environment's folder: {e}"
            )));
        }
        Ok(EnvironmentId(id))
    }

    /// The environment `id`, or `not_found` when it doesn't exist or its lifetime has ended. An
    /// ended one's folder is removed here, the first time anything asks for it.
    pub(super) fn environment(&self, id: &EnvironmentId) -> Result<Environment, Error> {
        let not_found = || error(ErrorKind::NotFound, format!("no environment {}", id.0));
        let folder = self.env_folder(id).ok_or_else(not_found)?;
        let meta = match fs::read(folder.join("meta.json")) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(not_found()),
            Err(e) => return Err(provider(format!("can't read {}: {e}", id.0))),
        };
        let meta: Meta = serde_json::from_slice(&meta)
            .map_err(|e| provider(format!("can't read {}'s meta.json: {e}", id.0)))?;
        let environment = Environment {
            id: id.clone(),
            root: folder.join("root"),
            meta,
        };
        if SystemTime::now() >= environment.deadline() {
            // Its commands' timers stop them at the deadline.
            if let Ok(Some(trashed)) = self.trash(id) {
                self.empty_trash(&trashed);
            }
            return Err(not_found());
        }
        Ok(environment)
    }

    /// Unpacks a `put`'s tar into `path` in `environment`, unless it was deleted meanwhile.
    pub(super) fn put(
        &self,
        environment: &Environment,
        path: &str,
        tar_base64: &str,
    ) -> Result<(), Error> {
        let _unpacking = self.lock_unpacking(false)?;
        if !environment.exists() {
            return Err(error(
                ErrorKind::NotFound,
                format!("no environment {}", environment.id.0),
            ));
        }
        if let Some(delay) = std::env::var("FAKE_PROVIDER_PUT_DELAY_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
        {
            std::thread::sleep(Duration::from_millis(delay));
        }
        environment.put(path, tar_base64)
    }

    /// Moves environment `id`'s folder to the trash in one rename, so from then on the environment
    /// doesn't exist for any request and a command can't start in it, and returns where the
    /// folder went; `None` when there was none.
    pub(super) fn trash(&self, id: &EnvironmentId) -> Result<Option<PathBuf>, Error> {
        let Some(folder) = self.env_folder(id) else {
            return Ok(None);
        };
        let trashed = self.trash.join(&id.0);
        let _moving = self.lock_unpacking(true)?;
        match fs::rename(&folder, &trashed) {
            Ok(()) => Ok(Some(trashed)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(provider(format!("can't remove {}: {e}", id.0))),
        }
    }

    /// Locks `unpacking.lock`, exclusive or shared, until the returned file closes. Each call
    /// opens the file anew, so it conflicts with this process's other holders as with another's.
    fn lock_unpacking(&self, exclusive: bool) -> Result<fs::File, Error> {
        let locked = (|| {
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&self.unpacking)?;
            if exclusive {
                file.lock()?;
            } else {
                file.lock_shared()?;
            }
            Ok::<_, io::Error>(file)
        })();
        locked.map_err(|e| provider(format!("can't lock {}: {e}", self.unpacking.display())))
    }

    /// Removes a trashed folder once nothing runs in it. A failure only leaves the folder until
    /// the next provider starts, so it is logged, not returned.
    pub(super) fn empty_trash(&self, trashed: &Path) {
        if let Err(e) = remove_all(trashed) {
            eprintln!("fake-provider: left {trashed:?}: {e}");
        }
    }

    pub(super) fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<Listed>, Error> {
        if let Some(problem) = labels_problem(labels) {
            return Err(invalid(problem));
        }
        let mut listed: Vec<Listed> = self
            .environments()?
            .into_iter()
            .filter(|found| {
                labels
                    .iter()
                    .all(|(k, v)| found.meta.labels.get(k) == Some(v))
            })
            .map(|found| Listed {
                id: found.id,
                labels: found.meta.labels,
                state: "running".to_string(),
            })
            .collect();
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(listed)
    }

    /// Copies the environment's workdir to a new snapshot, then writes its record, so
    /// `list_snapshots` never finds a snapshot whose copy isn't whole.
    pub(super) fn snapshot(
        &self,
        environment: &Environment,
        labels: &BTreeMap<String, String>,
    ) -> Result<SnapshotId, Error> {
        let (id, folder) = new_folder(&self.snapshots, "snap")?;
        let workdir = environment.resolve(&environment.meta.definition.workdir)?;
        let made = (|| {
            if workdir.is_dir() {
                copy_folder(&workdir, &folder)?;
            }
            let meta = SnapshotMeta {
                labels: labels.clone(),
                created_unix_seconds: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                size_bytes: folder_size(&folder)?,
            };
            fs::write(self.snapshot_meta(&id), serde_json::to_vec(&meta)?)
        })();
        if let Err(e) = made {
            let _ = remove_all(&folder);
            let _ = fs::remove_file(self.snapshot_meta(&id));
            return Err(provider(format!("can't copy the workdir: {e}")));
        }
        Ok(SnapshotId(id))
    }

    /// Removes the snapshot's record first, so `list_snapshots` stops finding it before its files
    /// go.
    pub(super) fn delete_snapshot(&self, id: &SnapshotId) -> Result<(), Error> {
        let Some(folder) = self.snapshot_folder(id) else {
            return Ok(());
        };
        let gone = |result: io::Result<()>| match result {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(provider(format!("can't remove {}: {e}", id.0)))
            }
            _ => Ok(()),
        };
        gone(fs::remove_file(self.snapshot_meta(&id.0)))?;
        gone(remove_all(&folder))
    }

    /// The snapshots carrying every one of `labels`, in id order.
    pub(super) fn list_snapshots(
        &self,
        labels: &BTreeMap<String, String>,
    ) -> Result<Vec<ListedSnapshot>, Error> {
        if let Some(problem) = labels_problem(labels) {
            return Err(invalid(problem));
        }
        let entries = fs::read_dir(&self.snapshots)
            .map_err(|e| provider(format!("can't list snapshots: {e}")))?;
        let mut listed: Vec<ListedSnapshot> = entries
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                let id = name.strip_suffix(".json")?;
                if !is_id(id, "snap") {
                    return None;
                }
                // A record deleted since the folder was read is a snapshot deleted meanwhile.
                let meta: SnapshotMeta =
                    serde_json::from_slice(&fs::read(self.snapshot_meta(id)).ok()?).ok()?;
                Some(ListedSnapshot {
                    snapshot_id: SnapshotId(id.to_string()),
                    labels: meta.labels,
                    created_unix_seconds: meta.created_unix_seconds,
                    size_bytes: Some(meta.size_bytes),
                    state: "ready".to_string(),
                })
            })
            .filter(|found| labels.iter().all(|(k, v)| found.labels.get(k) == Some(v)))
            .collect();
        listed.sort_by(|a, b| a.snapshot_id.cmp(&b.snapshot_id));
        Ok(listed)
    }

    /// Every environment that exists, skipping a folder still being created.
    fn environments(&self) -> Result<Vec<Environment>, Error> {
        let entries =
            fs::read_dir(&self.envs).map_err(|e| provider(format!("can't list envs: {e}")))?;
        Ok(entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|id| self.environment(&EnvironmentId(id)).ok())
            .collect())
    }

    /// The folder for an id this store could have made; `None` for any other id, which keeps an
    /// id such as `../x` from naming a path outside the state folder.
    fn env_folder(&self, id: &EnvironmentId) -> Option<PathBuf> {
        is_id(&id.0, "env").then(|| self.envs.join(&id.0))
    }

    fn snapshot_folder(&self, id: &SnapshotId) -> Option<PathBuf> {
        is_id(&id.0, "snap").then(|| self.snapshots.join(&id.0))
    }

    /// The record of the snapshot `id`, an id this store made.
    fn snapshot_meta(&self, id: &str) -> PathBuf {
        self.snapshots.join(format!("{id}.json"))
    }
}

impl Environment {
    pub(super) fn deadline(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.meta.deadline_unix_ms)
    }

    /// Whether the environment's folder is still there, which a `delete` ends.
    pub(super) fn exists(&self) -> bool {
        self.root.is_dir()
    }

    /// The folder on the Mac that stands for the environment's `/`.
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn workdir(&self) -> &str {
        &self.meta.definition.workdir
    }

    pub(super) fn secret_names(&self) -> &[String] {
        &self.meta.definition.secrets
    }

    /// Each secret's name and value, read again from the provider's environment.
    pub(super) fn secrets(&self) -> Result<Vec<(String, OsString)>, Error> {
        resolve_secrets(&self.meta.definition.secrets)
    }

    /// The folder on the Mac for `path` in this environment.
    pub(super) fn resolve(&self, path: &str) -> Result<PathBuf, Error> {
        inside(&self.root, path)
    }

    /// Unpacks a `put`'s tar into the folder `path`.
    pub(super) fn put(&self, path: &str, tar_base64: &str) -> Result<(), Error> {
        let tar = BASE64
            .decode(tar_base64)
            .map_err(|e| invalid(format!("tar_base64 isn't base64: {e}")))?;
        if tar.len() > TAR_LIMIT {
            return Err(over_limit(tar.len()));
        }
        let folder = self.resolve(path)?;
        fs::create_dir_all(&folder).map_err(|e| invalid(format!("can't make {path}: {e}")))?;
        tar::Archive::new(tar.as_slice())
            .unpack(&folder)
            .map_err(|e| invalid(format!("can't unpack the tar into {path}: {e}")))
    }

    /// Packs `path` for `get`: a folder's contents, or a file as one entry named by its name.
    pub(super) fn get(&self, path: &str) -> Result<String, Error> {
        let source = self.resolve(path)?;
        let metadata = match fs::symlink_metadata(&source) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(error(ErrorKind::NotFound, format!("nothing at {path}")));
            }
            Err(e) => return Err(provider(format!("can't read {path}: {e}"))),
        };
        let mut builder = tar::Builder::new(Vec::new());
        builder.follow_symlinks(false);
        let packed = if metadata.is_dir() {
            builder.append_dir_all("", &source)
        } else {
            let name = source
                .file_name()
                .expect("a resolved file path ends in a name");
            builder.append_path_with_name(&source, name)
        };
        let tar = packed
            .and_then(|()| builder.into_inner())
            .map_err(|e| provider(format!("can't pack {path}: {e}")))?;
        if tar.len() > TAR_LIMIT {
            return Err(over_limit(tar.len()));
        }
        Ok(BASE64.encode(tar))
    }
}

fn over_limit(size: usize) -> Error {
    invalid(format!(
        "the tar is {size} bytes, over the limit of 64 MiB ({TAR_LIMIT} bytes)"
    ))
}

/// `root` joined with the absolute `path`, or `invalid` when `path` isn't absolute or its `..`
/// parts climb out of `root`. The check is on the path's text only: a symlink inside the
/// environment can still point outside it, which a fake for tests accepts.
fn inside(root: &Path, path: &str) -> Result<PathBuf, Error> {
    let escapes = || invalid(format!("path {path} is outside the environment"));
    if !path.starts_with('/') {
        return Err(invalid(format!("path {path} isn't absolute")));
    }
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                parts.pop().ok_or_else(escapes)?;
            }
            Component::RootDir | Component::CurDir => {}
            Component::Prefix(_) => return Err(escapes()),
        }
    }
    Ok(parts
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part)))
}

fn resolve_secrets(names: &[String]) -> Result<Vec<(String, OsString)>, Error> {
    names
        .iter()
        .map(|name| {
            let valid = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_');
            let value = valid
                .then(|| std::env::var_os(format!("{SECRET_PREFIX}{name}")))
                .flatten()
                .ok_or_else(|| {
                    invalid(format!(
                        "unknown secret {name}: the fake provider reads it from {SECRET_PREFIX}{name}"
                    ))
                })?;
            Ok((name.clone(), value))
        })
        .collect()
}

/// Makes a new folder `<prefix>-<hex>` in `parent`, named after the time so an id isn't used
/// again after its folder is deleted.
fn new_folder(parent: &Path, prefix: &str) -> Result<(String, PathBuf), Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    for n in 0.. {
        let id = format!("{prefix}-{:x}", now + n);
        let folder = parent.join(&id);
        match fs::create_dir(&folder) {
            Ok(()) => return Ok((id, folder)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(provider(format!("can't make a folder in {parent:?}: {e}"))),
        }
    }
    unreachable!("some time-based name is free")
}

fn is_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|hex| !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Removes `folder` and everything in it. Its folders are made writable by their owner first:
/// a `put` keeps each entry's mode, so a folder can be read-only, and the entries of a read-only
/// folder can't be removed.
fn remove_all(folder: &Path) -> io::Result<()> {
    make_writable(folder);
    fs::remove_dir_all(folder)
}

/// Adds the owner's permissions to `folder` and every folder in it, following no symlink.
fn make_writable(folder: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = fs::symlink_metadata(folder) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(folder, fs::Permissions::from_mode(mode | 0o700));
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        make_writable(&entry.path());
    }
}

/// The bytes of the files in `folder` and every folder in it, following no symlink.
fn folder_size(folder: &Path) -> io::Result<u64> {
    let mut size = 0;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            size += folder_size(&entry.path())?;
        } else if kind.is_file() {
            size += entry.metadata()?.len();
        }
    }
    Ok(size)
}

/// Copies the folder `from` to `to`, keeping files' modes and symlinks as symlinks.
fn copy_folder(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let into = to.join(entry.file_name());
        if kind.is_dir() {
            copy_folder(&entry.path(), &into)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &into)?;
        } else {
            fs::copy(entry.path(), &into)?;
        }
    }
    Ok(())
}
