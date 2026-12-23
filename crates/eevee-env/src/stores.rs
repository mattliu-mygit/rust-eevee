//! Dependency stores: snapshots of a repository's default branch with its dependencies installed,
//! which work on the repository starts from instead of running its own setup.
//!
//! A store is built from the default branch's newest commit, X, never from a change's code (a
//! change's setup could poison what other work starts from): a setup environment of the
//! environment file's image gets X checked out, runs the store's setup ([`EnvironmentFile::store_setup`]),
//! and is snapshotted ([`build`], through a [`crate::runner::Runner`]). This module says when one
//! is due ([`Index::due`], [`Index::sync`]), records it ([`Index::change`]), and later finds it;
//! [`crate::shared`] decides when and in which process a build runs.
//!
//! The **index** is a JSON file at a path the caller picks ([`Index::new`]); the machine's, which
//! every product on it shares, is [`crate::shared::Stores::index`]'s, whose owner alone writes it: it records each store's repository, provider, X, recipe
//! ([`recipe_key`]: a hash of the image, the setup, the lockfile globs, and the archives, so a
//! changed recipe builds again), each lockfile's git blob ID at X, the snapshot, the image's
//! `PATH`, its size, its setup's output, and when it was built and last used. Every change holds
//! an exclusive `flock` on the index's folder. It is a local file because not every provider can
//! list snapshots by label.
//!
//! Work on a change ([`Index::lookup`]) starts from the newest store of its recipe on its provider
//! when, for each file the change touches and each lockfile name, the lockfile of that name
//! nearest above the file is the same at the change's head as at X, and no file the recipe's
//! `invalidate` matches differs ([`decide`]): a **hit**. Its environments then start from the
//! store and check the head (and a base) out over X, from a pack of the objects they hold that X
//! lacks ([`Git::pack`], made from the product's clone; `crate::prepare::Layout::checkout`).
//! Otherwise, when a store of the recipe exists, a **near miss**: the work's setup runs on top of
//! the newest store, so installs fetch only the difference, and the store itself is never
//! written; so, with no store of the recipe yet, from the newest store of an earlier recipe of the
//! same image, which eviction keeps until one of the recipe is recorded. With neither, a
//! **miss**: setup from the image.
//!
//! Eviction ([`choose`], [`evict`]) keeps the `keep` most recently used stores per repository and
//! a total size budget across them and the product's other snapshots ([`Kept`]), never one in use
//! or just used, nor a repository's last good store ([`last_good`]): its newest, which stays until
//! its replacement is built and recorded, however the replacement's build ends; [`make_room`]
//! frees about a snapshot's size when the provider has no room for one.
//!
//! Git runs on the product's clone ([`Git`]): a blob-less clone works, as lockfiles are compared
//! by blob ID, which git reads from the commits' folders alone.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::file::EnvironmentFile;
use eevee_sandbox::spawn::Spawn;

/// The most bytes of objects a hit's checkout pack may take by default. The pack goes into every
/// environment started from the store, in parts ([`crate::shared::checkout_from`]), and a session
/// sends it again each time it resumes, among mounts eevee takes up to 256 MiB together
/// ([`crate::shared::session_from`]). A change further from the store is a near miss, which tops
/// the store up once instead. A busy monorepo's pack measured 29 MiB against a store 30 days
/// older than its head; raise this when near misses name the pack's size as their reason.
pub const PACK_MOST: usize = 48 * 1024 * 1024;
/// How recently a store was used for eviction to leave it by default: a product records the store
/// in its own work's records moments after it picks it.
pub const RECENT_USE: i64 = 10 * 60;
/// How long a git command may take by default.
pub const GIT_LIMIT: Duration = Duration::from_secs(5 * 60);

/// The folder a store's snapshot keeps, and every environment's workdir.
pub const ROOT: &str = "/workspace";
/// Where under the root a store built by eevee ([`crate::shared`]) holds the default branch's
/// checkout, with the dependencies its setup installed beside the files.
pub const CHECKOUT: &str = "head";
/// Where under the root such a store keeps its archives ([`crate::prepare::Layout::archive`]).
pub const ARCHIVES: &str = ".eevee-store";
/// Where under the root such a build puts the repository's tar in parts, removed before the
/// snapshot.
pub const PARTS: &str = ".eevee-repo";
/// The file a store's setup steps write the settings later steps need to
/// ([`crate::Context::settings_file`]), such as `GOPROXY=file:///workspace/.cache/...`.
pub const SETTINGS_FILE: &str = "/workspace/.eevee-setup-env";
/// The variable every store's setup sees set to 1, so a setup command shared with work can
/// install what all work needs rather than what one change touches.
pub const VARIABLE: &str = "EEVEE_STORE";

/// Whether a store built by eevee may keep folder, under the root, as an archive: never its
/// checkout or the checkout's repository, which work checks out over, nor eevee's own folders.
pub fn archive_allowed(folder: &str) -> bool {
    folder != CHECKOUT
        && !folder
            .strip_prefix(CHECKOUT)
            .and_then(|rest| rest.strip_prefix("/.git"))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        && !folder.starts_with(".eevee")
}

/// One store, as the index records it.
#[derive(Clone, Debug, PartialEq)]
pub struct Store {
    pub repo: String,
    /// The provider's name in eevee's config.
    pub provider: String,
    /// The [`recipe_key`] of the environment file it was built by.
    pub recipe: String,
    /// The default branch's commit it holds, X.
    pub commit: String,
    /// Each lockfile at X, by path, and its git blob ID.
    pub lockfiles: BTreeMap<String, String>,
    /// A [`digest`] of the files `invalidate` matches at X, so the default branch's change to one,
    /// such as a new migration, builds a new store.
    pub invalidated: String,
    pub snapshot: String,
    /// The image's `PATH`, as the build's environment had it.
    pub path: String,
    pub image: String,
    pub size_bytes: u64,
    /// Unix seconds.
    pub built_at: i64,
    pub last_used_at: i64,
    /// What the store's setup printed on its standard output.
    pub setup_output: String,
    /// The folder under the root its archives are in, [`ARCHIVES`] for a store eevee built. None
    /// for one a product recorded before eevee built stores, whose layout that product knows.
    pub archives: Option<String>,
    /// The file its setup's steps wrote their settings to, [`SETTINGS_FILE`] for a store eevee
    /// built; None as for `archives`.
    pub settings_file: Option<String>,
}

impl Store {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "repo": self.repo, "provider": self.provider, "recipe": self.recipe,
            "commit": self.commit, "lockfiles": self.lockfiles, "invalidated": self.invalidated,
            "snapshot": self.snapshot,
            "path": self.path, "image": self.image, "size_bytes": self.size_bytes,
            "built_at": self.built_at, "last_used_at": self.last_used_at,
            "setup_output": self.setup_output,
        });
        // A store recorded without them is written back without them, unchanged.
        for (key, value) in [
            ("archives", &self.archives),
            ("settings_file", &self.settings_file),
        ] {
            if let Some(value) = value {
                v[key] = json!(value);
            }
        }
        v
    }

    pub fn from_json(v: &Value) -> Option<Store> {
        let text = |k: &str| v[k].as_str().map(str::to_string);
        Some(Store {
            repo: text("repo")?,
            provider: text("provider")?,
            recipe: text("recipe")?,
            commit: text("commit")?,
            lockfiles: v["lockfiles"]
                .as_object()?
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect(),
            invalidated: text("invalidated").unwrap_or_default(),
            snapshot: text("snapshot")?,
            path: text("path").unwrap_or_default(),
            image: text("image").unwrap_or_default(),
            size_bytes: v["size_bytes"].as_u64().unwrap_or_default(),
            built_at: v["built_at"].as_i64()?,
            last_used_at: v["last_used_at"].as_i64().unwrap_or_default(),
            setup_output: text("setup_output").unwrap_or_default(),
            archives: text("archives"),
            settings_file: text("settings_file"),
        })
    }

    /// When it was last used, or built when never.
    pub fn used(&self) -> i64 {
        self.last_used_at.max(self.built_at)
    }

    /// The first 12 characters of its commit.
    pub fn short_commit(&self) -> &str {
        &self.commit[..self.commit.len().min(12)]
    }
}

/// Whose stores a lookup or a build is about: a repository's on a provider, built by an
/// environment file's recipe.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub provider: &'a str,
    pub repo: &'a str,
    pub file: &'a EnvironmentFile,
}

/// A hash of what makes a store of file's what it is: the image, the store's setup, the lockfile
/// globs, and the archived folders and whether they are pruned. None when file names no store.
pub fn recipe_key(file: &EnvironmentFile) -> Option<String> {
    let recipe = file.store.as_ref()?;
    let setup = file.store_setup().map(|s| s.to_value());
    // A recipe from before archives and pruning hashes as it did, so its stores keep fitting.
    let text = match (recipe.archive.is_empty(), recipe.prune) {
        (true, _) => json!([file.image, setup, recipe.lockfiles]),
        (false, false) => json!([file.image, setup, recipe.lockfiles, recipe.archive]),
        (false, true) => json!([file.image, setup, recipe.lockfiles, recipe.archive, "prune"]),
    }
    .to_string();
    Some(hex(&Sha256::digest(text.as_bytes())[..8]))
}

/// A digest of a lockfile map, which a store and a product's build records keep.
pub fn digest(lockfiles: &BTreeMap<String, String>) -> String {
    hex(&Sha256::digest(json!(lockfiles).to_string().as_bytes())[..8])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// bytes as people read a size: `3.4 GB`, `48 MB`, `12 KB`.
pub fn size(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= 1024.0 * MB {
        format!("{:.1} GB", b / (1024.0 * MB))
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else {
        format!("{:.0} KB", b / 1024.0)
    }
}

/// A path glob as a regex over a whole path: `**` matches any run of folders, `*` and `?` match
/// within one folder or file name, and every other character matches itself.
pub fn glob(pattern: &str) -> Regex {
    let mut re = String::from("^");
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        let (part, len) = if rest.starts_with("**/") {
            ("(?:.*/)?".to_string(), 3)
        } else if rest.starts_with("**") {
            (".*".to_string(), 2)
        } else if c == '*' {
            ("[^/]*".to_string(), 1)
        } else if c == '?' {
            ("[^/]".to_string(), 1)
        } else {
            (regex::escape(&c.to_string()), c.len_utf8())
        };
        re.push_str(&part);
        rest = &rest[len..];
    }
    re.push('$');
    Regex::new(&re).expect("every literal character is escaped")
}

/// The index of stores, a JSON file.
#[derive(Clone, Debug)]
pub struct Index {
    path: PathBuf,
}

/// An exclusive flock, held until it drops.
struct Flock(#[allow(dead_code)] std::fs::File);

impl Index {
    /// The index at path, such as `<state>/stores/index.json`; a missing file is an empty index.
    pub fn new(path: impl Into<PathBuf>) -> Index {
        Index { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stores it records.
    pub fn read(&self) -> Vec<Store> {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|v| v["stores"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(Store::from_json)
            .collect()
    }

    /// Changes the stores with change and writes them back, whole (a new file renamed over the
    /// old, which every user may read), under an exclusive flock on the index's folder, which
    /// every change of every product sharing the index waits for. Only the user who owns the
    /// folder changes it: anyone else gets `PermissionDenied`, naming the owner, and asks for
    /// stores and reports what it uses instead ([`crate::shared`]). An entry it can't read, such as one a newer product wrote, is
    /// written back as it was; an index that exists but isn't one it can read, as one cut short or
    /// of another format, is refused, `InvalidData`, rather than written over, which would forget
    /// every store and leave its snapshot unused and never evicted.
    pub fn change<T>(&self, change: impl FnOnce(&mut Vec<Store>) -> T) -> std::io::Result<T> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        owned(dir)?;
        let _held = lock(dir)?;
        let entries = match std::fs::read(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
            Ok(bytes) => {
                let index: Option<Value> = serde_json::from_slice(&bytes).ok();
                let entries = index
                    .as_ref()
                    .filter(|v| v["format"] == 1)
                    .and_then(|v| v["stores"].as_array().cloned());
                entries.ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "{} isn't an index of stores of format 1, so it is left as it is",
                            self.path.display()
                        ),
                    )
                })?
            }
        };
        let (mut stores, mut unread) = (Vec::new(), Vec::new());
        for entry in entries {
            match Store::from_json(&entry) {
                Some(store) => stores.push(store),
                None => unread.push(entry),
            }
        }
        let result = change(&mut stores);
        let mut entries: Vec<Value> = stores.iter().map(Store::to_json).collect();
        entries.append(&mut unread);
        let text = serde_json::to_string_pretty(&json!({"format": 1, "stores": entries}))
            .expect("JSON values encode")
            + "\n";
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let new = dir.join(format!(".{name}.{}.new", std::process::id()));
        let _ = std::fs::remove_file(&new);
        // Every user reads the index; only its folder's owner writes it.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&new)?;
        file.write_all(text.as_bytes())?;
        drop(file);
        std::fs::rename(&new, &self.path)?;
        Ok(result)
    }

    /// The stores of target's repository on its provider built by its file's recipe, newest
    /// first, each with the lockfiles its recipe's globs take now ([`Git::lockfiles_at`]); none
    /// when the file names no store.
    pub fn fitting(&self, target: Target) -> Vec<Store> {
        let (Some(key), Some(recipe)) = (recipe_key(target.file), target.file.store.as_ref())
        else {
            return Vec::new();
        };
        let mut stores: Vec<Store> = self
            .read()
            .into_iter()
            .filter(|s| s.repo == target.repo && s.provider == target.provider && s.recipe == key)
            .map(|s| Store {
                lockfiles: counted_only(&s.lockfiles, &recipe.lockfiles),
                ..s
            })
            .collect();
        stores.sort_by_key(|s| std::cmp::Reverse(s.built_at));
        stores
    }

    /// The newest store of target's repository on its provider of an earlier recipe with the
    /// file's image, which [`last_good`] keeps until a store of the recipe now is recorded, so a
    /// changed recipe, or its build that failed, leaves work a store to top up rather than none.
    /// Its lockfiles are those its recipe's globs took.
    fn earlier_recipe(&self, target: Target) -> Option<Store> {
        let key = recipe_key(target.file)?;
        self.read()
            .into_iter()
            .filter(|s| {
                s.repo == target.repo
                    && s.provider == target.provider
                    && s.recipe != key
                    && s.image == target.file.image
            })
            .max_by_key(|s| s.built_at)
    }

    /// The newest of [`Index::fitting`], which most work starts from.
    pub fn newest(&self, target: Target) -> Option<Store> {
        self.fitting(target).into_iter().next()
    }

    /// Whether a store with this snapshot is still recorded.
    pub fn exists(&self, snapshot: &str) -> bool {
        self.read().iter().any(|s| s.snapshot == snapshot)
    }

    /// Records the store with this snapshot as used at now (Unix seconds).
    pub fn mark_used(&self, snapshot: &str, now: i64) -> std::io::Result<()> {
        self.change(|stores| {
            for s in stores.iter_mut().filter(|s| s.snapshot == snapshot) {
                s.last_used_at = now;
            }
        })
    }

    /// Where work on target's repository at head, branched from base, starts: None when its file
    /// names no store, else a store, or why none; the caller records a store it takes as used
    /// ([`crate::shared::Stores::find`] does, for a product). A
    /// hit's pack is at most pack_most bytes; a near miss's has no limit, since its setup
    /// environment takes it in parts.
    pub fn lookup(
        &self,
        target: Target,
        git: &Git,
        head: &str,
        base: &str,
        pack_most: usize,
    ) -> Option<Lookup> {
        let recipe = target.file.store.as_ref()?;
        let stores = self.fitting(target);
        if stores.is_empty() {
            // The store eviction keeps until one of the recipe is recorded ([`last_good`]), of the
            // same image: the work's setup tops it up, as for a near miss.
            if let Some(older) = self.earlier_recipe(target) {
                let found = git.pack(&older.commit, &[head, base]);
                return Some(match found {
                    Ok(pack) => Lookup::Near(
                        Box::new(older),
                        pack,
                        "no store of the environment file's recipe is built yet, so the setup runs on top of the newest store of an earlier one".into(),
                    ),
                    Err(why) => Lookup::Miss(why),
                });
            }
            let any = self.read().iter().any(|s| s.repo == target.repo);
            return Some(Lookup::Miss(match any {
                true => {
                    "no store matches the environment file's image, setup, and lockfiles yet".into()
                }
                false => "none is built yet".into(),
            }));
        }
        let found = (|| -> Result<Lookup, String> {
            let changed = git.changed_between(base, head)?;
            let at_head = git.lockfiles_at(head, &recipe.lockfiles)?;
            let mut why = None;
            let newest = stores[0].clone();
            for store in stores {
                let drift = git.changed_between(&store.commit, head)?;
                if let Err(w) = decide(&store, &recipe.invalidate, &changed, &drift, &at_head) {
                    why.get_or_insert(w);
                    continue;
                }
                let pack = git.pack(&store.commit, &[head, base])?;
                if pack.len() > pack_most {
                    why.get_or_insert(format!(
                        "the head and its base differ from the store's commit by {} of objects, over the {} a checkout from a store carries",
                        size(pack.len() as u64),
                        size(pack_most as u64)
                    ));
                    continue;
                }
                return Ok(Lookup::Hit(Box::new(store), pack));
            }
            let why = why.unwrap_or_else(|| "no store fits".into());
            let pack = git.pack(&newest.commit, &[head, base])?;
            Ok(Lookup::Near(Box::new(newest), pack, why))
        })();
        Some(found.unwrap_or_else(Lookup::Miss))
    }

    /// Whether target's repository needs a store built at its default branch's state: Ok with
    /// the store that already matches, or Err with why one is due.
    pub fn due(&self, target: Target, branch: &Branch) -> Result<Store, String> {
        let stores = self.fitting(target);
        if let Some(store) = stores
            .iter()
            .find(|s| s.lockfiles == branch.lockfiles && s.invalidated == branch.invalidated)
        {
            return Ok(store.clone());
        }
        Err(if stores.is_empty() {
            "it has none of its recipe".into()
        } else if stores.iter().any(|s| s.lockfiles == branch.lockfiles) {
            "files the store's invalidate matches changed on the default branch".into()
        } else {
            "the default branch's lockfiles changed".into()
        })
    }
}

/// Unix seconds now.
pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Whether path, which pattern, one of a recipe's lockfile globs, matches, is a lockfile of the
/// recipe's: under no skipped folder ([`crate::skipped_folder`]) but those pattern names.
fn counted(path: &str, pattern: &str) -> bool {
    let named: Vec<&str> = pattern
        .split('/')
        .filter(|p| !p.contains(['*', '?', '[']))
        .collect();
    match path.rsplit_once('/') {
        Some((dir, _)) => dir
            .split('/')
            .all(|d| !crate::skipped_folder(d) || named.contains(&d)),
        None => true,
    }
}

/// lockfiles, a store's as it recorded them, without those its recipe's globs no longer take
/// ([`counted`]), as a store built before the rule recorded them, so they don't make it differ
/// from the default branch or a change's head.
fn counted_only(
    lockfiles: &BTreeMap<String, String>,
    globs: &[String],
) -> BTreeMap<String, String> {
    let globs: Vec<(Regex, &String)> = globs.iter().map(|g| (glob(g), g)).collect();
    lockfiles
        .iter()
        .filter(|(path, _)| {
            globs
                .iter()
                .any(|(g, pattern)| g.is_match(path) && counted(path, pattern))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Ok when this process's user owns folder, else `PermissionDenied` naming the owner.
fn owned(folder: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(folder)?.uid();
    // SAFETY: geteuid takes nothing and can't fail.
    let me = unsafe { libc::geteuid() };
    if owner == me {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "{} belongs to uid {owner}, and only its owner changes the index of stores; uid {me} asks for stores and reports what it uses instead",
            folder.display()
        ),
    ))
}

/// An exclusive flock on folder, waiting for it.
fn lock(folder: &Path) -> std::io::Result<Flock> {
    let file = std::fs::File::open(folder)?;
    loop {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Flock(file));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What a lookup found.
pub enum Lookup {
    /// A store to start from, and the pack its checkouts need.
    Hit(Box<Store>, Vec<u8>),
    /// No store matches, but one of the recipe exists, or, with none of it yet, one of an earlier
    /// recipe of the same image: the newest, the pack of its checkouts, and why none matched. The
    /// work's setup tops it up.
    Near(Box<Store>, Vec<u8>, String),
    /// No store to start from, and why.
    Miss(String),
}

/// The default branch's newest commit and what a store of it would record.
#[derive(Clone, Debug, PartialEq)]
pub struct Branch {
    pub head: String,
    pub lockfiles: BTreeMap<String, String>,
    /// The [`digest`] of the files `invalidate` matches there.
    pub invalidated: String,
}

/// For each changed file and each name the known lockfiles have, the known lockfile of that name
/// nearest above the file (in its folder, else its folder's, up to the repository's top), as a
/// setup installs in the nearest folder with a lockfile.
pub fn nearest<'a>(changed: &[String], known: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
    let names: BTreeSet<&str> = known
        .iter()
        .map(|p| p.rsplit('/').next().unwrap_or(p))
        .collect();
    let mut found = BTreeSet::new();
    for file in changed {
        for name in &names {
            let mut dir = file.rsplit_once('/').map(|(d, _)| d);
            loop {
                let candidate = match dir {
                    Some(d) => format!("{d}/{name}"),
                    None => name.to_string(),
                };
                if let Some(hit) = known.get(candidate.as_str()) {
                    found.insert(*hit);
                    break;
                }
                match dir {
                    Some(d) => dir = d.rsplit_once('/').map(|(d, _)| d),
                    None => break,
                }
            }
        }
    }
    found
}

/// Whether work on a change that touches changed, with at_head its head's lockfiles and drift the
/// files that differ between the store's commit and its head, may start from store: Ok, or why
/// not. A file invalidate matches rules the store out when the change touches it, or when it
/// differs from the store's in the project of a lockfile nearest the change, such as a migration
/// the default branch added after the change branched, which the store's setup applied, in the
/// service the change touches. A file's project is that of the innermost lockfiles above it, so
/// a lockfile at the top of the repository, such as one for its lint tools, holds only the files
/// no other lockfile's folder does.
pub fn decide(
    store: &Store,
    invalidate: &[String],
    changed: &[String],
    drift: &[String],
    at_head: &BTreeMap<String, String>,
) -> Result<(), String> {
    let invalidate: Vec<Regex> = invalidate.iter().map(|g| glob(g)).collect();
    let invalid = |f: &&String| invalidate.iter().any(|g| g.is_match(f));
    if let Some(file) = changed.iter().find(invalid) {
        return Err(format!(
            "{file} changed, which the store's invalidate rules out"
        ));
    }
    let known: BTreeSet<&str> = store
        .lockfiles
        .keys()
        .chain(at_head.keys())
        .map(String::as_str)
        .collect();
    let touched = nearest(changed, &known);
    for lockfile in &touched {
        match (store.lockfiles.get(*lockfile), at_head.get(*lockfile)) {
            (Some(a), Some(b)) if a == b => {}
            (Some(_), Some(_)) => return Err(format!("{lockfile} changed")),
            (None, _) => return Err(format!("{lockfile} is new since the store")),
            (_, None) => return Err(format!("{lockfile} is gone at the head")),
        }
    }
    let folder = |l: &str| {
        l.rsplit_once('/')
            .map_or(String::new(), |(d, _)| d.to_string())
    };
    // The lockfiles of the deepest folder above file that holds any.
    let innermost = |file: &str| -> Vec<&str> {
        let mut best: Option<usize> = None;
        let mut found = Vec::new();
        for l in &known {
            let d = folder(l);
            if !(d.is_empty() || file.starts_with(&format!("{d}/"))) {
                continue;
            }
            let depth = match d.is_empty() {
                true => 0,
                false => d.matches('/').count() + 1,
            };
            match best {
                Some(b) if depth < b => {}
                Some(b) if depth == b => found.push(*l),
                _ => {
                    best = Some(depth);
                    found = vec![*l];
                }
            }
        }
        found
    };
    let under = |file: &str| innermost(file).iter().any(|l| touched.contains(l));
    if let Some(file) = drift.iter().filter(invalid).find(|f| under(f)) {
        return Err(format!(
            "{file} differs between the store's commit and the head, which the store's invalidate rules out"
        ));
    }
    Ok(())
}

/// What eviction keeps for a repository: how many of its stores, and its recipe now.
#[derive(Clone, Debug)]
pub struct Policy {
    pub keep: usize,
    pub recipe: String,
}

impl Policy {
    /// The policy file's store sets, or None when it names no store.
    pub fn of(file: &EnvironmentFile) -> Option<Policy> {
        Some(Policy {
            keep: file.store.as_ref()?.keep,
            recipe: recipe_key(file)?,
        })
    }
}

/// What [`choose`] spares.
#[derive(Clone, Debug, Default)]
pub struct Spared {
    /// The snapshots of stores work uses now.
    pub in_use: BTreeSet<String>,
    /// Repositories whose policy can't be read now, as while someone edits their environment
    /// file: their stores stay until it reads again, though they count against the budget.
    pub unknown: BTreeSet<String>,
    /// How recently, in seconds before now, a store was used for it to stay ([`RECENT_USE`]).
    pub recent: i64,
}

/// The stores to delete, by index in stores: a repository's beyond its keep, least recently used
/// first, and those of an old recipe or a repository with no policy; then, while the rest take
/// more than budget bytes, the least recently used across repositories. Never one spared, nor a
/// repository's last good store ([`last_good`]), which stays until its replacement is recorded.
pub fn choose(
    stores: &[Store],
    policies: &BTreeMap<String, Policy>,
    spared: &Spared,
    budget: u64,
    now: i64,
) -> Vec<usize> {
    let is_spared = |s: &Store| {
        spared.in_use.contains(&s.snapshot)
            || now - s.used() < spared.recent
            || spared.unknown.contains(&s.repo)
    };
    let newest = last_good(stores, policies);
    let mut order: Vec<usize> = (0..stores.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(stores[i].used()));
    let mut doomed = BTreeSet::new();
    let mut kept: BTreeMap<&str, usize> = BTreeMap::new();
    for &i in &order {
        let s = &stores[i];
        let current = policies.get(&s.repo).filter(|p| p.recipe == s.recipe);
        let last = newest.get(s.repo.as_str()) == Some(&i);
        let keep = match current {
            Some(p) => {
                let n = kept.entry(&s.repo).or_default();
                *n += 1;
                *n <= p.keep || last
            }
            None => last,
        };
        if !keep && !is_spared(s) {
            doomed.insert(i);
        }
    }
    let mut total: u64 = (0..stores.len())
        .filter(|i| !doomed.contains(i))
        .map(|i| stores[i].size_bytes)
        .sum();
    for &i in order.iter().rev() {
        if total <= budget {
            break;
        }
        let s = &stores[i];
        if doomed.contains(&i) || is_spared(s) || newest.get(s.repo.as_str()) == Some(&i) {
            continue;
        }
        doomed.insert(i);
        total = total.saturating_sub(s.size_bytes);
    }
    doomed.into_iter().collect()
}

/// Each repository's last good store, by index in stores, which eviction never deletes: its
/// newest of its recipe now, or, while it has none, its newest of an older recipe, until a build of
/// the recipe now is recorded. A changed recipe builds again, and a build can fail; work on the
/// repository meanwhile tops up the store it had, of the same image ([`Index::lookup`]'s near
/// miss), rather than setting up from the image. A repository with no policy has none: its file
/// names no store, so no replacement comes.
pub fn last_good<'a>(
    stores: &'a [Store],
    policies: &BTreeMap<String, Policy>,
) -> BTreeMap<&'a str, usize> {
    let mut newest: BTreeMap<&str, (bool, usize)> = BTreeMap::new();
    for (i, s) in stores.iter().enumerate() {
        let Some(policy) = policies.get(&s.repo) else {
            continue;
        };
        let current = policy.recipe == s.recipe;
        let better = newest
            .get(s.repo.as_str())
            .is_none_or(|&(was, j)| (current, s.built_at) > (was, stores[j].built_at));
        if better {
            newest.insert(&s.repo, (current, i));
        }
    }
    newest.into_iter().map(|(repo, (_, i))| (repo, i)).collect()
}

/// git on a product's clone of the repository, a blob-less one or not.
#[derive(Clone, Debug)]
pub struct Git {
    clone: PathBuf,
    limit: Duration,
    stop: fn() -> bool,
}

impl Git {
    /// git in clone, each command within [`GIT_LIMIT`].
    pub fn new(clone: impl Into<PathBuf>) -> Git {
        Git {
            clone: clone.into(),
            limit: GIT_LIMIT,
            stop: || false,
        }
    }

    /// Each command within limit.
    pub fn limit(mut self, limit: Duration) -> Git {
        self.limit = limit;
        self
    }

    /// Ends a running command, which then fails with "stopped", once stop says to, such as when
    /// the product is asked to stop.
    pub fn stop_when(mut self, stop: fn() -> bool) -> Git {
        self.stop = stop;
        self
    }

    /// git in the clone, with no pager, no prompt, and none of the caller's variables that point
    /// git elsewhere.
    fn command(&self) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&self.clone)
            .arg("--no-pager")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_EXTERNAL_DIFF")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        command
    }

    /// Runs git with args, input on its standard input, within the limit, and returns its output,
    /// or why it failed: its last line on standard error, the limit, or a stop.
    pub fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
        self.run_with(args, input, &[])
    }

    fn run_with(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        env: &[(&str, &str)],
    ) -> Result<Vec<u8>, String> {
        let what = args
            .iter()
            .find(|a| !a.starts_with('-') && !a.contains('='))
            .copied()
            .unwrap_or("");
        let mut command = self.command();
        command
            .args(args)
            .envs(env.iter().copied())
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command
            .spawn_locked()
            .map_err(|e| format!("git didn't start: {e}"))?;
        let writer = input.map(|bytes| {
            let mut stdin = child.stdin.take().expect("piped");
            let bytes = bytes.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            })
        });
        let reader = |mut from: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = from.read_to_end(&mut bytes);
                bytes
            })
        };
        let out = reader(Box::new(child.stdout.take().expect("piped")));
        let err = reader(Box::new(child.stderr.take().expect("piped")));
        let deadline = Instant::now() + self.limit;
        let ended = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if (self.stop)() => break Err("stopped".to_string()),
                Ok(None) if Instant::now() >= deadline => {
                    break Err(format!(
                        "git {what} ran over {} minutes",
                        self.limit.as_secs().div_ceil(60)
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => break Err(format!("git {what} couldn't be waited for: {e}")),
            }
        };
        if ended.is_err() {
            // SAFETY: killpg with the unreaped child's own group id, which process_group(0) made.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait();
        }
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        let out = out.join().unwrap_or_default();
        let err = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
        match ended? {
            status if status.success() => Ok(out),
            _ => Err(format!(
                "git {what} failed: {}",
                err.lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("it said nothing")
                    .trim()
            )),
        }
    }

    /// The lockfiles commit holds that one of globs matches, each with its git blob ID, but none
    /// under a folder that holds no project of the repository's own ([`crate::skipped_folder`]:
    /// vendored, test fixtures, test data, examples) that the glob it matches doesn't name, so
    /// `**/uv.lock` takes no fixture's `uv.lock`, while `examples/app/uv.lock` takes that one.
    pub fn lockfiles_at(
        &self,
        commit: &str,
        globs: &[String],
    ) -> Result<BTreeMap<String, String>, String> {
        self.matching_at(commit, globs, true)
    }

    /// The files commit holds that one of globs matches, each with its git blob ID, which git
    /// reads from the commit's folders alone, so a blob-less clone needs no file's contents; with
    /// projects, only the lockfiles [`Git::lockfiles_at`] takes.
    fn matching_at(
        &self,
        commit: &str,
        globs: &[String],
        projects: bool,
    ) -> Result<BTreeMap<String, String>, String> {
        let globs: Vec<(Regex, &String)> = globs.iter().map(|g| (glob(g), g)).collect();
        let listed = self.run(&["ls-tree", "-r", "-z", "--full-tree", commit], None)?;
        Ok(listed
            .split(|&b| b == 0)
            .filter_map(|entry| {
                let entry = std::str::from_utf8(entry).ok()?;
                let (meta, path) = entry.split_once('\t')?;
                let mut meta = meta.split(' ');
                let (_, kind, oid) = (meta.next()?, meta.next()?, meta.next()?);
                let taken = globs
                    .iter()
                    .any(|(g, pattern)| g.is_match(path) && (!projects || counted(path, pattern)));
                (kind == "blob" && taken).then(|| (path.to_string(), oid.to_string()))
            })
            .collect())
    }

    /// The files that differ between base and head, a renamed file under both names.
    pub fn changed_between(&self, base: &str, head: &str) -> Result<Vec<String>, String> {
        let listed = self.run(
            &["diff", "--name-only", "-z", "--no-renames", base, head],
            None,
        )?;
        Ok(listed
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect())
    }

    /// The object IDs commits hold, their folders and files, without their history, listing a
    /// file whose contents the clone lacks without fetching it.
    fn objects(&self, commits: &[&str]) -> Result<BTreeSet<String>, String> {
        let mut args = vec!["rev-list", "--objects", "--no-walk", "--missing=allow-any"];
        args.extend(commits.iter().copied());
        let listed = self.run(&args, None)?;
        Ok(String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|l| l.split(' ').next())
            .filter(|oid| !oid.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// A pack of the objects commits hold that commit, a store's, lacks: with it, a store's
    /// shallow repository of commit checks each of them out (`crate::prepare::Layout::checkout`).
    /// Empty when it needs none. The file contents a blob-less clone lacks come first, in one
    /// fetch per commit.
    pub fn pack(&self, commit: &str, commits: &[&str]) -> Result<Vec<u8>, String> {
        for c in commits {
            self.fetch_contents(c)?;
        }
        let have = self.objects(&[commit])?;
        let wanted: Vec<String> = self
            .objects(commits)?
            .into_iter()
            .filter(|oid| !have.contains(oid))
            .collect();
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let list = wanted.join("\n") + "\n";
        self.run(&["pack-objects", "--stdout", "-q"], Some(list.as_bytes()))
    }

    /// The default branch's newest commit on origin, fetched when the clone lacks it.
    pub fn default_head(&self) -> Result<String, String> {
        let listed = self.run(&["ls-remote", "origin", "HEAD"], None)?;
        let head = String::from_utf8_lossy(&listed)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string();
        if head.is_empty() {
            return Err("origin names no default branch".into());
        }
        let commit = format!("{head}^{{commit}}");
        let known = self
            .run_with(
                &["cat-file", "-e", &commit],
                None,
                &[("GIT_NO_LAZY_FETCH", "1")],
            )
            .is_ok();
        if !known {
            self.run(&fetch_args(false, &["origin", &head]), None)?;
        }
        Ok(head)
    }

    /// The default branch's newest commit, with the lockfiles and the digest of the files
    /// `invalidate` matches there, for file's recipe; None when it names no store.
    pub fn branch(&self, file: &EnvironmentFile) -> Option<Result<Branch, String>> {
        let recipe = file.store.as_ref()?;
        Some((|| {
            let head = self.default_head()?;
            let lockfiles = self.lockfiles_at(&head, &recipe.lockfiles)?;
            let invalidated = digest(&self.matching_at(&head, &recipe.invalidate, false)?);
            Ok(Branch {
                head,
                lockfiles,
                invalidated,
            })
        })())
    }

    /// Fetches the file contents commit holds that the clone lacks, in one fetch, so a shallow
    /// repository of commit can be made from it.
    pub fn fetch_contents(&self, commit: &str) -> Result<(), String> {
        let listed = self.run_with(
            &[
                "rev-list",
                "--objects",
                "--no-walk",
                "--missing=print",
                commit,
            ],
            None,
            &[("GIT_NO_LAZY_FETCH", "1")],
        )?;
        let missing: Vec<String> = String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|l| l.strip_prefix('?'))
            .map(str::to_string)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let list = missing.join("\n") + "\n";
        self.run(
            &fetch_args(true, &["--stdin", "origin"]),
            Some(list.as_bytes()),
        )
        .map(|_| ())
    }

    /// A tar of a shallow git repository holding commits, each at a depth of 1, as
    /// `<checkout>/.git`, with the first checked out branch `shallow-0`, made from the clone in
    /// a folder under scratch, which is removed after: what an environment checks the commits out
    /// from ([`crate::prepare::Layout::first_checkout`]), since a git bundle can't hold commits
    /// without their history, which a blob-less clone lacks. The clone must hold the commits'
    /// contents ([`Git::fetch_contents`]).
    pub fn shallow(
        &self,
        commits: &[&str],
        scratch: &Path,
        checkout: &str,
    ) -> Result<Vec<u8>, String> {
        let repo = scratch.join("shallow-repo");
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(scratch)
            .map_err(|e| format!("couldn't make {}: {e}", scratch.display()))?;
        let made = (|| {
            let repo_text = repo.display().to_string();
            let git = |args: &[&str]| -> Result<(), String> {
                let out = Command::new("git")
                    .args(args)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .stdin(Stdio::null())
                    .output_locked()
                    .map_err(|e| format!("git didn't start: {e}"))?;
                match out.status.success() {
                    true => Ok(()),
                    false => Err(format!(
                        "git {} failed: {}",
                        args.join(" "),
                        String::from_utf8_lossy(&out.stderr).trim()
                    )),
                }
            };
            git(&["init", "--quiet", "--template=", &repo_text])?;
            // Protocol v2 fetches a commit by its ID.
            let source = format!("file://{}", self.clone.display());
            let refs: Vec<String> = commits
                .iter()
                .enumerate()
                .map(|(n, c)| format!("{c}:refs/heads/shallow-{n}"))
                .collect();
            let mut fetch = vec![
                "-C",
                &repo_text,
                "-c",
                "protocol.version=2",
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=1",
                &source,
            ];
            fetch.extend(refs.iter().map(String::as_str));
            git(&fetch)?;
            git(&[
                "-C",
                &repo_text,
                "symbolic-ref",
                "HEAD",
                "refs/heads/shallow-0",
            ])?;
            let mut tar = tar::Builder::new(Vec::new());
            tar.follow_symlinks(false);
            tar.append_dir_all(format!("{checkout}/.git"), repo.join(".git"))
                .and_then(|()| tar.into_inner())
                .map_err(|e| format!("couldn't make the repository's tar: {e}"))
        })();
        let _ = std::fs::remove_dir_all(&repo);
        made
    }
}

/// A quiet blob-less fetch's arguments, with rest after them; only_named fetches only the objects
/// named, without negotiating history.
fn fetch_args<'a>(only_named: bool, rest: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![];
    if only_named {
        args.extend(["-c", "fetch.negotiationAlgorithm=noop"]);
    }
    args.extend([
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--no-auto-gc",
        "--filter=blob:none",
    ]);
    args.extend(rest);
    args
}

/// How a store's last build of a repository ended, as the product recorded it, for
/// [`Index::sync`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LastBuild {
    /// The recipe ([`recipe_key`]), the lockfiles' [`digest`], and the invalidated digest it built.
    pub recipe: String,
    pub lockfiles: String,
    pub invalidated: String,
    pub ok: bool,
    /// When it ended, in Unix seconds; None while it runs.
    pub ended_at: Option<i64>,
    pub error: String,
}

/// What [`Index::sync`] says of a repository.
#[derive(Clone, Debug, PartialEq)]
pub enum Due {
    /// A store matches the default branch.
    Fits(Box<Store>),
    /// The last build of the same state failed less than the retry time ago, with why.
    Failed(String),
    /// A build is due, and why.
    Build(String),
}

impl Index {
    /// Whether to build target's store at the default branch's state: a build of a state whose
    /// last build failed waits retry_after seconds since it ended. last is the last build that
    /// ended; whether one runs now is the product's to know, such as by a lock the build holds,
    /// and a running one is no reason to build.
    pub fn sync(
        &self,
        target: Target,
        branch: &Branch,
        last: Option<&LastBuild>,
        now: i64,
        retry_after: i64,
    ) -> Due {
        let why = match self.due(target, branch) {
            Ok(store) => return Due::Fits(Box::new(store)),
            Err(why) => why,
        };
        let same = |l: &&LastBuild| {
            !l.ok
                && Some(l.recipe.as_str()) == recipe_key(target.file).as_deref()
                && l.lockfiles == digest(&branch.lockfiles)
                && l.invalidated == branch.invalidated
                && l.ended_at.is_some_and(|t| now - t < retry_after)
        };
        match last.filter(same) {
            Some(last) => Due::Failed(last.error.clone()),
            None => Due::Build(why),
        }
    }
}

/// What a store's build is given ([`build`]).
pub struct Build<'a> {
    /// Where the work's change files are checked out and its archives kept.
    pub layout: &'a crate::prepare::Layout,
    /// The folder, a plain name under the root, the repository's tar goes in, in parts.
    pub parts: &'a str,
    /// A folder on the product's machine for the shallow repository.
    pub scratch: &'a Path,
    /// The setup environment's idempotency key, lifetime, and deadline.
    pub key: String,
    pub lifetime: Duration,
    pub deadline: Instant,
    /// How long the checkout may take.
    pub checkout_limit: Duration,
    /// The file the setup's steps write the settings later steps need to
    /// ([`crate::Context::settings_file`]).
    pub settings_file: Option<&'a str>,
    pub mint: &'a dyn Fn() -> crate::Minted,
    pub noted: &'a dyn Fn(&str),
    pub logged: &'a dyn Fn(&str),
}

/// Why a store's build, or a top-up of one ([`crate::shared::top_up`]), failed.
#[derive(Debug)]
pub enum BuildFailed {
    /// The environment file names no store, or no setup for it, git failed, or the store's
    /// layout or the runner's root doesn't fit.
    Before(String),
    /// The setup environment failed.
    Run(crate::runner::Failure),
    /// The index couldn't record the store.
    Index(std::io::Error),
}

impl std::fmt::Display for BuildFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildFailed::Before(why) => write!(f, "{why}"),
            BuildFailed::Run(failure) => write!(f, "{failure}"),
            BuildFailed::Index(e) => write!(f, "couldn't record the store in the index: {e}"),
        }
    }
}

/// Builds a store of repo, from the runner's environment file, at the default branch's state
/// branch, which git, a clone of repo, holds, and records it in index: a setup environment from
/// the image gets the branch's head checked out at the layout's checkout, from a shallow
/// repository put in parts, runs the store's setup ([`EnvironmentFile::store_setup`]) with every
/// project (as [`crate::Changes::Everything`]) and [`VARIABLE`] set to 1, with the recipe's own
/// `variable` if it names one, prunes and archives the
/// recipe's folders, and is measured and snapshotted (the runner's
/// [`crate::runner::Runner::prepare`]). The store's setup output is what the setup printed,
/// empty for nothing.
pub fn build(
    runner: &crate::runner::Runner,
    index: &Index,
    repo: &str,
    git: &Git,
    branch: &Branch,
    build: Build,
) -> Result<Store, BuildFailed> {
    use crate::runner::{Checkout, Command as Run, Prepare, Put};
    let file = runner.file();
    let (Some(recipe), Some(key)) = (file.store.as_ref(), recipe_key(file)) else {
        return Err(BuildFailed::Before(
            "its environment file names no store".into(),
        ));
    };
    let Some(setup) = file.store_setup() else {
        return Err(BuildFailed::Before(
            "its environment file's store names no setup, and the file none either".into(),
        ));
    };
    git.fetch_contents(&branch.head)
        .map_err(BuildFailed::Before)?;
    let checkout = build.layout.checkout_name();
    let tar = git
        .shallow(&[&branch.head], build.scratch, checkout)
        .map_err(BuildFailed::Before)?;
    let command = build
        .layout
        .first_checkout(build.parts)
        .map_err(|e| BuildFailed::Before(e.to_string()))?;
    let mut context = crate::Context::new(checkout, runner.root())
        .map_err(|e| BuildFailed::Before(e.to_string()))?;
    if let Some(settings) = build.settings_file {
        context = context
            .settings_file(settings)
            .map_err(|e| BuildFailed::Before(e.to_string()))?;
    }
    let context = context
        .changes(crate::Changes::Everything)
        .secrets(file.secret_names());
    let mut script = setup.script(&context);
    for variable in recipe.variable.iter().map(String::as_str).chain([VARIABLE]) {
        script = format!("{variable}=1; export {variable}\n{script}");
    }
    let mut after = Vec::new();
    if !recipe.archive.is_empty() {
        if recipe.prune {
            after.push((
                Run::sh(crate::prepare::PRUNE, recipe.archive.clone()),
                "prune the store's folders".to_string(),
                false,
            ));
        }
        after.push((
            Run::sh(&build.layout.archive(), recipe.archive.clone()),
            "archive the store's folders".to_string(),
            true,
        ));
    }
    let made = runner
        .prepare(Prepare {
            from: None,
            key: build.key,
            lifetime: build.lifetime,
            deadline: build.deadline,
            puts: vec![Put {
                at: format!("{}/{}", runner.root().trim_end_matches('/'), build.parts),
                bytes: tar,
                doing: "put the repository".into(),
            }],
            checkout: Some(Checkout {
                command: Run::sh(&command, [branch.head.as_str(), ""]),
                doing: "check out the store's commit".into(),
                limit: build.checkout_limit,
            }),
            setup: Some((script, build.mint)),
            after,
            measure: true,
            noted: build.noted,
            logged: build.logged,
        })
        .map_err(BuildFailed::Run)?;
    let now = now();
    let store = Store {
        repo: repo.to_string(),
        provider: runner.name().to_string(),
        recipe: key,
        commit: branch.head.clone(),
        lockfiles: branch.lockfiles.clone(),
        invalidated: branch.invalidated.clone(),
        snapshot: made.snapshot.0,
        path: made.path,
        image: file.image.clone(),
        size_bytes: made.bytes.unwrap_or_default(),
        built_at: now,
        last_used_at: now,
        setup_output: made.shown,
        archives: Some(build.layout.archives().to_string()),
        settings_file: build.settings_file.map(str::to_string),
    };
    index
        .change(|stores| stores.push(store.clone()))
        .map_err(BuildFailed::Index)?;
    Ok(store)
}

/// A snapshot a product keeps besides its stores, which shares the provider's room with them,
/// such as one its work keeps for later: [`make_room`] and [`evict`] delete these too.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub provider: String,
    /// The snapshot's ID on its provider.
    pub snapshot: String,
    /// Its size, when measured; the largest known counts for it otherwise.
    pub bytes: Option<u64>,
    /// When it was last used, in Unix seconds.
    pub used: i64,
    /// Whether work uses it now, which spares it.
    pub in_use: bool,
    /// Whether it counts against the budget: one that goes on its own soon, such as the snapshot
    /// of work running now, counts nothing.
    pub counts: bool,
}

impl Kept {
    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider, "snapshot": self.snapshot, "bytes": self.bytes,
            "used": self.used, "in_use": self.in_use, "counts": self.counts,
        })
    }

    pub fn from_json(v: &Value) -> Option<Kept> {
        Some(Kept {
            provider: v["provider"].as_str()?.to_string(),
            snapshot: v["snapshot"].as_str()?.to_string(),
            bytes: v["bytes"].as_u64(),
            used: v["used"].as_i64().unwrap_or_default(),
            in_use: v["in_use"].as_bool().unwrap_or(true),
            counts: v["counts"].as_bool().unwrap_or(true),
        })
    }
}

/// What [`make_room`] and [`evict`] ask the product to delete: a store, or a kept snapshot, by
/// index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doomed {
    Store(usize),
    Kept(usize),
}

/// The size counted for a snapshot whose size wasn't measured: the largest known, a store's or
/// a kept one's, or 0 with none.
pub fn largest(stores: &[Store], kept: &[Kept]) -> u64 {
    (stores.iter().map(|s| s.size_bytes))
        .chain(kept.iter().filter_map(|k| k.bytes))
        .max()
        .unwrap_or_default()
}

/// Makes room for a snapshot of about needed bytes (without needed, the largest known) on
/// provider, which had none: has delete remove, until they free needed bytes, stores there past
/// their repository's newest, least recently used first, never one spared; then kept snapshots
/// there that nothing uses, in the order given. delete says whether it deleted it. Returns how
/// many delete was asked for.
pub fn make_room(
    stores: &[Store],
    kept: &[Kept],
    provider: &str,
    needed: Option<u64>,
    spared: &Spared,
    now: i64,
    delete: &mut dyn FnMut(Doomed) -> bool,
) -> usize {
    let needed = needed.unwrap_or_else(|| largest(stores, kept)).max(1);
    let mut newest: BTreeMap<&str, &Store> = BTreeMap::new();
    for s in stores.iter().filter(|s| s.provider == provider) {
        if newest
            .get(s.repo.as_str())
            .is_none_or(|n| n.built_at < s.built_at)
        {
            newest.insert(&s.repo, s);
        }
    }
    let mut old: Vec<usize> = (0..stores.len())
        .filter(|&i| {
            let s = &stores[i];
            s.provider == provider
                && !spared.in_use.contains(&s.snapshot)
                && now - s.used() >= spared.recent
                && newest.get(s.repo.as_str()).map(|n| &n.snapshot) != Some(&s.snapshot)
        })
        .collect();
    old.sort_by_key(|&i| stores[i].used());
    let (mut freed, mut asked) = (0u64, 0);
    for i in old {
        if freed >= needed {
            break;
        }
        asked += 1;
        if delete(Doomed::Store(i)) {
            freed += stores[i].size_bytes.max(1);
        }
    }
    for (i, k) in kept.iter().enumerate() {
        if freed >= needed {
            break;
        }
        if k.provider != provider || k.in_use {
            continue;
        }
        asked += 1;
        if delete(Doomed::Kept(i)) {
            freed += k.bytes.unwrap_or(needed).max(1);
        }
    }
    asked
}

/// Evicts ([`choose`]) the stores past each repository's policy and, while the rest and the
/// kept snapshots that count take more than budget bytes, the least recently used across
/// repositories; then, while still over, kept snapshots that count and nothing uses, in the
/// order given.
/// delete deletes each and says whether it did.
pub fn evict(
    stores: &[Store],
    kept: &[Kept],
    policies: &BTreeMap<String, Policy>,
    spared: &Spared,
    budget: u64,
    now: i64,
    delete: &mut dyn FnMut(Doomed) -> bool,
) {
    let estimate = largest(stores, kept);
    let in_kept: u64 = kept
        .iter()
        .filter(|k| k.counts)
        .map(|k| k.bytes.unwrap_or(estimate))
        .sum();
    let doomed = choose(
        stores,
        policies,
        spared,
        budget.saturating_sub(in_kept),
        now,
    );
    for &i in &doomed {
        delete(Doomed::Store(i));
    }
    let mut total = in_kept
        + (0..stores.len())
            .filter(|i| !doomed.contains(i))
            .map(|i| stores[i].size_bytes)
            .sum::<u64>();
    for (i, k) in kept.iter().enumerate() {
        if total <= budget {
            break;
        }
        if k.in_use || !k.counts {
            continue;
        }
        if delete(Doomed::Kept(i)) {
            total = total.saturating_sub(k.bytes.unwrap_or(estimate));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::Format;

    fn store(lockfiles: &[(&str, &str)]) -> Store {
        Store {
            repo: "o/r".into(),
            provider: "p".into(),
            recipe: "k".into(),
            commit: "x".into(),
            lockfiles: lockfiles
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            invalidated: String::new(),
            snapshot: "s".into(),
            path: String::new(),
            image: "i".into(),
            size_bytes: 0,
            built_at: 0,
            last_used_at: 0,
            setup_output: String::new(),
            archives: None,
            settings_file: None,
        }
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn files(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn globs_match_whole_paths() {
        assert!(glob("services/*/go.sum").is_match("services/a/go.sum"));
        assert!(!glob("services/*/go.sum").is_match("services/a/b/go.sum"));
        assert!(glob("**/go.sum").is_match("go.sum"));
        assert!(glob("**/go.sum").is_match("a/b/go.sum"));
        assert!(glob("db/**").is_match("db/m/1.sql"));
        assert!(!glob("a.lock").is_match("xa.lock"));
        assert!(glob("a?.lock").is_match("ab.lock"));
    }

    #[test]
    fn a_recipe_key_hashes_the_image_setup_lockfiles_and_archives() {
        let key =
            |text: &str| recipe_key(&EnvironmentFile::parse(text, &Format::default()).unwrap());
        assert_eq!(key(r#"{"image": "i"}"#), None);
        // A string setup hashes as the products that shipped stores before this crate hashed it,
        // so their stores keep fitting.
        assert_eq!(
            key(r#"{"image": "i", "setup": "make", "store": {"lockfiles": ["a.lock"]}}"#).unwrap(),
            hex(&Sha256::digest(br#"["i","make",["a.lock"]]"#)[..8])
        );
        let a = key(
            r#"{"image": "i", "setup": {"steps": [{"uses": "go"}]}, "store": {"lockfiles": ["a"]}}"#,
        );
        let b = key(
            r#"{"image": "i", "setup": {"steps": [{"uses": "go", "where": "changed", "timeout": 900}]}, "store": {"lockfiles": ["a"]}}"#,
        );
        assert_eq!(a, b);
        let c = key(
            r#"{"image": "i", "setup": {"steps": [{"uses": "go", "where": "all"}]}, "store": {"lockfiles": ["a"]}}"#,
        );
        assert_ne!(a, c);
        let archived = key(
            r#"{"image": "i", "setup": "make", "store": {"lockfiles": ["a.lock"], "archive": [".cache"]}}"#,
        );
        let pruned = key(
            r#"{"image": "i", "setup": "make", "store": {"lockfiles": ["a.lock"], "archive": [".cache"], "prune": true}}"#,
        );
        assert_ne!(archived, pruned);
    }

    #[test]
    fn the_nearest_lockfile_of_each_name_above_a_changed_file_counts() {
        let known: BTreeSet<&str> = [
            "go.sum",
            "services/a/go.sum",
            "app/bun.lock",
            "app/web/bun.lock",
        ]
        .into_iter()
        .collect();
        let found = nearest(&files(&["services/a/x/y.go", "app/web/src/a.ts"]), &known);
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            ["app/web/bun.lock", "go.sum", "services/a/go.sum"]
        );
        let found = nearest(&files(&["README.md"]), &known);
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["go.sum"]);
        let found = nearest(&files(&["app/bun.lock"]), &known);
        assert!(found.contains("app/bun.lock"));
    }

    #[test]
    fn work_starts_from_a_store_while_the_lockfiles_nearest_its_changes_match() {
        let s = store(&[("app/bun.lock", "1"), ("svc/go.sum", "2")]);
        let head = map(&[("app/bun.lock", "1"), ("svc/go.sum", "3")]);
        // The change touches the app only: svc's go.sum differs, but nothing it touches is under it.
        assert_eq!(decide(&s, &[], &files(&["app/a.ts"]), &[], &head), Ok(()));
        assert_eq!(
            decide(&s, &[], &files(&["svc/main.go"]), &[], &head),
            Err("svc/go.sum changed".into())
        );
        assert_eq!(
            decide(
                &s,
                &[],
                &files(&["app/bun.lock"]),
                &[],
                &map(&[("app/bun.lock", "9")])
            ),
            Err("app/bun.lock changed".into())
        );
        let new = map(&[
            ("app/bun.lock", "1"),
            ("svc/go.sum", "2"),
            ("new/go.sum", "4"),
        ]);
        assert_eq!(
            decide(&s, &[], &files(&["new/x.go"]), &[], &new),
            Err("new/go.sum is new since the store".into())
        );
        assert_eq!(
            decide(
                &s,
                &["svc/migrations/**".into()],
                &files(&["svc/migrations/1.sql"]),
                &[],
                &head
            ),
            Err("svc/migrations/1.sql changed, which the store's invalidate rules out".into())
        );
        // A migration the default branch added since the change branched, which the store
        // applied, rules the store out for a change in its service, but not for one elsewhere.
        let same = map(&[("app/bun.lock", "1"), ("svc/go.sum", "2")]);
        let invalidate = ["svc/migrations/**".to_string()];
        let drift = files(&["svc/migrations/2.sql", "svc/x.go"]);
        assert_eq!(
            decide(&s, &invalidate, &files(&["svc/x.go"]), &drift, &same),
            Err("svc/migrations/2.sql differs between the store's commit and the head, which the store's invalidate rules out".into())
        );
        assert_eq!(
            decide(&s, &invalidate, &files(&["app/a.ts"]), &drift, &same),
            Ok(())
        );
        // A lockfile at the top, for the repository's tools, is nearest a change outside both
        // projects, but the migration is svc's, whose go.sum is the innermost above it.
        let s = store(&[
            ("bun.lock", "0"),
            ("app/bun.lock", "1"),
            ("svc/go.sum", "2"),
        ]);
        let same = map(&[
            ("bun.lock", "0"),
            ("app/bun.lock", "1"),
            ("svc/go.sum", "2"),
        ]);
        assert_eq!(
            decide(&s, &invalidate, &files(&["docs/a.ts"]), &drift, &same),
            Ok(())
        );
        assert!(decide(&s, &invalidate, &files(&["svc/x.go"]), &drift, &same).is_err());
        // A migration in no project of its own is the top lockfile's.
        let drift = files(&["db/2.sql"]);
        assert!(
            decide(
                &s,
                &["db/**".to_string()],
                &files(&["docs/a.ts"]),
                &drift,
                &same
            )
            .is_err()
        );
    }

    fn sized(repo: &str, recipe: &str, snapshot: &str, built: i64, used: i64, size: u64) -> Store {
        Store {
            repo: repo.into(),
            recipe: recipe.into(),
            snapshot: snapshot.into(),
            built_at: built,
            last_used_at: used,
            size_bytes: size,
            ..store(&[])
        }
    }

    #[test]
    fn eviction_keeps_the_most_recently_used_per_repository_and_spares_those_in_use() {
        let now = 1_000_000;
        let day = 86400;
        let stores = vec![
            sized("a", "k", "a1", now - 9 * day, now - 9 * day, 1),
            sized("a", "k", "a2", now - 5 * day, now - day, 1),
            sized("a", "k", "a3", now - 2 * day, now - 2 * day, 1),
            sized("a", "old", "a4", now - 20 * day, now - 20 * day, 1),
            sized("gone", "k", "g1", now - 3 * day, now - 3 * day, 1),
            sized("a", "k", "a5", now - 30 * day, now - 60, 1),
        ];
        let policies = BTreeMap::from([(
            "a".to_string(),
            Policy {
                keep: 2,
                recipe: "k".into(),
            },
        )]);
        let picked = |in_use: &[&str], budget: u64| -> Vec<&str> {
            let spared = Spared {
                in_use: in_use.iter().map(|s| s.to_string()).collect(),
                unknown: BTreeSet::new(),
                recent: RECENT_USE,
            };
            choose(&stores, &policies, &spared, budget, now)
                .into_iter()
                .map(|i| stores[i].snapshot.as_str())
                .collect()
        };
        // a5 was used a minute ago, so it and a2 are the two most recent; a3 is a's newest.
        assert_eq!(picked(&[], 100), ["a1", "a4", "g1"]);
        assert_eq!(picked(&["a1", "g1"], 100), ["a4"]);
        // Over the budget, the least recently used go too, but never a repository's newest or
        // one just used.
        assert_eq!(picked(&[], 1), ["a1", "a2", "a4", "g1"]);
        // A repository whose environment file can't be read keeps its stores, which still count
        // against the budget, so another repository's go instead.
        let spared = Spared {
            unknown: BTreeSet::from(["gone".to_string()]),
            recent: RECENT_USE,
            ..Spared::default()
        };
        let kept = |budget: u64| -> Vec<&str> {
            choose(&stores, &policies, &spared, budget, now)
                .into_iter()
                .map(|i| stores[i].snapshot.as_str())
                .collect()
        };
        assert_eq!(kept(100), ["a1", "a4"]);
        assert_eq!(kept(3), ["a1", "a2", "a4"]);
    }

    #[test]
    fn a_changed_recipe_keeps_the_last_good_store_until_a_store_of_the_new_one_is_recorded() {
        let now = 1_000_000;
        let day = 86400;
        // The recipe changed to "new": a build of it started, and may fail.
        let mut stores = vec![
            sized("a", "old", "a1", now - 3 * day, now - 3 * day, 5),
            sized("a", "old", "a2", now - 2 * day, now - 2 * day, 5),
            sized("b", "k", "b1", now - 4 * day, now - 4 * day, 5),
        ];
        let policies = BTreeMap::from([
            (
                "a".to_string(),
                Policy {
                    keep: 2,
                    recipe: "new".into(),
                },
            ),
            (
                "b".to_string(),
                Policy {
                    keep: 2,
                    recipe: "k".into(),
                },
            ),
        ]);
        let spared = Spared {
            recent: RECENT_USE,
            ..Spared::default()
        };
        let picked = |stores: &[Store], budget: u64| -> Vec<String> {
            choose(stores, &policies, &spared, budget, now)
                .into_iter()
                .map(|i| stores[i].snapshot.clone())
                .collect()
        };
        // The older one of the old recipe goes; the newest stays, however small the budget.
        assert_eq!(picked(&stores, 100), ["a1"]);
        assert_eq!(picked(&stores, 0), ["a1"]);
        assert_eq!(last_good(&stores, &policies).get("a"), Some(&1));
        // Once a store of the new recipe is recorded, it is the last good one, and the old go.
        stores.push(sized("a", "new", "a3", now - day, now - day, 5));
        assert_eq!(picked(&stores, 100), ["a1", "a2"]);
        assert_eq!(last_good(&stores, &policies).get("a"), Some(&3));
        // A store of the recipe now counts as good even when an older recipe's was built later.
        stores[3].built_at = now - 5 * day;
        assert_eq!(last_good(&stores, &policies).get("a"), Some(&3));
        assert_eq!(picked(&stores, 100), ["a1", "a2"]);
    }

    #[test]
    fn the_index_round_trips_and_marks_use() {
        let dir = std::env::temp_dir().join(format!("eevee-env-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = Index::new(dir.join("stores").join("index.json"));
        assert!(index.read().is_empty());
        let s = Store {
            snapshot: "snap-1".into(),
            built_at: 5,
            ..store(&[("go.sum", "abc")])
        };
        index.change(|stores| stores.push(s.clone())).unwrap();
        assert_eq!(index.read(), vec![s.clone()]);
        index.mark_used("snap-1", 99).unwrap();
        assert_eq!(index.read()[0].last_used_at, 99);
        assert!(index.exists("snap-1") && !index.exists("snap-2"));
        let written: Value = serde_json::from_slice(&std::fs::read(index.path()).unwrap()).unwrap();
        assert_eq!(written["format"], 1);
        // An entry it can't read stays; an index it can't read isn't written over.
        let odd = json!({"repo": "o/r", "built_at": "soon"});
        let text = json!({"format": 1, "stores": [s.to_json(), odd.clone()]}).to_string();
        std::fs::write(index.path(), text).unwrap();
        index.mark_used("snap-1", 100).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(index.path()).unwrap()).unwrap();
        assert_eq!(written["stores"][1], odd);
        assert_eq!(index.read()[0].last_used_at, 100);
        for broken in [
            "{\"format\": 1, \"stores\": [",
            "{\"format\": 2, \"stores\": []}",
        ] {
            std::fs::write(index.path(), broken).unwrap();
            let e = index.mark_used("snap-1", 101).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read_to_string(index.path()).unwrap(), broken);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn kept(provider: &str, bytes: Option<u64>, in_use: bool, counts: bool) -> Kept {
        Kept {
            provider: provider.into(),
            snapshot: String::new(),
            bytes,
            used: 0,
            in_use,
            counts,
        }
    }

    #[test]
    fn making_room_deletes_old_stores_then_kept_snapshots_until_enough_is_freed() {
        let now = 1_000_000;
        let day = 86400;
        let stores = vec![
            sized("a", "k", "a-new", now - day, now - day, 10),
            sized("a", "k", "a-old", now - 5 * day, now - 5 * day, 10),
            sized("a", "k", "a-older", now - 9 * day, now - 9 * day, 10),
            sized("a", "k", "a-used", now - 8 * day, now - 60, 10),
        ];
        let others = vec![
            kept("p", Some(5), false, true),
            kept("p", Some(5), true, true),
            kept("q", Some(5), false, true),
            kept("p", None, false, true),
        ];
        let spared = Spared {
            recent: RECENT_USE,
            ..Spared::default()
        };
        let run = |needed: Option<u64>, failing: &[Doomed]| {
            let mut asked = vec![];
            make_room(&stores, &others, "p", needed, &spared, now, &mut |d| {
                asked.push(d);
                !failing.contains(&d)
            });
            asked
        };
        // The oldest first, never the newest or one just used; 10 bytes is enough.
        assert_eq!(run(Some(10), &[]), [Doomed::Store(2)]);
        // A failed delete frees nothing, so the next goes too, then kept snapshots on the same
        // provider that nothing uses, one of unknown size counting as all that is needed.
        assert_eq!(
            run(Some(25), &[Doomed::Store(2)]),
            [
                Doomed::Store(2),
                Doomed::Store(1),
                Doomed::Kept(0),
                Doomed::Kept(3)
            ]
        );
        // Without needed, the largest snapshot known.
        assert_eq!(run(None, &[]), [Doomed::Store(2)]);
    }

    #[test]
    fn eviction_counts_kept_snapshots_against_the_budget_and_deletes_them_last() {
        let now = 1_000_000;
        let day = 86400;
        let stores = vec![
            sized("a", "k", "a1", now - 2 * day, now - 2 * day, 10),
            sized("a", "k", "a2", now - 3 * day, now - 3 * day, 10),
        ];
        let policies = BTreeMap::from([(
            "a".to_string(),
            Policy {
                keep: 2,
                recipe: "k".into(),
            },
        )]);
        let others = vec![
            kept("p", Some(10), false, true),
            kept("p", Some(10), true, true),
            kept("p", Some(100), false, false),
        ];
        let spared = Spared {
            recent: RECENT_USE,
            ..Spared::default()
        };
        let run = |budget: u64| {
            let mut asked = vec![];
            evict(
                &stores,
                &others,
                &policies,
                &spared,
                budget,
                now,
                &mut |d| {
                    asked.push(d);
                    true
                },
            );
            asked
        };
        // 20 bytes of stores and 20 of kept snapshots that count fit 40.
        assert_eq!(run(40), []);
        // Over 30, the older store goes first, then nothing more is needed.
        assert_eq!(run(30), [Doomed::Store(1)]);
        // Over 10, a kept snapshot nothing uses goes too, but never the newest store, one in
        // use, or one that counts nothing.
        assert_eq!(run(15), [Doomed::Store(1), Doomed::Kept(0)]);
    }

    #[test]
    fn a_build_is_due_unless_a_store_fits_or_the_same_state_failed_lately() {
        let file = EnvironmentFile::parse(
            r#"{"image": "i", "setup": "make", "store": {"lockfiles": ["go.sum"]}}"#,
            &Format::default(),
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("eevee-env-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = Index::new(dir.join("index.json"));
        let target = Target {
            provider: "p",
            repo: "o/r",
            file: &file,
        };
        let branch = Branch {
            head: "h".into(),
            lockfiles: map(&[("go.sum", "b1")]),
            invalidated: String::new(),
        };
        let failed = LastBuild {
            recipe: recipe_key(&file).unwrap(),
            lockfiles: digest(&branch.lockfiles),
            invalidated: String::new(),
            ok: false,
            ended_at: Some(1000),
            error: "it broke".into(),
        };
        let now = 1000 + 3600;
        assert_eq!(
            index.sync(target, &branch, Some(&failed), now, 6 * 3600),
            Due::Failed("it broke".into())
        );
        // Past the retry time, or after a change of lockfiles, it builds again.
        assert!(matches!(
            index.sync(target, &branch, Some(&failed), now, 3600),
            Due::Build(_)
        ));
        let other = LastBuild {
            lockfiles: "other".into(),
            ..failed.clone()
        };
        assert!(matches!(
            index.sync(target, &branch, Some(&other), now, 6 * 3600),
            Due::Build(_)
        ));
        let fits = Store {
            recipe: recipe_key(&file).unwrap(),
            ..store(&[("go.sum", "b1")])
        };
        index.change(|stores| stores.push(fits.clone())).unwrap();
        assert_eq!(
            index.sync(target, &branch, Some(&failed), now, 6 * 3600),
            Due::Fits(Box::new(fits))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shallow_repository_checks_out_the_commits_where_the_layout_says() {
        let dir = std::env::temp_dir().join(format!("eevee-env-shallow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clone = dir.join("clone");
        let sh = |cwd: &Path, script: &str| {
            let out = Command::new("sh")
                .args(["-c", script])
                .current_dir(cwd)
                .output_locked()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::create_dir_all(&clone).unwrap();
        let commit = "git -c user.name=t -c user.email=t@t commit -qm";
        let revs = sh(
            &clone,
            &format!(
                "git init -q && echo base > a && git add a && {commit} base && echo head > a && {commit} head -a && git rev-parse HEAD HEAD~1"
            ),
        );
        let (head, base) = revs.split_once('\n').unwrap();
        let tar = Git::new(&clone)
            .shallow(&[head, base], &dir.join("scratch"), "work")
            .unwrap();
        let env = dir.join("env");
        std::fs::create_dir_all(env.join("parts")).unwrap();
        std::fs::write(env.join("parts/part-0000"), &tar[..tar.len() / 2]).unwrap();
        std::fs::write(env.join("parts/part-0001"), &tar[tar.len() / 2..]).unwrap();
        let layout = crate::prepare::Layout::new("archives", "work", "other", "t").unwrap();
        assert!(layout.first_checkout("../parts").is_err());
        let script = layout.first_checkout("parts").unwrap();
        let out = Command::new("sh")
            .args(["-c", &script, "sh", head, base])
            .current_dir(&env)
            .output_locked()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(env.join("work/a")).unwrap(),
            "head\n"
        );
        assert_eq!(
            std::fs::read_to_string(env.join("other/a")).unwrap(),
            "base\n"
        );
        assert!(!env.join("parts").exists() && !dir.join("scratch/shallow-repo").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
