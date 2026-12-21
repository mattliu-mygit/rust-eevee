//! Dependency stores (`eevee_env::stores`) against a real git repository: when one is due, what a
//! lookup finds, and the pack a hit's checkout takes.

use std::path::{Path, PathBuf};
use std::process::Command;

use eevee_env::stores::{Git, Index, Lookup, PACK_MOST, Store, Target, recipe_key};
use eevee_env::{EnvironmentFile, Format};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("eevee-env-stores-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs git in dir, returning its output, trimmed.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Writes files in the work tree at dir and commits them, returning the commit.
fn commit(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", message]);
    git(dir, &["rev-parse", "HEAD"])
}

const FILE: &str = r#"{"image": "registry.example.com/tools:1", "setup": "make deps",
  "store": {"lockfiles": ["**/go.sum", "app/bun.lock"], "invalidate": ["svc/migrations/**"]}}"#;

#[test]
fn a_store_is_due_until_one_matches_and_a_lookup_finds_a_hit_a_near_miss_or_a_miss() {
    let dir = folder("lookup");
    let origin = dir.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q"]);
    let x = commit(
        &origin,
        &[
            ("app/bun.lock", "a1"),
            ("app/src/a.ts", "a"),
            ("svc/go.sum", "s1"),
            ("svc/main.go", "m"),
            ("svc/migrations/1.sql", "one"),
        ],
        "store's commit",
    );
    git(&dir, &["clone", "-q", origin.to_str().unwrap(), "clone"]);
    let clone = Git::new(dir.join("clone"));
    let file = EnvironmentFile::parse(FILE, &Format::default()).unwrap();
    let target = Target {
        provider: "p",
        repo: "example-org/example-repo",
        file: &file,
    };
    let index = Index::new(dir.join("state/stores/index.json"));

    // No store yet: one is due, and a lookup misses.
    let branch = clone.branch(&file).unwrap().unwrap();
    assert_eq!(branch.head, x);
    assert_eq!(
        branch.lockfiles.keys().collect::<Vec<_>>(),
        ["app/bun.lock", "svc/go.sum"]
    );
    assert_eq!(
        index.due(target, &branch).unwrap_err(),
        "it has none of its recipe"
    );
    match index.lookup(target, &clone, &x, &x, PACK_MOST) {
        Some(Lookup::Miss(why)) => assert_eq!(why, "none is built yet"),
        _ => panic!("expected a miss"),
    }

    // A store of X: no longer due.
    let store = Store {
        repo: target.repo.into(),
        provider: "p".into(),
        recipe: recipe_key(&file).unwrap(),
        commit: x.clone(),
        lockfiles: branch.lockfiles.clone(),
        invalidated: branch.invalidated.clone(),
        snapshot: "snap-x".into(),
        path: "/usr/bin:/bin".into(),
        image: file.image.clone(),
        size_bytes: 1,
        built_at: 1,
        last_used_at: 1,
        setup_output: String::new(),
    };
    index.change(|stores| stores.push(store.clone())).unwrap();
    assert_eq!(index.due(target, &branch).unwrap().snapshot, "snap-x");

    // A change to the app only: a hit, with a pack of what X lacks, and the store marked used.
    let work = dir.join("clone");
    git(&work, &["checkout", "-qb", "change"]);
    let head = commit(&work, &[("app/src/a.ts", "changed")], "app change");
    match index.lookup(target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Hit(found, pack)) => {
            assert_eq!(found.snapshot, "snap-x");
            assert!(pack.starts_with(b"PACK"), "a git pack");
        }
        _ => panic!("expected a hit"),
    }
    assert!(index.read()[0].last_used_at > 1);
    // Over the pack's limit, the same change is a near miss saying why.
    match index.lookup(target, &clone, &head, &x, 10) {
        Some(Lookup::Near(_, _, why)) => assert!(why.contains("over the"), "{why}"),
        _ => panic!("expected a near miss"),
    }

    // A change to the service's lockfile: a near miss from the newest store.
    let head = commit(&work, &[("svc/go.sum", "s2")], "svc deps");
    match index.lookup(target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Near(found, _, why)) => {
            assert_eq!(found.snapshot, "snap-x");
            assert_eq!(why, "svc/go.sum changed");
        }
        _ => panic!("expected a near miss"),
    }

    // The default branch adds a migration: a store is due again, saying why.
    let main = commit(&origin, &[("svc/migrations/2.sql", "two")], "migration");
    let branch = clone.branch(&file).unwrap().unwrap();
    assert_eq!(branch.head, main);
    assert_eq!(
        index.due(target, &branch).unwrap_err(),
        "files the store's invalidate matches changed on the default branch"
    );

    // Another recipe fits none of the stores.
    let other =
        EnvironmentFile::parse(&FILE.replace("make deps", "make other"), &Format::default())
            .unwrap();
    let target = Target {
        file: &other,
        ..target
    };
    match index.lookup(target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Miss(why)) => assert!(why.starts_with("no store matches"), "{why}"),
        _ => panic!("expected a miss"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_git_command_past_its_limit_or_stopped_is_killed_saying_so() {
    let dir = folder("limit");
    git(&dir, &["init", "-q"]);
    let slow = ["-c", "alias.slow=!sleep 30", "slow"];
    let started = std::time::Instant::now();
    let e = Git::new(&dir)
        .limit(std::time::Duration::from_millis(200))
        .run(&slow, None)
        .unwrap_err();
    assert!(e.starts_with("git slow ran over"), "{e}");
    let e = Git::new(&dir)
        .stop_when(|| true)
        .run(&slow, None)
        .unwrap_err();
    assert_eq!(e, "stopped");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let e = Git::new(&dir)
        .run(&["cat-file", "-e", "nope"], None)
        .unwrap_err();
    assert!(e.starts_with("git cat-file failed: "), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}
