//! The machine's stores ([`eevee_env::shared`]): environment files in eevee's config folder, what
//! products report, and `eevee-env store` building, syncing, and evicting on the fake provider.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use eevee_env::from_store::{FromStore, Mount, Report, SessionPlacement, TopUp, session_from};
use eevee_env::runner::{Failure, Hooks, Labels, Role, Runner};
use eevee_env::shared::{AfterFailure, BuildFailed, NotBuilt, Stores};
use eevee_env::stores::{Git, Kept, Lookup, PACK_MOST, ROOT, Store, Target};
use eevee_env::{EnvironmentFile, Format, Minter};
use eevee_os::spawn::Spawn;
use eevee_sandbox::client::Provider;
use eevee_sandbox::config::Config;
use eevee_sandbox::error::Error as SandboxError;
use eevee_sandbox::types::{
    CreateRequest, EnvironmentDefinition, EnvironmentId, ExecRequest, Network, SnapshotId,
};
use serde_json::{Value, json};

/// A folder of the test's own: eevee's config, its state, an origin repository, and the fake
/// provider's state.
struct World(PathBuf);

impl World {
    fn new(name: &str) -> World {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eevee-env-shared-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(
            dir.join("config/config.toml"),
            format!(
                "[providers.fake]\ncommand = [\"{}\"]\n\n[stores]\nbuild = \"fake\"\nremote = \"file://{}/origin/{{repo}}\"\n",
                env!("CARGO_BIN_EXE_eevee-env-fake-provider"),
                dir.display()
            ),
        )
        .unwrap();
        World(dir)
    }

    fn stores(&self) -> Stores {
        Stores::new(
            &self.0.join("state"),
            Config::load_from(&self.0.join("config/config.toml")).unwrap(),
        )
    }

    fn environment(&self, repo: &str, file: Value) {
        let path = self
            .0
            .join("config/environments")
            .join(format!("{repo}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, file.to_string()).unwrap();
    }

    /// The origin of repo, made with files on its first commit, or a new commit of them.
    fn commit(&self, repo: &str, files: &[(&str, &str)]) -> String {
        let origin = self.0.join("origin").join(repo);
        if !origin.exists() {
            std::fs::create_dir_all(&origin).unwrap();
            git(&origin, &["init", "-q", "--initial-branch=main"]);
        }
        for (path, text) in files {
            std::fs::write(origin.join(path), text).unwrap();
        }
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "commit"]);
        git(&origin, &["rev-parse", "HEAD"])
    }

    fn eevee_env(&self, args: &[&str]) -> Output {
        self.eevee_env_command(args).output_locked().unwrap()
    }

    fn eevee_env_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_eevee-env"));
        command
            .args(args)
            .env("EEVEE_CONFIG", self.0.join("config/config.toml"))
            .env("EEVEE_STATE", self.0.join("state"))
            .env("FAKE_PROVIDER_STATE", self.0.join("provider"))
            .env("PATH", "/usr/bin:/bin");
        command
    }

    /// Points `[stores] remote` at a remote that never answers: a socket that takes connections
    /// and says nothing, until it is dropped.
    fn silent_remote(&self) -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = self.0.join("config/config.toml");
        let text = std::fs::read_to_string(&config).unwrap().replace(
            &format!("file://{}/origin/", self.0.display()),
            &format!("git://{}/", listener.local_addr().unwrap()),
        );
        std::fs::write(&config, text).unwrap();
        listener
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output_locked()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn store(snapshot: &str, built_at: i64) -> Store {
    Store {
        repo: "example-org/example-repo".into(),
        provider: "fake".into(),
        recipe: "k".into(),
        commit: "c".repeat(40),
        lockfiles: Default::default(),
        invalidated: String::new(),
        snapshot: snapshot.into(),
        path: String::new(),
        image: "i".into(),
        size_bytes: 10,
        built_at,
        last_used_at: built_at,
        setup_output: String::new(),
        archives: ".eevee-store".into(),
        settings_file: None,
    }
}

#[test]
fn environment_files_live_in_eevees_config_folder_and_products_report_what_they_use() {
    let world = World::new("files");
    let stores = world.stores();
    world.environment(
        "example-org/example-repo",
        json!({"image": "i", "work_network": {"mode": "allow", "hosts": ["pypi.org"]},
               "generated": {"note": "check it"},
               "store": {"lockfiles": ["go.sum"]}}),
    );
    world.environment("example-org/other", json!({"image": "i"}));
    assert_eq!(
        stores.repos(),
        ["example-org/example-repo", "example-org/other"]
    );
    let env = stores
        .environment("example-org/example-repo", &Format::default())
        .unwrap()
        .unwrap();
    assert!(env.generated);
    assert_eq!(env.file.work_hosts, ["pypi.org"]);
    assert_eq!(env.file.store.unwrap().lockfiles, ["go.sum"]);
    assert!(
        stores
            .environment("example-org/none", &Format::default())
            .unwrap()
            .is_none()
    );
    assert!(stores.environment_path("../x").is_err());

    // A product can't record its use before the owner's first sync or build makes the folders,
    // so it can't become their owner.
    let e = stores.mark_used("product-a", "snap-1").unwrap_err();
    assert!(e.contains("isn't there yet"), "{e}");
    assert!(!stores.folder().exists());
    // Once the stores' folder is there, as after a product moved its stores in, the owner's
    // product makes the rest.
    std::fs::create_dir_all(stores.folder()).unwrap();
    stores.mark_used("product-a", "snap-0").unwrap();
    stores.evict().unwrap();
    // What isn't a plain file in usage/, such as a FIFO, is skipped rather than waited on.
    let fifo = stores.folder().join("usage/stuck.json");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status_locked()
            .unwrap()
            .success()
    );
    // A store recorded long ago, which one product used now and another holds.
    stores
        .index()
        .change(|s| s.push(store("snap-1", 1)))
        .unwrap();
    assert_eq!(stores.read().unwrap()[0].last_used_at, 1);
    stores.mark_used("product-a", "snap-1").unwrap();
    assert!(stores.read().unwrap()[0].last_used_at > 1);
    stores.hold("product-b", "snap-1").unwrap();
    let usage = std::fs::read_to_string(stores.folder().join("usage/product-b.json")).unwrap();
    assert!(
        usage.contains(&format!("\"pid\": {}", std::process::id())),
        "{usage}"
    );
    stores.release("product-b", "snap-1").unwrap();
    let usage: Value = serde_json::from_str(
        &std::fs::read_to_string(stores.folder().join("usage/product-b.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(usage["held"], json!([]));
    let kept = Kept {
        provider: "fake".into(),
        snapshot: "kept-1".into(),
        bytes: Some(5),
        used: 1,
        in_use: false,
        counts: true,
    };
    stores
        .report(
            "product-a",
            &Report {
                in_use: vec!["snap-1".into()],
                kept: vec![kept.clone()],
            },
        )
        .unwrap();
    assert!(stores.requests("product-a").is_empty());
    assert!(stores.mark_used("Bad/Name", "snap-1").is_err());
    assert!(stores.evict().is_ok() && !stores.status().is_empty());
    // Every user reads what the owner writes; any user's product writes its own usage file.
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(stores.folder()), 0o755);
    assert_eq!(mode(&stores.folder().join("usage")), 0o1777);
    assert_eq!(mode(&stores.folder().join("index.json")), 0o644);
}

#[test]
fn eevee_env_builds_a_store_syncs_and_evicts_past_keep_and_asks_products_to_delete_over_budget() {
    let world = World::new("cli");
    let repo = "example-org/example-repo";
    let first = world.commit(repo, &[("go.sum", "one\n")]);
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1",
               "setup": "cd head && mkdir -p deps && echo \"$EEVEE_STORE\" > deps/x && cat go.sum",
               "store": {"lockfiles": ["go.sum"], "archive": ["head/deps"], "keep": 1}}),
    );
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("built a store of {}", &first[..12])),
        "{}",
        text(&out)
    );
    let stores = world.stores();
    let built = stores.index().read().unwrap();
    assert_eq!(built.len(), 1);
    assert_eq!(built[0].archives, ".eevee-store");
    assert_eq!(
        built[0].settings_file.as_deref(),
        Some("/workspace/.eevee-setup-env")
    );
    assert_eq!(built[0].setup_output, "one");
    let files = world.0.join("provider/snapshots").join(&built[0].snapshot);
    assert_eq!(archived(&files, "head/deps/x"), "1\n");
    let status = world.eevee_env(&["store", "status", "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["repos"][0]["last_build"]["ok"], true);

    // The default branch matches: a sync builds nothing.
    let out = world.eevee_env(&["store", "sync"]);
    assert!(
        text(&out).contains("matches the default branch's lockfiles"),
        "{}",
        text(&out)
    );

    // A changed lockfile: a sync starts a build of its own, which records a second store.
    world.commit(repo, &[("go.sum", "two\n")]);
    let out = world.eevee_env(&["store", "sync", "--quiet"]);
    assert!(text(&out).contains("started a build"), "{}", text(&out));
    let deadline = Instant::now() + Duration::from_secs(120);
    while stores.index().read().unwrap().len() < 2 || stores.building(repo) {
        assert!(Instant::now() < deadline, "the build didn't end");
        std::thread::sleep(Duration::from_millis(200));
    }
    // The first, used long ago, is past keep: eviction deletes it from the provider and the index.
    let old = built[0].snapshot.clone();
    stores
        .index()
        .change(|all| {
            for s in all.iter_mut().filter(|s| s.snapshot == old) {
                s.built_at = 1;
                s.last_used_at = 1;
            }
        })
        .unwrap();
    // A product keeps a snapshot over the budget: eviction asks it to delete that.
    std::fs::write(
        world.0.join("config/config.toml"),
        std::fs::read_to_string(world.0.join("config/config.toml")).unwrap()
            + "budget_gb = 0.000000001\n",
    )
    .unwrap();
    world
        .stores()
        .report(
            "product-a",
            &Report {
                in_use: vec![],
                kept: vec![Kept {
                    provider: "fake".into(),
                    snapshot: "kept-1".into(),
                    bytes: Some(1 << 20),
                    used: 1,
                    in_use: false,
                    counts: true,
                }],
            },
        )
        .unwrap();
    let out = world.eevee_env(&["store", "evict"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("deleted the store of"),
        "{}",
        text(&out)
    );
    let left = stores.index().read().unwrap();
    assert_eq!(left.len(), 1);
    assert_ne!(left[0].snapshot, old);
    assert!(!world.0.join("provider/snapshots").join(&old).exists());
    let asked = world.stores().requests("product-a");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].snapshot, "kept-1");
}

#[test]
fn a_sync_with_an_index_it_cant_read_says_so_and_builds_nothing() {
    let world = World::new("unreadable");
    let repo = "example-org/example-repo";
    world.commit(repo, &[("go.sum", "one\n")]);
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1", "setup": "true",
               "store": {"lockfiles": ["go.sum"]}}),
    );
    let stores = world.stores();
    std::fs::create_dir_all(stores.folder()).unwrap();
    let index = stores.index();
    for broken in [
        "{\"format\": 1, \"stores\": [",
        "{\"format\": 2, \"stores\": []}",
    ] {
        std::fs::write(index.path(), broken).unwrap();
        let out = world.eevee_env(&["store", "sync"]);
        assert!(
            !out.status.success() && text(&out).contains("isn't an index of stores of format 1"),
            "{}",
            text(&out)
        );
        let log = stores.folder().join("repos").join(repo).join("build.log");
        assert!(!log.exists(), "a build started: {}", text(&out));
        let out = world.eevee_env(&["store", "status"]);
        assert!(
            text(&out).contains("isn't an index of stores of format 1"),
            "{}",
            text(&out)
        );
        assert_eq!(std::fs::read_to_string(index.path()).unwrap(), broken);
    }
}

#[test]
fn status_and_sync_name_each_entry_they_cant_read_and_a_change_keeps_it() {
    let world = World::new("odd-entry");
    let stores = world.stores();
    std::fs::create_dir_all(stores.folder()).unwrap();
    let good = store("snap-1", 1);
    let odd = json!({"repo": "example-org/odd", "snapshot": "snap-odd", "built_at": "soon"});
    let index = stores.index();
    let entries = json!({"format": 1, "stores": [good.to_json(), odd.clone(), {}]});
    std::fs::write(index.path(), entries.to_string()).unwrap();
    let named = [
        format!(
            "{}: an entry it can't read as a store (repo example-org/odd, snapshot snap-odd) is left out, so eviction never deletes its snapshot; correct or remove the entry",
            index.path().display()
        ),
        format!(
            "{}: an entry it can't read as a store (repo unknown, snapshot unknown) is left out, so eviction never deletes its snapshot; correct or remove the entry",
            index.path().display()
        ),
    ];

    let status = stores.status();
    assert_eq!(status[..2], named, "{status:?}");
    assert!(
        status[2..]
            .iter()
            .any(|line| line.contains("snapshot snap-1")),
        "{status:?}"
    );
    assert_eq!(stores.status_json()["unread"], json!(named));
    // Quiet still says them: nothing else would.
    let out = world.eevee_env(&["store", "status"]);
    assert!(text(&out).contains(&named[0]), "{}", text(&out));
    let out = world.eevee_env(&["store", "sync", "--quiet"]);
    assert!(text(&out).contains(&named[1]), "{}", text(&out));

    // A change of the index, such as the sync's eviction of the store no file names, writes
    // them back as they were.
    let written: Value = serde_json::from_slice(&std::fs::read(index.path()).unwrap()).unwrap();
    assert_eq!(written["stores"], json!([odd, {}]), "{}", text(&out));
}

#[test]
fn clones_go_where_stores_clones_says_and_a_deleted_clone_is_made_again() {
    let world = World::new("clones");
    let repo = "example-org/example-repo";
    world.commit(repo, &[("go.sum", "one\n")]);
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1",
               "setup": "cd head && mkdir -p deps && echo x > deps/x",
               "store": {"lockfiles": ["go.sum"], "archive": ["head/deps"]}}),
    );
    let clones = world.0.join("cache/clones");
    let config = world.0.join("config/config.toml");
    std::fs::write(
        &config,
        std::fs::read_to_string(&config).unwrap() + &format!("clones = \"{}\"\n", clones.display()),
    )
    .unwrap();
    let clone = clones.join("example-org/example-repo");
    let repo_folder = world.0.join("state/stores/repos/example-org/example-repo");

    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        clone.join(".git").is_dir(),
        "no clone at {}",
        clone.display()
    );
    assert!(!repo_folder.join("clone").exists());
    assert!(repo_folder.join("build.json").is_file());
    assert_eq!(world.stores().index().read().unwrap().len(), 1);

    // A deleted clone is made again from the remote, with the commit it now holds.
    std::fs::remove_dir_all(&clone).unwrap();
    let second = world.commit(repo, &[("go.sum", "two\n")]);
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("built a store of {}", &second[..12])),
        "{}",
        text(&out)
    );
    assert_eq!(git(&clone, &["rev-parse", "origin/HEAD"]), second);
    assert!(!repo_folder.join("clone").exists());
    assert_eq!(
        std::fs::read_dir(&clones).unwrap().count(),
        1,
        "only the clone is left in the clones folder"
    );

    // A relative path is refused, naming the setting.
    std::fs::write(
        &config,
        std::fs::read_to_string(&config)
            .unwrap()
            .replace(&clones.display().to_string(), "relative/clones"),
    )
    .unwrap();
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(!out.status.success());
    assert!(
        text(&out).contains("[stores] clones must be an absolute path"),
        "{}",
        text(&out)
    );
}

#[test]
fn repos_whose_names_join_alike_get_folders_clones_and_stores_of_their_own() {
    // Joined with `-`, both are example-org-repo.
    let repos = ["example-org/repo", "example/org-repo"];
    for clones in [false, true] {
        let world = World::new("names");
        let mut heads = vec![];
        for repo in repos {
            heads.push(world.commit(repo, &[("go.sum", &format!("{repo}\n"))]));
            world.environment(
                repo,
                json!({"image": "registry.example.com/tools:1",
                       "setup": "cd head && cat go.sum",
                       "store": {"lockfiles": ["go.sum"]}}),
            );
        }
        let clones_folder = world.0.join("cache/clones");
        if clones {
            let config = world.0.join("config/config.toml");
            std::fs::write(
                &config,
                std::fs::read_to_string(&config).unwrap()
                    + &format!("clones = \"{}\"\n", clones_folder.display()),
            )
            .unwrap();
        }
        for repo in repos {
            let out = world.eevee_env(&["store", "build", repo]);
            assert!(out.status.success(), "{repo}: {}", text(&out));
        }
        let built = world.stores().index().read().unwrap();
        assert_eq!(built.len(), 2, "{built:?}");
        for (repo, head) in repos.iter().zip(&heads) {
            let store = built.iter().find(|s| s.repo == *repo).unwrap();
            assert_eq!(&store.commit, head, "{repo}'s store is of its own commit");
            assert_eq!(
                store.setup_output, *repo,
                "{repo}'s store is of its own files"
            );
            let folder = world.0.join("state/stores/repos").join(repo);
            assert!(folder.join("build.json").is_file(), "{}", folder.display());
            let clone = match clones {
                true => clones_folder.join(repo),
                false => folder.join("clone"),
            };
            assert_eq!(git(&clone, &["rev-parse", "origin/HEAD"]), *head);
        }
        assert!(!world.0.join("state/stores/repos/example-org-repo").exists());
    }
}

#[test]
fn a_build_that_finds_one_running_waits_for_it_and_says_its_store() {
    let world = World::new("wait");
    let repo = "example-org/example-repo";
    let head = world.commit(repo, &[("go.sum", "one\n")]);
    // Long enough that the second build starts while the first runs.
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1",
               "setup": "sleep 3 && cd head && cat go.sum",
               "store": {"lockfiles": ["go.sum"]}}),
    );
    let outs: Vec<Output> = std::thread::scope(|scope| {
        let builds: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| world.eevee_env(&["store", "build", repo])))
            .collect();
        builds.into_iter().map(|b| b.join().unwrap()).collect()
    });
    for out in &outs {
        assert!(out.status.success(), "{}", text(out));
    }
    let built = world.stores().index().read().unwrap();
    assert_eq!(built.len(), 1, "only one build ran: {built:?}");
    assert_eq!(built[0].commit, head);
    let said: Vec<String> = outs.iter().map(text).collect();
    let (builder, waiter): (Vec<&String>, Vec<&String>) = said.iter().partition(|t| {
        t.contains(&format!("built a store of {}", &head[..12])) && !t.contains("waited")
    });
    assert_eq!((builder.len(), waiter.len()), (1, 1), "{said:?}");
    assert!(
        waiter[0].contains("waited for the build of its store that ran")
            && waiter[0].contains(&format!("snapshot {}", built[0].snapshot)),
        "the second says the first's store: {}",
        waiter[0]
    );
}

#[test]
fn a_build_stops_waiting_at_its_limit_and_builds_when_the_one_it_waited_for_left_no_record() {
    let world = World::new("wait-limit");
    let repo = "example-org/example-repo";
    let head = world.commit(repo, &[("go.sum", "one\n")]);
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1",
               "setup": "cd head && cat go.sum",
               "store": {"lockfiles": ["go.sum"]}}),
    );
    let folder = world.0.join("state/stores/repos").join(repo);
    std::fs::create_dir_all(&folder).unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join("build.lock"))
        .unwrap();
    let flock = |op| {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), op) }, 0);
    };
    // Another process's build holds the lock past the wait.
    flock(libc::LOCK_EX);
    let stores = world.stores().build_wait(Duration::from_millis(500));
    let started = Instant::now();
    let why = stores
        .build(repo, AfterFailure::HoldOff)
        .unwrap_err()
        .to_string();
    assert!(why.contains("still runs after"), "{why}");
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(stores.index().read().unwrap().is_empty());

    // The holder ends without a record, as a killed one does: the waiter builds.
    let out = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_secs(1));
            flock(libc::LOCK_UN);
        });
        world.eevee_env(&["store", "build", repo])
    });
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("built a store of {}", &head[..12])),
        "{}",
        text(&out)
    );
    assert_eq!(world.stores().index().read().unwrap().len(), 1);
}

/// The fake provider on the world's state, in this process, as a product starts it.
/// The record of repo's last build.
fn build_record(world: &World, repo: &str) -> Value {
    let path = world
        .0
        .join("state/stores/repos")
        .join(repo)
        .join("build.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_failed_build_holds_off_the_same_file_until_forced_changed_or_past_its_time() {
    let world = World::new("held-off");
    let repo = "example-org/example-repo";
    world.commit(repo, &[("go.sum", "one\n")]);
    let failing = json!({"image": "registry.example.com/tools:1",
                         "setup": "cd head && echo broken setup >&2 && exit 7",
                         "store": {"lockfiles": ["go.sum"]}});
    world.environment(repo, failing.clone());
    let out = world.eevee_env(&["store", "build", repo]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("held off"), "{}", text(&out));
    let failed = build_record(&world, repo);
    assert_eq!(failed["ok"], false, "{failed}");

    // The same file again, soon: held off without building, naming the failure, with its own exit
    // code and prefix; the record is still the failed build's.
    for args in [["store", "build", repo], ["store", "rebuild", repo]] {
        let out = world.eevee_env(&args);
        assert_eq!(out.status.code(), Some(3), "{}", text(&out));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.starts_with(&format!("eevee-env: held off: {repo}: its last build ("))
                && said.contains(failed["run"].as_str().unwrap())
                && said.contains(
                    "so it builds again in 6 hours, or now with eevee-env store build --force"
                )
                && said.contains(failed["error"].as_str().unwrap()),
            "{said}"
        );
        assert_eq!(build_record(&world, repo), failed);
    }
    let folder = world.0.join("state/stores/repos").join(repo);
    assert!(
        !folder.join("build.log").exists(),
        "rebuild started a build"
    );

    // --force builds anyway.
    let out = world.eevee_env(&["store", "build", "--force", repo]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("held off"), "{}", text(&out));
    let forced = build_record(&world, repo);
    assert_ne!(forced["run"], failed["run"], "--force built again");
    assert_eq!(forced["ok"], false);

    // A changed file builds at once.
    let mut fixed = failing.clone();
    fixed["setup"] = json!("cd head && cat go.sum");
    world.environment(repo, fixed);
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(world.stores().index().read().unwrap().len(), 1);

    // Past its time, the same file builds again.
    world.environment(repo, failing);
    let stores = world.stores().retry_after(2);
    match stores.build(repo, AfterFailure::HoldOff) {
        Err(NotBuilt::Failed(why)) => assert!(!why.contains("held off"), "{why}"),
        other => panic!("the changed file builds: {other:?}"),
    }
    let failed = build_record(&world, repo);
    match stores.build(repo, AfterFailure::HoldOff) {
        Err(NotBuilt::HeldOff(held)) => {
            assert_eq!(held.run, failed["run"].as_str().unwrap());
            assert_eq!(held.retry_at, held.ended_at + 2);
            assert_eq!(held.error, failed["error"].as_str().unwrap());
        }
        other => panic!("held off: {other:?}"),
    }
    assert_eq!(build_record(&world, repo), failed);
    std::thread::sleep(Duration::from_millis(2100));
    match stores.build(repo, AfterFailure::HoldOff) {
        Err(NotBuilt::Failed(why)) => assert!(!why.contains("held off"), "{why}"),
        other => panic!("it builds past its time: {other:?}"),
    }
    assert_ne!(build_record(&world, repo)["run"], failed["run"]);
}

#[test]
fn a_build_that_waited_for_one_that_failed_says_that_failure_and_builds_nothing() {
    let world = World::new("wait-failed");
    let repo = "example-org/example-repo";
    world.commit(repo, &[("go.sum", "one\n")]);
    // Long enough that the second build starts while the first runs.
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1",
               "setup": "sleep 3 && exit 7",
               "store": {"lockfiles": ["go.sum"]}}),
    );
    let outs: Vec<Output> = std::thread::scope(|scope| {
        let builds: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| world.eevee_env(&["store", "build", "--force", repo])))
            .collect();
        builds.into_iter().map(|b| b.join().unwrap()).collect()
    });
    let said: Vec<String> = outs.iter().map(text).collect();
    for out in &outs {
        assert_eq!(out.status.code(), Some(1), "{said:?}");
    }
    let run = build_record(&world, repo)["run"]
        .as_str()
        .unwrap()
        .to_string();
    let waiter: Vec<&String> = said
        .iter()
        .filter(|t| t.contains("waited for the build of its store that ran"))
        .collect();
    assert_eq!(waiter.len(), 1, "{said:?}");
    assert!(
        waiter[0].contains(&format!("({run}, ended")) && waiter[0].contains("which failed"),
        "the second says the first's failure: {}",
        waiter[0]
    );
}

/// An `eevee-env` command running in a process group of its own, killed with it whatever
/// happens, whose standard error comes a line at a time as it says it.
struct Running {
    child: std::process::Child,
    lines: mpsc::Receiver<String>,
    stderr: Vec<String>,
}

/// What a [`Running`] said once it ended.
struct Ended {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Running {
    fn start(world: &World, args: &[&str]) -> Running {
        let mut child = world
            .eevee_env_command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn_locked()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stderr)
                .lines()
                .map_while(Result::ok)
            {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Running {
            child,
            lines,
            stderr: vec![],
        }
    }

    /// Waits until it says a line holding text on standard error.
    fn says(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.stderr.iter().any(|line| line.contains(text)) {
            match self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => self.stderr.push(line),
                Err(_) => panic!("it never said {text:?}: {:?}", self.stderr),
            }
        }
    }

    fn terminate(&self) {
        // SAFETY: kill on the process this test started.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
    }

    /// Waits for it to end.
    fn end(mut self) -> Ended {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "it didn't end: {:?}",
                self.stderr
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        // The reader ends with the pipe.
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(10)) {
            self.stderr.push(line);
        }
        let mut stdout = String::new();
        std::io::Read::read_to_string(&mut self.child.stdout.take().unwrap(), &mut stdout).unwrap();
        Ended {
            code: status.code(),
            stdout,
            stderr: self.stderr.join("\n"),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: killpg on the group this test started.
        unsafe { libc::killpg(self.child.id() as i32, libc::SIGKILL) };
    }
}

/// Waits for the file at path to exist.
fn exists(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{} never came", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An environment file of repo whose setup, until the file `go` in the world exists, makes the
/// file `started` there and sleeps, so a test can stop its build in the middle.
fn stoppable(world: &World, repo: &str) -> (PathBuf, PathBuf) {
    let (started, go) = (world.0.join("started"), world.0.join("go"));
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1",
               "setup": format!(
                   "if [ ! -e '{}' ]; then touch '{}'; sleep 60; fi; cd head && cat go.sum",
                   go.display(),
                   started.display()
               ),
               "store": {"lockfiles": ["go.sum"]}}),
    );
    (started, go)
}

/// Starts `store build` of repo, whose file is [`stoppable`], and waits until its setup runs, for
/// the test to stop it.
fn stop_a_build(world: &World, repo: &str) -> Running {
    let started = world.0.join("started");
    let _ = std::fs::remove_file(&started);
    let _ = std::fs::remove_file(world.0.join("go"));
    let build = Running::start(world, &["store", "build", repo]);
    exists(&started);
    build
}

/// Checks that the build of repo that ended says a signal stopped it, with its own exit code, and
/// its record says the stop, with no `ok`.
fn ended_stopped(world: &World, repo: &str, ended: &Ended) {
    assert_eq!(ended.code, Some(4), "{}", ended.stderr);
    assert!(
        ended.stderr.lines().any(|line| line.starts_with(&format!(
            "eevee-env: stopped: {repo}: a signal stopped its build ("
        )) && line
            .ends_with("which holds nothing off, so the next one builds at once")),
        "{}",
        ended.stderr
    );
    let record = build_record(world, repo);
    assert_eq!(record["stopped"], true, "{record}");
    assert!(record.get("ok").is_none(), "{record}");
    assert!(record["ended_at"].is_i64(), "{record}");
    assert!(
        record["lockfiles"].is_string(),
        "it read the branch: {record}"
    );
}

#[test]
fn a_build_a_signal_stopped_holds_nothing_off_so_the_next_build_and_sync_build_at_once() {
    let world = World::new("stopped");
    let repo = "example-org/example-repo";
    let head = world.commit(repo, &[("go.sum", "one\n")]);
    let (_, go) = stoppable(&world, repo);

    let build = stop_a_build(&world, repo);
    build.terminate();
    ended_stopped(&world, repo, &build.end());
    let out = world.eevee_env(&["store", "status"]);
    assert!(
        text(&out).contains("  last build stopped ")
            && text(&out).contains("which holds nothing off"),
        "{}",
        text(&out)
    );
    assert_eq!(world.stores().held(repo), Ok(None));

    // The same file builds at once, without --force.
    std::fs::write(&go, "").unwrap();
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("built a store of {}", &head[..12])),
        "{}",
        text(&out)
    );

    // New lockfiles make a store due; a sync after a stop of their build starts one.
    let head = world.commit(repo, &[("go.sum", "two\n")]);
    let build = stop_a_build(&world, repo);
    build.terminate();
    ended_stopped(&world, repo, &build.end());
    let stopped = build_record(&world, repo);
    assert_eq!(stopped["commit"], head.as_str());
    std::fs::write(&go, "").unwrap();
    let out = world.eevee_env(&["store", "sync"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(&format!(
            "{repo}: started a build of its store at {}",
            &head[..12]
        )) && !text(&out).contains("last build failed"),
        "{}",
        text(&out)
    );
    // The sync's build ends with a store of the new head.
    let deadline = Instant::now() + Duration::from_secs(60);
    while build_record(&world, repo)["ok"] != true || world.stores().building(repo) {
        assert!(
            Instant::now() < deadline,
            "the sync's build didn't end: {}",
            build_record(&world, repo)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        world
            .stores()
            .index()
            .read()
            .unwrap()
            .iter()
            .any(|s| s.commit == head)
    );
}

#[test]
fn a_build_that_waited_for_one_a_signal_stopped_builds_its_store_itself() {
    let world = World::new("wait-stopped");
    let repo = "example-org/example-repo";
    let head = world.commit(repo, &[("go.sum", "one\n")]);
    let (_, go) = stoppable(&world, repo);
    let first = stop_a_build(&world, repo);
    let mut second = Running::start(&world, &["store", "build", repo]);
    second.says(&format!(
        "eevee-env: {repo}: waits for the build of its store that runs"
    ));
    std::fs::write(&go, "").unwrap();
    first.terminate();
    ended_stopped(&world, repo, &first.end());
    let second = second.end();
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    assert!(
        second.stderr.contains(&format!(
            "eevee-env: {repo}: a signal stopped the build of its store it waited for ("
        )) && second.stderr.contains("so it builds one itself"),
        "{}",
        second.stderr
    );
    assert!(
        second
            .stdout
            .starts_with(&format!("{repo}: built a store of {}", &head[..12])),
        "{}",
        second.stdout
    );
    assert_eq!(build_record(&world, repo)["ok"], true);
    assert_eq!(world.stores().index().read().unwrap().len(), 1);
}

fn fake_provider(world: &World) -> Arc<Provider> {
    let env = [
        (
            "FAKE_PROVIDER_STATE".to_string(),
            world.0.join("provider").display().to_string(),
        ),
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
    ];
    Arc::new(
        Provider::spawn(
            &[env!("CARGO_BIN_EXE_eevee-env-fake-provider").to_string()],
            &json!({}),
            &env,
        )
        .unwrap(),
    )
}

/// A product's hooks, which record what the runner says.
#[derive(Default)]
struct ProductHooks(Mutex<Vec<String>>);

impl ProductHooks {
    fn said(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Hooks for ProductHooks {
    fn labels(&self, role: Role) -> Labels {
        Labels::from([
            ("product".to_string(), "product-a".to_string()),
            ("role".to_string(), format!("{role:?}").to_lowercase()),
        ])
    }

    fn stopped(&self) -> bool {
        false
    }

    fn created(&self, id: &EnvironmentId, role: Role) {
        self.0
            .lock()
            .unwrap()
            .push(format!("created {} {role:?}", id.0));
    }

    fn deleted(&self, id: &EnvironmentId, result: Result<(), &SandboxError>) {
        self.0
            .lock()
            .unwrap()
            .push(format!("deleted {} {}", id.0, result.is_ok()));
    }

    fn say(&self, line: &str) {
        self.0.lock().unwrap().push(line.to_string());
    }
}

/// A session's environment, as eevee makes one on the fake from placement: created from its
/// snapshot, its mounts put, and its before commands run, in the order eevee runs them. The fake
/// runs commands on this machine, so the before commands' `cd /workspace` goes to the
/// environment's `/workspace` instead. Returns the environment's root folder here.
fn session_environment(
    world: &World,
    provider: &Provider,
    placement: &SessionPlacement,
    key: &str,
) -> PathBuf {
    let request = CreateRequest {
        definition: EnvironmentDefinition {
            image: "i".into(),
            install: None,
            workdir: ROOT.into(),
            resources: eevee_env::file::default_resources(),
            lifetime_seconds: 600,
            network: Network::Off,
            secrets: vec![],
            services: None,
        },
        labels: BTreeMap::from([("product".to_string(), "product-a".to_string())]),
        idempotency_key: key.into(),
        from_snapshot: Some(SnapshotId(placement.snapshot.clone())),
    };
    let id = provider.create(&request).unwrap();
    for mount in &placement.mounts {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append_dir_all("", &mount.local).unwrap();
        provider
            .put(&id, mount.at.to_str().unwrap(), &tar.into_inner().unwrap())
            .unwrap();
    }
    for before in &placement.before {
        let line = before.replace("cd '/workspace'", "cd \"$FAKE_PROVIDER_ROOT/workspace\"");
        assert_ne!(&line, before, "{before}");
        let mut printed = Vec::new();
        let code = provider
            .exec(
                &id,
                &ExecRequest {
                    argv: vec!["sh".into(), "-c".into(), line],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 120,
                    stdin: false,
                },
                &mut |_, data| printed.extend_from_slice(data),
                &|| false,
            )
            .unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&printed));
    }
    world
        .0
        .join("provider/envs")
        .join(&id.0)
        .join("root/workspace")
}

/// Every file under folder with its contents, by path, to tell whether anything changed.
fn tree(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let name = path.strip_prefix(folder).unwrap().display().to_string();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_symlink() {
                found.insert(
                    name,
                    std::fs::read_link(&path)
                        .unwrap()
                        .display()
                        .to_string()
                        .into_bytes(),
                );
            } else {
                found.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// Prints a file of the store's archive in the folder `$1`, run as `sh -c DEPS_FILE sh <folder>
/// <file>`.
const DEPS_FILE: &str = "if [ -f \"$1/deps.tar.zst\" ]; then zstd -dc < \"$1/deps.tar.zst\"; \
                         else gzip -dc < \"$1/deps.tar.gz\"; fi | tar -xOf - \"$2\"";

/// A file of the store's archive in a snapshot's `.eevee-store`: `deps.tar.zst`, or
/// `deps.tar.gz` where the fake provider's commands found no zstd on their `PATH`.
fn archived(snapshot: &Path, file: &str) -> String {
    let out = Command::new("sh")
        .args(["-c", DEPS_FILE, "sh", ".eevee-store", file])
        .current_dir(snapshot)
        .output_locked()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The product's blob-less clone of repo's origin, with every branch.
fn product_clone(world: &World, repo: &str) -> Git {
    let clone = world.0.join("product-clone");
    let out = Command::new("git")
        .args(["clone", "-q", "--filter=blob:none", "--no-checkout"])
        .arg(format!(
            "file://{}",
            world.0.join("origin").join(repo).display()
        ))
        .arg(&clone)
        .output_locked()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    Git::new(clone)
}

#[test]
fn a_session_from_a_store_checks_the_change_out_from_mounted_parts_again_on_each_resume() {
    let world = World::new("session");
    let repo = "example-org/example-repo";
    let first = world.commit(repo, &[("go.sum", "one\n")]);
    world.environment(
        repo,
        json!({"image": "i", "setup": "cd head && mkdir -p deps && cat go.sum > deps/lock",
               "store": {"lockfiles": ["go.sum"], "archive": ["head/deps"]}}),
    );
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    // A change that adds a file of 40 KB, which no lockfile names: a hit, whose pack goes in
    // parts of 4 KiB.
    let origin = world.0.join("origin").join(repo);
    git(&origin, &["checkout", "-qb", "change"]);
    let mut n: u64 = 7;
    let big: String = (0..40_000)
        .map(|_| {
            n = n
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            char::from(b'a' + (n >> 59) as u8 % 26)
        })
        .collect();
    let head = world.commit(repo, &[("app.txt", &big)]);
    let clone = product_clone(&world, repo);
    let stores = world.stores();
    let env = stores
        .environment(repo, &Format::default())
        .unwrap()
        .unwrap();
    let target = Target {
        provider: "fake",
        repo,
        file: &env.file,
    };
    let Some(Lookup::Hit(store, pack)) =
        stores.find("product-a", target, &clone, &head, &first, PACK_MOST)
    else {
        panic!("a change of no lockfile is a hit");
    };
    assert!(pack.len() > 3 * 4096, "{}", pack.len());
    let folder = world.0.join("product/pack");
    let placement = session_from(
        FromStore {
            store: &store,
            pack: pack.clone(),
            head: &head,
            second: Some((&first, "base")),
        },
        &folder,
        4096,
    )
    .unwrap();
    assert_eq!(placement.snapshot, store.snapshot);
    assert_eq!(
        placement.mounts,
        [Mount {
            local: folder.clone(),
            at: "/workspace/.eevee-store-pack".into()
        }]
    );
    let parts = |f: &Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(f)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let written = parts(&folder);
    assert_eq!(written.len(), pack.len().div_ceil(4096));
    assert_eq!(written[0], "part-0000");

    // The session starts: its before command joins the parts and checks the change out over the
    // store's checkout, with the base beside it and the store's archives unpacked.
    let provider = fake_provider(&world);
    let check = |root: &Path| {
        assert_eq!(
            std::fs::read_to_string(root.join("head/app.txt")).unwrap(),
            big
        );
        assert_eq!(git(&root.join("head"), &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&root.join("base"), &["rev-parse", "HEAD"]), first);
        assert_eq!(
            std::fs::read_to_string(root.join("head/deps/lock")).unwrap(),
            "one\n"
        );
        assert!(!root.join(".eevee-store-pack").exists());
    };
    check(&session_environment(
        &world,
        &provider,
        &placement,
        "session-1",
    ));
    // A resume makes a new environment from the same snapshot, puts the mounts again from this
    // machine, and runs the before command again: the same checkouts.
    check(&session_environment(
        &world,
        &provider,
        &placement,
        "session-2",
    ));

    // Placed again in the same folder, as after the product restarted, with larger parts: the
    // earlier parts are gone, so none follows the new pack's.
    let again = session_from(
        FromStore {
            store: &store,
            pack: pack.clone(),
            head: &head,
            second: None,
        },
        &folder,
        1 << 20,
    )
    .unwrap();
    assert_eq!(parts(&folder), ["part-0000"]);
    let root = session_environment(&world, &provider, &again, "session-3");
    assert_eq!(git(&root.join("head"), &["rev-parse", "HEAD"]), head);
    assert!(!root.join("base").exists());
    // An empty pack, as for work at the store's own commit, mounts nothing.
    let none = session_from(
        FromStore {
            store: &store,
            pack: vec![],
            head: &first,
            second: None,
        },
        &folder,
        4096,
    )
    .unwrap();
    assert!(none.mounts.is_empty() && parts(&folder).is_empty());
    let root = session_environment(&world, &provider, &none, "session-4");
    assert_eq!(git(&root.join("head"), &["rev-parse", "HEAD"]), first);
}

#[test]
fn a_near_miss_tops_up_a_copy_of_the_store_with_the_changes_dependencies_and_leaves_the_store() {
    let world = World::new("top-up");
    let repo = "example-org/example-repo";
    let first = world.commit(repo, &[("go.sum", "one\n")]);
    let file = json!({"image": "i",
        "setup": "cd head && mkdir -p deps && cat go.sum > deps/lock && echo \"commit=${EEVEE_STORE_COMMIT:-none} store=${EEVEE_STORE:-0}\" > deps/how && echo \"token $SETUP_TOKEN\"",
        "setup_secrets": [{"name": "SETUP_TOKEN", "command": ["printf", "token-value-0123456789"]}],
        "store": {"lockfiles": ["go.sum"], "archive": ["head/deps"]}});
    world.environment(repo, file.clone());
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    let stores = world.stores();
    let built = stores.index().read().unwrap();
    let store_files = world.0.join("provider/snapshots").join(&built[0].snapshot);
    assert_eq!(
        archived(&store_files, "head/deps/how"),
        "commit=none store=1\n"
    );
    let before = tree(&store_files);

    // A change of the lockfile: a near miss.
    let origin = world.0.join("origin").join(repo);
    git(&origin, &["checkout", "-qb", "change"]);
    let head = world.commit(repo, &[("go.sum", "two\n")]);
    let clone = product_clone(&world, repo);
    let env = stores
        .environment(repo, &Format::default())
        .unwrap()
        .unwrap();
    let target = Target {
        provider: "fake",
        repo,
        file: &env.file,
    };
    let Some(Lookup::Near(store, pack, why)) =
        stores.find("product-a", target, &clone, &head, &first, PACK_MOST)
    else {
        panic!("a changed lockfile is a near miss");
    };
    assert!(why.contains("go.sum changed"), "{why}");

    let provider = fake_provider(&world);
    let hooks = Arc::new(ProductHooks::default());
    let runner = Runner::new(
        provider.clone(),
        "fake",
        env.file.clone(),
        ROOT,
        hooks.clone(),
    );
    let log = Mutex::new(String::new());
    let mint = || Minter::default().mint(&env.file.setup_secrets).minted;
    let noted = |_: &str| {};
    let logged = |text: &str| *log.lock().unwrap() = text.to_string();
    let top = |key: &str, pack: Vec<u8>| TopUp {
        from: FromStore {
            store: &store,
            pack,
            head: &head,
            second: Some((&first, "base")),
        },
        base: &first,
        git: &clone,
        key: key.into(),
        lifetime: Duration::from_secs(600),
        deadline: Instant::now() + Duration::from_secs(120),
        mint: &mint,
        noted: &noted,
        logged: &logged,
    };
    let topped = stores
        .prepare("product-a", &runner, top("top-up-1", pack.clone()))
        .unwrap();
    assert_eq!(topped.store, store.snapshot);
    assert_ne!(topped.snapshot, store.snapshot);
    assert!(topped.bytes.is_some_and(|b| b > 0));
    // The snapshot holds the change checked out, the base beside it, and the change's lockfile
    // installed by the file's setup, which saw the store's commit and isn't a store's build, its
    // folders kept as archives again.
    let files = world.0.join("provider/snapshots").join(&topped.snapshot);
    assert_eq!(
        std::fs::read_to_string(files.join("head/go.sum")).unwrap(),
        "two\n"
    );
    assert_eq!(
        std::fs::read_to_string(files.join("base/go.sum")).unwrap(),
        "one\n"
    );
    assert_eq!(archived(&files, "head/deps/lock"), "two\n");
    assert_eq!(
        archived(&files, "head/deps/how"),
        format!("commit={first} store=0\n")
    );
    assert!(!files.join("head/deps").exists() && !files.join(".eevee-store-pack").exists());
    // As in a build, the setup's log has its secret replaced.
    let logged = log.lock().unwrap().clone();
    assert!(
        logged.contains("token [setup secret SETUP_TOKEN]"),
        "{logged}"
    );
    assert!(!logged.contains("token-value-0123456789"), "{logged}");
    // The store is untouched, the index records no other store, and the product's hold ended.
    assert_eq!(tree(&store_files), before);
    let index = stores.index().read().unwrap();
    assert_eq!(index.len(), 1);
    assert_eq!(index[0].snapshot, store.snapshot);
    let usage: Value = serde_json::from_str(
        &std::fs::read_to_string(stores.folder().join("usage/product-a.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(usage["held"], json!([]));
    // The setup environment was the product's, labelled by its hooks, and is gone.
    let said = hooks.said();
    assert!(said.iter().any(|l| l.ends_with(" Setup")), "{said:?}");
    assert!(
        said.iter()
            .any(|l| l.starts_with("deleted ") && l.ends_with(" true")),
        "{said:?}"
    );
    // The product keeps the snapshot.
    let kept = topped.kept(5, true);
    assert_eq!(
        (kept.snapshot.as_str(), kept.provider.as_str()),
        (topped.snapshot.as_str(), "fake")
    );
    assert!(kept.counts && kept.in_use && kept.bytes == topped.bytes);

    // A session from it only unpacks the archives: the change and its dependencies are there.
    let placement = topped.session();
    assert_eq!(placement.snapshot, topped.snapshot);
    assert!(placement.mounts.is_empty());
    let root = session_environment(&world, &provider, &placement, "topped-session");
    assert_eq!(
        std::fs::read_to_string(root.join("head/deps/lock")).unwrap(),
        "two\n"
    );
    assert_eq!(git(&root.join("head"), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&root.join("base"), &["rev-parse", "HEAD"]), first);

    // A setup that leaves a secret's value in a file fails, naming it, and makes no snapshot.
    let mut leaky = file.clone();
    leaky["setup"] = json!("printf '%s' \"$SETUP_TOKEN\" > head/leaked");
    let leaky = EnvironmentFile::parse(&leaky.to_string(), &Format::default()).unwrap();
    let runner = Runner::new(provider.clone(), "fake", leaky, ROOT, hooks.clone());
    let snapshots = std::fs::read_dir(world.0.join("provider/snapshots"))
        .unwrap()
        .count();
    match stores.prepare("product-a", &runner, top("top-up-2", pack)) {
        Err(BuildFailed::Run(Failure::SecretsLeft(found))) => {
            assert_eq!(
                found,
                [("SETUP_TOKEN".to_string(), "head/leaked".to_string())]
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        std::fs::read_dir(world.0.join("provider/snapshots"))
            .unwrap()
            .count(),
        snapshots
    );
    assert_eq!(tree(&store_files), before);
}

#[test]
fn a_clone_from_a_remote_that_never_answers_ends_at_its_limit() {
    let world = World::new("silent");
    let remote = world.silent_remote();
    let stores = world.stores().git_limit(Duration::from_secs(1));
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(stores.init_environment("example-org/example-repo", None));
    });
    let said = receive.recv_timeout(Duration::from_secs(15));
    // A clone still waiting ends with the remote.
    drop(remote);
    let why = said.expect("the clone ran past its limit").unwrap_err();
    assert!(
        why.starts_with("couldn't clone git://") && why.contains("git clone ran over"),
        "{why}"
    );
    let folder = world.0.join("state/stores/repos/example-org/example-repo");
    let left = std::fs::read_dir(&folder).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".clone"))
            .count()
    });
    assert_eq!(left, 0, "a partial clone is left in {}", folder.display());
}

#[test]
fn a_clone_from_a_remote_that_never_answers_stops_at_a_signal() {
    let world = World::new("silent-stop");
    let repo = "example-org/example-repo";
    world.environment(
        repo,
        json!({"image": "registry.example.com/tools:1", "setup": "true",
               "store": {"lockfiles": ["go.sum"]}}),
    );
    let remote = world.silent_remote();
    remote.set_nonblocking(true).unwrap();
    let build = world
        .eevee_env_command(&["store", "build", repo])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn_locked()
        .unwrap();
    /// Kills the build's group, whatever happens.
    struct Group(i32);
    impl Drop for Group {
        fn drop(&mut self) {
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }
    let _group = Group(build.id() as i32);
    let deadline = Instant::now() + Duration::from_secs(30);
    let _asked = loop {
        match remote.accept() {
            Ok((asked, _)) => break asked,
            Err(_) => {
                assert!(
                    Instant::now() < deadline,
                    "the clone never reached the remote"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    unsafe { libc::kill(build.id() as i32, libc::SIGTERM) };
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(build.wait_with_output());
    });
    let out = receive
        .recv_timeout(Duration::from_secs(15))
        .expect("the build didn't stop at the signal")
        .unwrap();
    assert!(!out.status.success());
    assert!(text(&out).contains("stopped"), "{}", text(&out));
}
