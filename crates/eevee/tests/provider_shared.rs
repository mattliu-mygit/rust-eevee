//! Runs in the product's own environment (`ProviderPlacement::environment`): a product restores a
//! snapshot once, in an environment it makes with `once::environment_request`'s request, and its
//! runs use that environment instead of each creating one. eevee creates nothing, never retries
//! in another environment, and when a run ends removes only the run's folder, the login's file
//! with it, leaving the environment and its snapshot's folder to the product.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy` ([`provider`]),
//! as in `tests/provider_snapshot.rs`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use eevee::error::Kind;
use eevee::spec::{Level, Placement, SNAPSHOT_FOLDER};
use eevee_sandbox::types::{
    CreateRequest, EnvironmentDefinition, EnvironmentId, Network, Resources, SnapshotId,
};
use provider::*;
use serde_json::json;

/// A Claude stand-in that reads its prompt, notes where it started and what the snapshot holds,
/// and replays a short answer.
fn claude_noting() -> String {
    format!(
        "cat >/dev/null\n\
         root=$(cd \"$FAKE_PROVIDER_ROOT\" && pwd -P)\n\
         pwd -P | sed \"s|^$root||\" >>\"$dir/seen-cwd\"\n\
         cat \"$FAKE_PROVIDER_ROOT/workspace/repo/file\" >>\"$dir/seen-file\"\n\
         echo mine >>\"$FAKE_PROVIDER_ROOT/workspace/repo/written\"\n\
         if [ -f \"$dir/wrote-output\" ]; then mkdir -p \"$FAKE_PROVIDER_ROOT/outputs\"; echo first >\"$FAKE_PROVIDER_ROOT/outputs/review.txt\"; fi\n\
         cat '{}'",
        fixture("claude/text-blocks.jsonl").display()
    )
}

fn snapshot_of(provider: &eevee_sandbox::client::Provider) -> String {
    let setup = provider
        .create(&CreateRequest {
            definition: EnvironmentDefinition {
                image: IMAGE.into(),
                install: Some("mkdir -p repo && echo hi >repo/file".into()),
                workdir: SNAPSHOT_FOLDER.into(),
                resources: Resources {
                    cpu: "1".into(),
                    memory: "1Gi".into(),
                },
                lifetime_seconds: 600,
                network: Network::Off,
                secrets: Vec::new(),
                services: None,
            },
            labels: BTreeMap::from([("team".to_string(), "agents".to_string())]),
            idempotency_key: "setup-shared".into(),
            from_snapshot: None,
        })
        .unwrap();
    let SnapshotId(snapshot) = provider.snapshot(&setup).unwrap();
    provider.delete(&setup).unwrap();
    snapshot
}

#[test]
fn runs_share_the_products_environment_which_stays_without_their_folders() {
    let world = World::new("shared");
    world.stand_in("claude", &claude_noting());
    let provider = world.provider();
    let snapshot = snapshot_of(&provider);
    let mut spec = world.spec(claude(), Level::Auto, &provider);
    spec.profile.network = true;
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot.clone());
    placement.start_in = Some("/workspace/repo".into());

    // The product's environment, made from eevee's request: the snapshot, the CLI's hosts, and
    // its login secret.
    let request = eevee::once::environment_request(&spec, Duration::from_secs(900)).unwrap();
    assert_eq!(request.from_snapshot, Some(SnapshotId(snapshot.clone())));
    assert_eq!(request.definition.workdir, SNAPSHOT_FOLDER);
    assert_eq!(request.definition.lifetime_seconds, 900);
    assert_eq!(
        request.definition.secrets,
        vec!["CLAUDE_CODE_OAUTH_TOKEN".to_string()]
    );
    let (made, deleted) = (world.sent("create").len(), world.sent("delete").len());
    let EnvironmentId(id) = provider.create(&request).unwrap();
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.environment = Some(id.clone());
    // A folder outside the snapshot's that the environment has, as an image's.
    std::fs::create_dir_all(world.path().join("state/envs").join(&id).join("root/opt")).unwrap();

    // Two runs in it: neither creates or deletes an environment, and each sees the other's
    // writes in the snapshot's folder; only the first writes the output, which the second doesn't
    // get back as its own.
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    // A mount goes with the run; the snapshot's own file, named as an output too, stays for the
    // next run.
    let findings = world.path().join("findings");
    std::fs::create_dir_all(&findings).unwrap();
    std::fs::write(findings.join("old.txt"), "old").unwrap();
    let into_repo = world.path().join("into-repo");
    std::fs::create_dir_all(&into_repo).unwrap();
    std::fs::write(into_repo.join("run-finding.txt"), "found").unwrap();
    placement.mounts = vec![
        eevee::spec::Mount {
            local: findings,
            at: "/mnt/findings".into(),
            read_only: false,
        },
        // A folder mount in a folder already there goes, that folder staying.
        eevee::spec::Mount {
            local: into_repo,
            at: "/opt/extra".into(),
            read_only: false,
        },
    ];
    placement.outputs = vec!["/outputs/review.txt".into(), "/workspace/repo/file".into()];
    for n in 0..2 {
        let marker = world.path().join("wrote-output");
        if n == 0 {
            std::fs::write(&marker, "").unwrap();
        } else {
            let _ = std::fs::remove_file(&marker);
        }
        let (result, _) = run(&spec, "Go.");
        let outcome = result.unwrap();
        assert_eq!(outcome.answer, "First part.\n\nSecond part.");
        let output = outcome
            .outputs
            .get(std::path::Path::new("/outputs/review.txt"))
            .cloned();
        match n {
            0 => assert_eq!(output.as_deref(), Some(&b"first\n"[..])),
            _ => assert_eq!(output, None),
        }
    }
    assert_eq!(world.sent("create").len(), made + 1);
    assert_eq!(world.sent("delete").len(), deleted);
    assert_eq!(world.environments(), vec![id.clone()]);
    let seen = |file: &str| std::fs::read_to_string(world.path().join(file)).unwrap();
    assert_eq!(seen("seen-cwd"), "/workspace/repo\n/workspace/repo\n");
    assert_eq!(seen("seen-file"), "hi\nhi\n");
    assert!(
        world
            .path()
            .join("state/envs")
            .join(&id)
            .join("root/workspace/repo/file")
            .is_file()
    );
    assert!(
        !world
            .path()
            .join("state/envs")
            .join(&id)
            .join("root/mnt/findings")
            .exists()
    );
    let opt = world.path().join("state/envs").join(&id).join("root/opt");
    assert!(opt.is_dir());
    assert!(!opt.join("extra").exists());
    let root = world.path().join("state/envs").join(&id).join("root");
    assert_eq!(
        std::fs::read_to_string(root.join("workspace/repo/written")).unwrap(),
        "mine\nmine\n"
    );
    // An output left outside the snapshot's folder, as when a run's removal failed, refuses the
    // next run rather than coming back as its own.
    std::fs::create_dir_all(root.join("outputs")).unwrap();
    std::fs::write(root.join("outputs/review.txt"), "stale").unwrap();
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("/outputs/review.txt"), "{error}");
    std::fs::remove_file(root.join("outputs/review.txt")).unwrap();
    // A mount over a file the environment has is refused: its copy would stay.
    std::fs::write(root.join("opt/app.conf"), "image's own").unwrap();
    let conf = world.path().join("app.conf");
    std::fs::write(&conf, "this run's").unwrap();
    let mut over = spec.clone();
    let Placement::Provider(placement) = &mut over.placement else {
        unreachable!()
    };
    placement.mounts = vec![eevee::spec::Mount {
        local: conf,
        at: "/opt/app.conf".into(),
        read_only: true,
    }];
    let error = run(&over, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(
        std::fs::read_to_string(root.join("opt/app.conf")).unwrap(),
        "image's own"
    );
    // So is a folder mount at a folder it has, whose mode the put would change.
    let Placement::Provider(placement) = &mut over.placement else {
        unreachable!()
    };
    placement.mounts = vec![eevee::spec::Mount {
        local: world.path().join("into-repo"),
        at: "/opt".into(),
        read_only: true,
    }];
    let error = run(&over, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // The runs' folders, and the login's file in them, are gone.
    let left: Vec<String> = std::fs::read_dir(root.join("tmp"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("eevee-run-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    world.assert_no_secret();

    provider.delete(&EnvironmentId(id)).unwrap();
    provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
}

#[test]
fn a_provider_error_in_the_products_environment_isnt_retried_elsewhere() {
    let world = World::new("shared-gone");
    world.stand_in("claude", &claude_noting());
    let provider = world.provider();
    let snapshot = snapshot_of(&provider);
    let mut spec = world.spec(claude(), Level::Auto, &provider);
    spec.profile.network = true;
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot.clone());
    // An environment the provider doesn't have.
    placement.environment = Some("env-gone".into());
    let (made, deleted) = (world.sent("create").len(), world.sent("delete").len());
    let (result, _) = run(&spec, "Go.");
    let error = result.unwrap_err();
    assert!(matches!(error.kind, Kind::Sandbox(_)), "{error:?}");
    assert_eq!(world.sent("create").len(), made);
    assert_eq!(world.sent("delete").len(), deleted);
    provider.delete_snapshot(&SnapshotId(snapshot)).unwrap();
}

#[test]
fn an_environment_without_its_snapshot_or_for_a_session_is_refused() {
    let world = World::new("shared-refused");
    let provider = world.provider();
    let mut spec = world.spec(claude(), Level::Auto, &provider);
    spec.profile.network = true;
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.environment = Some("env-1".into());
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(error.message.contains("from_snapshot"), "{}", error.message);
    // Nor one that carries a session, whose folder is the same in every run.
    let mut carried = spec.clone();
    let Placement::Provider(placement) = &mut carried.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some("snap-1".into());
    placement.session = Some(eevee::spec::SessionCarry {
        restore: None,
        save: world.path().join("session.tar.gz"),
        outputs: None,
    });
    carried.profile.keep_session = true;
    let error = carried.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(
        error.message.contains("carry a session"),
        "{}",
        error.message
    );
    // Nor one with a mount in the snapshot's folder, whose files would stay over the snapshot's.
    let mut mounted = spec.clone();
    let Placement::Provider(placement) = &mut mounted.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some("snap-1".into());
    placement.mounts = vec![eevee::spec::Mount {
        local: world.path().to_path_buf(),
        at: "/workspace/repo".into(),
        read_only: true,
    }];
    let error = mounted.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(error.message.contains("mount in"), "{}", error.message);
    // Nor one that starts services, which only an environment's delete stops.
    let mut served = spec.clone();
    let Placement::Provider(placement) = &mut served.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some("snap-1".into());
    served.services = vec!["sleep 1000".into()];
    let error = served.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused);
    assert!(error.message.contains("services"), "{}", error.message);
    let error = eevee::once::environment_request(&spec, Duration::from_secs(60)).unwrap_err();
    assert_eq!(error.kind, Kind::Refused);

    // A session that carries its session pauses by deleting its environment, so it can't use
    // the product's (one without carry can: `tests/provider_session_live.rs`).
    let error = match eevee::session::Session::start(&carried) {
        Err(error) => error,
        Ok(_) => panic!("a carried session in the product's environment started"),
    };
    assert_eq!(error.kind, Kind::Refused, "{}", error.message);
    assert!(error.message.contains("pauses"), "{}", error.message);
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_run_whose_provider_stops_reading_ends_by_its_timeout_in_the_products_environment() {
    // The provider passes the CLI's command on, then reads nothing more: the 1 MiB prompt can't all
    // be written, nor the removal of the run's folder sent after it.
    let world = World::new("shared-stalled");
    world.stand_in("claude", &claude_noting());
    let provider = world.provider_with(
        json!([{"method": "exec", "argv": "claude", "stall": true}]),
        json!({}),
    );
    let snapshot = snapshot_of(&provider);
    let mut spec = world.spec(claude(), Level::Auto, &provider);
    spec.profile.network = true;
    spec.timeout = Duration::from_secs(3);
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot);
    let request = eevee::once::environment_request(&spec, Duration::from_secs(900)).unwrap();
    let EnvironmentId(id) = provider.create(&request).unwrap();
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.environment = Some(id);
    let (send, done) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        let cancel = Arc::new(AtomicBool::new(false));
        let _ = send.send(run_cancelled(&spec, &"x".repeat(1024 * 1024), &cancel).0);
    });
    let result = done
        .recv_timeout(Duration::from_secs(60))
        .expect("the run should end within 60 seconds");
    let error = result.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout, "{error}");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3 + 9), "{took:?}");
}

#[test]
fn devins_answer_from_an_earlier_run_isnt_a_later_ones() {
    // Devin at full writes its answer file only when told to; its answer file is absolute.
    let world = World::new("shared-devin-answer");
    world.stand_in(
        "devin",
        r#"root="${FAKE_PROVIDER_ROOT:?}"
prev=""
for arg in "$@"; do
  [ "$prev" = "--export" ] && export="$root$arg"
  prev="$arg"
done
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"}]}' >"$export"
if [ -f "$dir/answer-now" ]; then mkdir -p "$root/out"; printf 'first answer' >"$root/out/answer.txt"; fi
echo printed
"#,
    );
    let provider = world.provider();
    let snapshot = snapshot_of(&provider);
    let mut spec = world.spec(devin(), Level::Full, &provider);
    spec.profile.network = true;
    spec.profile.web = true;
    if let eevee::spec::Agent::Devin { options, .. } = &mut spec.agent {
        options.answer_file = Some(std::path::PathBuf::from("/out/answer.txt"));
    }
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot);
    let request = eevee::once::environment_request(&spec, Duration::from_secs(900)).unwrap();
    let EnvironmentId(id) = provider.create(&request).unwrap();
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.environment = Some(id);
    let marker = world.path().join("answer-now");
    std::fs::write(&marker, "").unwrap();
    let first = run(&spec, "Answer.").0.unwrap();
    assert_eq!(first.answer, "first answer");
    std::fs::remove_file(&marker).unwrap();
    // The second writes none: its answer isn't the first's.
    match run(&spec, "Answer.").0 {
        Ok(outcome) => assert_ne!(outcome.answer, "first answer"),
        Err(error) => assert!(!error.message.contains("first answer"), "{error}"),
    }
    // One left there, as when an earlier run's removal failed, is refused, not taken.
    let Placement::Provider(placement) = &spec.placement else {
        unreachable!()
    };
    let out = world
        .path()
        .join("state/envs")
        .join(placement.environment.as_ref().unwrap())
        .join("root/out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("answer.txt"), "stale answer").unwrap();
    let error = run(&spec, "Answer.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
}

#[test]
fn a_passing_provider_error_before_the_cli_is_retried_in_the_same_environment() {
    let world = World::new("shared-retried");
    world.stand_in("claude", &claude_noting());
    let provider =
        world.provider_with(json!([{"method": "put", "kind": "no_response"}]), json!({}));
    let snapshot = snapshot_of(&provider);
    let mut spec = world.spec(claude(), Level::Auto, &provider);
    spec.profile.network = true;
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot);
    let request = eevee::once::environment_request(&spec, Duration::from_secs(900)).unwrap();
    let EnvironmentId(id) = provider.create(&request).unwrap();
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.environment = Some(id.clone());
    let made = world.sent("create").len();
    let (result, _) = run(&spec, "Go.");
    assert_eq!(result.unwrap().answer, "First part.\n\nSecond part.");
    assert_eq!(world.sent("create").len(), made);
    assert!(world.sent("put").len() >= 2);
    assert_eq!(world.environments(), vec![id]);
}

#[test]
fn the_removal_after_a_run_retries_a_passing_error() {
    let world = World::new("shared-clear-retried");
    world.stand_in("claude", &claude_noting());
    let provider = world.provider_with(
        json!([{"method": "exec", "step": "clear", "kind": "quota"}]),
        json!({}),
    );
    let snapshot = snapshot_of(&provider);
    let mut spec = world.spec(claude(), Level::Auto, &provider);
    spec.profile.network = true;
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.from_snapshot = Some(snapshot);
    placement.outputs = vec!["/outputs/review.txt".into()];
    let request = eevee::once::environment_request(&spec, Duration::from_secs(900)).unwrap();
    let EnvironmentId(id) = provider.create(&request).unwrap();
    let Placement::Provider(placement) = &mut spec.placement else {
        unreachable!()
    };
    placement.environment = Some(id);
    let marker = world.path().join("wrote-output");
    std::fs::write(&marker, "").unwrap();
    let first = run(&spec, "Go.").0.unwrap();
    assert!(
        first
            .outputs
            .contains_key(std::path::Path::new("/outputs/review.txt"))
    );
    std::fs::remove_file(&marker).unwrap();
    // The first run's output went despite the quota, so the second isn't refused for it.
    let second = run(&spec, "Go.").0.unwrap();
    assert!(
        !second
            .outputs
            .contains_key(std::path::Path::new("/outputs/review.txt"))
    );
}
