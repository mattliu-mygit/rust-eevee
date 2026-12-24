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
//! before the same state builds again. Then it evicts ([`Stores::evict`]). [`Stores::build`]
//! (`eevee-env store build`) holds off the same way on its own, from the build's record, which
//! outlives every process: when the last build, from the same environment file, failed less than
//! [`RETRY_AFTER`] ago, it builds nothing and returns [`NotBuilt::HeldOff`], unless forced. A build
//! a signal stopped ([`stopping`]) is no failure: its record says `stopped`, it returns
//! [`NotBuilt::Stopped`], and it holds nothing off, in a sync or a build. A build is
//! [`build`] in eevee's layout ([`crate::stores::CHECKOUT`],
//! [`crate::stores::ARCHIVES`], [`crate::stores::SETTINGS_FILE`]), with
//! [`crate::stores::VARIABLE`] set, its environments labelled `product=eevee-env`, `job=store`,
//! the repository, and the run; it first deletes any environment an earlier build of the
//! repository left (`Runner::sweep`).
//!
//! **Products** don't build or evict: they call what [`crate::from_store`] holds. A product finds
//! a store for its work ([`Stores::find`]: hit, near miss, or miss), which records the store as
//! used by it; opens work from a hit ([`crate::from_store::open_from`],
//! [`crate::from_store::FromStore`]), or places an eevee session on it
//! ([`crate::from_store::session_from`]); tops up a near miss in a setup environment of its own,
//! whose snapshot it keeps ([`Stores::prepare`], [`crate::from_store::Topped`]); holds a store
//! while its work runs ([`Stores::hold`], [`Stores::release`]); reports what it uses and the
//! snapshots of its own it keeps ([`Stores::report`]), which eviction counts against the budget;
//! and deletes those eviction asks it to ([`Stores::requests`]), since only it knows whether its
//! work still needs one. A product that has no room for a snapshot frees some at once with
//! [`Stores::make_room`]. [`Stores::init_environment`] (`eevee-env env init`) writes a repository's starter environment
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
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eevee_sandbox::client::Provider;
use eevee_sandbox::config::{Config, ProviderSpec};
use eevee_sandbox::error::Error as SandboxError;
use eevee_sandbox::types::{EnvironmentId, SnapshotId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::file::{EnvironmentFile, Format};
use crate::from_store::Report;
use crate::prepare::Layout;
use crate::runner::{Checkout, Command as Run, Failure, Hooks, Labels, Prepare, Put, Role, Runner};
use crate::stores::{
    self, ARCHIVES, Branch, CHECKOUT, Doomed, Due, Git, Index, Kept, LastBuild, PARTS, Policy,
    ROOT, SETTINGS_FILE, Spared, Store, Target, VARIABLE, digest, hex, recipe_key,
};
use eevee_os::fs::write_atomic;
use eevee_os::signals::stopping;
use eevee_os::spawn::Spawn;

/// The variable naming the state folder to use instead of the default one.
pub const STATE_VARIABLE: &str = "EEVEE_STATE";
/// The table of eevee's config that holds the stores' settings, and names their provider as its
/// `build` job.
pub const SECTION: &str = "stores";
/// `[stores] budget_gb` when the config leaves it out.
pub const BUDGET_GB: f64 = 50.0;
/// `[stores] remote` when the config leaves it out; `{repo}` is the repository's `owner/name`.
pub const REMOTE: &str = "https://github.com/{repo}.git";
/// How long after a build failed the same state builds again: a sync waits this long to build the
/// same recipe and lockfiles, and [`Stores::build`] to build from the same environment file.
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
pub(crate) const CHECKOUT_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long a product's report of what it uses counts: one older is a product that stopped
/// reporting, whose `in_use` no longer spares a store.
pub const FRESH: i64 = 3600;
/// The most of a usage file the owner reads.
const USAGE_MOST: u64 = 1 << 20;
/// What names the folders in memory a checkout from a store makes ([`Layout`]'s tag).
pub(crate) const TAG: &str = "eevee";

/// The machine's state folder: `$EEVEE_STATE`, else `$XDG_STATE_HOME/eevee`, else
/// `~/.local/state/eevee` ([`eevee_os::dirs::state_dir`]).
pub fn state_dir() -> Result<PathBuf, String> {
    eevee_os::dirs::state_dir("eevee", Some(STATE_VARIABLE)).map_err(|e| e.to_string())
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
    read_environment_digest(path, format).map(|(env, _)| env)
}

/// [`read_environment`], with a digest of what the file says besides `generated`, which a build
/// records to know the file it built from.
fn read_environment_digest(path: &Path, format: &Format) -> Result<(Environment, String), String> {
    let at = |why: String| format!("{}: {why}", path.display());
    let text = fs::read_to_string(path).map_err(|e| at(format!("can't read it: {e}")))?;
    let mut value: Value =
        serde_json::from_str(&text).map_err(|e| at(format!("it is not JSON: {e}")))?;
    let generated = value
        .as_object_mut()
        .and_then(|o| o.remove("generated"))
        .is_some();
    let text = value.to_string();
    let file = EnvironmentFile::parse(&text, format).map_err(|e| at(e.message))?;
    let digest = hex(&Sha256::digest(text.as_bytes())[..8]);
    Ok((
        Environment {
            path: path.to_path_buf(),
            file,
            generated,
        },
        digest,
    ))
}

/// What every product's usage file says, together.
#[derive(Default)]
pub(crate) struct Usage {
    /// When each store was last used, by snapshot.
    pub(crate) used: BTreeMap<String, i64>,
    /// The stores' snapshots work uses now: fresh reports' and live holds'.
    pub(crate) in_use: BTreeSet<String>,
    /// The snapshots each product keeps, with the product's name.
    pub(crate) kept: Vec<(String, Kept)>,
}

/// The dependency stores of this machine.
#[derive(Clone, Debug)]
pub struct Stores {
    folder: PathBuf,
    environments: PathBuf,
    config: Config,
    /// How recently a store was used for eviction to spare it ([`Stores::recent_use`]).
    pub(crate) recent: i64,
    build_wait: Duration,
    /// How long after a build failed the same state builds again ([`Stores::retry_after`]).
    retry_after: i64,
    git_limit: Duration,
    clone_limit: Duration,
    /// The variables git runs without ([`Stores::git_without`]).
    git_without: Vec<String>,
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
            retry_after: RETRY_AFTER,
            git_limit: stores::GIT_LIMIT,
            clone_limit: stores::CLONE_LIMIT,
            git_without: Vec::new(),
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

    /// Builds the same state again only seconds after a build of it failed, fewer than
    /// [`RETRY_AFTER`], such as a test's: in a sync, and in [`Stores::build`].
    pub fn retry_after(mut self, seconds: i64) -> Stores {
        self.retry_after = seconds.clamp(0, RETRY_AFTER);
        self
    }

    /// Gives each git command at most limit, less than [`stores::GIT_LIMIT`], and a repository's
    /// first clone at most limit, less than [`stores::CLONE_LIMIT`], such as a test's.
    pub fn git_limit(mut self, limit: Duration) -> Stores {
        self.git_limit = limit.min(stores::GIT_LIMIT);
        self.clone_limit = limit.min(stores::CLONE_LIMIT);
        self
    }

    /// Runs each git command, its clones, syncs, and builds' among them, without the variables in
    /// names ([`Git::without`]), such as secrets the product's process holds.
    pub fn git_without(mut self, names: &[impl AsRef<str>]) -> Stores {
        self.git_without = names.iter().map(|n| n.as_ref().to_string()).collect();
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
    pub(crate) fn ready(&self) -> Result<(), String> {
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

    /// [`Stores::environment`], with the digest of the file a build records.
    fn environment_digest(
        &self,
        repo: &str,
        format: &Format,
    ) -> Result<Option<(Environment, String)>, String> {
        let path = self.environment_path(repo)?;
        if !path.exists() {
            return Ok(None);
        }
        read_environment_digest(&path, format).map(Some)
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

    /// The stores the index records, each last used when the index or any product says, or why
    /// the index can't be read ([`Index::read`]).
    pub fn read(&self) -> Result<Vec<Store>, String> {
        let mut stores = self.index().read().map_err(|e| e.to_string())?;
        let usage = self.usage();
        for s in &mut stores {
            if let Some(&used) = usage.used.get(&s.snapshot) {
                s.last_used_at = s.last_used_at.max(used);
            }
        }
        Ok(stores)
    }

    /// What every product's usage file says.
    pub(crate) fn usage(&self) -> Usage {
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
        usage
    }

    /// Whether a build of repo runs now.
    pub fn building(&self, repo: &str) -> bool {
        let Ok(dir) = self.repo_folder(repo) else {
            return false;
        };
        match fs::File::open(dir.join("build.lock")) {
            Ok(file) => file.try_lock().is_err(),
            Err(_) => false,
        }
    }

    /// The record of repo's last build: building now, or how it ended; None when it has none
    /// it can read.
    fn build_record(&self, repo: &str) -> Option<BuildRecord> {
        let dir = self.repo_folder(repo).ok()?;
        serde_json::from_value(read_json(&dir.join("build.json"))?).ok()
    }

    fn write_build_record(&self, repo: &str, record: &BuildRecord) -> Result<(), String> {
        let dir = self.repo_folder(repo)?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(record).expect("a build record encodes") + "\n";
        write_atomic(&dir.join("build.json"), text.as_bytes(), 0o644)
            .map_err(|e| format!("couldn't write {}: {e}", dir.join("build.json").display()))
    }

    /// git on clone, each command within `git_limit`, stopped by a signal ([`stopping`]), and
    /// without the variables `git_without` names.
    fn git(&self, clone: &Path) -> Git {
        Git::new(clone)
            .limit(self.git_limit)
            .stop_when(stopping)
            .without(&self.git_without)
    }

    /// eevee's clone of repo ([`Stores::clone_path`]), made from `[stores] remote` when there is
    /// none: blob-less, as lockfiles are compared by blob ID, within `clone_limit`, and otherwise
    /// like every other git command ([`Stores::git`]).
    fn clone_of(&self, repo: &str) -> Result<PathBuf, String> {
        let clone = self.clone_path(repo)?;
        if clone.join(".git").is_dir() {
            return Ok(clone);
        }
        let remote = self.remote(repo)?;
        let name = format!(
            ".{}.{}",
            name_of(&clone).unwrap_or_default(),
            std::process::id()
        );
        let making = clone.with_file_name(&name);
        let _ = fs::remove_dir_all(&making);
        let parent = clone.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let cloned = self.git(parent).limit(self.clone_limit).run(
            &[
                "clone",
                "--quiet",
                "--filter=blob:none",
                "--no-checkout",
                &remote,
                &name,
            ],
            None,
        );
        if let Err(why) = cloned {
            let _ = fs::remove_dir_all(&making);
            return Err(format!("couldn't clone {remote}: {why}"));
        }
        fs::rename(&making, &clone).map_err(|e| e.to_string())?;
        Ok(clone)
    }

    /// For each repository whose environment file names a store, starts a build, with me (the
    /// command that runs this program, such as `["eevee-env"]`) and `store build <repo>`, in a
    /// session of its own, when a store is due on the default branch; then evicts. A line per
    /// repository, with quiet only for one where it started a build or something failed. An index
    /// it can't read ([`Index::read`]) is an error, and nothing builds; each entry of it that
    /// isn't a store it can read gets a line, quiet or not ([`Index::unread`]).
    pub fn sync(&self, me: &[String], quiet: bool) -> Result<Vec<String>, String> {
        self.ready()?;
        // Not as an empty index, which would make every repository's build due.
        let mut lines = self.index().unread().map_err(|e| e.to_string())?;
        let now = stores::now();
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
        let branch = match self.git(&clone).branch(file) {
            Some(Ok(branch)) => branch,
            Some(Err(why)) => return (format!("couldn't read its default branch: {why}"), true),
            None => return ("its environment file names no store".into(), false),
        };
        let target = Target {
            provider,
            repo,
            file,
        };
        let last = self.build_record(repo).map(BuildRecord::last);
        let why = match self
            .index()
            .sync(target, &branch, last.as_ref(), now, self.retry_after)
        {
            Err(e) => return (e.to_string(), true),
            Ok(Due::Fits(store)) => {
                return (
                    format!(
                        "its store of {} matches the default branch's lockfiles",
                        store.short_commit()
                    ),
                    false,
                );
            }
            Ok(Due::Failed(error)) => {
                return (
                    format!(
                        "its last build failed, so it builds again {} after: {error}",
                        span(self.retry_after, true)
                    ),
                    false,
                );
            }
            Ok(Due::Build(why)) => why,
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

    /// Starts `<me> store build --force <repo>` in a session of its own, which outlives the
    /// caller, its output in the repository's `build.log`. It builds even when the repository's
    /// last build failed recently: whether that holds it off is the caller's to check first, as a
    /// sync does by the default branch's state and `store rebuild` by [`Stores::held`].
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
            .args(["store", "build", "--force", repo])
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

    /// Why repo's next build would be held off ([`NotBuilt::HeldOff`]): its last build, from the
    /// environment file as it is now, failed less than [`RETRY_AFTER`] ago, after it read the
    /// default branch. None when it would build: the file changed since, the time is past, its
    /// last build didn't fail or failed earlier, as when git couldn't reach the remote, a signal
    /// stopped it, or it ran before builds recorded their file. An error when the file can't be
    /// read.
    pub fn held(&self, repo: &str) -> Result<Option<HeldOff>, String> {
        Ok(match self.environment_digest(repo, &Format::default())? {
            Some((_, file)) => self.held_from(repo, &file, stores::now()),
            None => None,
        })
    }

    /// [`Stores::held`] for the file whose digest is file, at now.
    fn held_from(&self, repo: &str, file: &str, now: i64) -> Option<HeldOff> {
        let record = self.build_record(repo)?;
        let ended_at = record.ended_at?;
        let held = record.ok == Some(false)
            && !record.stopped
            && record.file.as_deref() == Some(file)
            && record.lockfiles.is_some()
            && now - ended_at < self.retry_after;
        held.then(|| HeldOff {
            repo: repo.to_string(),
            run: record.run,
            ended_at,
            retry_at: ended_at + self.retry_after,
            error: record.error.unwrap_or_default(),
            now,
        })
    }

    /// Builds a store of repo from its default branch's newest commit on the remote, then
    /// evicts. Returns what it did, a line for the build and one for each store eviction deleted.
    ///
    /// When another build of repo runs, it builds nothing: it waits for that build to end, at most
    /// [`BUILD_WAIT`], and returns what it did, so the caller finds its store in the index, or its
    /// error. When that build left no end in its record, as when it was killed, or a signal
    /// stopped it, this one builds.
    ///
    /// With [`AfterFailure::HoldOff`], it builds nothing when its last build, from the same
    /// environment file, failed less than [`RETRY_AFTER`] ago ([`Stores::held`]): it returns
    /// [`NotBuilt::HeldOff`], which says that failure. [`AfterFailure::Build`] builds anyway, as
    /// after fixing what the file doesn't hold, such as a secret.
    ///
    /// A signal ([`stopping`]) stops it, deleting what it made, with [`NotBuilt::Stopped`]; its
    /// record says `stopped` and no `ok`, so the stop holds no build off.
    pub fn build(&self, repo: &str, after_failure: AfterFailure) -> Result<Vec<String>, NotBuilt> {
        self.ready()?;
        let dir = self.repo_folder(repo)?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("build.lock"))
            .map_err(|e| e.to_string())?;
        // Held until lock drops at the end.
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                eprintln!(
                    "eevee-env: {repo}: waits for the build of its store that runs, at most {} min",
                    self.build_wait.as_secs() / 60
                );
                self.wait_for_build(repo, &lock)?;
                if let Some(said) = self.what_it_built(repo) {
                    return said.map_err(NotBuilt::Failed);
                }
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.to_string().into()),
        }
        let (env, file) = match self.environment_digest(repo, &Format::default())? {
            Some((env, file)) if env.file.store.is_some() => (env, file),
            Some(_) => return Err(format!("{repo}: its environment file names no store").into()),
            None => {
                return Err(format!(
                    "{repo}: it has no environment file at {}",
                    self.environment_path(repo)?.display()
                )
                .into());
            }
        };
        if after_failure == AfterFailure::HoldOff
            && let Some(held) = self.held_from(repo, &file, stores::now())
        {
            return Err(NotBuilt::HeldOff(held));
        }
        let spec = self.provider()?.ok_or_else(|| {
            format!(
                "{repo}: [{SECTION}] build in {} names no provider to build its store on",
                self.config.path().display()
            )
        })?;
        let started = stores::now();
        let run = format!("store-{started}-{:04x}", std::process::id() & 0xffff);
        let mut record = BuildRecord {
            run: run.clone(),
            recipe: recipe_key(&env.file).unwrap_or_default(),
            file: Some(file),
            started_at: started,
            provider: spec.name.clone(),
            ..BuildRecord::default()
        };
        self.write_build_record(repo, &record)?;
        let built = self.build_in(repo, &env, &spec, &dir, &run, &mut record);
        let ended = stores::now();
        record.ended_at = Some(ended);
        record.seconds = Some(ended - started);
        let mut lines = vec![];
        match &built {
            Ok(store) => {
                record.ok = Some(true);
                record.snapshot = Some(store.snapshot.clone());
                record.size_bytes = Some(store.size_bytes);
                lines.push(format!(
                    "{repo}: built a store of {} in {} s, {}, snapshot {}",
                    store.short_commit(),
                    ended - started,
                    stores::size(store.size_bytes),
                    store.snapshot
                ));
            }
            // Stopped: neither built nor failed, so no `ok`, which a reader from before
            // `stopped` takes as no failure too.
            Err(why) if stopping() => {
                record.stopped = true;
                record.error = Some(why.clone());
            }
            Err(why) => {
                record.ok = Some(false);
                record.error = Some(why.clone());
            }
        }
        self.write_build_record(repo, &record)?;
        lines.extend(self.evict()?);
        match built {
            Ok(_) => Ok(lines),
            Err(why) if record.stopped => {
                lines.insert(
                    0,
                    format!(
                        "{repo}: a signal stopped its build ({why}), which holds nothing off, so the next one builds at once"
                    ),
                );
                Err(NotBuilt::Stopped(lines.join("\n")))
            }
            Err(why) => {
                lines.insert(0, format!("{repo}: {why}"));
                Err(lines.join("\n").into())
            }
        }
    }

    /// Waits for the build of repo that holds lock to end, at most `build_wait`, then takes lock.
    /// A signal stops the wait ([`NotBuilt::Stopped`]).
    fn wait_for_build(&self, repo: &str, lock: &fs::File) -> Result<(), NotBuilt> {
        let deadline = Instant::now() + self.build_wait;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(()),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(e)) => return Err(e.to_string().into()),
            }
            if stopping() {
                return Err(NotBuilt::Stopped(format!(
                    "{repo}: a signal stopped it while it waited for the build of its store that runs"
                )));
            }
            if Instant::now() >= deadline {
                return Err(NotBuilt::Failed(format!(
                    "{repo}: a build of its store still runs after {} min of waiting for it; eevee-env store status shows it",
                    self.build_wait.as_secs() / 60
                )));
            }
            std::thread::sleep(WAIT_STEP);
        }
    }

    /// What the last build of repo did, from its record, as [`Stores::build`] says it; None when
    /// the record holds no end, as when that build was killed, or a signal stopped that build,
    /// whose stop is no failure to say. Called once the build this waited for let go of the lock,
    /// the record is that build's: it writes its end before it evicts, so the record can't say
    /// when that build ended against when this began waiting. Only a build that failed before it
    /// wrote a record, such as one with no environment file, leaves an earlier build's record,
    /// whose age the line says.
    fn what_it_built(&self, repo: &str) -> Option<Result<Vec<String>, String>> {
        let record = self.build_record(repo)?;
        let ended = record.ended_at?;
        let run = format!("{}, ended {}", record.run, ago(stores::now() - ended));
        if record.stopped {
            eprintln!(
                "eevee-env: {repo}: a signal stopped the build of its store it waited for ({run}), so it builds one itself"
            );
            return None;
        }
        if record.ok != Some(true) {
            let error = record.error.as_deref().unwrap_or("it left no error");
            return Some(Err(format!(
                "{repo}: waited for the build of its store that ran ({run}), which failed: {error}"
            )));
        }
        let snapshot = record.snapshot.as_deref().unwrap_or_default();
        let stores = match self.read() {
            Ok(stores) => stores,
            Err(why) => {
                return Some(Err(format!(
                    "{repo}: waited for the build of its store that ran ({run}), which built snapshot {snapshot}, but the index can't be read: {why}"
                )));
            }
        };
        Some(match stores.into_iter().find(|s| s.snapshot == snapshot) {
            Some(store) => Ok(vec![format!(
                "{repo}: waited for the build of its store that ran ({run}), which built a store of {} in {} s, {}, snapshot {}",
                store.short_commit(),
                record.seconds.unwrap_or_default(),
                stores::size(store.size_bytes),
                store.snapshot
            )]),
            None => Err(format!(
                "{repo}: waited for the build of its store that ran ({run}), which built snapshot {snapshot}, but the index no longer holds it"
            )),
        })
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
        record: &mut BuildRecord,
    ) -> Result<Store, String> {
        let clone = self.clone_of(repo)?;
        let git = self.git(&clone);
        let branch = git
            .branch(&env.file)
            .unwrap_or_else(|| Err("its environment file names no store".into()))?;
        record.commit = Some(branch.head.clone());
        record.lockfiles = Some(digest(&branch.lockfiles));
        record.invalidated = Some(branch.invalidated.clone());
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
        let built = build(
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
        let stores = self.read()?;
        let usage = self.usage();
        let (policies, unknown) = self.policies(&stores);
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

    /// Each repository's policy ([`Policy::of`] its environment file), of those with a file and
    /// those with stores, and the repositories whose file can't be read now, whose stores stay.
    pub(crate) fn policies(
        &self,
        stores: &[Store],
    ) -> (BTreeMap<String, Policy>, BTreeSet<String>) {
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
        (policies, unknown)
    }

    /// Writes requests/<product>.json, the snapshots eviction asks product to delete.
    fn write_requests(&self, product: &str, snapshots: Vec<Kept>) -> Result<(), String> {
        let path = self.folder.join("requests").join(format!("{product}.json"));
        let value = json!({
            "format": 1, "written_at": stores::now(),
            "snapshots": snapshots.iter().map(Kept::to_json).collect::<Vec<_>>(),
        });
        write_atomic(&path, (pretty(&value) + "\n").as_bytes(), 0o644)
            .map_err(|e| format!("couldn't write {}: {e}", path.display()))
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
        let git = self.git(&self.clone_of(repo)?);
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

    /// The lines `eevee-env store status` prints: each entry of the index it can't read as a
    /// store ([`Index::unread`]), then each repository with stores or a recipe, its stores, and
    /// its last build.
    pub fn status(&self) -> Vec<String> {
        let now = stores::now();
        let stores = match self.read() {
            Ok(stores) => stores,
            Err(why) => return vec![why],
        };
        let mut lines = self
            .index()
            .unread()
            .unwrap_or_else(|e| vec![e.to_string()]);
        let unread = lines.len();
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
            let last = self.build_record(&repo).unwrap_or_default();
            let ended = ago(now - last.ended_at.unwrap_or(now));
            if self.building(&repo) {
                lines.push(format!(
                    "  building{} since {}",
                    last.commit
                        .map(|c| format!(" {}", &c[..c.len().min(12)]))
                        .unwrap_or_default(),
                    ago(now - last.started_at)
                ));
            } else if last.stopped {
                lines.push(format!(
                    "  last build stopped {ended}, which holds nothing off: {}",
                    last.error.unwrap_or_default()
                ));
            } else if last.ok == Some(false) {
                lines.push(format!(
                    "  last build failed {ended}: {}",
                    last.error.unwrap_or_default()
                ));
            } else if last.ok == Some(true) {
                lines.push(format!(
                    "  last build took {} s, {ended}",
                    last.seconds.unwrap_or_default()
                ));
            }
        }
        if lines.len() == unread {
            lines.push(
                "No repository's environment file names a store, and no store is left.".into(),
            );
        }
        lines
    }

    /// What status says, as JSON: the folders, each repository's stores and last build, and
    /// the lines naming each entry of the index it can't read as a store (`unread`).
    pub fn status_json(&self) -> Value {
        let stores = match self.read() {
            Ok(stores) => stores,
            Err(why) => {
                return json!({
                    "index": self.index().path(),
                    "environments": self.environments,
                    "error": why,
                });
            }
        };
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
            "unread": self.index().unread().unwrap_or_else(|e| vec![e.to_string()]),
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

/// Why a store's build, or a top-up of one ([`crate::from_store::top_up`]), failed.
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
/// project (as [`crate::Changes::Everything`]) and [`VARIABLE`] set to 1, prunes and archives the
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
    let script = format!(
        "{VARIABLE}=1; export {VARIABLE}\n{}",
        setup.script(&context)
    );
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
    let now = stores::now();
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
        archives: build.layout.archives().to_string(),
        settings_file: build.settings_file.map(str::to_string),
    };
    index
        .change(|stores| stores.push(store.clone()))
        .map_err(BuildFailed::Index)?;
    Ok(store)
}

/// Whether [`Stores::build`] holds off after a recent failure of the same environment file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterFailure {
    /// Builds nothing, and says that failure ([`NotBuilt::HeldOff`]).
    HoldOff,
    /// Builds anyway (`eevee-env store build --force`).
    Build,
}

/// Why [`Stores::build`] built no store.
#[derive(Clone, Debug, PartialEq)]
pub enum NotBuilt {
    /// It didn't start, since the repository's last build, from the same environment file,
    /// failed less than [`RETRY_AFTER`] ago.
    HeldOff(HeldOff),
    /// A signal ([`eevee_os::signals`]) stopped it, as it built or waited for another build; with
    /// what happened, and a line for each store eviction deleted after it. A stop is no failure:
    /// it holds no build off.
    Stopped(String),
    /// It ran and failed, the build it waited for failed, or it couldn't run; with why, and a line
    /// for each store eviction deleted after it.
    Failed(String),
}

impl NotBuilt {
    /// What [`NotBuilt::Stopped`]'s words start with, so a product can tell a stop from a failure
    /// in what `eevee-env` says, where it follows `eevee-env: ` on standard error.
    /// `eevee-env store build` also exits [`crate::cli::STOPPED`].
    pub const STOPPED: &str = "stopped: ";
}

impl std::fmt::Display for NotBuilt {
    /// [`HeldOff`]'s words, which start with [`HeldOff::PREFIX`]; a stop's, after
    /// [`NotBuilt::STOPPED`]; or the failure's.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotBuilt::HeldOff(held) => write!(f, "{held}"),
            NotBuilt::Stopped(what) => write!(f, "{}{what}", NotBuilt::STOPPED),
            NotBuilt::Failed(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for NotBuilt {}

impl From<String> for NotBuilt {
    /// A failure with why.
    fn from(why: String) -> NotBuilt {
        NotBuilt::Failed(why)
    }
}

/// A repository's last build failed recently, from the environment file as it is now, so the
/// next build waits ([`Stores::held`], [`NotBuilt::HeldOff`]).
#[derive(Clone, Debug, PartialEq)]
pub struct HeldOff {
    pub repo: String,
    /// The run of the build that failed, as `eevee-env store status --json` records it.
    pub run: String,
    /// When it ended, and when the same file builds again, in Unix seconds.
    pub ended_at: i64,
    pub retry_at: i64,
    /// Why it failed.
    pub error: String,
    /// When this was found, in Unix seconds, which the words count from.
    pub now: i64,
}

impl HeldOff {
    /// What its words start with, so a product can tell it from a failure in what `eevee-env`
    /// says, where it follows `eevee-env: ` on standard error. `eevee-env store build` also exits
    /// [`crate::cli::HELD_OFF`].
    pub const PREFIX: &str = "held off: ";
}

impl std::fmt::Display for HeldOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}{}: its last build ({}) failed {}, from the same environment file, so it builds again in {}, or now with eevee-env store build --force; it failed with: {}",
            HeldOff::PREFIX,
            self.repo,
            self.run,
            ago(self.now - self.ended_at),
            span(self.retry_at - self.now, true),
            self.error
        )
    }
}

/// A repository's last build, as its `build.json` records it: written as the build starts, again
/// once it knows the default branch's state, and once more as it ends.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BuildRecord {
    run: String,
    /// The recipe ([`recipe_key`]) it builds.
    recipe: String,
    /// The digest of the environment file it builds from; None in a record of a build before
    /// builds recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    /// Unix seconds.
    started_at: i64,
    provider: String,
    /// The default branch's head it builds, its lockfiles' [`digest`], and the digest of the files
    /// `invalidate` matches there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lockfiles: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invalidated: Option<String>,
    /// When it ended, in Unix seconds, and how long it took; None while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seconds: Option<i64>,
    /// Whether it built a store, once it ended; None for one a signal stopped too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    /// Whether a signal stopped it ([`stopping`]), which is no failure: it holds no build off.
    /// Such a record has an end and an error but no `ok`, so a reader from before this field,
    /// which holds off only after `ok: false`, holds nothing off for it either; false in a record
    /// from before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stopped: bool,
    /// The store it built, or why it failed or stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl BuildRecord {
    /// It as [`Index::sync`] reads it.
    fn last(self) -> LastBuild {
        LastBuild {
            recipe: self.recipe,
            lockfiles: self.lockfiles.unwrap_or_default(),
            invalidated: self.invalidated.unwrap_or_default(),
            // A stopped build is no failure.
            ok: self.ok != Some(false) || self.stopped,
            ended_at: self.ended_at,
            error: self.error.unwrap_or_default(),
        }
    }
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
pub(crate) struct Providers(BTreeMap<String, Result<Provider, String>>);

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
    pub(crate) fn delete_store(&mut self, stores: &Stores, s: &Store, now: i64) -> String {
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
    format!("{} ago", span(seconds, false))
}

/// seconds as "3 minutes" and so on, counted down to the unit, or up when up, as for a time to
/// wait.
fn span(seconds: i64, up: bool) -> String {
    let count = |s: i64, unit: i64| match up {
        true => (s + unit - 1) / unit,
        false => s / unit,
    };
    let (n, unit) = match seconds.max(0) {
        s if s < 120 => (s, "second"),
        s if s < 7200 => (count(s, 60), "minute"),
        s if s < 2 * 86400 => (count(s, 3600), "hour"),
        s => (count(s, 86400), "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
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
pub(crate) fn check_product(product: &str) -> Result<(), String> {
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
pub(crate) fn alive(pid: i64) -> bool {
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

/// The JSON of the file at path, a plain file, read without following a link or waiting on what
/// isn't a file, such as a FIFO another user put in `usage/`, at most [`USAGE_MOST`] bytes.
pub(crate) fn read_json(path: &Path) -> Option<Value> {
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

pub(crate) fn pretty(v: &Value) -> String {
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
    fn the_stores_git_runs_without_the_variables_named() {
        let dir =
            std::env::temp_dir().join(format!("eevee-env-git-without-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let config = Config::load_from(&dir.join("config.toml")).unwrap();
        let stores = Stores::new(&dir, config).git_without(&["HOME"]);
        let git = stores.git(&dir);
        git.run(&["init", "-q"], None).unwrap();
        let out = git.run(&["-c", "alias.probe=!env", "probe"], None);
        let _ = fs::remove_dir_all(&dir);
        let out = String::from_utf8(out.unwrap()).unwrap();
        assert!(!out.lines().any(|l| l.starts_with("HOME=")), "{out}");
        assert!(out.lines().any(|l| l.starts_with("PATH=")), "{out}");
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
