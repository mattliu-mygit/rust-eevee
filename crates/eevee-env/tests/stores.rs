//! Dependency stores (`eevee_env::stores`) against a real git repository: when one is due, what a
//! lookup finds, and the pack a hit's checkout takes.

use std::path::{Path, PathBuf};
use std::process::Command;

use eevee_env::stores::{Branch, Due, Git, Index, Lookup, PACK_MOST, Store, Target, recipe_key};
use eevee_env::{EnvironmentFile, Format};
use eevee_os::spawn::Spawn;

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
        .output_locked()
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

/// What a sync says of target's store at branch, with no build recorded: Ok with the store that
/// fits, or Err with why one is due.
fn due(index: &Index, target: Target, branch: &Branch) -> Result<Store, String> {
    match index.sync(target, branch, None, 0, 0).unwrap() {
        Due::Fits(store) => Ok(*store),
        Due::Build(why) => Err(why),
        Due::Failed(why) => panic!("no build is recorded, yet it says one failed: {why}"),
    }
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
        due(&index, target, &branch).unwrap_err(),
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
        archives: ".eevee-store".into(),
        settings_file: None,
    };
    index.change(|stores| stores.push(store.clone())).unwrap();
    assert_eq!(due(&index, target, &branch).unwrap().snapshot, "snap-x");

    // A change to the app only: a hit, with a pack of what X lacks; the index records no use,
    // which the product reports (`shared::Stores::find`).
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
    assert_eq!(index.read().unwrap()[0].last_used_at, 1);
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
        due(&index, target, &branch).unwrap_err(),
        "files the store's invalidate matches changed on the default branch"
    );

    // Another recipe fits none of the stores, so it is due; until one of it is built, work on
    // the repository tops up the store of the earlier recipe, of the same image.
    let other =
        EnvironmentFile::parse(&FILE.replace("make deps", "make other"), &Format::default())
            .unwrap();
    let other_target = Target {
        file: &other,
        ..target
    };
    assert_eq!(
        due(&index, other_target, &branch).unwrap_err(),
        "it has none of its recipe"
    );
    match index.lookup(other_target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Near(found, pack, why)) => {
            assert_eq!(found.snapshot, "snap-x");
            assert!(pack.starts_with(b"PACK"), "a git pack");
            assert!(why.contains("of an earlier one"), "{why}");
        }
        _ => panic!("expected a near miss"),
    }
    // Another image's work can't start from it.
    let imaged =
        EnvironmentFile::parse(&FILE.replace("tools:1", "tools:2"), &Format::default()).unwrap();
    let target = Target {
        file: &imaged,
        ..target
    };
    match index.lookup(target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Miss(why)) => assert!(why.starts_with("no store matches"), "{why}"),
        _ => panic!("expected a miss"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_index_it_cant_read_is_an_error_to_a_lookup_and_a_sync_not_an_empty_index() {
    let dir = folder("unreadable");
    let origin = dir.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q"]);
    let x = commit(&origin, &[("svc/go.sum", "s1")], "one");
    git(&dir, &["clone", "-q", origin.to_str().unwrap(), "clone"]);
    let clone = Git::new(dir.join("clone"));
    let file = EnvironmentFile::parse(FILE, &Format::default()).unwrap();
    let target = Target {
        provider: "p",
        repo: "example-org/example-repo",
        file: &file,
    };
    let branch = clone.branch(&file).unwrap().unwrap();
    let index = Index::new(dir.join("stores/index.json"));
    std::fs::create_dir_all(dir.join("stores")).unwrap();
    let mut wrong = vec![];
    for broken in [
        "{\"format\": 1, \"stores\": [",
        "{\"format\": 2, \"stores\": []}",
    ] {
        std::fs::write(index.path(), broken).unwrap();
        match index.lookup(target, &clone, &x, &x, PACK_MOST) {
            Some(Lookup::Miss(why)) if why.contains("isn't an index of stores of format 1") => {}
            Some(Lookup::Miss(why)) => wrong.push(format!("{broken}: lookup missed saying {why}")),
            _ => wrong.push(format!("{broken}: lookup found a store")),
        }
        match index.sync(target, &branch, None, 0, 0) {
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {}
            due => wrong.push(format!("{broken}: sync said {due:?}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fixtures_or_examples_lockfile_neither_makes_a_store_due_nor_rules_one_out() {
    let dir = folder("samples");
    let origin = dir.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q"]);
    let x = commit(
        &origin,
        &[
            ("uv.lock", "root"),
            ("src/app.py", "a"),
            ("skills/review/evals/fixtures/case-1/uv.lock", "f1"),
            ("Examples/demo/uv.lock", "e1"),
            ("tools/test-data/uv.lock", "t1"),
            ("named/examples/app/uv.lock", "n1"),
        ],
        "store's commit",
    );
    git(&dir, &["clone", "-q", origin.to_str().unwrap(), "clone"]);
    let clone = Git::new(dir.join("clone"));
    let text = r#"{"image": "registry.example.com/tools:1", "setup": "make deps",
      "store": {"lockfiles": ["**/uv.lock", "named/examples/app/uv.lock"]}}"#;
    let file = EnvironmentFile::parse(text, &Format::default()).unwrap();
    let target = Target {
        provider: "p",
        repo: "example-org/example-repo",
        file: &file,
    };
    // `**/uv.lock` takes no sample's; a glob that names an examples folder takes its own.
    let branch = clone.branch(&file).unwrap().unwrap();
    assert_eq!(
        branch.lockfiles.keys().collect::<Vec<_>>(),
        ["named/examples/app/uv.lock", "uv.lock"]
    );
    // A store an older eevee-env recorded with the samples' lockfiles fits as one without them.
    let mut recorded = branch.lockfiles.clone();
    recorded.insert(
        "skills/review/evals/fixtures/case-1/uv.lock".into(),
        "old".into(),
    );
    let index = Index::new(dir.join("state/stores/index.json"));
    let store = Store {
        repo: target.repo.into(),
        provider: "p".into(),
        recipe: recipe_key(&file).unwrap(),
        commit: x.clone(),
        lockfiles: recorded,
        invalidated: branch.invalidated.clone(),
        snapshot: "snap-x".into(),
        path: "/usr/bin:/bin".into(),
        image: file.image.clone(),
        size_bytes: 1,
        built_at: 1,
        last_used_at: 1,
        setup_output: String::new(),
        archives: ".eevee-store".into(),
        settings_file: None,
    };
    index.change(|stores| stores.push(store)).unwrap();
    assert_eq!(due(&index, target, &branch).unwrap().snapshot, "snap-x");
    // The default branch changes a fixture's lockfile and an example's: no store is due.
    commit(
        &origin,
        &[
            ("skills/review/evals/fixtures/case-1/uv.lock", "f2"),
            ("Examples/demo/uv.lock", "e2"),
        ],
        "samples",
    );
    let branch = clone.branch(&file).unwrap().unwrap();
    assert_eq!(due(&index, target, &branch).unwrap().snapshot, "snap-x");
    // A change to a fixture's lockfile is a hit, as the root's lockfile matches.
    let work = dir.join("clone");
    git(&work, &["checkout", "-qb", "change"]);
    let head = commit(
        &work,
        &[
            ("tools/test-data/uv.lock", "t2"),
            ("tools/test-data/x.py", "x"),
        ],
        "test data",
    );
    match index.lookup(target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Hit(found, _)) => assert_eq!(found.snapshot, "snap-x"),
        Some(Lookup::Near(_, _, why)) => panic!("expected a hit: {why}"),
        _ => panic!("expected a hit"),
    }
    // The named example's lockfile still counts.
    let head = commit(&work, &[("named/examples/app/uv.lock", "n2")], "named");
    match index.lookup(target, &clone, &head, &x, PACK_MOST) {
        Some(Lookup::Near(_, _, why)) => assert_eq!(why, "named/examples/app/uv.lock changed"),
        _ => panic!("expected a near miss"),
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

#[test]
fn a_git_command_runs_without_the_variables_named_and_with_the_rest() {
    let dir = folder("without");
    git(&dir, &["init", "-q"]);
    let probe = ["-c", "alias.probe=!env", "probe"];
    let names = |git: Git| -> Vec<String> {
        let out = String::from_utf8(git.run(&probe, None).unwrap()).unwrap();
        out.lines()
            .filter_map(|l| l.split_once('=').map(|(name, _)| name.to_string()))
            .collect()
    };
    let all = names(Git::new(&dir));
    assert!(all.iter().any(|n| n == "HOME") && all.iter().any(|n| n == "PATH"));
    let left = names(Git::new(&dir).without(&["HOME"]));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!left.iter().any(|n| n == "HOME"), "{left:?}");
    assert!(left.iter().any(|n| n == "PATH"), "{left:?}");
}

#[test]
fn a_git_command_returns_at_its_exit_though_what_it_left_running_holds_its_output() {
    let dir = folder("held");
    git(&dir, &["init", "-q"]);
    let pid_file = dir.join("held.pid");
    let alias = format!(
        "alias.hold=!sleep 30 & echo $! > {}; echo held",
        pid_file.display()
    );
    let started = std::time::Instant::now();
    let out = Git::new(&dir)
        .limit(std::time::Duration::from_secs(10))
        .run(&["-c", &alias, "hold"], None);
    let took = started.elapsed();
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // What it left running in its group went with it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let running = unsafe { libc::kill(pid, 0) } == 0;
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.unwrap(), b"held\n");
    assert!(took < std::time::Duration::from_secs(5), "after {took:?}");
    assert!(!running, "sleep {pid} still runs");
}
