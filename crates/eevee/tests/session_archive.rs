//! Moving one session between this machine and session carry's archives
//! (`eevee::archive`): `pack_session` takes only that session's files from a fixture home, and
//! `unpack_session` writes an archive into one with `restore`'s checks, following no link.
//! Every home is a temporary folder; nothing reads the user's own.

mod support;

use std::io::Read;
use std::path::{Path, PathBuf};

use eevee::archive::{RunsIn, pack_session, unpack_session};
use eevee::error::Kind;
use eevee::registry::Cli;
use support::Folder;

const CLAUDE_ID: &str = "0b1d6c56-4f2a-4c3e-9a51-2f7e8d9c0a1b";
const OTHER_ID: &str = "7c2e1f00-1111-4222-8333-944455566677";
const CODEX_ID: &str = "01a27da5-8286-7961-b1cc-9ca0f9a3b6e1";

/// Writes `contents` at `path` below `home`, making its folders.
fn put(home: &Path, path: &str, contents: &str) {
    let path = home.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// A Claude home with the session [`CLAUDE_ID`] (its transcript and a sub-agent's) beside
/// another session in the same project, a project's memory, and another project's session.
fn claude_home(home: &Path) {
    let project = ".claude/projects/-home-user-example-repo";
    put(home, &format!("{project}/{CLAUDE_ID}.jsonl"), "turn one\n");
    put(
        home,
        &format!("{project}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
        "sub-agent\n",
    );
    put(home, &format!("{project}/{OTHER_ID}.jsonl"), "another\n");
    put(
        home,
        &format!("{project}/{OTHER_ID}/tool-results/r.txt"),
        "x",
    );
    put(home, &format!("{project}/memory/MEMORY.md"), "notes");
    put(
        home,
        &format!(".claude/projects/-home-user-other/{OTHER_ID}.jsonl"),
        "elsewhere\n",
    );
    put(home, ".claude/settings.json", "{}");
}

/// A Codex home (`CODEX_HOME`) with the rollout of [`CODEX_ID`], another day's rollout of
/// another thread, its login, and its history.
fn codex_home(home: &Path) {
    put(
        home,
        &format!("sessions/2026/12/15/rollout-2026-12-15T22-58-48-{CODEX_ID}.jsonl"),
        "rollout\n",
    );
    put(
        home,
        "sessions/2026/12/14/rollout-2026-12-14T11-00-19-01a275ed-5cb6-7c00-b920-2d9d2cc5eb62.jsonl",
        "other\n",
    );
    put(home, "auth.json", "{\"tokens\":{}}");
    put(home, "history.jsonl", "{}\n");
}

/// The archive's entries, by path, with each file's contents (`None` for a folder).
fn entries(archive: &Path) -> Vec<(String, Option<String>)> {
    let file = std::fs::File::open(archive).unwrap();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    (archive.entries().unwrap())
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().display().to_string();
            let contents = match entry.header().entry_type() {
                tar::EntryType::Directory => None,
                _ => {
                    let mut text = String::new();
                    entry.read_to_string(&mut text).unwrap();
                    Some(text)
                }
            };
            (path.trim_end_matches('/').to_string(), contents)
        })
        .collect()
}

/// Every file and folder below `root`, relative to it, sorted; a link shows as `<path> -> link`.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, folder: &Path, all: &mut Vec<String>) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().display().to_string();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_symlink() {
                all.push(format!("{relative} -> link"));
            } else if meta.is_dir() {
                all.push(format!("{relative}/"));
                walk(root, &path, all);
            } else {
                all.push(relative);
            }
        }
    }
    let mut all = Vec::new();
    walk(root, root, &mut all);
    all.sort();
    all
}

fn strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect()
}

#[test]
fn a_claude_session_packs_only_its_own_files_and_unpacks_into_a_new_home() {
    let folder = Folder::new("archive-claude");
    let home = folder.0.join("home");
    claude_home(&home);
    let save = folder.0.join("session.tar.gz");
    let packed = pack_session(Cli::Claude, &home, CLAUDE_ID, &save, RunsIn::Same).unwrap();
    let project = ".claude/projects/-home-user-example-repo";
    let expected = vec![
        (".claude/projects".to_string(), None),
        (project.to_string(), None),
        (format!("{project}/{CLAUDE_ID}"), None),
        (format!("{project}/{CLAUDE_ID}/subagents"), None),
        (
            format!("{project}/{CLAUDE_ID}.jsonl"),
            Some("turn one\n".to_string()),
        ),
        (
            format!("{project}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
            Some("sub-agent\n".to_string()),
        ),
    ];
    assert_eq!(entries(&save), expected);
    let paths: Vec<String> = expected.iter().map(|(path, _)| path.clone()).collect();
    assert_eq!(strings(&packed), paths);

    // Into a home that has nothing yet: the same files, and nothing else.
    let other = folder.0.join("other");
    std::fs::create_dir(&other).unwrap();
    let written = unpack_session(Cli::Claude, &save, &other, CLAUDE_ID, RunsIn::Same).unwrap();
    assert_eq!(strings(&written), paths);
    assert_eq!(
        tree(&other),
        [
            ".claude/",
            ".claude/projects/",
            &format!("{project}/"),
            &format!("{project}/{CLAUDE_ID}.jsonl"),
            &format!("{project}/{CLAUDE_ID}/"),
            &format!("{project}/{CLAUDE_ID}/subagents/"),
            &format!("{project}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(other.join(format!("{project}/{CLAUDE_ID}.jsonl"))).unwrap(),
        "turn one\n"
    );
}

#[test]
fn an_unpack_replaces_the_sessions_files_and_leaves_the_rest() {
    let folder = Folder::new("archive-replace");
    let home = folder.0.join("home");
    claude_home(&home);
    let save = folder.0.join("session.tar.gz");
    // The session went on elsewhere: its archive holds a longer transcript.
    let moved = folder.0.join("moved");
    claude_home(&moved);
    let project = ".claude/projects/-home-user-example-repo";
    put(
        &moved,
        &format!("{project}/{CLAUDE_ID}.jsonl"),
        "turn one\nturn two\n",
    );
    pack_session(Cli::Claude, &moved, CLAUDE_ID, &save, RunsIn::Same).unwrap();
    let before = tree(&home);
    unpack_session(Cli::Claude, &save, &home, CLAUDE_ID, RunsIn::Same).unwrap();
    assert_eq!(tree(&home), before);
    assert_eq!(
        std::fs::read_to_string(home.join(format!("{project}/{CLAUDE_ID}.jsonl"))).unwrap(),
        "turn one\nturn two\n"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(format!("{project}/{OTHER_ID}.jsonl"))).unwrap(),
        "another\n"
    );
}

#[test]
fn a_codex_session_packs_its_rollout_and_never_the_login() {
    let folder = Folder::new("archive-codex");
    let home = folder.0.join("codex-home");
    codex_home(&home);
    let save = folder.0.join("session.tar.gz");
    pack_session(Cli::Codex, &home, CODEX_ID, &save, RunsIn::Same).unwrap();
    let rollout = format!("sessions/2026/12/15/rollout-2026-12-15T22-58-48-{CODEX_ID}.jsonl");
    assert_eq!(
        entries(&save),
        [
            ("sessions".to_string(), None),
            ("sessions/2026".to_string(), None),
            ("sessions/2026/12".to_string(), None),
            ("sessions/2026/12/15".to_string(), None),
            (rollout.clone(), Some("rollout\n".to_string())),
        ]
    );
    let other = folder.0.join("other");
    std::fs::create_dir(&other).unwrap();
    unpack_session(Cli::Codex, &save, &other, CODEX_ID, RunsIn::Same).unwrap();
    assert_eq!(
        std::fs::read_to_string(other.join(&rollout)).unwrap(),
        "rollout\n"
    );

    // A link in its sessions, which could hold the rollout.
    std::os::unix::fs::symlink(&other, home.join("sessions/2026/linked")).unwrap();
    std::fs::remove_file(&save).unwrap();
    let error = pack_session(Cli::Codex, &home, CODEX_ID, &save, RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("eevee follows no link"), "{error}");
    assert!(!save.exists());
}

#[test]
fn what_cant_be_packed_alone_or_safely_is_refused() {
    let folder = Folder::new("archive-refused");
    let home = folder.0.join("home");
    claude_home(&home);
    put(&home, ".local/share/devin/cli/sessions.db", "every session");
    let save = folder.0.join("session.tar.gz");
    let refused = |cli: Cli, id: &str, says: &str| {
        let error = pack_session(cli, &home, id, &save, RunsIn::Same).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        assert!(error.message.contains(says), "{error}");
        assert!(!save.exists());
    };
    refused(Cli::Devin, "d1", "keeps every session in one database");
    refused(Cli::Cursor, "c1", "doesn't know its session store");
    for id in ["", "../x", "a/b", ".."] {
        refused(Cli::Claude, id, "isn't a plain name");
    }

    // A session that isn't there.
    let error = pack_session(Cli::Claude, &home, "missing-1", &save, RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error.message.contains("has no session missing-1"),
        "{error}"
    );

    // A link in the session, or on the way to it.
    let project = home.join(".claude/projects/-home-user-example-repo");
    std::os::unix::fs::symlink("/etc/hosts", project.join(CLAUDE_ID).join("hosts")).unwrap();
    refused(Cli::Claude, CLAUDE_ID, "isn't a folder or a plain file");
    std::fs::remove_file(project.join(CLAUDE_ID).join("hosts")).unwrap();
    // A project folder that is a link holding the session, or one holding another session,
    // which is passed over.
    let linked = home.join(".claude/projects/-home-user-linked");
    std::os::unix::fs::symlink(&project, &linked).unwrap();
    refused(Cli::Claude, CLAUDE_ID, "-home-user-linked is a link");
    std::fs::remove_file(&linked).unwrap();
    std::os::unix::fs::symlink(home.join(".claude/projects/-home-user-other"), &linked).unwrap();
    pack_session(Cli::Claude, &home, CLAUDE_ID, &save, RunsIn::Same).unwrap();
    std::fs::remove_file(&save).unwrap();
    std::fs::remove_file(&linked).unwrap();
    let elsewhere = folder.0.join("elsewhere");
    std::fs::rename(home.join(".claude"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, home.join(".claude")).unwrap();
    refused(Cli::Claude, CLAUDE_ID, "eevee follows no link");
}

#[test]
fn a_session_over_256_mib_is_refused_before_it_is_read() {
    // A sparse file: nothing writes the 256 MiB, and the pack refuses it by its size.
    let folder = Folder::new("archive-large");
    let home = folder.0.join("home");
    claude_home(&home);
    let big = home.join(format!(
        ".claude/projects/-home-user-example-repo/{CLAUDE_ID}/big"
    ));
    std::fs::File::create(&big)
        .unwrap()
        .set_len(256 * 1024 * 1024)
        .unwrap();
    let save = folder.0.join("session.tar.gz");
    let error = pack_session(Cli::Claude, &home, CLAUDE_ID, &save, RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(
        error.message.contains("256 MiB a session may take"),
        "{error}"
    );
    assert!(!save.exists());
}

/// An archive holding `files` (path, contents; `None` for a folder), each name of up to 100
/// bytes written as given, `..` included; `link` adds a link at that path.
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
        if name.len() > 100 {
            // Too long for the old name field: a GNU long name, which takes no `..`.
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(text.len() as u64);
            header.set_mode(0o600);
            builder
                .append_data(&mut header, name, text.as_bytes())
                .unwrap();
            continue;
        }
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
fn an_unpack_refuses_what_a_restore_would_and_writes_nothing() {
    let folder = Folder::new("archive-unpack-refused");
    let home = folder.0.join("home");
    std::fs::create_dir(&home).unwrap();
    let archive = folder.0.join("bad.tar.gz");
    let session = ".claude/projects/p/s.jsonl";
    let rollout = "sessions/2026/12/15/rollout-t-s.jsonl";
    for (cli, id, files, link) in [
        // A path out of the home.
        (
            Cli::Claude,
            "s",
            vec![("../escaped.jsonl", Some("x"))],
            None,
        ),
        (
            Cli::Claude,
            "s",
            vec![(".claude/projects/../../escaped", Some("x"))],
            None,
        ),
        // Not a session path: Codex's login, Claude's settings.
        (Cli::Codex, "s", vec![("auth.json", Some("{}"))], None),
        (
            Cli::Claude,
            "s",
            vec![(".claude/settings.json", Some("{}"))],
            None,
        ),
        // A link.
        (
            Cli::Claude,
            "s",
            vec![(session, Some("x"))],
            Some(".claude/projects/p/link"),
        ),
        // A file, and a file below it, which would leave the first written.
        (
            Cli::Codex,
            "s",
            vec![
                (rollout, Some("x")),
                (&format!("{rollout}/rollout-u-s.jsonl"), Some("x")),
            ],
            None,
        ),
        // An id that isn't a plain name.
        (Cli::Claude, "../s", vec![(session, Some("x"))], None),
        // Cursor's store isn't known.
        (Cli::Cursor, "s", vec![(session, Some("x"))], None),
    ] {
        archive_of(&archive, &files, link);
        let error = unpack_session(cli, &archive, &home, id, RunsIn::Same).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{files:?}: {error}");
        assert!(tree(&folder.0.join("home")).is_empty(), "{files:?}");
        assert!(!folder.0.join("escaped.jsonl").exists());
    }
}

#[test]
fn an_unpack_follows_no_link_in_the_home() {
    let folder = Folder::new("archive-unpack-link");
    let home = folder.0.join("home");
    let outside = folder.0.join("outside");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(outside.join("projects/p")).unwrap();
    let archive = folder.0.join("session.tar.gz");
    archive_of(
        &archive,
        &[
            (".claude/projects/p", None),
            (".claude/projects/p/s.jsonl", Some("x")),
        ],
        None,
    );
    // `.claude` leads out of the home.
    std::os::unix::fs::symlink(&outside, home.join(".claude")).unwrap();
    let error = unpack_session(Cli::Claude, &archive, &home, "s", RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("eevee follows no link"), "{error}");
    assert_eq!(tree(&outside), ["projects/", "projects/p/"]);

    // The session file is a link to a file outside.
    std::fs::remove_file(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".claude/projects/p")).unwrap();
    std::fs::write(outside.join("target"), "kept").unwrap();
    std::os::unix::fs::symlink(
        outside.join("target"),
        home.join(".claude/projects/p/s.jsonl"),
    )
    .unwrap();
    let error = unpack_session(Cli::Claude, &archive, &home, "s", RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert_eq!(
        std::fs::read_to_string(outside.join("target")).unwrap(),
        "kept"
    );
}

#[test]
fn a_devin_session_unpacks_only_into_a_home_without_a_database() {
    let folder = Folder::new("archive-devin");
    let archive = folder.0.join("session.tar.gz");
    archive_of(
        &archive,
        &[
            (".local/share/devin/cli/sessions.db", Some("db")),
            (".local/share/devin/cli/summaries", None),
            (
                ".local/share/devin/cli/summaries/history_d1.md",
                Some("summary"),
            ),
        ],
        None,
    );
    let fresh = folder.0.join("fresh");
    std::fs::create_dir(&fresh).unwrap();
    unpack_session(Cli::Devin, &archive, &fresh, "d1", RunsIn::Same).unwrap();
    assert_eq!(
        std::fs::read_to_string(fresh.join(".local/share/devin/cli/sessions.db")).unwrap(),
        "db"
    );

    // A home with its own database, which holds every other session there.
    let used = folder.0.join("used");
    put(&used, ".local/share/devin/cli/sessions.db", "every session");
    let error = unpack_session(Cli::Devin, &archive, &used, "d1", RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("already has"), "{error}");
    assert_eq!(
        std::fs::read_to_string(used.join(".local/share/devin/cli/sessions.db")).unwrap(),
        "every session"
    );
    assert!(!used.join(".local/share/devin/cli/summaries").exists());
}

#[test]
fn an_unpack_writes_only_the_named_sessions_files() {
    // A provider run's agent can write anything in its home: another session's transcript, a
    // project's memory, which Claude would load here. Only the named session's files come in.
    let folder = Folder::new("archive-unpack-only");
    let home = folder.0.join("home");
    claude_home(&home);
    let project = ".claude/projects/-home-user-example-repo";
    let archive = folder.0.join("session.tar.gz");
    let transcript = format!("{project}/{CLAUDE_ID}.jsonl");
    let sub_agent = format!("{project}/{CLAUDE_ID}/subagents/agent-b2.jsonl");
    let other = format!("{project}/{OTHER_ID}.jsonl");
    let memory = format!("{project}/memory/MEMORY.md");
    archive_of(
        &archive,
        &[
            (".claude/projects", None),
            (project, None),
            (&format!("{project}/memory"), None),
            (&memory, Some("injected")),
            (&other, Some("replaced")),
            (&transcript, Some("turn one\nturn two\n")),
            (&sub_agent, Some("sub-agent two\n")),
            (".claude/projects/-home-user-new/x.jsonl", Some("new")),
        ],
        None,
    );
    let written = unpack_session(Cli::Claude, &archive, &home, CLAUDE_ID, RunsIn::Same).unwrap();
    assert_eq!(
        strings(&written),
        [".claude/projects", project, &transcript, &sub_agent]
    );
    let read = |path: &str| std::fs::read_to_string(home.join(path)).unwrap();
    assert_eq!(read(&transcript), "turn one\nturn two\n");
    assert_eq!(read(&sub_agent), "sub-agent two\n");
    assert_eq!(read(&other), "another\n");
    assert_eq!(read(&memory), "notes");
    assert!(!home.join(".claude/projects/-home-user-new").exists());

    // An archive without the session's files.
    let error = unpack_session(Cli::Claude, &archive, &home, "absent-1", RunsIn::Same).unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(
        error
            .message
            .contains("holds no file of claude's session absent-1"),
        "{error}"
    );
}

/// The name Claude gives the project folder of a session that runs in the real path of
/// `folder`, all of whose characters are ASCII here.
fn local_project(folder: &Path) -> String {
    let real = folder.canonicalize().unwrap();
    let text = real.to_str().unwrap();
    assert!(text.is_ascii(), "{text}");
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The paths of `entries` that are files.
fn files(entries: &[(String, Option<String>)]) -> Vec<String> {
    (entries.iter())
        .filter(|(_, contents)| contents.is_some())
        .map(|(path, _)| path.clone())
        .collect()
}

#[test]
fn a_claude_session_moves_to_the_project_folder_of_where_it_runs_next() {
    let folder = Folder::new("archive-moves");
    let home = folder.0.join("home");
    claude_home(&home);
    let save = folder.0.join("session.tar.gz");

    // To a provider run that carries it: its own workdir, or the start folder it names.
    for (runs_in, project) in [
        (
            RunsIn::Provider { start_in: None },
            ".claude/projects/-tmp-eevee-run-session-work",
        ),
        (
            RunsIn::Provider {
                start_in: Some(Path::new("/workspace/example-repo")),
            },
            ".claude/projects/-workspace-example-repo",
        ),
        // Each UTF-16 unit of anything else is a `-`, as Claude names it.
        (
            RunsIn::Provider {
                start_in: Some(Path::new("/workspace/caf\u{e9}-\u{1f600}")),
            },
            ".claude/projects/-workspace-caf----",
        ),
    ] {
        let packed = pack_session(Cli::Claude, &home, CLAUDE_ID, &save, runs_in).unwrap();
        let expected = vec![
            (".claude/projects".to_string(), None),
            (project.to_string(), None),
            (format!("{project}/{CLAUDE_ID}"), None),
            (format!("{project}/{CLAUDE_ID}/subagents"), None),
            (
                format!("{project}/{CLAUDE_ID}.jsonl"),
                Some("turn one\n".to_string()),
            ),
            (
                format!("{project}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
                Some("sub-agent\n".to_string()),
            ),
        ];
        assert_eq!(entries(&save), expected, "{runs_in:?}");
        let paths: Vec<String> = expected.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(strings(&packed), paths, "{runs_in:?}");
    }

    // Back to this machine, into the project folder of the folder it resumes in, here a new
    // one: only its files, and the home's own sessions stay.
    let back = RunsIn::Provider { start_in: None };
    pack_session(Cli::Claude, &home, CLAUDE_ID, &save, back).unwrap();
    let workdir = folder.0.join("checkouts/example-repo");
    std::fs::create_dir_all(&workdir).unwrap();
    let local = format!(".claude/projects/{}", local_project(&workdir));
    let other = folder.0.join("other");
    std::fs::create_dir(&other).unwrap();
    let written = unpack_session(
        Cli::Claude,
        &save,
        &other,
        CLAUDE_ID,
        RunsIn::Local(&workdir),
    )
    .unwrap();
    assert_eq!(
        strings(&written),
        [
            ".claude/projects".to_string(),
            local.clone(),
            format!("{local}/{CLAUDE_ID}"),
            format!("{local}/{CLAUDE_ID}/subagents"),
            format!("{local}/{CLAUDE_ID}.jsonl"),
            format!("{local}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
        ]
    );
    assert_eq!(
        tree(&other),
        [
            ".claude/".to_string(),
            ".claude/projects/".to_string(),
            format!("{local}/"),
            format!("{local}/{CLAUDE_ID}.jsonl"),
            format!("{local}/{CLAUDE_ID}/"),
            format!("{local}/{CLAUDE_ID}/subagents/"),
            format!("{local}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
        ]
    );
    let before = tree(&home);
    unpack_session(
        Cli::Claude,
        &save,
        &home,
        CLAUDE_ID,
        RunsIn::Local(&workdir),
    )
    .unwrap();
    let mut after = before.clone();
    after.extend([
        format!("{local}/"),
        format!("{local}/{CLAUDE_ID}.jsonl"),
        format!("{local}/{CLAUDE_ID}/"),
        format!("{local}/{CLAUDE_ID}/subagents/"),
        format!("{local}/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
    ]);
    after.sort();
    assert_eq!(tree(&home), after);

    // A link on the way to the folder is resolved, as Claude sees the folder it runs in.
    let linked = folder.0.join("linked");
    std::os::unix::fs::symlink(&workdir, &linked).unwrap();
    let again = folder.0.join("again");
    std::fs::create_dir(&again).unwrap();
    unpack_session(
        Cli::Claude,
        &save,
        &again,
        CLAUDE_ID,
        RunsIn::Local(&linked),
    )
    .unwrap();
    assert!(again.join(format!("{local}/{CLAUDE_ID}.jsonl")).is_file());
}

#[test]
fn a_codex_session_keeps_its_paths_wherever_it_runs() {
    let folder = Folder::new("archive-codex-moves");
    let home = folder.0.join("home");
    codex_home(&home);
    let same = folder.0.join("same.tar.gz");
    let moved = folder.0.join("moved.tar.gz");
    pack_session(Cli::Codex, &home, CODEX_ID, &same, RunsIn::Same).unwrap();
    let to = RunsIn::Provider {
        start_in: Some(Path::new("/workspace/example-repo")),
    };
    pack_session(Cli::Codex, &home, CODEX_ID, &moved, to).unwrap();
    assert_eq!(entries(&moved), entries(&same));
    let other = folder.0.join("other");
    std::fs::create_dir(&other).unwrap();
    let written =
        unpack_session(Cli::Codex, &moved, &other, CODEX_ID, RunsIn::Local(&home)).unwrap();
    assert_eq!(
        files(&entries(&same)),
        strings(&written)
            .into_iter()
            .filter(|path| path.ends_with(".jsonl"))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_claude_session_in_several_project_folders_moves_only_from_where_it_runs_next() {
    let folder = Folder::new("archive-several");
    let workdir = folder.0.join("example-repo");
    std::fs::create_dir(&workdir).unwrap();
    let local = local_project(&workdir);
    let home = folder.0.join("home");
    for (project, text) in [("-home-user-a", "a\n"), (local.as_str(), "here\n")] {
        put(
            &home,
            &format!(".claude/projects/{project}/{CLAUDE_ID}.jsonl"),
            text,
        );
    }
    let save = folder.0.join("session.tar.gz");
    // The one already where it runs next is the conversation.
    pack_session(
        Cli::Claude,
        &home,
        CLAUDE_ID,
        &save,
        RunsIn::Local(&workdir),
    )
    .unwrap();
    assert_eq!(
        files(&entries(&save)),
        [format!(".claude/projects/{local}/{CLAUDE_ID}.jsonl")]
    );
    assert_eq!(entries(&save).last().unwrap().1.as_deref(), Some("here\n"));
    // Elsewhere, eevee can't tell which: refused, naming them, and nothing is written.
    let error = pack_session(
        Cli::Claude,
        &home,
        CLAUDE_ID,
        &folder.0.join("refused.tar.gz"),
        RunsIn::Provider { start_in: None },
    )
    .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(error.message.contains("several project folders"), "{error}");
    assert!(error.message.contains("-home-user-a"), "{error}");
    assert!(!folder.0.join("refused.tar.gz").exists());
    // Kept as they are where it ran.
    pack_session(Cli::Claude, &home, CLAUDE_ID, &save, RunsIn::Same).unwrap();
    assert_eq!(files(&entries(&save)).len(), 2);

    // An unpack chooses the same way.
    let fresh = folder.0.join("fresh");
    std::fs::create_dir(&fresh).unwrap();
    let error = unpack_session(
        Cli::Claude,
        &save,
        &fresh,
        CLAUDE_ID,
        RunsIn::Provider { start_in: None },
    )
    .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    assert!(tree(&fresh).is_empty());
    unpack_session(
        Cli::Claude,
        &save,
        &fresh,
        CLAUDE_ID,
        RunsIn::Local(&workdir),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(fresh.join(format!(".claude/projects/{local}/{CLAUDE_ID}.jsonl")))
            .unwrap(),
        "here\n"
    );
    assert!(!fresh.join(".claude/projects/-home-user-a").exists());
}

#[test]
fn a_folder_claude_cant_name_a_project_after_is_refused_before_anything_is_read() {
    let folder = Folder::new("archive-folder-refused");
    let home = folder.0.join("home");
    claude_home(&home);
    let save = folder.0.join("session.tar.gz");
    let long = format!("/workspace/{}", "a".repeat(200));
    for (start, why) in [
        ("workspace/repo", "plain absolute path"),
        ("/workspace/../etc", "plain absolute path"),
        (long.as_str(), "with a hash"),
    ] {
        let runs_in = RunsIn::Provider {
            start_in: Some(Path::new(start)),
        };
        let error = pack_session(Cli::Claude, &home, CLAUDE_ID, &save, runs_in).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{start}: {error}");
        assert!(error.message.contains(why), "{start}: {error}");
        assert!(!save.exists(), "{start}");
    }
    // A local folder that isn't there has no real path to name it after.
    let missing = folder.0.join("missing");
    let error = pack_session(
        Cli::Claude,
        &home,
        CLAUDE_ID,
        &save,
        RunsIn::Local(&missing),
    )
    .unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(error.message.contains("missing"), "{error}");
    pack_session(Cli::Claude, &home, CLAUDE_ID, &save, RunsIn::Same).unwrap();
    let other = folder.0.join("other");
    std::fs::create_dir(&other).unwrap();
    let error = unpack_session(
        Cli::Claude,
        &save,
        &other,
        CLAUDE_ID,
        RunsIn::Local(&missing),
    )
    .unwrap_err();
    assert_eq!(error.kind, Kind::Failed, "{error}");
    assert!(tree(&other).is_empty());
}
