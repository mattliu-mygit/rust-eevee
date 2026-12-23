//! The scripts a product runs in its environments (`eevee_env::prepare`), run here with this
//! machine's `sh`, `perl`, `git`, `tar`, `gzip`, and `zstd`.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use eevee_env::prepare::{self, Layout};
use eevee_env::{Changes, Context, Minted, SecretValue, Setup};
use eevee_sandbox::spawn::Spawn;

/// A fresh folder for one test, removed first.
fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("eevee-env-prepare-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs argv in dir with input on its standard input and env added; returns its exit code,
/// standard output, and standard error.
fn run(dir: &Path, argv: &[String], input: &[u8], env: &[(&str, &Path)]) -> (i32, String, String) {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (*k, v.as_os_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // SETUP_RUN stops its whole process group past its time, as a provider runs each command
        // in a group of its own.
        .process_group(0)
        .spawn_locked()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn sh(dir: &Path, script: &str, args: &[&str], env: &[(&str, &Path)]) -> String {
    let mut argv = vec!["sh".to_string(), "-c".into(), script.into(), "sh".into()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let (code, out, err) = run(dir, &argv, b"", env);
    assert_eq!(code, 0, "{script}: {err}");
    out.trim().to_string()
}

/// The entries of a store's compressed archive, one `tar -tv` line each.
fn listing(dir: &Path, archive: &str) -> String {
    let decompress = if archive.ends_with(".zst") {
        "zstd -dc"
    } else {
        "gzip -dc"
    };
    sh(
        dir,
        &format!("{decompress} < {archive} | tar -tvf -"),
        &[],
        &[],
    )
}

/// A `PATH` of every command on this one but zstd, as links in a folder of dir, for a store's
/// scripts in an environment without it.
fn path_without_zstd(dir: &Path) -> std::ffi::OsString {
    let bin = dir.join("no-zstd-bin");
    std::fs::create_dir_all(&bin).unwrap();
    for folder in std::env::split_paths(&std::env::var_os("PATH").unwrap()) {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name != "zstd" && !bin.join(&name).exists() {
                let _ = std::os::unix::fs::symlink(entry.path(), bin.join(&name));
            }
        }
    }
    bin.into_os_string()
}

/// A repository at head with the store's commit checked out and the head's commit beside it,
/// which it prints; what the test adds after stays untracked.
fn store_repo(dir: &Path) -> String {
    let commit = "git -c user.name=t -c user.email=t@t commit -qm";
    sh(
        dir,
        &format!(
            "git init -q head && cd head && echo store > a && git add a && {commit} store && \
             echo head > a && {commit} head -a && git rev-parse HEAD && git checkout -q HEAD~1"
        ),
        &[],
        &[],
    )
}

/// Runs script as sh does in dir, with the variables env, and returns whether it succeeded and
/// its standard error.
fn try_sh(
    dir: &Path,
    script: &str,
    args: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
) -> (bool, String) {
    let out = Command::new("sh")
        .args(["-c", script, "sh"])
        .args(args)
        .current_dir(dir)
        .envs(env.iter().copied())
        .output_locked()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn minted(pairs: &[(&str, &str)]) -> Minted {
    Minted(
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), SecretValue::new(v).unwrap()))
            .collect(),
    )
}

#[test]
fn a_setup_larger_than_one_argument_runs_from_standard_input_with_its_secrets_replaced() {
    let dir = folder("setup");
    let made = minted(&[("MADE_TOKEN", "made-secret-value-1")]);
    // Over 128 KiB, which Linux caps one argument at: a comment line per changed folder.
    let mut script = String::from("echo \"made $MADE_TOKEN provider $PROVIDER_TOKEN\"\n");
    for n in 0..6000 {
        script.push_str(&format!("# services/s{n}/some/changed/folder/name\n"));
    }
    script.push_str("export LEFT_FOR_AFTER=yes\necho to-stderr >&2\n");
    assert!(script.len() > 200 * 1024);
    let mut argv = prepare::setup_argv(60, "/workspace", &["PROVIDER_TOKEN"]);
    argv.splice(
        0..0,
        [
            "env".to_string(),
            "PROVIDER_TOKEN=provider-secret-value-2".into(),
        ],
    );
    let (code, out, err) = run(&dir, &argv, &prepare::setup_input(&made, &script), &[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.trim(),
        "made [setup secret MADE_TOKEN] provider [setup secret PROVIDER_TOKEN]"
    );
    assert!(err.contains("to-stderr"), "{err}");
    // The setup's file went with it.
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cache_outside_the_root_is_named() {
    let dir = folder("cache");
    let (code, _, err) = run(
        &dir,
        &prepare::setup_argv(60, "/workspace", &[]),
        &prepare::setup_input(
            &minted(&[]),
            "export GOMODCACHE=/tmp/gomod npm_config_cache=/workspace/.npm\n",
        ),
        &[],
    );
    assert_eq!(code, 0, "{err}");
    // Named as go reports it, or as the variable says where go is missing.
    assert!(
        err.contains("GOMODCACHE is /tmp/gomod, outside /workspace"),
        "{err}"
    );
    assert!(!err.contains("npm_config_cache is"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_setup_that_fails_exits_as_it_did_and_one_past_its_time_exits_124() {
    let dir = folder("exits");
    let made = minted(&[]);
    let (code, _, _) = run(
        &dir,
        &prepare::setup_argv(60, "/workspace", &[]),
        &prepare::setup_input(&made, "exit 7\n"),
        &[],
    );
    assert_eq!(code, 7);
    let (code, _, _) = run(
        &dir,
        &prepare::setup_argv(1, "/workspace", &[]),
        &prepare::setup_input(&made, "sleep 30\n"),
        &[],
    );
    assert_eq!(code, 124);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_steps_setup_for_a_change_of_thousands_of_folders_runs_through_the_setup_runner() {
    let dir = folder("steps");
    std::fs::create_dir_all(dir.join("repo/app")).unwrap();
    let file = eevee_env::EnvironmentFile::parse(
        r#"{"image": "i", "setup": {"steps": [{"run": "echo ran in $(basename \"$PWD\")"}]}}"#,
        &eevee_env::Format::default(),
    )
    .unwrap();
    let root = dir.to_string_lossy().into_owned();
    let changed: Vec<String> = (0..5000)
        .map(|n| format!("app/folder-{n}/with/a/long/name/file.ts"))
        .collect();
    let context = Context::new("repo", &root)
        .unwrap()
        .changes(Changes::Files(changed));
    let script = Setup::script(file.setup.as_ref().unwrap(), &context);
    let (code, out, err) = run(
        &dir,
        &prepare::setup_argv(60, "/workspace", &[]),
        &prepare::setup_input(&minted(&[]), &script),
        &[],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("ran in eevee-env-prepare-steps"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secrets_left_names_the_file_and_the_secret_never_the_value() {
    let dir = folder("left");
    std::fs::create_dir_all(dir.join("repo")).unwrap();
    std::fs::write(dir.join("repo/.npmrc"), "token=made-secret-value-1\n").unwrap();
    std::fs::write(dir.join("repo/clean"), "nothing here\n").unwrap();
    let argv: Vec<String> = ["sh", "-c", prepare::SECRETS_LEFT, "sh"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let made = minted(&[("MADE_TOKEN", "made-secret-value-1")]);
    let (code, out, _) = run(&dir, &argv, &made.lines(), &[]);
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "MADE_TOKEN\trepo/.npmrc");
    assert!(!out.contains("made-secret-value-1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_layout_takes_plain_names_only() {
    assert!(Layout::new(".store", "head", "base", "eevee").is_ok());
    for bad in ["", ".", "..", "a/b", "a b", "a$b"] {
        assert!(Layout::new(bad, "head", "base", "eevee").is_err(), "{bad}");
        assert!(
            Layout::new(".store", bad, "base", "eevee").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_store_archives_its_folders_and_a_checkout_over_it_unpacks_them_into_memory() {
    let dir = folder("checkout");
    let shm = folder("checkout-shm");
    let layout = Layout::new(".store", "head", "base", "eevee").unwrap();
    let commit = "git -c user.name=t -c user.email=t@t commit -qm";
    // The store's commit, then the base's, then the head's, in a repository at head checked out
    // at the store's, with a dependency folder git doesn't track, and some to prune.
    let revs = sh(
        &dir,
        &format!(
            "git init -q head && cd head && echo store > a && git add a && {commit} store && \
             echo base > a && {commit} base -a && echo head > a && {commit} head -a && \
             git rev-parse HEAD HEAD~1 && git checkout -q HEAD~2 && \
             mkdir -p node_modules/p/__tests__ && echo pad > node_modules/p/index.js && \
             echo map > node_modules/p/index.js.map && echo t > node_modules/p/__tests__/t.js"
        ),
        &[],
        &[],
    );
    let (head, base) = revs.split_once('\n').unwrap();
    let pruned = sh(&dir, prepare::PRUNE, &["head/node_modules"], &[]);
    assert!(pruned.starts_with("pruned "), "{pruned}");
    assert!(!dir.join("head/node_modules/p/index.js.map").exists());
    assert!(!dir.join("head/node_modules/p/__tests__").exists());
    sh(&dir, &layout.archive(), &["head/node_modules"], &[]);
    assert!(!dir.join("head/node_modules").exists());
    assert!(dir.join(".store/deps.tar.zst").is_file());
    assert_eq!(
        std::fs::read_to_string(dir.join(".store/deps.path")).unwrap(),
        "head/node_modules\n"
    );
    sh(
        &dir,
        &layout.checkout(),
        &["none", head, base, "memory"],
        &[("EEVEE_SHM", &shm)],
    );
    // The head in place, the base a worktree in memory, linked from base, and the dependencies
    // unpacked into memory, linked from where they were, which git ignores.
    assert_eq!(
        std::fs::read_to_string(dir.join("head/a")).unwrap(),
        "head\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("base/a")).unwrap(),
        "base\n"
    );
    let link = std::fs::read_link(dir.join("base")).unwrap();
    assert!(link.starts_with(&shm), "{link:?}");
    let deps = std::fs::read_link(dir.join("head/node_modules")).unwrap();
    assert!(deps.starts_with(&shm), "{deps:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("head/node_modules/p/index.js")).unwrap(),
        "pad\n"
    );
    assert_eq!(sh(&dir, "git -C head status --porcelain", &[], &[]), "");
    assert_eq!(
        sh(&dir, "git -C head config core.checkStat", &[], &[]),
        "minimal"
    );
    // A setup on top changes the dependencies; they become the archive again.
    std::fs::write(dir.join("head/node_modules/p/new.js"), "new\n").unwrap();
    sh(&dir, &layout.rearchive(), &[], &[]);
    assert!(!dir.join("head/node_modules").exists() && !deps.exists());
    let listed = listing(&dir, ".store/deps.tar.zst");
    assert!(listed.contains("node_modules/p/new.js"), "{listed}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&shm);
}

#[test]
fn a_checkout_over_a_store_of_the_head_alone_makes_no_worktree() {
    let dir = folder("checkout-head");
    let shm = folder("checkout-head-shm");
    let layout = Layout::new(".store", "head", "base", "eevee").unwrap();
    let commit = "git -c user.name=t -c user.email=t@t commit -qm";
    let head = sh(
        &dir,
        &format!(
            "git init -q head && cd head && echo store > a && git add a && {commit} store && \
             echo head > a && {commit} head -a && git rev-parse HEAD && git checkout -q HEAD~1 && \
             mkdir deps && echo dep > deps/d"
        ),
        &[],
        &[],
    );
    sh(&dir, &layout.archive(), &["head/deps"], &[]);
    sh(
        &dir,
        &layout.checkout(),
        &["none", &head, "", "memory"],
        &[("EEVEE_SHM", &shm)],
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("head/a")).unwrap(),
        "head\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("head/deps/d")).unwrap(),
        "dep\n"
    );
    assert!(!dir.join("base").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("head/.git/shallow"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.is_empty())
            .count(),
        0
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&shm);
}

#[test]
fn an_environment_without_zstd_gets_gzip_archives_and_unpacks_them_in_place_without_room() {
    let dir = folder("gzip");
    let layout = Layout::new(".store", "head", "base", "eevee").unwrap();
    let head = store_repo(&dir);
    std::fs::create_dir_all(dir.join(".cache/a")).unwrap();
    std::fs::write(dir.join(".cache/a/f"), "cached\n").unwrap();
    let path = path_without_zstd(&dir);
    let env = [("PATH", path.as_os_str())];
    let (ok, err) = try_sh(&dir, &layout.archive(), &[".cache", "head/missing"], &env);
    assert!(ok, "{err}");
    assert!(dir.join(".store/deps.tar.gz").is_file() && !dir.join(".cache").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join(".store/deps.path")).unwrap(),
        ".cache\n"
    );
    assert!(listing(&dir, ".store/deps.tar.gz").contains(".cache/a/f"));
    // No room in memory: the folder comes back where it was.
    let none = dir.join("no-shm");
    let env = [("PATH", path.as_os_str()), ("EEVEE_SHM", none.as_os_str())];
    let (ok, err) = try_sh(&dir, &layout.checkout(), &["none", &head, ""], &env);
    assert!(ok, "{err}");
    assert!(!dir.join(".cache").is_symlink());
    assert_eq!(
        std::fs::read_to_string(dir.join(".cache/a/f")).unwrap(),
        "cached\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_store_archived_before_compression_still_checks_out_and_is_archived_again_compressed() {
    let dir = folder("plain");
    let shm = folder("plain-shm");
    let layout = Layout::new(".store", "head", "base", "eevee").unwrap();
    let head = store_repo(&dir);
    // A store's archives as eevee kept them before: one plain tar each, of the folder from its
    // parent, beside the folder's path.
    sh(
        &dir,
        "mkdir -p head/node_modules/p .cargo/registry .store && echo pad > head/node_modules/p/index.js && \
         echo crate > .cargo/registry/c && tar -cf .store/1.tar -C head node_modules && \
         printf 'head/node_modules\\n' > .store/1.path && tar -cf .store/2.tar .cargo && \
         printf '.cargo\\n' > .store/2.path && rm -rf head/node_modules .cargo",
        &[],
        &[],
    );
    sh(
        &dir,
        &layout.checkout(),
        &["none", &head, "", "memory"],
        &[("EEVEE_SHM", &shm)],
    );
    let deps = std::fs::read_link(dir.join("head/node_modules")).unwrap();
    assert!(deps.starts_with(&shm), "{deps:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("head/node_modules/p/index.js")).unwrap(),
        "pad\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(".cargo/registry/c")).unwrap(),
        "crate\n"
    );
    assert_eq!(sh(&dir, "git -C head status --porcelain", &[], &[]), "");
    // Archived again, each becomes a compressed tar of its folder from the root.
    sh(&dir, &layout.rearchive(), &[], &[]);
    assert!(!dir.join("head/node_modules").exists() && !deps.exists());
    assert!(!dir.join(".store/1.tar").exists());
    assert!(listing(&dir, ".store/1.tar.zst").contains("head/node_modules/p/index.js"));
    assert!(listing(&dir, ".store/2.tar.zst").contains(".cargo/registry/c"));
    // And checks out again, in place this time.
    let none = dir.join("no-shm");
    sh(
        &dir,
        &layout.checkout(),
        &["none", "", ""],
        &[("EEVEE_SHM", &none)],
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("head/node_modules/p/index.js")).unwrap(),
        "pad\n"
    );
    assert!(!dir.join("head/node_modules").is_symlink());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&shm);
}

#[test]
fn folders_that_share_hardlinks_are_archived_together_and_unpacked_with_the_links() {
    let dir = folder("links");
    let shm = folder("links-shm");
    let layout = Layout::new(".store", "head", "base", "eevee").unwrap();
    let head = store_repo(&dir);
    // A package manager's store and the node_modules it links its files into.
    sh(
        &dir,
        "mkdir -p .pnpm-store/v10 head/node_modules/p && head -c 1048576 /dev/urandom > .pnpm-store/v10/blob && \
         ln .pnpm-store/v10/blob head/node_modules/p/index.js",
        &[],
        &[],
    );
    sh(
        &dir,
        &layout.archive(),
        &[".pnpm-store", "head/node_modules"],
        &[],
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(".store/deps.path")).unwrap(),
        ".pnpm-store\nhead/node_modules\n"
    );
    // The file's bytes are in the archive once: 1 MiB of random bytes don't compress.
    let bytes = std::fs::metadata(dir.join(".store/deps.tar.zst"))
        .unwrap()
        .len();
    assert!(bytes < 3 * 1024 * 1024 / 2, "{bytes}");
    let kib: u64 = std::fs::read_to_string(dir.join(".store/deps.kib"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!((1024..1536).contains(&kib), "{kib}");
    sh(
        &dir,
        &layout.checkout(),
        &["none", &head, "", "memory"],
        &[("EEVEE_SHM", &shm)],
    );
    use std::os::unix::fs::MetadataExt;
    let blob = std::fs::metadata(dir.join(".pnpm-store/v10/blob")).unwrap();
    let linked = std::fs::metadata(dir.join("head/node_modules/p/index.js")).unwrap();
    assert_eq!((blob.ino(), blob.nlink()), (linked.ino(), 2));
    assert!(
        std::fs::read_link(dir.join(".pnpm-store"))
            .unwrap()
            .starts_with(&shm)
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&shm);
}

#[test]
fn a_damaged_archive_fails_the_checkout() {
    for (name, path) in [("zst", None), ("gz", Some(()))] {
        let dir = folder(&format!("damaged-{name}"));
        let layout = Layout::new(".store", "head", "base", "eevee").unwrap();
        let head = store_repo(&dir);
        sh(
            &dir,
            "mkdir -p .cache && head -c 262144 /dev/urandom > .cache/blob",
            &[],
            &[],
        );
        let no_zstd = path_without_zstd(&dir);
        let mut env: Vec<(&str, &std::ffi::OsStr)> = vec![];
        if path.is_some() {
            env.push(("PATH", no_zstd.as_os_str()));
        }
        let (ok, err) = try_sh(&dir, &layout.archive(), &[".cache"], &env);
        assert!(ok, "{err}");
        // A changed byte of the checksum at the end, which only the decompressor checks, after
        // tar has every file; and the end cut off.
        let archive = dir.join(format!(".store/deps.tar.{name}"));
        let mut bytes = std::fs::read(&archive).unwrap();
        let checksum = bytes.len() - if name == "zst" { 1 } else { 8 };
        bytes[checksum] ^= 0xff;
        std::fs::write(&archive, &bytes).unwrap();
        let (ok, err) = try_sh(&dir, &layout.checkout(), &["none", &head, ""], &env);
        assert!(
            !ok,
            "{name}: an archive whose checksum is wrong checked out"
        );
        assert!(
            err.contains("couldn't unpack the store's archives"),
            "{name}: {err}"
        );
        std::fs::write(&archive, &bytes[..bytes.len() - 64]).unwrap();
        let (ok, err) = try_sh(&dir, &layout.checkout(), &["none", &head, ""], &env);
        assert!(!ok, "{name}: a damaged archive checked out");
        assert!(
            err.contains("couldn't unpack the store's archives"),
            "{name}: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
