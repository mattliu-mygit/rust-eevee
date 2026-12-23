//! The dependency stores of one machine, which every product on it shares: where their index,
//! builds, and the repositories' environment files live, how stores are built and evicted, and
//! the calls a product makes to find one, use it, and say what it keeps.
//!
//! - **The index** is `<state>/stores/index.json` ([`Stores::index`]), where `<state>` is
//!   `$EEVEE_STATE`, else `$XDG_STATE_HOME/eevee`, else `~/.local/state/eevee` ([`state_dir`]).
//!   Beside it: `repos/<owner>/<name>/` holds eevee's clone of each repository (`clone`, or
//!   `<owner>/<name>` in the folder `[stores] clones` names), its last build's record
//!   (`build.json`), lock (`build.lock`), output (`build.log`), and setup log (`setup.log`); `usage/<product>.json` what each product uses and keeps; and
//!   `requests/<product>.json` the snapshots eviction asks each product to delete.
//! - **The environment files** are `environments/<owner>/<name>.json` in eevee's config folder
//!   (beside `config.toml`, or the file `$EEVEE_CONFIG` names), one per repository, shared by every
//!   product ([`Stores::environment`]). A repository has stores when its file names a `store`.
//!   Every key of the file is common; what a product needs besides it, such as its own work
//!   network or where it checks a second commit out, stays in the product.
//! - **eevee's config** says where stores are built and how much they may take:
//!
//!   ```toml
//!   [stores]
//!   build = "coreweave"                                # the provider stores are built on
//!   budget_gb = 50                                     # stores and products' kept snapshots, together
//!   remote = "https://github.com/{repo}.git"           # where eevee clones each repository from
//!   clones = "/var/cache/eevee-clones"                 # where the clones go, when not in state
//!   ```
//!
//! **Builds** happen only through [`Stores::sync`] (`eevee-env store sync`, which a product or a
//! timer runs, such as every 15 minutes): for each repository whose file names a store, it reads
//! the default branch on the remote through eevee's own clone and, when a store is due
//! ([`crate::stores::Index::sync`]), starts [`Stores::build`] in a session of its own, one per
//! repository at a time (a `flock` on `build.lock`; a build that finds it held waits for that
//! build and says what it did); a build that failed waits [`RETRY_AFTER`]
//! before the same state builds again. Then it evicts ([`Stores::evict`]). A build is
//! [`crate::stores::build`] in eevee's layout ([`crate::stores::CHECKOUT`],
//! [`crate::stores::ARCHIVES`], [`crate::stores::SETTINGS_FILE`]), with
//! [`crate::stores::VARIABLE`] set, its environments labelled `product=eevee-env`, `job=store`,
//! the repository, and the run; it first deletes any environment an earlier build of the
//! repository left (`Runner::sweep`).
//!
//! **Products** don't build or evict. A product finds a store for its work ([`Stores::find`]:
//! hit, near miss, or miss), which records the store as used by it; opens work from a hit
//! ([`open_from`], [`FromStore`]), or places an eevee session on it ([`session_from`]); tops up a
//! near miss in a setup environment of its own, whose snapshot it keeps ([`Stores::prepare`],
//! [`Topped`]); holds a store while its work runs ([`Stores::hold`],
//! [`Stores::release`]); reports what it uses and the snapshots of its own it keeps
//! ([`Stores::report`]), which eviction counts against the budget; and deletes those eviction asks
//! it to ([`Stores::requests`]), since only it knows whether its work still needs one. A product
//! that has no room for a snapshot frees some at once with [`Stores::make_room`].
//! [`Stores::init_environment`] (`eevee-env env init`) writes a repository's starter environment
//! file ([`crate::starter`]) where they all read it.
//!
//! **Permissions.** Only the user who owns `<state>/stores` writes the index, builds, and evicts:
//! the first [`Stores::sync`] or build makes the folder, and any other user's call that would write
//! the index is refused (`crate::stores::Index::change`); a product's report before then is refused
//! too, so a product that runs first can't become the owner. Every user reads the index (mode 0644,
//! folders 0755). `usage/` is mode 1777, like `/tmp`: any user's product writes its own
//! `usage/<product>.json` (by a new file renamed over the old), and no user can replace another's.
//! The owner reads each only when it is a plain file, without following a link or waiting on a
//! FIFO. A report can only keep stores from eviction or
//! count its own snapshots against the budget, so a user who writes a false one makes eviction
//! keep more or delete sooner, never anything else. An owner who wants fewer writers makes `usage/`
//! before the first sync, with the mode and group it picks, such as 1770 and a group of the
//! products' users. `requests/` is the owner's and every user reads it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eevee_sandbox::client::Provider;
use eevee_sandbox::config::{Config, ProviderSpec};
use eevee_sandbox::error::Error as SandboxError;
use eevee_sandbox::types::{EnvironmentId, SnapshotId};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::file::{EnvironmentFile, Format};
use crate::prepare::Layout;
use crate::runner::{self, Command as Run, Failure, Hooks, Labels, Opening, Put, Role, Runner};
use crate::stores::{
    self, ARCHIVES, Build, BuildFailed, CHECKOUT, Doomed, Due, Git, Index, Kept, LastBuild, Lookup,
    PARTS, Policy, ROOT, SETTINGS_FILE, Spared, Store, Target, digest, recipe_key,
};
use eevee_sandbox::spawn::Spawn;

/// The variable naming the state folder to use instead of the default one.
pub const STATE_VARIABLE: &str = "EEVEE_STATE";
/// The table of eevee's config that holds the stores' settings, and names their provider as its
/// `build` job.
pub const SECTION: &str = "stores";
/// `[stores] budget_gb` when the config leaves it out.
pub const BUDGET_GB: f64 = 50.0;
/// `[stores] remote` when the config leaves it out; `{repo}` is the repository's `owner/name`.
pub const REMOTE: &str = "https://github.com/{repo}.git";
/// How long after a build failed a sync waits to build the same recipe and lockfiles again.
pub const RETRY_AFTER: i64 = 6 * 3600;
/// How long a store's build may take, from its environment's create to its snapshot.
pub const BUILD_LIMIT: Duration = Duration::from_secs(60 * 60);
/// How much longer than its build the setup environment may live, for its teardown and delete.
const LIFETIME_MARGIN: Duration = Duration::from_secs(5 * 60);
/// How long a build that finds another build of its repository running waits for it to end.
pub const BUILD_WAIT: Duration = Duration::from_secs(BUILD_LIMIT.as_secs() + 10 * 60);
/// How often a build waiting for another tries the lock.
const WAIT_STEP: Duration = Duration::from_millis(250);
/// How long a build's checkout may take.
const CHECKOUT_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long a product's report of what it uses counts: one older is a product that stopped
/// reporting, whose `in_use` no longer spares a store.
pub const FRESH: i64 = 3600;
/// The most of a usage file the owner reads.
const USAGE_MOST: u64 = 1 << 20;
/// How long a product's record of using a store is kept.
const USED_KEPT: i64 = 30 * 86400;
/// What names the folders in memory a checkout from a store makes ([`Layout`]'s tag).
const TAG: &str = "eevee";
/// Where under the root [`checkout_from`] puts the pack, in parts.
const PACK_PARTS: &str = ".eevee-store-pack";

/// The machine's state folder: `$EEVEE_STATE`, else `$XDG_STATE_HOME/eevee`, else
/// `~/.local/state/eevee`.
pub fn state_dir() -> Result<PathBuf, String> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(path) = set(STATE_VARIABLE) {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = set("XDG_STATE_HOME").map(PathBuf::from)
        && path.is_absolute()
    {
        return Ok(path.join("eevee"));
    }
    match set("HOME") {
        Some(home) => Ok(PathBuf::from(home).join(".local/state/eevee")),
        None => Err(format!(
            "HOME is not set, so eevee's state folder can't be found; set {STATE_VARIABLE}"
        )),
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Has SIGINT, SIGTERM, and SIGHUP stop what this process runs ([`stopping`]) rather than end it,
/// so a build deletes its environment first.
pub fn stop_on_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
}

/// Whether a signal asked this process to stop ([`stop_on_signals`]).
pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// A repository's environment file, read.
#[derive(Clone, Debug, PartialEq)]
pub struct Environment {
    pub path: PathBuf,
    pub file: EnvironmentFile,
    /// Whether the file holds `generated`: a tool wrote it, with notes in that key on what to
    /// check, and nobody has said they checked it by deleting the key.
    pub generated: bool,
}

/// Reads the environment file at path, taking out `generated` (notes a tool that wrote it left),
/// with format; an error names the path.
pub fn read_environment(path: &Path, format: &Format) -> Result<Environment, String> {
    let at = |why: String| format!("{}: {why}", path.display());
    let text = fs::read_to_string(path).map_err(|e| at(format!("can't read it: {e}")))?;
    let mut value: Value =
        serde_json::from_str(&text).map_err(|e| at(format!("it is not JSON: {e}")))?;
    let generated = value
        .as_object_mut()
        .and_then(|o| o.remove("generated"))
        .is_some();
    let file = EnvironmentFile::parse(&value.to_string(), format).map_err(|e| at(e.message))?;
    Ok(Environment {
        path: path.to_path_buf(),
        file,
        generated,
    })
}

/// What a product uses and keeps ([`Stores::report`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// The snapshots of stores its work uses now.
    pub in_use: Vec<String>,
    /// The snapshots of its own it keeps on providers, which share their room with the stores.
    pub kept: Vec<Kept>,
}

/// What every product's usage file says, together.
#[derive(Default)]
struct Usage {
    /// When each store was last used, by snapshot.
    used: BTreeMap<String, i64>,
    /// The stores' snapshots work uses now: fresh reports' and live holds'.
    in_use: BTreeSet<String>,
    /// The snapshots each product keeps, with the product's name.
    kept: Vec<(String, Kept)>,
}

/// The dependency stores of this machine.
#[derive(Clone, Debug)]
pub struct Stores {
    folder: PathBuf,
    environments: PathBuf,
    config: Config,
    recent: i64,
    build_wait: Duration,
}

impl Stores {
    /// The stores in [`state_dir`], with eevee's config ([`Config::load`]).
    pub fn open() -> Result<Stores, String> {
        let config = Config::load().map_err(|e| e.to_string())?;
        Ok(Stores::new(&state_dir()?, config))
    }

    /// The stores in state's `stores` folder, with config, whose folder holds the environment
    /// files.
    pub fn new(state: &Path, config: Config) -> Stores {
        let environments = config
            .path()
            .parent()
            .unwrap_or(Path::new("."))
            .join("environments");
        Stores {
            folder: state.join("stores"),
            environments,
            config,
            recent: stores::RECENT_USE,
            build_wait: BUILD_WAIT,
        }
    }

    /// Spares a store from eviction only seconds after its last use, fewer than
    /// [`stores::RECENT_USE`], such as a test's.
    pub fn recent_use(mut self, seconds: i64) -> Stores {
        self.recent = seconds.clamp(0, stores::RECENT_USE);
        self
    }

    /// Waits at most wait, less than [`BUILD_WAIT`], for another build of a repository to end
    /// ([`Stores::build`]), such as a test's.
    pub fn build_wait(mut self, wait: Duration) -> Stores {
        self.build_wait = wait.min(BUILD_WAIT);
        self
    }

    /// `<state>/stores`.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The folder of the environment files.
    pub fn environments(&self) -> &Path {
        &self.environments
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The index of stores.
    pub fn index(&self) -> Index {
        Index::new(self.folder.join("index.json"))
    }

    /// Whether this process's user may write the index: it owns the stores' folder, or there is
    /// none yet.
    pub fn owner(&self) -> bool {
        match fs::metadata(&self.folder) {
            // SAFETY: geteuid takes nothing and can't fail.
            Ok(meta) => meta.uid() == unsafe { libc::geteuid() },
            Err(_) => true,
        }
    }

    /// Makes the stores' folders, as their owner: refuses anyone else.
    fn ready(&self) -> Result<(), String> {
        if !self.owner() {
            return Err(format!(
                "{} belongs to another user, who alone builds and evicts its stores",
                self.folder.display()
            ));
        }
        let made = |path: &Path, mode: u32| -> std::io::Result<()> {
            if !path.is_dir() {
                fs::create_dir_all(path)?;
                fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            }
            Ok(())
        };
        (|| {
            made(&self.folder, 0o755)?;
            made(&self.folder.join("usage"), 0o1777)?;
            made(&self.folder.join("requests"), 0o755)?;
            made(&self.folder.join("repos"), 0o755)
        })()
        .map_err(|e| format!("couldn't make {}: {e}", self.folder.display()))
    }

    /// Where repo's environment file is.
    pub fn environment_path(&self, repo: &str) -> Result<PathBuf, String> {
        let (owner, name) = repo_name(repo)?;
        Ok(self.environments.join(owner).join(format!("{name}.json")))
    }

    /// repo's environment file read with format, or None when it has none.
    pub fn environment(&self, repo: &str, format: &Format) -> Result<Option<Environment>, String> {
        let path = self.environment_path(repo)?;
        if !path.exists() {
            return Ok(None);
        }
        read_environment(&path, format).map(Some)
    }

    /// The repositories with an environment file, in order.
    pub fn repos(&self) -> Vec<String> {
        let mut repos = Vec::new();
        for owner in entries(&self.environments)
            .into_iter()
            .filter(|p| p.is_dir())
        {
            for file in entries(&owner) {
                let (Some(o), Some(n)) = (name_of(&owner), name_of(&file)) else {
                    continue;
                };
                if let Some(n) = n.strip_suffix(".json") {
                    let repo = format!("{o}/{n}");
                    if repo_name(&repo).is_ok() {
                        repos.push(repo);
                    }
                }
            }
        }
        repos.sort();
        repos
    }

    /// The provider stores are built on, `[stores] build`, or None when it names none.
    pub fn provider(&self) -> Result<Option<ProviderSpec>, String> {
        self.config
            .provider_for(SECTION, "build")
            .map_err(|e| e.to_string())
    }

    /// `[stores] budget_gb`, in bytes.
    pub fn budget(&self) -> Result<u64, String> {
        let gb = match self.config.number(SECTION, "budget_gb") {
            Ok(Some(gb)) if gb > 0.0 => gb,
            Ok(None) => BUDGET_GB,
            Ok(Some(_)) => return Err("[stores] budget_gb must be more than 0".into()),
            Err(e) => return Err(e.to_string()),
        };
        Ok((gb * 1024.0 * 1024.0 * 1024.0) as u64)
    }

    /// Where eevee clones repo from: `[stores] remote` with `{repo}` replaced.
    fn remote(&self, repo: &str) -> Result<String, String> {
        let template = self
            .config
            .setting(SECTION, "remote")
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| REMOTE.to_string());
        Ok(template.replace("{repo}", repo))
    }

    /// The folder of repo's build record, lock, and logs, and of its clone unless
    /// `[stores] clones` names another folder: `repos/<owner>/<name>`, two folders, since an owner
    /// holds no `/` but either part may hold `-`, so no two repositories share one.
    fn repo_folder(&self, repo: &str) -> Result<PathBuf, String> {
        let (owner, name) = repo_name(repo)?;
        Ok(self.folder.join("repos").join(owner).join(name))
    }

    /// Where eevee's clone of repo is: `<clones>/<owner>/<name>` when `[stores] clones` names a
    /// folder, which must be an absolute path, else `clone` in [`Stores::repo_folder`].
    fn clone_path(&self, repo: &str) -> Result<PathBuf, String> {
        let Some(clones) = self
            .config
            .setting(SECTION, "clones")
            .map_err(|e| e.to_string())?
        else {
            return Ok(self.repo_folder(repo)?.join("clone"));
        };
        let clones = PathBuf::from(clones);
        if !clones.is_absolute() {
            return Err(format!(
                "[stores] clones must be an absolute path, not `{}`",
                clones.display()
            ));
        }
        let (owner, name) = repo_name(repo)?;
        Ok(clones.join(owner).join(name))
    }

    /// The stores the index records, each last used when the index or any product says.
    pub fn read(&self) -> Vec<Store> {
        let usage = self.usage();
        let mut stores = self.index().read();
        for s in &mut stores {
            if let Some(&used) = usage.used.get(&s.snapshot) {
                s.last_used_at = s.last_used_at.max(used);
            }
        }
        stores
    }

    /// Where work by product on target's repository at head, branched from base, starts
    /// ([`Index::lookup`]), from git, the product's clone of it: a store it records as used by
    /// product, or why none; None when the file names no store.
    pub fn find(
        &self,
        product: &str,
        target: Target,
        git: &Git,
        head: &str,
        base: &str,
        pack_most: usize,
    ) -> Option<Lookup> {
        let found = self.index().lookup(target, git, head, base, pack_most);
        if let Some(Lookup::Hit(store, _) | Lookup::Near(store, _, _)) = &found {
            let _ = self.mark_used(product, &store.snapshot);
        }
        found
    }

    /// Tops up a near miss for product's work ([`top_up`]) with runner, the product's: its
    /// provider, the repository's environment file, the root [`ROOT`], and its hooks, which label
    /// and record the setup environment, stop it, and hear its lines. The store is held
    /// ([`Stores::hold`]) while the setup environment is made from it. The snapshot it returns is
    /// the product's to keep ([`Topped`]).
    pub fn prepare(
        &self,
        product: &str,
        runner: &Runner,
        top: TopUp,
    ) -> Result<Topped, BuildFailed> {
        check_product(product).map_err(BuildFailed::Before)?;
        let store = top.from.store.snapshot.clone();
        if let Err(why) = self.hold(product, &store) {
            runner.hooks().say(&format!(
                "couldn't hold the store {store} while topping it up, so eviction could delete it meanwhile: {why}"
            ));
        }
        let topped = top_up(runner, top);
        let _ = self.release(product, &store);
        topped
    }

    /// Records that product used the store whose snapshot is snapshot now.
    pub fn mark_used(&self, product: &str, snapshot: &str) -> Result<(), String> {
        let now = stores::now();
        self.change_usage(product, |v| {
            let used = object(v, "used");
            used.retain(|_, t| t.as_i64().is_some_and(|t| now - t < USED_KEPT));
            used.insert(snapshot.to_string(), json!(now));
        })
    }

    /// Records that this process uses the store whose snapshot is snapshot, for product, until
    /// [`Stores::release`] or the process ends: eviction leaves it meanwhile.
    pub fn hold(&self, product: &str, snapshot: &str) -> Result<(), String> {
        let (pid, now) = (std::process::id(), stores::now());
        self.change_usage(product, |v| {
            let held = array(v, "held");
            held.retain(|h| h["pid"].as_i64().is_some_and(alive));
            held.push(json!({"snapshot": snapshot, "pid": pid, "at": now}));
            object(v, "used").insert(snapshot.to_string(), json!(now));
        })
    }

    /// Ends this process's hold of the store whose snapshot is snapshot ([`Stores::hold`]).
    pub fn release(&self, product: &str, snapshot: &str) -> Result<(), String> {
        let pid = std::process::id();
        self.change_usage(product, |v| {
            array(v, "held").retain(|h| {
                h["pid"].as_i64().is_some_and(alive)
                    && !(h["pid"] == pid && h["snapshot"] == snapshot)
            });
        })
    }

    /// Records what product uses and keeps now, replacing what it reported last. Its `in_use`
    /// counts for [`FRESH`] seconds.
    pub fn report(&self, product: &str, report: &Report) -> Result<(), String> {
        let now = stores::now();
        self.change_usage(product, |v| {
            v["reported_at"] = json!(now);
            v["in_use"] = json!(report.in_use);
            v["kept"] = Value::Array(report.kept.iter().map(Kept::to_json).collect());
        })
    }

    /// The snapshots of its own eviction asked product to delete when it last ran.
    pub fn requests(&self, product: &str) -> Vec<Kept> {
        if check_product(product).is_err() {
            return Vec::new();
        }
        let path = self.folder.join("requests").join(format!("{product}.json"));
        read_json(&path)
            .and_then(|v| v["snapshots"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(Kept::from_json)
            .collect()
    }

    /// Changes product's usage file with change, under its flock, writing it whole.
    fn change_usage(&self, product: &str, change: impl FnOnce(&mut Value)) -> Result<(), String> {
        check_product(product)?;
        // Only the stores' owner makes their folders, so a product that runs first, as another
        // user, can't become their owner: the owner's product may once the stores' folder is
        // there, as after a product moved its stores in, else its first sync or build does.
        let dir = self.folder.join("usage");
        if !dir.is_dir() {
            if !(self.folder.is_dir() && self.owner()) {
                return Err(format!(
                    "{} isn't there yet: the stores' owner makes it with its first sync",
                    dir.display()
                ));
            }
            self.ready()?;
        }
        let failed = |e: std::io::Error| {
            format!(
                "couldn't record {product}'s use of stores in {}: {e}",
                dir.display()
            )
        };
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(format!(".{product}.lock")))
            .map_err(failed)?;
        let _held = flock(&lock).map_err(failed)?;
        let path = dir.join(format!("{product}.json"));
        let mut value = read_json(&path)
            .filter(|v| v["format"] == 1)
            .unwrap_or_else(|| json!({"format": 1, "product": product}));
        change(&mut value);
        value["written_at"] = json!(stores::now());
        write_new(&path, &(pretty(&value) + "\n")).map_err(failed)
    }

    /// What every product's usage file says.
    fn usage(&self) -> Usage {
        let now = stores::now();
        let mut usage = Usage::default();
        for path in entries(&self.folder.join("usage")) {
            let Some(product) = name_of(&path)
                .filter(|n| !n.starts_with('.'))
                .and_then(|n| n.strip_suffix(".json"))
                .map(str::to_string)
            else {
                continue;
            };
            let Some(v) = read_json(&path).filter(|v| v["format"] == 1) else {
                continue;
            };
            for (snapshot, at) in v["used"].as_object().into_iter().flatten() {
                if let Some(at) = at.as_i64() {
                    let used = usage.used.entry(snapshot.clone()).or_default();
                    *used = (*used).max(at);
                }
            }
            if v["reported_at"].as_i64().is_some_and(|t| now - t < FRESH) {
                let in_use = v["in_use"].as_array().into_iter().flatten();
                usage
                    .in_use
                    .extend(in_use.filter_map(Value::as_str).map(str::to_string));
            }
            for held in v["held"].as_array().into_iter().flatten() {
                if held["pid"].as_i64().is_some_and(alive)
                    && let Some(snapshot) = held["snapshot"].as_str()
                {
                    usage.in_use.insert(snapshot.to_string());
                }
            }
            let kept = v["kept"].as_array().into_iter().flatten();
            usage.kept.extend(
                kept.filter_map(Kept::from_json)
                    .map(|k| (product.clone(), k)),
            );
        }
        usage.kept.sort_by_key(|(_, k)| k.used);
        usage
    }

    /// Whether a build of repo runs now.
    pub fn building(&self, repo: &str) -> bool {
        let Ok(dir) = self.repo_folder(repo) else {
            return false;
        };
        match fs::File::open(dir.join("build.lock")) {
            Ok(file) => try_flock(&file).ok().flatten().is_none(),
            Err(_) => false,
        }
    }

    /// The record of repo's last build: building now, or how it ended.
    fn build_record(&self, repo: &str) -> Value {
        self.repo_folder(repo)
            .ok()
            .and_then(|dir| read_json(&dir.join("build.json")))
            .unwrap_or_default()
    }

    fn write_build_record(&self, repo: &str, record: &Value) -> Result<(), String> {
        let dir = self.repo_folder(repo)?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        write_new(&dir.join("build.json"), &(pretty(record) + "\n"))
            .map_err(|e| format!("couldn't write {}: {e}", dir.join("build.json").display()))
    }

    /// eevee's clone of repo ([`Stores::clone_path`]), made from `[stores] remote` when there is
    /// none: blob-less, as lockfiles are compared by blob ID.
    fn clone_of(&self, repo: &str) -> Result<PathBuf, String> {
        let clone = self.clone_path(repo)?;
        if clone.join(".git").is_dir() {
            return Ok(clone);
        }
        let remote = self.remote(repo)?;
        let making = clone.with_file_name(format!(
            ".{}.{}",
            name_of(&clone).unwrap_or_default(),
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&making);
        fs::create_dir_all(clone.parent().unwrap_or(Path::new("."))).map_err(|e| e.to_string())?;
        let out = std::process::Command::new("git")
            .args(["clone", "--quiet", "--filter=blob:none", "--no-checkout"])
            .arg(&remote)
            .arg(&making)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::null())
            .output_locked()
            .map_err(|e| format!("git didn't start: {e}"))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&making);
            return Err(format!(
                "couldn't clone {remote}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        fs::rename(&making, &clone).map_err(|e| e.to_string())?;
        Ok(clone)
    }

    /// For each repository whose environment file names a store, starts a build, with me (the
    /// command that runs this program, such as `["eevee-env"]`) and `store build <repo>`, in a
    /// session of its own, when a store is due on the default branch; then evicts. A line per
    /// repository, with quiet only for one where it started a build or something failed.
    pub fn sync(&self, me: &[String], quiet: bool) -> Result<Vec<String>, String> {
        self.ready()?;
        let now = stores::now();
        let mut lines = vec![];
        let mut say = |repo: &str, (line, loud): (String, bool)| {
            if !quiet || loud {
                lines.push(format!("{repo}: {line}"));
            }
        };
        let provider = self.provider()?;
        for repo in self.repos() {
            if stopping() {
                return Err("stopped".into());
            }
            let env = match self.environment(&repo, &Format::default()) {
                Ok(Some(env)) if env.file.store.is_some() => env,
                Ok(_) => continue,
                Err(why) => {
                    say(
                        &repo,
                        (format!("couldn't read its environment file: {why}"), true),
                    );
                    continue;
                }
            };
            let Some(provider) = &provider else {
                say(
                    &repo,
                    (
                        format!(
                            "its environment file names a store, but [{SECTION}] build in {} names no provider to build it on",
                            self.config.path().display()
                        ),
                        true,
                    ),
                );
                continue;
            };
            say(
                &repo,
                self.sync_one(me, &repo, &env.file, &provider.name, now),
            );
        }
        lines.extend(self.evict()?);
        Ok(lines)
    }

    /// What sync does for repo, whose file is file, built on provider: the line it says, and
    /// whether quiet says it too.
    fn sync_one(
        &self,
        me: &[String],
        repo: &str,
        file: &EnvironmentFile,
        provider: &str,
        now: i64,
    ) -> (String, bool) {
        if self.building(repo) {
            return ("its store is building".into(), false);
        }
        let clone = match self.clone_of(repo) {
            Ok(clone) => clone,
            Err(why) => return (why, true),
        };
        let branch = match Git::new(&clone).stop_when(stopping).branch(file) {
            Some(Ok(branch)) => branch,
            Some(Err(why)) => return (format!("couldn't read its default branch: {why}"), true),
            None => return ("its environment file names no store".into(), false),
        };
        let target = Target {
            provider,
            repo,
            file,
        };
        let last = self.build_record(repo);
        let last = LastBuild {
            recipe: last["recipe"].as_str().unwrap_or_default().to_string(),
            lockfiles: last["lockfiles"].as_str().unwrap_or_default().to_string(),
            invalidated: last["invalidated"].as_str().unwrap_or_default().to_string(),
            ok: last["ok"] != false,
            ended_at: last["ended_at"].as_i64(),
            error: last["error"].as_str().unwrap_or_default().to_string(),
        };
        let why = match self
            .index()
            .sync(target, &branch, Some(&last), now, RETRY_AFTER)
        {
            Due::Fits(store) => {
                return (
                    format!(
                        "its store of {} matches the default branch's lockfiles",
                        store.short_commit()
                    ),
                    false,
                );
            }
            Due::Failed(error) => {
                return (
                    format!(
                        "its last build failed, so it builds again {} hours after: {error}",
                        RETRY_AFTER / 3600
                    ),
                    false,
                );
            }
            Due::Build(why) => why,
        };
        match self.spawn_build(me, repo) {
            Ok(()) => (
                format!(
                    "started a build of its store at {}, as {why}",
                    &branch.head[..branch.head.len().min(12)]
                ),
                true,
            ),
            Err(e) => (format!("couldn't start a build of its store: {e}"), true),
        }
    }

    /// Starts `<me> store build <repo>` in a session of its own, which outlives the caller, its
    /// output in the repository's `build.log`.
    pub fn spawn_build(&self, me: &[String], repo: &str) -> Result<(), String> {
        self.ready()?;
        let dir = self.repo_folder(repo)?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "log=$1; shift; \"$@\" </dev/null >\"$log\" 2>&1 &",
                "sh",
            ])
            .arg(dir.join("build.log"))
            .args(me)
            .args(["store", "build", repo])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: setsid touches no memory of ours and is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let status = command
            .status_locked()
            .map_err(|e| format!("couldn't start a build: {e}"))?;
        match status.success() {
            true => Ok(()),
            false => Err(format!("its start exited {status}")),
        }
    }

    /// Builds a store of repo from its default branch's newest commit on the remote, then
    /// evicts. Returns what it did, a line for the build and one for each store eviction deleted.
    ///
    /// When another build of repo runs, it builds nothing: it waits for that build to end, at most
    /// [`BUILD_WAIT`], and returns what it did, so the caller finds its store in the index, or its
    /// error. When that build left no end in its record, as when it was killed, this one builds.
    pub fn build(&self, repo: &str) -> Result<Vec<String>, String> {
        self.ready()?;
        let dir = self.repo_folder(repo)?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("build.lock"))
            .map_err(|e| e.to_string())?;
        let _held = match try_flock(&lock).map_err(|e| e.to_string())? {
            Some(held) => held,
            None => {
                let held = self.wait_for_build(repo, &lock)?;
                if let Some(said) = self.what_it_built(repo) {
                    return said;
                }
                held
            }
        };
        let env = match self.environment(repo, &Format::default())? {
            Some(env) if env.file.store.is_some() => env,
            Some(_) => return Err(format!("{repo}: its environment file names no store")),
            None => {
                return Err(format!(
                    "{repo}: it has no environment file at {}",
                    self.environment_path(repo)?.display()
                ));
            }
        };
        let spec = self.provider()?.ok_or_else(|| {
            format!(
                "{repo}: [{SECTION}] build in {} names no provider to build its store on",
                self.config.path().display()
            )
        })?;
        let started = stores::now();
        let run = format!("store-{started}-{:04x}", std::process::id() & 0xffff);
        let mut record = json!({
            "run": run, "recipe": recipe_key(&env.file).unwrap_or_default(),
            "started_at": started, "provider": spec.name,
        });
        self.write_build_record(repo, &record)?;
        let built = self.build_in(repo, &env, &spec, &dir, &run, &mut record);
        let ended = stores::now();
        record["ended_at"] = json!(ended);
        record["seconds"] = json!(ended - started);
        let mut lines = vec![];
        match &built {
            Ok(store) => {
                record["ok"] = json!(true);
                record["snapshot"] = json!(store.snapshot);
                record["size_bytes"] = json!(store.size_bytes);
                lines.push(format!(
                    "{repo}: built a store of {} in {} s, {}, snapshot {}",
                    store.short_commit(),
                    ended - started,
                    stores::size(store.size_bytes),
                    store.snapshot
                ));
            }
            Err(why) => {
                record["ok"] = json!(false);
                record["error"] = json!(why);
            }
        }
        self.write_build_record(repo, &record)?;
        lines.extend(self.evict()?);
        match built {
            Ok(_) => Ok(lines),
            Err(why) => {
                lines.insert(0, format!("{repo}: {why}"));
                Err(lines.join("\n"))
            }
        }
    }

    /// Waits for the build of repo that holds lock to end, at most `build_wait`, then takes lock.
    fn wait_for_build<'a>(&self, repo: &str, lock: &'a fs::File) -> Result<Flock<'a>, String> {
        let deadline = Instant::now() + self.build_wait;
        loop {
            if let Some(held) = try_flock(lock).map_err(|e| e.to_string())? {
                return Ok(held);
            }
            if stopping() {
                return Err(format!(
                    "{repo}: stopped while waiting for the build of its store that runs"
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{repo}: a build of its store still runs after {} min of waiting for it; eevee-env store status shows it",
                    self.build_wait.as_secs() / 60
                ));
            }
            std::thread::sleep(WAIT_STEP);
        }
    }

    /// What the last build of repo did, from its record, as [`Stores::build`] says it; None when
    /// the record holds no end, as when that build was killed. Called once the build this waited
    /// for let go of the lock, the record is that build's: it writes its end before it evicts, so
    /// the record can't say when that build ended against when this began waiting. Only a build
    /// that failed before it wrote a record, such as one with no environment file, leaves an
    /// earlier build's record, whose age the line says.
    fn what_it_built(&self, repo: &str) -> Option<Result<Vec<String>, String>> {
        let record = self.build_record(repo);
        let ended = record["ended_at"].as_i64()?;
        let run = format!(
            "{}, ended {}",
            record["run"].as_str().unwrap_or("?"),
            ago(stores::now() - ended)
        );
        if record["ok"] != true {
            let error = record["error"].as_str().unwrap_or("it left no error");
            return Some(Err(format!(
                "{repo}: waited for the build of its store that ran ({run}), which failed: {error}"
            )));
        }
        let snapshot = record["snapshot"].as_str().unwrap_or_default();
        Some(
            match self.read().into_iter().find(|s| s.snapshot == snapshot) {
                Some(store) => Ok(vec![format!(
                    "{repo}: waited for the build of its store that ran ({run}), which built a store of {} in {} s, {}, snapshot {}",
                    store.short_commit(),
                    record["seconds"],
                    stores::size(store.size_bytes),
                    store.snapshot
                )]),
                None => Err(format!(
                    "{repo}: waited for the build of its store that ran ({run}), which built snapshot {snapshot}, but the index no longer holds it"
                )),
            },
        )
    }

    /// The build itself: the default branch's head, the setup environment, its snapshot, and the
    /// index's record.
    fn build_in(
        &self,
        repo: &str,
        env: &Environment,
        spec: &ProviderSpec,
        dir: &Path,
        run: &str,
        record: &mut Value,
    ) -> Result<Store, String> {
        let clone = self.clone_of(repo)?;
        let git = Git::new(&clone).stop_when(stopping);
        let branch = git
            .branch(&env.file)
            .unwrap_or_else(|| Err("its environment file names no store".into()))?;
        record["commit"] = json!(branch.head);
        record["lockfiles"] = json!(digest(&branch.lockfiles));
        record["invalidated"] = json!(branch.invalidated);
        self.write_build_record(repo, record)?;
        let provider = Provider::spawn(&spec.command, &spec.options, &[])
            .map_err(|e| format!("couldn't start provider {}: {e}", spec.name))?;
        let capabilities = provider.capabilities().clone();
        let lacks = [
            (!capabilities.snapshots, "snapshots"),
            (!capabilities.stdin, "a command's stdin"),
            (!capabilities.network_allowlist, "a network allowlist"),
        ];
        if let Some((_, what)) = lacks.iter().find(|(lacks, _)| *lacks) {
            return Err(format!(
                "provider {} has no {what}, which a store's build needs",
                spec.name
            ));
        }
        let hooks = Arc::new(BuildHooks {
            stores: self.clone(),
            owner: owner_label(&self.folder),
            repo: label_value(repo),
            run: run.to_string(),
            provider: spec.name.clone(),
        });
        let runner = Runner::new(
            Arc::new(provider),
            spec.name.clone(),
            env.file.clone(),
            ROOT,
            hooks.clone(),
        );
        // What an earlier build of the repo left, as when its process was killed, goes first.
        if let Err(e) = runner.sweep(&hooks.repo_labels()) {
            eprintln!("eevee-env: couldn't list what earlier builds of {repo} left: {e}");
        }
        let work = dir.join("work");
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        let layout = Layout::new(ARCHIVES, CHECKOUT, "base", TAG).map_err(|e| e.message)?;
        let last = std::sync::Mutex::new(String::new());
        let noted = |line: &str| {
            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
            if *last != line {
                eprintln!("setup: {line}");
                *last = line.to_string();
            }
        };
        let log = dir.join("setup.log");
        let logged = |text: &str| {
            if let Err(e) = fs::write(&log, text) {
                eprintln!("eevee-env: couldn't write {}: {e}", log.display());
            }
        };
        let mint = || {
            let minting = crate::Minter::default().mint(&env.file.setup_secrets);
            for failure in &minting.failures {
                eprintln!(
                    "eevee-env: couldn't mint setup secret {} from {}: {}, so the setup runs without it; {}",
                    failure.name,
                    failure.source,
                    failure.why,
                    failure.fix.clone().unwrap_or_else(|| format!(
                        "check that its source, in setup_secrets of {}, works on this machine",
                        env.path.display()
                    ))
                );
            }
            minting.minted
        };
        let lifetime = (BUILD_LIMIT + LIFETIME_MARGIN)
            .min(Duration::from_secs(capabilities.max_lifetime_seconds));
        let built = stores::build(
            &runner,
            &self.index(),
            repo,
            &git,
            &branch,
            Build {
                layout: &layout,
                parts: PARTS,
                scratch: &work,
                key: format!("{run}-setup-{}", hooks.owner),
                lifetime,
                deadline: Instant::now() + BUILD_LIMIT,
                checkout_limit: CHECKOUT_LIMIT,
                settings_file: Some(SETTINGS_FILE),
                mint: &mint,
                noted: &noted,
                logged: &logged,
            },
        );
        let _ = fs::remove_dir_all(&work);
        built.map_err(|e| match e {
            BuildFailed::Run(failure) => failure_text(&failure),
            e => e.to_string(),
        })
    }

    /// Deletes the stores eviction picks ([`stores::evict`]): past each repository's `keep`,
    /// those of a repository with no store now, then past `[stores] budget_gb` with every
    /// product's kept snapshots counted, never one in use, used in the last
    /// [`stores::RECENT_USE`], a repository's last good store, or one of a repository whose file
    /// can't be read now. While still over the budget, asks the products to delete the snapshots
    /// they keep, least recently used first ([`Stores::requests`]). A line for each store deleted
    /// or not, and each snapshot asked for.
    pub fn evict(&self) -> Result<Vec<String>, String> {
        self.ready()?;
        let stores = self.read();
        let usage = self.usage();
        let mut policies = BTreeMap::new();
        let mut unknown = BTreeSet::new();
        let repos: BTreeSet<String> = self
            .repos()
            .into_iter()
            .chain(stores.iter().map(|s| s.repo.clone()))
            .collect();
        for repo in repos {
            match self.environment(&repo, &Format::default()) {
                Ok(Some(env)) => {
                    if let Some(policy) = Policy::of(&env.file) {
                        policies.insert(repo, policy);
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    unknown.insert(repo);
                }
            }
        }
        let spared = Spared {
            in_use: usage.in_use.clone(),
            unknown,
            recent: self.recent,
        };
        let kept: Vec<Kept> = usage.kept.iter().map(|(_, k)| k.clone()).collect();
        let now = stores::now();
        let mut providers = Providers::default();
        let mut lines = vec![];
        let mut asked: BTreeMap<String, Vec<Kept>> = BTreeMap::new();
        stores::evict(
            &stores,
            &kept,
            &policies,
            &spared,
            self.budget()?,
            now,
            &mut |doomed| match doomed {
                Doomed::Store(i) => {
                    lines.push(providers.delete_store(self, &stores[i], now));
                    true
                }
                Doomed::Kept(i) => {
                    let (product, k) = &usage.kept[i];
                    lines.push(format!(
                        "asked {product} to delete its snapshot {} on {}, over the budget",
                        k.snapshot, k.provider
                    ));
                    asked.entry(product.clone()).or_default().push(k.clone());
                    true
                }
            },
        );
        let products: BTreeSet<&String> = usage.kept.iter().map(|(p, _)| p).collect();
        for product in products {
            self.write_requests(product, asked.remove(product).unwrap_or_default())?;
        }
        Ok(lines)
    }

    /// Writes requests/<product>.json, the snapshots eviction asks product to delete.
    fn write_requests(&self, product: &str, snapshots: Vec<Kept>) -> Result<(), String> {
        let path = self.folder.join("requests").join(format!("{product}.json"));
        let value = json!({
            "format": 1, "written_at": stores::now(),
            "snapshots": snapshots.iter().map(Kept::to_json).collect::<Vec<_>>(),
        });
        write_new(&path, &(pretty(&value) + "\n"))
            .map_err(|e| format!("couldn't write {}: {e}", path.display()))
    }

    /// Makes room for a snapshot of about needed bytes on provider, which answered that it has
    /// no room ([`stores::make_room`]), for a product, which reports what it uses and keeps now:
    /// deletes stores there past their repository's newest that nothing uses, when this user owns
    /// them, then has delete_kept delete product's kept snapshots, by index in report's `kept`,
    /// saying whether it did. A line for each deleted or not.
    pub fn make_room(
        &self,
        provider: &str,
        needed: Option<u64>,
        report: &Report,
        delete_kept: &mut dyn FnMut(usize) -> bool,
    ) -> Vec<String> {
        let stores = self.read();
        let mut usage = self.usage();
        usage.in_use.extend(report.in_use.iter().cloned());
        let spared = Spared {
            in_use: usage.in_use,
            unknown: BTreeSet::new(),
            recent: self.recent,
        };
        let owner = self.owner();
        let now = stores::now();
        let mut providers = Providers::default();
        let mut lines = vec![];
        let index = self.index();
        stores::make_room(
            &stores,
            &report.kept,
            provider,
            needed,
            &spared,
            now,
            &mut |doomed| match doomed {
                Doomed::Store(i) if owner => {
                    let s = &stores[i];
                    lines.push(providers.delete_store(self, s, now));
                    !index.exists(&s.snapshot)
                }
                Doomed::Store(_) => false,
                Doomed::Kept(i) => delete_kept(i),
            },
        );
        if lines.is_empty() && !owner {
            lines.push("left the stores to their owner, who alone deletes them".into());
        }
        lines
    }

    /// Writes repo's starter environment file ([`crate::starter`]) where products read it
    /// ([`Stores::environment_path`]), from the lockfiles on its default branch's newest commit,
    /// which eevee's clone of it fetches from `[stores] remote`, naming image, else
    /// [`crate::starter::IMAGE_PLACEHOLDER`]: what `eevee-env env init` runs. It never writes
    /// over a file there, and writes none when the branch holds no lockfile a setup step installs
    /// from. Returns what to tell the user.
    pub fn init_environment(&self, repo: &str, image: Option<&str>) -> Result<Vec<String>, String> {
        let path = self.environment_path(repo)?;
        if path.exists() {
            return Err(format!(
                "{} exists already; env init writes a new file only, so move it aside first to start over",
                path.display()
            ));
        }
        self.ready()?;
        let git = Git::new(self.clone_of(repo)?).stop_when(stopping);
        let head = git
            .default_head()
            .map_err(|why| format!("{repo}: couldn't read its default branch: {why}"))?;
        let files = crate::starter::files_at(&git, &head)?;
        let made = crate::starter::starter(
            &files,
            image.unwrap_or(crate::starter::IMAGE_PLACEHOLDER),
            repo,
            "eevee-env",
        );
        if made.tools.is_empty() {
            let names: Vec<&str> = crate::Tool::ALL
                .iter()
                .flat_map(|t| t.lockfiles().iter().copied())
                .collect();
            return Err(format!(
                "{repo}: found no lockfile a setup step installs from on its default branch ({}), so there is nothing to start the file from",
                names.join(", ")
            ));
        }
        made.write_new(&path)?;
        Ok(vec![
            format!("Wrote {}.", path.display()),
            format!(
                "{}add any private registry's host to setup_network and its token to setup_secrets, then delete its generated key.",
                match image {
                    Some(_) => "Check it, ",
                    None => "Name your image in it (`image`), ",
                }
            ),
        ])
    }

    /// The lines `eevee-env store status` prints: each repository with stores or a recipe, its
    /// stores, and its last build.
    pub fn status(&self) -> Vec<String> {
        let now = stores::now();
        let stores = self.read();
        let mut lines = vec![];
        for repo in self.status_repos(&stores) {
            lines.push(format!("{repo}:"));
            let mut mine: Vec<&Store> = stores.iter().filter(|s| s.repo == repo).collect();
            mine.sort_by_key(|s| std::cmp::Reverse(s.built_at));
            for s in &mine {
                lines.push(format!(
                    "  store of {} on {}, {}, built {}, last used {}, snapshot {}",
                    s.short_commit(),
                    s.provider,
                    stores::size(s.size_bytes),
                    ago(now - s.built_at),
                    ago(now - s.used()),
                    s.snapshot
                ));
            }
            if mine.is_empty() {
                lines.push("  no store yet".into());
            }
            let last = self.build_record(&repo);
            if self.building(&repo) {
                lines.push(format!(
                    "  building{} since {}",
                    last["commit"]
                        .as_str()
                        .map(|c| format!(" {}", &c[..c.len().min(12)]))
                        .unwrap_or_default(),
                    ago(now - last["started_at"].as_i64().unwrap_or(now))
                ));
            } else if last["ok"] == false {
                lines.push(format!(
                    "  last build failed {}: {}",
                    ago(now - last["ended_at"].as_i64().unwrap_or(now)),
                    last["error"].as_str().unwrap_or("")
                ));
            } else if last["ok"] == true {
                lines.push(format!(
                    "  last build took {} s, {}",
                    last["seconds"],
                    ago(now - last["ended_at"].as_i64().unwrap_or(now))
                ));
            }
        }
        if lines.is_empty() {
            lines.push(
                "No repository's environment file names a store, and no store is left.".into(),
            );
        }
        lines
    }

    /// What status says, as JSON: the folders, and each repository's stores and last build.
    pub fn status_json(&self) -> Value {
        let stores = self.read();
        let repos: Vec<Value> = self
            .status_repos(&stores)
            .into_iter()
            .map(|repo| {
                json!({
                    "repo": repo,
                    "stores": stores.iter().filter(|s| s.repo == repo).map(Store::to_json).collect::<Vec<_>>(),
                    "building": self.building(&repo),
                    "last_build": self.build_record(&repo),
                })
            })
            .collect();
        json!({
            "index": self.index().path(),
            "environments": self.environments,
            "repos": repos,
        })
    }

    /// The repositories status shows: those whose file names a store, and those with stores.
    fn status_repos(&self, stores: &[Store]) -> BTreeSet<String> {
        let mut repos: BTreeSet<String> = self
            .repos()
            .into_iter()
            .filter(|r| {
                self.environment(r, &Format::default())
                    .is_ok_and(|e| e.is_some_and(|e| e.file.store.is_some()))
            })
            .collect();
        repos.extend(stores.iter().map(|s| s.repo.clone()));
        repos
    }
}

/// Work to open from a store: the store, the pack of the objects the commits hold that its
/// commit lacks ([`Git::pack`], from the product's clone), the head to check out at
/// `<root>/head`, the store's checkout, where its setup installed the dependencies, which stay,
/// and maybe a second commit with the plain folder name under the root it goes in, as a worktree.
pub struct FromStore<'a> {
    pub store: &'a Store,
    pub pack: Vec<u8>,
    pub head: &'a str,
    pub second: Option<(&'a str, &'a str)>,
}

/// The store's layout, its second commit's folder `base` unless second names one; refused for a
/// store recorded before eevee built stores, which holds a product's layout only that product
/// knows.
fn layout_of(store: &Store, second: Option<&str>) -> Result<Layout, String> {
    let Some(archives) = store.archives.as_deref() else {
        return Err(format!(
            "the store of {} was recorded before eevee built stores, so only the product that built it knows its layout",
            store.short_commit()
        ));
    };
    Layout::new(archives, CHECKOUT, second.unwrap_or("base"), TAG).map_err(|e| e.message)
}

/// The store's checkout ([`Layout::checkout`]) of from's head over the store's own, with its
/// second commit beside it, run in the root, from the pack in parts in [`PACK_PARTS`] under it;
/// with memory, the second commit's worktree goes in memory when there is room, which only an
/// environment never snapshotted may take.
fn store_checkout(from: &FromStore, memory: bool) -> Result<Run, String> {
    let layout = layout_of(from.store, from.second.map(|(_, folder)| folder))?;
    let commit = from.second.map_or("", |(commit, _)| commit);
    let memory = if memory { "memory" } else { "" };
    Ok(Run::sh(
        &layout.checkout(),
        [PACK_PARTS, from.head, commit, memory].map(str::to_string),
    )
    .cwd(ROOT))
}

/// command as one shell line that runs it in its folder, for a command that runs from any
/// folder, such as an eevee session's before command, which runs where the agent starts.
fn shell_line(command: &Run) -> String {
    let argv: Vec<String> = command
        .argv
        .iter()
        .map(|a| crate::steps::quote(a))
        .collect();
    let cwd = command.cwd.as_deref().unwrap_or(ROOT);
    format!("cd {} && {}", crate::steps::quote(cwd), argv.join(" "))
}

/// What work opened from a store first puts in and runs, as [`runner::Open`]'s `puts` and
/// `checkout`, in the root: the pack in parts, and the store's checkout ([`Layout::checkout`]) of
/// the head over the store's own, with the second commit beside it. A store recorded before eevee
/// built stores holds a product's layout, which only that product knows.
pub fn checkout_from(from: FromStore) -> Result<(Vec<Put>, Run), String> {
    let command = store_checkout(&from, true)?;
    let puts = vec![Put {
        at: format!("{ROOT}/{PACK_PARTS}"),
        bytes: from.pack,
        doing: "put the store checkout's pack".into(),
    }];
    Ok((puts, command))
}

/// A file or folder of this machine that a session's environment gets at an absolute path,
/// writable, as eevee's `ProviderPlacement::mounts` takes it (`eevee::spec::Mount` with
/// `read_only: false`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub local: PathBuf,
    pub at: PathBuf,
}

/// Where an eevee session on a provider starts from a store, for a product whose work is a
/// session (it pauses, so it can't run in an environment [`Runner::open`] made): its
/// `ProviderPlacement::from_snapshot`, its `mounts`, and its `RunSpec::before` commands, which
/// eevee runs in each environment the session starts or resumes in, as root, before the agent
/// starts. A session takes files of this machine only as mounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPlacement {
    pub snapshot: String,
    pub mounts: Vec<Mount>,
    pub before: Vec<String>,
}

/// Places an eevee session on a store ([`SessionPlacement`]), as [`checkout_from`] does work the
/// runner opens: from the store's snapshot, with the head checked out at `<root>/head` over the
/// store's own checkout, where its setup installed the dependencies, and with `from.second` a
/// commit beside it as a worktree. The pack goes in folder, a folder of the product's own that
/// holds nothing else, as files `part-0000`, `part-0001`, … of at most part bytes each (products
/// pass [`runner::PUT_PART`]; a test, less), which replace any parts an earlier placement left
/// there; the session mounts folder at `<root>/.eevee-store-pack`, and its before command joins
/// the parts in order and checks the commits out, then unpacks the store's archives, in memory
/// when there is room. An empty pack mounts nothing.
///
/// The product keeps folder as it is until the session ends: eevee gives each environment the
/// session resumes in its mounts again from this machine and reruns the before command there.
/// Each such environment starts from the store's snapshot, so the rerun checks the same commits
/// out over the same files, as the start did; the agent's work since, which that environment
/// lacks, is the product's to carry (README's "Pausing and resuming").
///
/// eevee puts a session's mounts in parts, up to 256 MiB together, so a hit's pack, which a
/// lookup's `pack_most` bounds, reaches a session this way when `pack_most` is up to that; a
/// larger mount is refused when the session starts. A near miss is topped up
/// ([`Stores::prepare`]), whose setup environment takes any pack in parts, and the session
/// starts from [`Topped::session`].
pub fn session_from(
    from: FromStore,
    folder: &Path,
    part: usize,
) -> Result<SessionPlacement, String> {
    let command = store_checkout(&from, true)?;
    write_parts(folder, &from.pack, part).map_err(|e| {
        format!(
            "couldn't write the store checkout's pack in {}: {e}",
            folder.display()
        )
    })?;
    let mounts = match from.pack.is_empty() {
        true => vec![],
        false => vec![Mount {
            local: folder.to_path_buf(),
            at: Path::new(ROOT).join(PACK_PARTS),
        }],
    };
    Ok(SessionPlacement {
        snapshot: from.store.snapshot.clone(),
        mounts,
        before: vec![shell_line(&command)],
    })
}

/// Writes bytes in folder as files `part-0000`, … of at most part bytes, which sort in order,
/// first removing the `part-` files there, so an earlier, larger pack's last parts don't follow.
fn write_parts(folder: &Path, bytes: &[u8], part: usize) -> std::io::Result<()> {
    fs::create_dir_all(folder)?;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("part-") {
            fs::remove_file(entry.path())?;
        }
    }
    for (n, chunk) in bytes.chunks(part.clamp(1, runner::PUT_PART)).enumerate() {
        fs::write(folder.join(format!("part-{n:04}")), chunk)?;
    }
    Ok(())
}

/// The variable a top-up's setup ([`top_up`]) sees set to the store's commit, so it can tell
/// what changed since, such as which migrations the store's databases lack.
pub const STORE_COMMIT: &str = "EEVEE_STORE_COMMIT";

/// A near miss to top up ([`Stores::prepare`], [`top_up`]).
pub struct TopUp<'a> {
    /// The near miss's store ([`Lookup::Near`]), the pack of the objects the head and the second
    /// commit hold that its commit lacks, the head, and maybe the second commit and its folder,
    /// as for work opened from a store.
    pub from: FromStore<'a>,
    /// The commit the change branched from: the files that differ from it to the head are the
    /// change's, whose projects the setup's `changed` steps install.
    pub base: &'a str,
    /// The product's clone, which lists those files.
    pub git: &'a Git,
    /// The setup environment's idempotency key, how long it may live, and when its snapshot
    /// must be made.
    pub key: String,
    pub lifetime: Duration,
    pub deadline: Instant,
    /// Makes the setup's secrets on this machine, just before the setup runs, as a store's
    /// build does.
    pub mint: &'a dyn Fn() -> crate::Minted,
    /// Takes the setup's newest line about every second, and its log once it ends, each
    /// secret's value replaced.
    pub noted: &'a dyn Fn(&str),
    pub logged: &'a dyn Fn(&str),
}

/// A snapshot a top-up made ([`Stores::prepare`]): the change's checkouts over a store's, with
/// the change's dependency difference installed and the store's folders kept as archives again.
/// It is the product's: it reports it as kept ([`Report::kept`], [`Topped::kept`]) and deletes
/// it when it no longer needs it, or when eviction asks ([`Stores::requests`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Topped {
    /// The snapshot, on the provider the runner speaks to, named provider in eevee's config.
    pub snapshot: String,
    pub provider: String,
    /// The snapshot of the store it was made from.
    pub store: String,
    /// The image's `PATH`, as the setup environment had it.
    pub path: String,
    /// Its root's size in bytes.
    pub bytes: Option<u64>,
    /// The start of what the setup printed on its standard output, and how long it took.
    pub shown: String,
    pub setup_took: Option<Duration>,
    /// The store's archives' folder and the second commit's folder (`base` without one).
    archives: String,
    worktree: String,
}

impl Topped {
    /// What work opened from it runs first, as [`runner::Open`]'s `checkout`, with no puts: it
    /// holds the checkouts, so this only unpacks the store's archives, in memory when there is
    /// room, and points the worktree and the repository at each other.
    pub fn checkout(&self) -> Run {
        let layout = Layout::new(&self.archives, CHECKOUT, &self.worktree, TAG)
            .expect("a top-up's layout was checked when it was made");
        Run::sh(
            &layout.checkout(),
            ["", "", "", "memory"].map(str::to_string),
        )
        .cwd(ROOT)
    }

    /// Places an eevee session on it ([`SessionPlacement`]): no mounts, and [`Topped::checkout`]
    /// as its before command, which each environment the session resumes in runs again from the
    /// same snapshot.
    pub fn session(&self) -> SessionPlacement {
        SessionPlacement {
            snapshot: self.snapshot.clone(),
            mounts: vec![],
            before: vec![shell_line(&self.checkout())],
        }
    }

    /// It as a snapshot the product keeps ([`Report::kept`]), last used at used (Unix seconds),
    /// in use by its work now or not.
    pub fn kept(&self, used: i64, in_use: bool) -> Kept {
        Kept {
            provider: self.provider.clone(),
            snapshot: self.snapshot.clone(),
            bytes: self.bytes,
            used,
            in_use,
            counts: true,
        }
    }
}

/// Tops up a near miss's store with runner, the product's, whose file is the repository's
/// environment file and whose root is [`ROOT`], as Whooper's reviews do: a setup environment
/// from the store's snapshot (a copy; the store itself is never written) gets the pack in parts
/// and checks the head, and the second commit, out over the store's checkout, without memory, as
/// it is snapshotted after; unpacks the store's archives; runs the file's `setup` (not the
/// store's) with the setup's secrets, minted just before, its `changed` steps installing the
/// projects of the files that differ from `top.base` to the head, its settings in the store's
/// settings file, and [`STORE_COMMIT`] set to the store's commit; keeps the store's folders as
/// archives again ([`Layout::rearchive`]); then, as [`Runner::prepare`] does every setup, fails
/// when a file holds a setup secret's value, and measures and snapshots it. With no `setup`, it
/// only checks out. The snapshot is never recorded as a store: it holds what a change's own
/// setup installed, which no other work may start from.
pub fn top_up(runner: &Runner, top: TopUp) -> Result<Topped, BuildFailed> {
    let TopUp {
        from,
        base,
        git,
        key,
        lifetime,
        deadline,
        mint,
        noted,
        logged,
    } = top;
    if runner.root() != ROOT {
        return Err(BuildFailed::Before(format!(
            "a top-up's runner must keep {ROOT}, where the store's snapshot is, not {}",
            runner.root()
        )));
    }
    let store = from.store;
    let worktree = from.second.map_or("base", |(_, folder)| folder);
    let layout = layout_of(store, Some(worktree)).map_err(BuildFailed::Before)?;
    let checkout = store_checkout(&from, false).map_err(BuildFailed::Before)?;
    let file = runner.file();
    let script = match &file.setup {
        Some(setup) => {
            let changes = match git.changed_between(base, from.head) {
                Ok(files) => crate::Changes::Files(files),
                Err(why) => {
                    runner.hooks().say(&format!(
                        "couldn't list the change's files ({why}), so the setup's steps install every project"
                    ));
                    crate::Changes::Everything
                }
            };
            let mut context = crate::Context::new(CHECKOUT, ROOT)
                .map_err(|e| BuildFailed::Before(e.to_string()))?;
            if let Some(settings) = &store.settings_file {
                context = context
                    .settings_file(settings)
                    .map_err(|e| BuildFailed::Before(e.to_string()))?;
            }
            let context = context.changes(changes).secrets(file.secret_names());
            Some(format!(
                "{STORE_COMMIT}={}; export {STORE_COMMIT}\n{}",
                crate::steps::quote(&store.commit),
                setup.script(&context)
            ))
        }
        None => None,
    };
    let made = runner
        .prepare(runner::Prepare {
            from: Some(SnapshotId(store.snapshot.clone())),
            key,
            lifetime,
            deadline,
            puts: vec![Put {
                at: format!("{ROOT}/{PACK_PARTS}"),
                bytes: from.pack,
                doing: "put the store checkout's pack".into(),
            }],
            checkout: Some(runner::Checkout {
                command: checkout,
                doing: "check out the change over the store".into(),
                limit: CHECKOUT_LIMIT,
            }),
            setup: script.map(|script| (script, mint)),
            after: vec![(
                Run::sh(&layout.rearchive(), Vec::<String>::new()),
                "archive the topped-up folders again".into(),
                true,
            )],
            measure: true,
            noted,
            logged,
        })
        .map_err(BuildFailed::Run)?;
    Ok(Topped {
        snapshot: made.snapshot.0,
        provider: runner.name().to_string(),
        store: store.snapshot.clone(),
        path: made.path,
        bytes: made.bytes,
        shown: made.shown,
        setup_took: made.setup_took,
        archives: layout.archives().to_string(),
        worktree: worktree.to_string(),
    })
}

/// Opens a work sandbox from a store with runner ([`Runner::open`]): work's request from the
/// store's snapshot, the checkout [`checkout_from`] gives, and the file's `start` command held
/// running; its checkout and start go without work's secrets. what names it in a failure, such as
/// `the task's sandbox`.
pub fn open_from(
    runner: &Arc<Runner>,
    from: FromStore,
    work: runner::Work,
    deadline: Instant,
    what: &str,
) -> Result<Opening, String> {
    let snapshot = SnapshotId(from.store.snapshot.clone());
    let (puts, checkout) = checkout_from(from)?;
    let unset = work.secrets.clone();
    let request = runner.work_request(runner::Work {
        from: Some(snapshot),
        ..work
    });
    Ok(runner.open(
        runner::Open {
            request,
            puts,
            checkout: Some((checkout, "the checkout from the dependency store".into())),
            checkout_limit: runner::START_LIMIT,
            start: true,
            hold: true,
            unset,
            deadline,
            what: what.into(),
        },
        None,
    ))
}

/// The hooks of a store's build: its labels, the stop, and its log on standard error.
struct BuildHooks {
    stores: Stores,
    owner: String,
    repo: String,
    run: String,
    provider: String,
}

impl BuildHooks {
    /// The labels every build of the repository's environments carry.
    fn repo_labels(&self) -> Labels {
        Labels::from([
            ("owner".to_string(), self.owner.clone()),
            ("product".to_string(), "eevee-env".to_string()),
            ("job".to_string(), "store".to_string()),
            ("repo".to_string(), self.repo.clone()),
        ])
    }
}

impl Hooks for BuildHooks {
    fn labels(&self, role: Role) -> Labels {
        let mut labels = self.repo_labels();
        labels.insert("run".into(), self.run.clone());
        labels.insert(
            "phase".into(),
            match role {
                Role::Setup => "setup",
                Role::Work => "work",
            }
            .into(),
        );
        labels
    }

    fn stopped(&self) -> bool {
        stopping()
    }

    fn created(&self, id: &EnvironmentId, _role: Role) {
        eprintln!("eevee-env: created environment {}", id.0);
    }

    fn deleted(&self, id: &EnvironmentId, result: Result<(), &SandboxError>) {
        if let Err(e) = result {
            eprintln!(
                "eevee-env: couldn't delete environment {}, which the next build of the repository deletes: {e}",
                id.0
            );
        }
    }

    fn make_room(&self, error: &SandboxError, needed: Option<u64>) {
        eprintln!(
            "eevee-env: provider {} has no room for the store's snapshot ({error}), so eevee deletes old stores nothing uses and tries once more",
            self.provider
        );
        let lines = self
            .stores
            .make_room(&self.provider, needed, &Report::default(), &mut |_| false);
        for line in lines {
            eprintln!("eevee-env: {line}");
        }
    }

    fn say(&self, line: &str) {
        eprintln!("eevee-env: {line}");
    }
}

/// The providers eviction deletes from, each started once.
#[derive(Default)]
struct Providers(BTreeMap<String, Result<Provider, String>>);

impl Providers {
    fn get(&mut self, config: &Config, name: &str) -> Result<&Provider, String> {
        let started = self.0.entry(name.to_string()).or_insert_with(|| {
            let command = config.provider_command(name).map_err(|e| e.to_string())?;
            let options = config.provider_options(name).map_err(|e| e.to_string())?;
            match (command, options) {
                (Some(command), Some(options)) => Provider::spawn(&command, &options, &[])
                    .map_err(|e| format!("couldn't start provider {name}: {e}")),
                _ => Err(format!("eevee's config no longer names provider {name}")),
            }
        });
        started.as_ref().map_err(|e| e.clone())
    }

    /// Deletes store s from its provider and then from the index; says what it did.
    fn delete_store(&mut self, stores: &Stores, s: &Store, now: i64) -> String {
        let provider = match self.get(&stores.config, &s.provider) {
            Ok(provider) => provider,
            Err(why) => {
                return format!(
                    "{}: couldn't delete the store of {}: {why}",
                    s.repo, s.commit
                );
            }
        };
        match provider.delete_snapshot(&SnapshotId(s.snapshot.clone())) {
            Ok(()) => match stores
                .index()
                .change(|all| all.retain(|x| x.snapshot != s.snapshot))
            {
                Ok(()) => format!(
                    "{}: deleted the store of {} ({}), last used {}",
                    s.repo,
                    s.short_commit(),
                    stores::size(s.size_bytes),
                    ago(now - s.used())
                ),
                Err(e) => format!(
                    "{}: deleted the store of {} but couldn't drop it from the index: {e}",
                    s.repo, s.commit
                ),
            },
            Err(e) => format!("{}: couldn't delete the store of {}: {e}", s.repo, s.commit),
        }
    }
}

/// A build's failure in words.
fn failure_text(failure: &Failure) -> String {
    failure.to_string()
}

/// seconds as "3 minutes ago" and so on.
pub fn ago(seconds: i64) -> String {
    let (n, unit) = match seconds.max(0) {
        s if s < 120 => (s, "second"),
        s if s < 7200 => (s / 60, "minute"),
        s if s < 2 * 86400 => (s / 3600, "hour"),
        s => (s / 86400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// repo's owner and name, refusing what isn't `owner/name` of letters, digits, and `._-`.
fn repo_name(repo: &str) -> Result<(&str, &str), String> {
    let part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    match repo.split_once('/') {
        Some((owner, name)) if part(owner) && part(name) => Ok((owner, name)),
        _ => Err(format!("{repo} is not a repository's owner/name")),
    }
}

/// Refuses a product name that isn't lowercase letters, digits, and `-`.
fn check_product(product: &str) -> Result<(), String> {
    let ok = !product.is_empty()
        && product.len() <= 40
        && product
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    match ok {
        true => Ok(()),
        false => Err(format!(
            "{product} is not a product's name: lowercase letters, digits, and -"
        )),
    }
}

/// The owner label of the environments of the stores in folder: a hash of its canonical path.
fn owner_label(folder: &Path) -> String {
    let folder = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let digest = Sha256::digest(folder.display().to_string().as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// repo as a label's value: letters, digits, `_`, and `-`, at most 54 characters, ending in a
/// letter or digit.
fn label_value(repo: &str) -> String {
    let mut value: String = repo
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() || c == '_' {
            true => c,
            false => '-',
        })
        .take(54)
        .collect();
    while value.ends_with(['-', '_']) {
        value.pop();
    }
    value
}

/// Whether the process pid is alive, as another user's is too.
fn alive(pid: i64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks the process.
    let killed = unsafe { libc::kill(pid, 0) };
    killed == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The object at key of v, made when missing.
fn object<'a>(v: &'a mut Value, key: &str) -> &'a mut serde_json::Map<String, Value> {
    if !v[key].is_object() {
        v[key] = json!({});
    }
    v[key].as_object_mut().expect("an object")
}

/// The array at key of v, made when missing.
fn array<'a>(v: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    if !v[key].is_array() {
        v[key] = json!([]);
    }
    v[key].as_array_mut().expect("an array")
}

/// The JSON of the file at path, a plain file, read without following a link or waiting on what
/// isn't a file, such as a FIFO another user put in `usage/`, at most [`USAGE_MOST`] bytes.
fn read_json(path: &Path) -> Option<Value> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(USAGE_MOST).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Writes text to path whole: a new file, every user may read, renamed over it.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = name_of(path).unwrap_or_default();
    let new = dir.join(format!(".{name}.{}.new", std::process::id()));
    let _ = fs::remove_file(&new);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&new)?;
    file.write_all(text.as_bytes())?;
    drop(file);
    fs::rename(&new, path)
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).expect("JSON values encode")
}

/// The entries of dir, in order; none when it can't be read.
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

fn name_of(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}

/// An exclusive flock on file, held until it drops, waiting for it.
struct Flock<'a>(&'a fs::File);

impl Drop for Flock<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor the caller owns.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn flock(file: &fs::File) -> std::io::Result<Flock<'_>> {
    use std::os::fd::AsRawFd;
    // SAFETY: flock on a descriptor the caller owns.
    match unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } {
        0 => Ok(Flock(file)),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// An exclusive flock on file if no one holds one, else None.
fn try_flock(file: &fs::File) -> std::io::Result<Option<Flock<'_>>> {
    use std::os::fd::AsRawFd;
    // SAFETY: flock on a descriptor the caller owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(Flock(file)));
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        true => Ok(None),
        false => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_names_are_checked() {
        assert_eq!(
            label_value("example-org/example.repo"),
            "example-org-example-repo"
        );
        assert_eq!(label_value("o/r."), "o-r");
        assert!(repo_name("o/r").is_ok());
        for bad in ["o", "o/", "/r", "o/r/x", "../r", "o/..", "o r/x"] {
            assert!(repo_name(bad).is_err(), "{bad}");
        }
        assert!(check_product("prompting-time").is_ok());
        assert!(check_product("Whooper").is_err() && check_product("a/b").is_err());
        assert_eq!(ago(30), "30 seconds ago");
        assert_eq!(ago(3600), "60 minutes ago");
        assert_eq!(ago(86400), "24 hours ago");
    }

    #[test]
    fn a_process_that_runs_is_alive_and_one_that_ended_is_not() {
        assert!(alive(std::process::id() as i64));
        let mut child = std::process::Command::new("true").spawn_locked().unwrap();
        let pid = child.id() as i64;
        child.wait().unwrap();
        assert!(!alive(pid));
        assert!(!alive(0) && !alive(-1));
    }
}
