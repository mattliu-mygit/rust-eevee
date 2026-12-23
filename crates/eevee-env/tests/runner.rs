//! The runner against the fake provider, behind eevee's provider double
//! (`crates/eevee/tests/fixtures/provider-proxy`), which injects the provider's faults: the setup
//! environment that makes a snapshot, and the sandbox work runs in, with the hooks a product
//! records them through.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eevee_env::runner::{
    Checkout, Command, Failure, Hooks, Labels, Open, Prepare, Prepared, Put, Role, Runner, Start,
    Work,
};
use eevee_env::{EnvironmentFile, Format, Minted, SecretValue};
use eevee_os::spawn::Spawn;
use eevee_sandbox::client::Provider;
use eevee_sandbox::error::Error as SandboxError;
use eevee_sandbox::types::{EnvironmentId, SnapshotId};
use serde_json::{Value, json};

const TOKEN: &str = "token-value-0123456789";

/// A folder of the test's own, holding the fake's state and the proxy's log, whose provider
/// processes stop when it drops.
struct World(PathBuf);

impl World {
    fn new(name: &str) -> World {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eevee-env-runner-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("log")).unwrap();
        World(dir)
    }

    /// The fake provider behind the proxy, which answers faults as `PROXY_FAULTS` says.
    fn provider(&self, faults: Value) -> Arc<Provider> {
        let proxy =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../eevee/tests/fixtures/provider-proxy");
        let command = ["python3".to_string(), proxy.display().to_string()];
        let env: Vec<(String, String)> = [
            (
                "PROXY_TARGET",
                env!("CARGO_BIN_EXE_eevee-env-fake-provider").to_string(),
            ),
            ("PROXY_LOG", self.0.join("log").display().to_string()),
            ("PROXY_FAULTS", faults.to_string()),
            (
                "FAKE_PROVIDER_STATE",
                self.0.join("state").display().to_string(),
            ),
            ("PATH", "/usr/bin:/bin".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Arc::new(Provider::spawn(&command, &json!({}), &env).unwrap())
    }

    /// The folder the fake keeps snapshot id's files in.
    fn snapshot(&self, id: &SnapshotId) -> PathBuf {
        self.0.join("state/snapshots").join(&id.0)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let pids = std::fs::read_to_string(self.0.join("log/pids")).unwrap_or_default();
        for pid in pids
            .split_whitespace()
            .filter_map(|p| p.parse::<i32>().ok())
        {
            // SAFETY: kill(2) takes a pid and a signal and touches no memory of ours.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Hooks that record what the runner tells them, a line each.
#[derive(Default)]
struct Recorder {
    said: Mutex<Vec<String>>,
    stop: AtomicBool,
}

impl Recorder {
    fn note(&self, line: String) {
        self.said.lock().unwrap().push(line);
    }

    fn said(&self) -> Vec<String> {
        self.said.lock().unwrap().clone()
    }

    fn has(&self, start: &str) -> bool {
        self.said().iter().any(|l| l.starts_with(start))
    }

    fn count(&self, start: &str) -> usize {
        self.said().iter().filter(|l| l.starts_with(start)).count()
    }
}

/// The labels every environment of the tests' carries, which sweep lists them by.
fn job() -> Labels {
    Labels::from([
        ("product".to_string(), "example".to_string()),
        ("job".to_string(), "test-1".to_string()),
    ])
}

impl Hooks for Recorder {
    fn labels(&self, role: Role) -> Labels {
        let mut labels = job();
        labels.insert("role".into(), format!("{role:?}").to_lowercase());
        labels
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn created(&self, id: &EnvironmentId, role: Role) {
        self.note(format!("created {} {role:?}", id.0));
    }

    fn deleted(&self, id: &EnvironmentId, result: Result<(), &SandboxError>) {
        match result {
            Ok(()) => self.note(format!("deleted {}", id.0)),
            Err(e) => self.note(format!("undeleted {}: {e}", id.0)),
        }
    }

    fn snapshotted(&self, made: &Prepared) {
        self.note(format!("snapshotted {}", made.snapshot.0));
    }

    fn make_room(&self, error: &SandboxError, needed: Option<u64>) {
        self.note(format!("make_room {:?} {needed:?}", error.kind));
    }

    fn tore_down(&self, id: &EnvironmentId, result: Result<i32, &Failure>) {
        self.note(format!(
            "tore_down {} {:?}",
            id.0,
            result.map_err(|e| e.to_string())
        ));
    }

    fn say(&self, line: &str) {
        self.note(format!("say {line}"));
    }

    fn began(&self, step: &str) {
        self.note(format!("began {step}"));
    }

    fn took(&self, step: &str, _since: Instant) {
        self.note(format!("took {step}"));
    }
}

fn file(text: &str) -> EnvironmentFile {
    EnvironmentFile::parse(text, &Format::default()).unwrap()
}

fn runner(world: &World, faults: Value, file: EnvironmentFile) -> (Arc<Runner>, Arc<Recorder>) {
    let hooks = Arc::new(Recorder::default());
    let runner = Runner::new(
        world.provider(faults),
        "fake",
        file,
        "/workspace",
        hooks.clone(),
    )
    .part_size(4)
    .retry_waits(vec![Duration::from_millis(50)])
    .start_limit(Duration::from_secs(300));
    (Arc::new(runner), hooks)
}

fn minted() -> Minted {
    Minted(vec![("API_TOKEN".into(), SecretValue::new(TOKEN).unwrap())])
}

/// A prepare from the image: the bytes go in parts, which the checkout joins, and setup runs
/// with the made secret, printing it.
fn prepare<'a>(setup: &str, mint: &'a dyn Fn() -> Minted, logged: &'a dyn Fn(&str)) -> Prepare<'a> {
    Prepare {
        from: None,
        key: "key-1".into(),
        lifetime: Duration::from_secs(600),
        deadline: Instant::now() + Duration::from_secs(300),
        puts: vec![Put {
            at: "/workspace/.parts".into(),
            bytes: b"hello, parts".to_vec(),
            doing: "put the bytes".into(),
        }],
        checkout: Some(Checkout {
            command: Command::sh(
                "cat .parts/part-* > joined && rm -rf .parts",
                Vec::<String>::new(),
            ),
            doing: "join the parts".into(),
            limit: Duration::from_secs(300),
        }),
        setup: Some((setup.to_string(), mint)),
        after: vec![(
            Command::sh("tar -cf made.tar made && rm made", Vec::<String>::new()),
            "archive what the setup made".into(),
            true,
        )],
        measure: true,
        noted: &|_| {},
        logged,
    }
}

#[test]
fn prepare_sets_up_with_the_secret_replaced_snapshots_and_deletes_the_setup_environment() {
    let world = World::new("prepare");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1", "teardown": "echo bye"}"#),
    );
    let log = Mutex::new(String::new());
    let logged = |text: &str| *log.lock().unwrap() = text.to_string();
    let made = runner
        .prepare(prepare(
            r#"echo "token is $API_TOKEN"; echo "$API_TOKEN" >&2; echo ok > made"#,
            &minted,
            &logged,
        ))
        .unwrap();
    assert_eq!(made.shown, "token is [setup secret API_TOKEN]");
    assert!(!made.path.is_empty());
    assert!(made.bytes.is_some_and(|b| b > 0), "{:?}", made.bytes);
    assert!(made.setup_took.is_some());
    let log = log.lock().unwrap().clone();
    assert!(
        log.contains("[setup secret API_TOKEN]") && !log.contains(TOKEN),
        "{log}"
    );
    // The snapshot holds the joined parts and the archive the after command made.
    let files = world.snapshot(&made.snapshot);
    assert_eq!(
        std::fs::read_to_string(files.join("joined")).unwrap(),
        "hello, parts"
    );
    assert!(files.join("made.tar").is_file() && !files.join("made").exists());
    // The hooks heard of each step, in order, and the environment went.
    let said = hooks.said();
    let steps: Vec<&str> = said
        .iter()
        .map(|l| l.split_whitespace().take(2).last().unwrap_or(""))
        .filter(|w| w.starts_with("setup_"))
        .collect();
    assert_eq!(
        steps,
        [
            "setup_create",
            "setup_checkouts",
            "setup_command",
            "setup_archive_and_check",
            "setup_snapshot"
        ]
    );
    let id = said[0].split_whitespace().nth(1).unwrap().to_string();
    assert_eq!(said[0], format!("created {id} Setup"));
    let order: Vec<&String> = said
        .iter()
        .filter(|l| {
            l.starts_with("snapshotted") || l.starts_with("tore_down") || l.starts_with("deleted")
        })
        .collect();
    assert_eq!(
        order,
        [
            &format!("snapshotted {}", made.snapshot.0),
            &format!("tore_down {id} Ok(0)"),
            &format!("deleted {id}"),
        ]
    );
    assert!(runner.provider().list(&job()).unwrap().is_empty());
}

#[test]
fn a_secret_the_setup_leaves_behind_fails_the_prepare_and_the_environment_still_goes() {
    let world = World::new("secrets");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1"}"#),
    );
    let made = runner.prepare(prepare(
        r#"echo "$API_TOKEN" > leak; echo ok > made"#,
        &minted,
        &|_| {},
    ));
    match made {
        Err(Failure::SecretsLeft(found)) => {
            assert_eq!(found, [("API_TOKEN".to_string(), "leak".to_string())])
        }
        other => panic!("{other:?}"),
    }
    assert!(!hooks.has("snapshotted"));
    assert_eq!(hooks.count("deleted"), 1);
    assert!(runner.provider().list(&job()).unwrap().is_empty());
}

#[test]
fn a_create_the_provider_doesnt_answer_is_tried_again_and_a_snapshot_with_no_room_makes_room() {
    let world = World::new("retry");
    let faults = json!([
        {"method": "create", "kind": "no_response"},
        {"method": "snapshot", "kind": "quota"},
    ]);
    let (runner, hooks) = runner(
        &world,
        faults,
        file(r#"{"image": "registry.example.com/tools:1"}"#),
    );
    runner
        .prepare(prepare("echo ok > made", &minted, &|_| {}))
        .unwrap();
    assert!(
        hooks.has("say the provider didn't start the setup's environment"),
        "{:?}",
        hooks.said()
    );
    assert_eq!(hooks.count("created"), 1);
    assert!(hooks.has("make_room Quota Some("), "{:?}", hooks.said());
    assert!(hooks.has("snapshotted"));
}

#[test]
fn a_stop_ends_the_setup_at_once_and_deletes_its_environment_without_the_teardown() {
    let world = World::new("stop");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1", "teardown": "echo bye"}"#),
    );
    let stopper = hooks.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        stopper.stop.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let made = runner.prepare(prepare("sleep 60", &minted, &|_| {}));
    assert!(matches!(made, Err(Failure::Stopped)), "{made:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(!hooks.has("tore_down"));
    assert_eq!(hooks.count("deleted"), 1);
}

/// A snapshot to open sandboxes from, holding `ready`.
fn snapshot(runner: &Runner) -> SnapshotId {
    let mut prepare = prepare("echo ok > made", &|| Minted(vec![]), &|_| {});
    prepare.setup = None;
    prepare.after = vec![];
    prepare.checkout = Some(Checkout {
        command: Command::sh("rm -rf .parts; echo ready > ready", Vec::<String>::new()),
        doing: "ready".into(),
        limit: Duration::from_secs(300),
    });
    runner.prepare(prepare).unwrap().snapshot
}

fn open(runner: &Runner, from: SnapshotId, checkout: &str) -> Open {
    Open {
        request: runner.work_request(Work {
            from: Some(from),
            hosts: vec!["api.example.com".into()],
            secrets: vec![],
            lifetime: Duration::from_secs(600),
            key: "sandbox-1".into(),
        }),
        puts: vec![Put {
            at: "/workspace/.pack".into(),
            bytes: b"the pack".to_vec(),
            doing: "put the pack".into(),
        }],
        checkout: Some(Checkout {
            command: Command::sh(checkout, Vec::<String>::new()),
            doing: "the checkout".into(),
            limit: Duration::from_secs(300),
        }),
        start: Start::Hold,
        unset: vec![],
        deadline: Instant::now() + Duration::from_secs(300),
        what: "the sandbox".into(),
    }
}

#[test]
fn a_sandbox_asked_for_early_opens_with_its_checkout_and_a_held_start_command_and_takes_several_runs()
 {
    let world = World::new("open");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(
            r#"{"image": "registry.example.com/tools:1", "work_network": {"mode": "allow", "hosts": ["registry.example.com"]},
                "start": "echo started > started; (sleep 300 &)"}"#,
        ),
    );
    let from = snapshot(&runner);
    let request = open(&runner, from.clone(), "").request;
    assert_eq!(request.labels["role"], "work");
    let asked = runner.ask(
        request,
        "the sandbox",
        Instant::now() + Duration::from_secs(300),
    );
    let mut sandbox = runner
        .open(
            open(&runner, from, "cat .pack/part-* > got && rm -rf .pack"),
            Some(asked),
        )
        .wait()
        .unwrap();
    assert!(sandbox.held.is_some());
    assert_eq!(hooks.count("created"), 2, "{:?}", hooks.said());
    assert!(hooks.has("took sandbox_create") && hooks.has("took sandbox_ready"));
    // Two runs in the one sandbox, as a product's steps and a session resumed after a pause
    // would make, through its id.
    for _ in 0..2 {
        let (code, printed) = runner
            .env(&sandbox.id, "the sandbox")
            .printed(
                &Command::sh("cat ready got started", Vec::<String>::new()),
                Instant::now() + Duration::from_secs(30),
                "read",
            )
            .unwrap();
        assert_eq!((code, printed.as_str()), (0, "ready\nthe packstarted\n"));
    }
    sandbox.release();
    runner.sweep(&job()).unwrap();
    assert!(runner.provider().list(&job()).unwrap().is_empty());
    assert!(hooks.has(&format!("deleted {}", sandbox.id.0)));
}

#[test]
fn a_sandbox_whose_checkout_fails_is_deleted_and_says_why() {
    let world = World::new("open-fails");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1"}"#),
    );
    let from = snapshot(&runner);
    let opened = runner
        .open(open(&runner, from, "echo broken; exit 3"), None)
        .wait();
    assert_eq!(
        opened.err().as_deref(),
        Some("the checkout exited 3 in the sandbox: broken")
    );
    assert_eq!(hooks.count("deleted"), 2, "{:?}", hooks.said());
    assert!(runner.provider().list(&job()).unwrap().is_empty());
}

#[test]
fn a_failed_checkout_ends_the_open_without_waiting_for_the_start_command() {
    let world = World::new("checkout-fails-early");
    let (runner, _hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1", "start": "sleep 60"}"#),
    );
    let from = snapshot(&runner);
    for start in [Start::Hold, Start::Run] {
        let mut open = open(&runner, from.clone(), "echo broken; exit 3");
        open.start = start;
        open.request.idempotency_key = format!("sandbox-{start:?}");
        let began = Instant::now();
        let opened = runner.open(open, None).wait();
        assert_eq!(
            opened.err().as_deref(),
            Some("the checkout exited 3 in the sandbox: broken")
        );
        let took = began.elapsed();
        assert!(took < Duration::from_secs(20), "{start:?}: {took:?}");
    }
    assert!(runner.provider().list(&job()).unwrap().is_empty());
}

#[test]
fn a_sandbox_asked_for_and_discarded_is_deleted_once_created() {
    let world = World::new("discard");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1"}"#),
    );
    let from = snapshot(&runner);
    let asked = runner.ask(
        open(&runner, from, "").request,
        "the sandbox",
        Instant::now() + Duration::from_secs(300),
    );
    asked.discard(&runner).join().unwrap();
    assert_eq!(hooks.count("created"), 2);
    assert_eq!(hooks.count("deleted"), 2);
    assert!(runner.provider().list(&job()).unwrap().is_empty());
}

#[test]
fn a_store_builds_from_a_commit_with_its_setup_and_archives_and_goes_in_the_index() {
    use eevee_env::prepare::Layout;
    use eevee_env::shared::{Build, build};
    use eevee_env::stores::{Branch, Git, Index};
    let world = World::new("store");
    let clone = world.0.join("clone");
    std::fs::create_dir_all(&clone).unwrap();
    let out = std::process::Command::new("sh")
        .args([
            "-c",
            "git init -q && echo mod > go.sum && git add go.sum && git -c user.name=t -c user.email=t@t commit -qm one && git rev-parse HEAD",
        ])
        .current_dir(&clone)
        .output_locked()
        .unwrap();
    assert!(out.status.success());
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(
            r#"{"image": "registry.example.com/tools:1",
                "setup": "cd repo && mkdir -p deps && echo \"store=$EXAMPLE_STORE $EEVEE_STORE\" > deps/x && cat go.sum",
                "store": {"lockfiles": ["go.sum"], "archive": ["repo/deps"], "variable": "EXAMPLE_STORE"}}"#,
        ),
    );
    let index = Index::new(world.0.join("stores/index.json"));
    let layout = Layout::new("archives", "repo", "base", "example").unwrap();
    let branch = Branch {
        head: head.clone(),
        lockfiles: Default::default(),
        invalidated: String::new(),
    };
    let store = build(
        &runner,
        &index,
        "example-org/example-repo",
        &Git::new(&clone),
        &branch,
        Build {
            layout: &layout,
            parts: ".parts",
            scratch: &world.0.join("scratch"),
            key: "build-1".into(),
            lifetime: Duration::from_secs(600),
            deadline: Instant::now() + Duration::from_secs(300),
            checkout_limit: Duration::from_secs(300),
            settings_file: None,
            mint: &|| Minted(vec![]),
            noted: &|_| {},
            logged: &|_| {},
        },
    )
    .unwrap();
    assert_eq!(index.read().unwrap(), std::slice::from_ref(&store));
    assert_eq!(
        (store.commit.as_str(), store.provider.as_str()),
        (head.as_str(), "fake")
    );
    assert_eq!(store.setup_output, "mod");
    assert!(store.size_bytes > 0);
    // The snapshot holds the checkout at the commit, and the setup's folder as an archive.
    let files = world.snapshot(&SnapshotId(store.snapshot.clone()));
    assert_eq!(
        std::fs::read_to_string(files.join("repo/go.sum")).unwrap(),
        "mod\n"
    );
    assert!(!files.join("repo/deps").exists() && !files.join(".parts").exists());
    let tar = std::process::Command::new("sh")
        .args([
            "-c",
            "if [ -f archives/deps.tar.zst ]; then zstd -dc < archives/deps.tar.zst; \
             else gzip -dc < archives/deps.tar.gz; fi | tar -xOf - repo/deps/x",
        ])
        .current_dir(&files)
        .output_locked()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&tar.stdout), "store=1 1\n");
    assert_eq!(
        (store.archives.as_deref(), store.settings_file.as_deref()),
        (Some("archives"), None)
    );
    assert_eq!(hooks.count("deleted"), 1);
}

#[test]
fn a_stop_while_a_held_start_command_runs_ends_the_open_and_deletes_the_sandbox() {
    let world = World::new("stop-start");
    let (runner, hooks) = runner(
        &world,
        json!([]),
        file(r#"{"image": "registry.example.com/tools:1", "start": "sleep 60"}"#),
    );
    let from = snapshot(&runner);
    let stopper = hooks.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        stopper.stop.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let mut open = open(&runner, from, "true");
    open.puts.clear();
    let opened = runner.open(open, None).wait();
    assert_eq!(
        opened.err().as_deref(),
        Some("the repo's start command didn't end in the sandbox: stopped")
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(runner.provider().list(&job()).unwrap().is_empty());
}
