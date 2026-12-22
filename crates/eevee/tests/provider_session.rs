//! Session carry on a provider (`ProviderPlacement::session`): a run packs the CLI's session
//! files, never its login, into an archive on this machine, and a later run, in a new
//! environment, restores it into the same home path and resumes the session. A session that
//! holds the login, or one over 256 MiB, fails the run without an archive; `resume` and
//! `keep_session` stay refused on a provider without session carry.
//!
//! The provider is `eevee-fake-provider` behind `tests/fixtures/provider-proxy`
//! ([`provider`]), as in `tests/provider_run.rs`.

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::io::Read;
use std::path::{Path, PathBuf};

use eevee::error::{Kind, Stage};
use eevee::spec::{Agent, CursorOptions, Level, RunSpec, SessionCarry};
use eevee_sandbox::client::Provider;
use provider::*;

/// Each CLI's stand-in: it finds its session file where the CLI keeps it, says what it found
/// when it resumes (`$dir/seen`) and the `HOME` it ran with (`$dir/homes`), adds a turn to the
/// session, leaves a file the CLI keeps outside its sessions, runs `$dir/extra` when there is
/// one, and answers.
const CLAUDE: &str = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
session="$root$HOME/.claude/projects/-workspace-head/s1.jsonl"
resumed=""
for arg in "$@"; do case "$arg" in --resume=*) resumed=${arg#--resume=} ;; esac; done
echo "$HOME" >>"$dir/homes"
if [ -n "$resumed" ]; then cat "$session" >"$dir/seen" 2>/dev/null || echo none >"$dir/seen"; fi
mkdir -p "${session%/*}" "$root$HOME/.claude/todos"
echo turn >>"$session"
echo todo >"$root$HOME/.claude/todos/t.json"
if [ -f "$dir/extra" ]; then . "$dir/extra"; fi
printf '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s1"}\n'
"#;

const CODEX: &str = r#"cat >/dev/null
root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
session="$root$CODEX_HOME/sessions/2026/12/18/rollout-t1.jsonl"
resumed="" prev="" answer=""
for arg in "$@"; do
  [ "$prev" = resume ] && resumed=$arg
  [ "$prev" = "-o" ] && answer="$root$arg"
  prev=$arg
done
echo "$HOME" >>"$dir/homes"
if [ -n "$resumed" ]; then cat "$session" >"$dir/seen" 2>/dev/null || echo none >"$dir/seen"; fi
mkdir -p "${session%/*}"
echo turn >>"$session"
echo history >"$root$CODEX_HOME/history.jsonl"
if [ -f "$dir/extra" ]; then . "$dir/extra"; fi
echo '{"type":"thread.started","thread_id":"t1"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"ok"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
if [ -n "$answer" ]; then printf ok >"$answer"; fi
"#;

const DEVIN: &str = r#"root="${FAKE_PROVIDER_ROOT:?runs only in a fake provider environment}"
store="$root$HOME/.local/share/devin/cli"
session="$store/sessions.db"
resumed="" prev="" export=""
for arg in "$@"; do
  case "$arg" in --resume=*) resumed=${arg#--resume=} ;; esac
  [ "$prev" = "--export" ] && export="$root$arg"
  prev=$arg
done
echo "$HOME" >>"$dir/homes"
if [ -n "$resumed" ]; then cat "$session" >"$dir/seen" 2>/dev/null || echo none >"$dir/seen"; fi
mkdir -p "$store/summaries" "$store/logs"
echo turn >>"$session"
echo summary >"$store/summaries/history_d1.md"
echo log >"$store/logs/devin.log"
if [ -f "$dir/extra" ]; then . "$dir/extra"; fi
printf '{"schema_version":"ATIF-v1.7","agent":{"name":"devin","version":"1"},"session_id":"d1","steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","message":"ok"}]}' >"$export"
echo ok
"#;

/// The three CLIs whose sessions carry: each one's agent, stand-in, session id, and the
/// archive's entries after one run, relative to the run's home (Codex's `CODEX_HOME`).
fn clis() -> Vec<(
    Agent,
    &'static str,
    &'static str,
    &'static str,
    Vec<&'static str>,
)> {
    vec![
        (
            claude(),
            "claude",
            CLAUDE,
            "s1",
            vec![
                ".claude/projects",
                ".claude/projects/-workspace-head",
                ".claude/projects/-workspace-head/s1.jsonl",
            ],
        ),
        (
            codex(),
            "codex",
            CODEX,
            "t1",
            vec![
                "sessions",
                "sessions/2026",
                "sessions/2026/12",
                "sessions/2026/12/18",
                "sessions/2026/12/18/rollout-t1.jsonl",
            ],
        ),
        (
            devin(),
            "devin",
            DEVIN,
            "d1",
            vec![
                ".local/share/devin/cli/sessions.db",
                ".local/share/devin/cli/summaries",
                ".local/share/devin/cli/summaries/history_d1.md",
            ],
        ),
    ]
}

/// A spec for `agent` that keeps its session and carries it from `restore` to `save`.
fn carrying(
    world: &World,
    agent: Agent,
    provider: &std::sync::Arc<Provider>,
    restore: Option<&Path>,
    save: &Path,
) -> RunSpec {
    let mut spec = world.spec(agent, Level::None, provider);
    spec.profile.keep_session = true;
    placement(&mut spec).session = Some(SessionCarry {
        restore: restore.map(Path::to_path_buf),
        save: save.to_path_buf(),
        outputs: None,
    });
    spec
}

/// The archive's entries, by path, with each file's contents (`None` for a folder).
fn entries(archive: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let file = std::fs::File::open(archive).unwrap();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut all = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().display().to_string();
        let path = path.trim_end_matches('/').to_string();
        let contents = match entry.header().entry_type() {
            tar::EntryType::Directory => None,
            tar::EntryType::Regular => {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                Some(bytes)
            }
            other => panic!("{path} is a {other:?}"),
        };
        all.push((path, contents));
    }
    all
}

/// An archive holding `files` (path, contents; `None` for a folder), as the product could
/// hand eevee one, each name written as given, `..` included; `link` adds a link at that path.
fn archive_of(path: &Path, files: &[(&str, Option<&str>)], link: Option<&str>) {
    fn header(name: &str, kind: tar::EntryType, size: u64) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(0o600);
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header
    }
    let file = std::fs::File::create(path).unwrap();
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, contents) in files {
        let (kind, text) = match contents {
            Some(text) => (tar::EntryType::Regular, *text),
            None => (tar::EntryType::Directory, ""),
        };
        let mut header = header(name, kind, text.len() as u64);
        header.set_cksum();
        builder.append(&header, text.as_bytes()).unwrap();
    }
    if let Some(name) = link {
        let mut header = header(name, tar::EntryType::Symlink, 0);
        header.set_link_name("/etc/passwd").unwrap();
        header.set_cksum();
        builder.append(&header, std::io::empty()).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
}

#[test]
fn a_carried_session_resumes_in_a_new_environment() {
    for (agent, name, stand_in, id, expected) in clis() {
        let world = World::new(&format!("session-{name}"));
        world.stand_in(name, stand_in);
        let provider = world.provider();
        let save = world.path().join("state.tar.gz");

        // The first message saves its session.
        let spec = carrying(&world, agent.clone(), &provider, None, &save);
        let outcome = run(&spec, "First.").0.unwrap();
        assert_eq!(outcome.answer, "ok", "{name}");
        assert_eq!(
            outcome.session_archive.as_deref(),
            Some(save.as_path()),
            "{name}"
        );
        let first = entries(&save);
        let paths: Vec<&str> = first.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, expected, "{name}: only its session files");

        // The second resumes it, in a new environment, at the same home path.
        let mut spec = carrying(&world, agent, &provider, Some(&save), &save);
        spec.resume = Some(id.into());
        let outcome = run(&spec, "Second.").0.unwrap();
        assert_eq!(
            outcome.session_archive.as_deref(),
            Some(save.as_path()),
            "{name}"
        );
        assert_eq!(
            std::fs::read_to_string(world.path().join("seen")).unwrap(),
            "turn\n",
            "{name}: the second run found the first's session"
        );
        let homes = std::fs::read_to_string(world.path().join("homes")).unwrap();
        let homes: Vec<&str> = homes.lines().collect();
        assert_eq!(homes.len(), 2, "{name}");
        assert_eq!(homes[0], homes[1], "{name}: the same home path in each run");
        assert!(homes[0].starts_with("/tmp/eevee-run-"), "{name}: {homes:?}");
        // The archive now holds both turns.
        let second = entries(&save);
        let session = second.last().unwrap().clone();
        let turns = match name {
            "devin" => second
                .iter()
                .find(|(path, _)| path.ends_with("sessions.db"))
                .unwrap()
                .clone(),
            _ => session,
        };
        assert_eq!(turns.1.as_deref(), Some(&b"turn\nturn\n"[..]), "{name}");
        assert_eq!(world.sent("create").len(), 2, "{name}");
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
    }
}

#[test]
fn the_archive_never_holds_the_login_file() {
    // Codex's and Devin's logins are files in their homes: neither is packed, and nothing in
    // the archive holds a secret.
    for (agent, name, stand_in, _, _) in clis().into_iter().skip(1) {
        let world = World::new(&format!("session-login-{name}"));
        world.stand_in(name, stand_in);
        let provider = world.provider();
        let save = world.path().join("state.tar.gz");
        let spec = carrying(&world, agent, &provider, None, &save);
        run(&spec, "Go.").0.unwrap();
        for (path, contents) in entries(&save) {
            assert!(
                !path.ends_with("auth.json") && !path.ends_with("credentials.toml"),
                "{name}: {path}"
            );
            let text = String::from_utf8_lossy(contents.as_deref().unwrap_or_default());
            for secret in secrets() {
                assert!(!text.contains(&secret), "{name}: {path} holds {secret:?}");
            }
        }
    }

    // An archive that would put a file at the login's path, outside the CLI's sessions, or
    // through a link, is refused before anything is created.
    let world = World::new("session-restore-refused");
    world.stand_in("devin", DEVIN);
    world.stand_in("codex", CODEX);
    let provider = world.provider();
    let save = world.path().join("state.tar.gz");
    let archive = world.path().join("given.tar.gz");
    for (agent, files, link, why) in [
        (
            devin(),
            vec![(".local/share/devin/credentials.toml", Some("x = 1"))],
            None,
            ".local/share/devin/credentials.toml",
        ),
        (codex(), vec![("auth.json", Some("{}"))], None, "auth.json"),
        (
            devin(),
            vec![(".local/share/devin/cli/sessions.db/x", Some("x"))],
            None,
            ".local/share/devin/cli/sessions.db/x",
        ),
        (
            codex(),
            vec![("sessions/../auth.json", Some("{}"))],
            None,
            "sessions/../auth.json",
        ),
        (codex(), vec![], Some("sessions/link"), "sessions/link"),
    ] {
        archive_of(&archive, &files, link);
        let spec = carrying(&world, agent, &provider, Some(&archive), &save);
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{why}: {error}");
        assert!(error.message.contains(why), "{why}: {error}");
        assert!(error.message.contains("session archive"), "{error}");
    }
    assert!(world.sent("create").is_empty());
    assert!(!save.exists());
}

#[test]
fn a_session_file_holding_the_secret_fails_the_run_without_an_archive() {
    // Claude writes its login's variable into its session, Codex its login file into its
    // rollout: neither run saves an archive, and the previous one stays.
    for (agent, name, stand_in, extra) in [
        (
            claude(),
            "claude",
            CLAUDE,
            "echo \"$CLAUDE_CODE_OAUTH_TOKEN\" >>\"$session\"",
        ),
        (
            codex(),
            "codex",
            CODEX,
            "cat \"$root$CODEX_HOME/auth.json\" >>\"$session\"",
        ),
    ] {
        let world = World::new(&format!("session-leak-{name}"));
        world.stand_in(name, stand_in);
        std::fs::write(world.path().join("extra"), extra).unwrap();
        let provider = world.provider();
        let save = world.path().join("state.tar.gz");
        std::fs::write(&save, "the previous archive").unwrap();
        let spec = carrying(&world, agent, &provider, None, &save);
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Unreadable, "{name}: {error}");
        assert_eq!(error.stage, Some(Stage::Readback), "{name}: {error}");
        assert!(
            error.message.contains("session holds its login"),
            "{name}: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(&save).unwrap(),
            "the previous archive",
            "{name}"
        );
        let leftovers: Vec<PathBuf> = std::fs::read_dir(world.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains("state.tar.gz."))
            .collect();
        assert!(leftovers.is_empty(), "{name}: {leftovers:?}");
        world.assert_no_secret();
        assert!(world.environments().is_empty(), "{name}");
    }
}

#[test]
fn resume_on_a_provider_without_session_is_still_refused() {
    let world = World::new("session-refused");
    world.stand_in("claude", CLAUDE);
    let provider = world.provider();
    let save = world.path().join("state.tar.gz");

    // Without session carry, resume and keep_session are refused there, as before.
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.resume = Some("s1".into());
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(
        error.message,
        "claude can't resume on a provider without session carry \
         (ProviderPlacement::session): a new environment holds no session"
    );
    let mut spec = world.spec(claude(), Level::None, &provider);
    spec.profile.keep_session = true;
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("keep_session"), "{error}");

    // With it, the run must keep its session, and resume only a session it restores.
    let mut spec = carrying(&world, claude(), &provider, None, &save);
    spec.profile.keep_session = false;
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(
        error.message,
        "session carry saves the CLI's session, so the run must keep it: keep_session: true"
    );
    let mut spec = carrying(&world, claude(), &provider, None, &save);
    spec.resume = Some("s1".into());
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(
        error.message,
        "resume on a provider needs a session archive to restore (session.restore): a new \
         environment holds no session"
    );

    // A session's outputs folder isn't a run's: its outputs come back in its Outcome.
    let mut spec = carrying(&world, claude(), &provider, None, &save);
    placement(&mut spec).session.as_mut().unwrap().outputs = Some(world.path().into());
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("Outcome::outputs"), "{error}");

    // Cursor's sessions can't carry.
    let cursor = Agent::Cursor {
        model: None,
        options: CursorOptions::default(),
    };
    let spec = carrying(&world, cursor, &provider, None, &save);
    let error = spec.check().unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error
            .message
            .starts_with("cursor can't carry a session on a provider"),
        "{error}"
    );
    assert!(world.sent("create").is_empty());
}

#[test]
fn a_session_past_256_mib_fails_saying_so() {
    // Sparse files, so nothing writes the 256 MiB: Claude's one file of 256 MiB and a byte,
    // and Devin's database and its write-ahead log, 130 MiB each, two session paths.
    for (name, agent, stand_in, extra, says) in [
        (
            "claude",
            claude(),
            CLAUDE,
            "dd if=/dev/zero of=\"${session%/*}/big\" bs=1 count=0 seek=268435457 2>/dev/null",
            "/.claude/projects/-workspace-head/big holds 268435457 bytes, over the 268435456 \
             bytes (256 MiB) its archive may hold",
        ),
        (
            "devin",
            devin(),
            DEVIN,
            "dd if=/dev/zero of=\"$session\" bs=1 count=0 seek=136314880 2>/dev/null; \
             dd if=/dev/zero of=\"$store/sessions.db-wal\" bs=1 count=0 seek=136314880 2>/dev/null",
            "bytes (256 MiB) its archive may hold",
        ),
    ] {
        let world = World::new(&format!("session-large-{name}"));
        world.stand_in(name, stand_in);
        std::fs::write(world.path().join("extra"), extra).unwrap();
        let provider = world.provider();
        let save = world.path().join("state.tar.gz");
        let spec = carrying(&world, agent, &provider, None, &save);
        let error = run(&spec, "Go.").0.unwrap_err();
        assert_eq!(error.kind, Kind::Unreadable, "{error}");
        assert!(
            error.message.starts_with(&format!("{name}'s session ")),
            "{error}"
        );
        assert!(error.message.contains(says), "{error}");
        assert!(!save.exists());
        assert!(world.environments().is_empty());
    }
}

#[test]
fn a_link_in_the_session_fails_naming_it() {
    let world = World::new("session-link");
    world.stand_in("claude", CLAUDE);
    std::fs::write(
        world.path().join("extra"),
        "ln -s s1.jsonl \"${session%/*}/latest\"",
    )
    .unwrap();
    let provider = world.provider();
    let save = world.path().join("state.tar.gz");
    let spec = carrying(&world, claude(), &provider, None, &save);
    let error = run(&spec, "Go.").0.unwrap_err();
    assert_eq!(error.kind, Kind::Unreadable, "{error}");
    assert!(
        error.message.contains(
            "claude's session at /tmp/eevee-run-session/home/.claude/projects hold only \
             folders and plain files, no link"
        ),
        "{error}"
    );
    assert!(!save.exists());
}

#[test]
fn a_session_that_cant_be_saved_keeps_the_answer() {
    // The folder the archive goes in can't be written: the run still answers, says why, and
    // names no archive.
    let world = World::new("session-unsaved");
    world.stand_in("claude", CLAUDE);
    let provider = world.provider();
    let folder = world.path().join("sessions");
    std::fs::create_dir(&folder).unwrap();
    let save = folder.join("state.tar.gz");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
    let spec = carrying(&world, claude(), &provider, None, &save);
    let (result, events) = run(&spec, "Go.");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let outcome = result.unwrap();
    assert_eq!(outcome.answer, "ok");
    assert_eq!(outcome.session_archive, None);
    assert!(
        events.iter().any(|event| matches!(
            event,
            eevee::events::Event::Status { text }
                if text.starts_with("can't write the session archive")
                    && text.ends_with("the session wasn't saved")
        )),
        "{events:?}"
    );
    assert!(std::fs::read_dir(&folder).unwrap().next().is_none());
}

#[test]
fn a_large_session_comes_back_in_chunks_each_read_again_when_lost_or_damaged() {
    // 17 MiB that doesn't compress, so its save comes back in two chunks of 16 MiB and the
    // rest; the first chunk's read is lost once, or comes back with something extra once.
    let mut state: u64 = 11;
    let noise: Vec<u8> = (0..17 * 1024 * 1024)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as u8
        })
        .collect();
    for (name, fault) in [
        (
            "lost",
            serde_json::json!({"method": "exec", "argv_part": "head -c", "after_forwarding": true,
                "kind": "no_response", "message": "output was lost in transit"}),
        ),
        (
            "damaged",
            serde_json::json!({"method": "exec", "argv_part": "head -c",
                "inject": [["stdout", "extra"]]}),
        ),
    ] {
        let world = World::new(&format!("session-chunks-{name}"));
        world.stand_in("claude", CLAUDE);
        std::fs::write(world.path().join("noise"), &noise).unwrap();
        std::fs::write(
            world.path().join("extra"),
            "cp \"$dir/noise\" \"${session%/*}/big\"",
        )
        .unwrap();
        let provider = world.provider_with(serde_json::json!([fault]), serde_json::json!({}));
        let save = world.path().join("state.tar.gz");
        let spec = carrying(&world, claude(), &provider, None, &save);
        let outcome = run(&spec, "Go.").0.unwrap();
        assert_eq!(
            outcome.session_archive.as_deref(),
            Some(save.as_path()),
            "{name}"
        );
        let big = entries(&save)
            .into_iter()
            .find(|(path, _)| path.ends_with("/big"))
            .unwrap();
        assert!(
            big.1.as_deref() == Some(&noise[..]),
            "{name}: the whole file"
        );
        // Read at 0 twice, the first lost or damaged, then at 16 MiB; then the staging folder
        // removed.
        let execs = world.sent("exec");
        let argvs: Vec<Vec<String>> = (execs.iter())
            .map(|exec| serde_json::from_value(exec["argv"].clone()).unwrap())
            .collect();
        let offsets: Vec<&str> = (argvs.iter())
            .filter(|argv| argv.iter().any(|arg| arg.contains("head -c")))
            .map(|argv| argv[5].as_str())
            .collect();
        assert_eq!(offsets, ["0", "0", "16777216"], "{name}");
        let staged = (argvs.iter())
            .find(|argv| argv.iter().any(|arg| arg.contains("head -c")))
            .map(|argv| argv[4].trim_end_matches("/staged").to_string())
            .unwrap();
        assert!(staged.starts_with("tmp/eevee-save-"), "{staged}");
        assert!(
            argvs
                .iter()
                .any(|argv| argv[..] == ["rm", "-rf", "--", &staged]),
            "{name}: the staging folder removed"
        );
        assert!(world.environments().is_empty(), "{name}");
        world.assert_no_secret();
    }
}
