//! What a product calls to use the machine's stores ([`crate::shared`]): finding one for its work,
//! holding it and reporting what it uses and keeps, making room on its provider, and starting work
//! from a store: a sandbox the runner opens, an eevee session placed on it, or a near miss topped
//! up in a setup environment of the product's own.

use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eevee_sandbox::types::SnapshotId;
use serde_json::{Value, json};

use crate::prepare::Layout;
use crate::runner::{self, Command as Run, Opening, Put, Runner};
use crate::shared::{
    BuildFailed, CHECKOUT_LIMIT, Providers, Stores, TAG, alive, check_product, pretty, read_json,
};
use crate::stores::{self, CHECKOUT, Doomed, Git, Kept, Lookup, ROOT, Spared, Store, Target};
use eevee_os::fs::write_atomic;

/// How long a product's record of using a store is kept.
const USED_KEPT: i64 = 30 * 86400;
/// Where under the root [`checkout_from`] puts the pack, in parts.
const PACK_PARTS: &str = ".eevee-store-pack";

/// What a product uses and keeps ([`Stores::report`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// The snapshots of stores its work uses now.
    pub in_use: Vec<String>,
    /// The snapshots of its own it keeps on providers, which share their room with the stores.
    pub kept: Vec<Kept>,
}

impl Stores {
    /// Where work by product on target's repository at head, branched from base, starts
    /// ([`crate::stores::Index::lookup`]), from git, the product's clone of it: a store it
    /// records as used by product, or why none; None when the file names no store.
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
    /// counts for [`crate::shared::FRESH`] seconds.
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
        let path = self
            .folder()
            .join("requests")
            .join(format!("{product}.json"));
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
        let dir = self.folder().join("usage");
        if !dir.is_dir() {
            if !(self.folder().is_dir() && self.owner()) {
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
        // Held until lock drops at the end.
        lock.lock().map_err(failed)?;
        let path = dir.join(format!("{product}.json"));
        let mut value = read_json(&path)
            .filter(|v| v["format"] == 1)
            .unwrap_or_else(|| json!({"format": 1, "product": product}));
        change(&mut value);
        value["written_at"] = json!(stores::now());
        write_atomic(&path, (pretty(&value) + "\n").as_bytes()).map_err(failed)
    }

    /// Makes room for a snapshot of about needed bytes on provider, which answered that it has
    /// no room ([`stores::make_room`]), for a product, which reports what it uses and keeps now:
    /// deletes stores there that eviction would spare none of ([`Stores::evict`]: in use, just
    /// used, a repository's last good store, or one whose file can't be read now), when this
    /// user owns them, then has delete_kept delete product's kept snapshots, by index in report's `kept`,
    /// saying whether it did. A line for each deleted or not.
    pub fn make_room(
        &self,
        provider: &str,
        needed: Option<u64>,
        report: &Report,
        delete_kept: &mut dyn FnMut(usize) -> bool,
    ) -> Vec<String> {
        let mut lines = vec![];
        // With no index to read, only the product's own snapshots go.
        let stores = self.read().unwrap_or_else(|why| {
            lines.push(format!("left the stores alone: {why}"));
            vec![]
        });
        let mut usage = self.usage();
        usage.in_use.extend(report.in_use.iter().cloned());
        let (policies, unknown) = self.policies(&stores);
        let spared = Spared {
            in_use: usage.in_use,
            unknown,
            recent: self.recent,
        };
        let owner = self.owner();
        let now = stores::now();
        let mut providers = Providers::default();
        let index = self.index();
        stores::make_room(
            &stores,
            &report.kept,
            provider,
            needed,
            &policies,
            &spared,
            now,
            &mut |doomed| match doomed {
                Doomed::Store(i) if owner => {
                    let s = &stores[i];
                    lines.push(providers.delete_store(self, s, now));
                    index.exists(&s.snapshot).is_ok_and(|kept| !kept)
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
        fs::write(folder.join(eevee_sandbox::parts::part_name(n)), chunk)?;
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
            checkout: Some(runner::Checkout {
                command: checkout,
                doing: "the checkout from the dependency store".into(),
                limit: runner::START_LIMIT,
            }),
            start: runner::Start::Hold,
            unset,
            deadline,
            what: what.into(),
        },
        None,
    ))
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
