//! The machine's stores ([`eevee_env::shared`]): environment files in eevee's config folder, what
//! products report, and `eevee-env store` building, syncing, and evicting on the fake provider.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use eevee_env::Format;
use eevee_env::shared::{Report, Stores};
use eevee_env::stores::{Kept, Store};
use eevee_sandbox::config::Config;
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
        Command::new(env!("CARGO_BIN_EXE_eevee-env"))
            .args(args)
            .env("EEVEE_CONFIG", self.0.join("config/config.toml"))
            .env("EEVEE_STATE", self.0.join("state"))
            .env("FAKE_PROVIDER_STATE", self.0.join("provider"))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap()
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
        .output()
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
        archives: None,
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
               "store": {"lockfiles": ["go.sum"], "variable": "OLD_STORE"}}),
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
    assert_eq!(
        env.file.store.unwrap().variable.as_deref(),
        Some("OLD_STORE")
    );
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
            .status()
            .unwrap()
            .success()
    );
    // A store recorded long ago, which one product used now and another holds.
    stores
        .index()
        .change(|s| s.push(store("snap-1", 1)))
        .unwrap();
    assert_eq!(stores.read()[0].last_used_at, 1);
    stores.mark_used("product-a", "snap-1").unwrap();
    assert!(stores.read()[0].last_used_at > 1);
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
               "setup": "cd head && mkdir -p deps && echo \"$EEVEE_STORE $OLD_STORE\" > deps/x && cat go.sum",
               "store": {"lockfiles": ["go.sum"], "archive": ["head/deps"], "keep": 1, "variable": "OLD_STORE"}}),
    );
    let out = world.eevee_env(&["store", "build", repo]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("built a store of {}", &first[..12])),
        "{}",
        text(&out)
    );
    let stores = world.stores();
    let built = stores.index().read();
    assert_eq!(built.len(), 1);
    assert_eq!(built[0].archives.as_deref(), Some(".eevee-store"));
    assert_eq!(
        built[0].settings_file.as_deref(),
        Some("/workspace/.eevee-setup-env")
    );
    assert_eq!(built[0].setup_output, "one");
    let files = world.0.join("provider/snapshots").join(&built[0].snapshot);
    let tar = Command::new("tar")
        .args(["-xOf", ".eevee-store/1.tar", "deps/x"])
        .current_dir(&files)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&tar.stdout), "1 1\n");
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
    while stores.index().read().len() < 2 || stores.building(repo) {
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
    let left = stores.index().read();
    assert_eq!(left.len(), 1);
    assert_ne!(left[0].snapshot, old);
    assert!(!world.0.join("provider/snapshots").join(&old).exists());
    let asked = world.stores().requests("product-a");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].snapshot, "kept-1");
}
