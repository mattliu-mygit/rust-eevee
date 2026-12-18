//! Writing the config: a job's provider, the top-level default, a product's settings, and a
//! provider's command, keeping what the file already says.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use eevee_sandbox::config::{Config, Document};

/// A temporary folder, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "eevee-sandbox-config-write-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    fn file(&self, text: &str) -> PathBuf {
        let path = self.0.join("config.toml");
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The files in `folder`, sorted.
fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

const HAND_EDITED: &str = r#"# Where my jobs run; edited by hand.
default = "local"

[providers.coreweave]
command = "~/.local/share/eevee/coreweave/bin/coreweave-provider"  # installed by hand
team = "my-forge-team"        # the Forge team

[example-product]
foo = 1
"#;

#[test]
fn saving_one_job_keeps_comments_and_unknown_keys() {
    let folder = Folder::new();
    let path = folder.file(HAND_EDITED);
    let mut document = Document::load(&path).unwrap();
    document
        .set_job("example-product", "review", Some("coreweave"))
        .unwrap();
    document.save(&path).unwrap();

    let text = read(&path);
    assert_eq!(
        text,
        HAND_EDITED.replace("foo = 1\n", "foo = 1\nreview = \"coreweave\"\n")
    );
    assert_eq!(
        files(&folder.0),
        ["config.toml"],
        "no temporary file is left"
    );
    let config = Config::load_from(&path).unwrap();
    assert_eq!(
        config
            .provider_for("example-product", "review")
            .unwrap()
            .map(|p| p.name),
        Some("coreweave".to_string())
    );
    assert_eq!(
        Document::load(&path)
            .unwrap()
            .job("example-product", "review"),
        Some("coreweave".to_string())
    );
}

#[test]
fn clearing_a_job_removes_its_key() {
    let folder = Folder::new();
    let path = folder.file(
        "[example-product]\ndraft_calls = \"coreweave\"   # for now\njudge_calls = \"local\"\n",
    );
    let mut document = Document::load(&path).unwrap();
    assert_eq!(
        document.job("example-product", "draft_calls"),
        Some("coreweave".to_string())
    );
    document
        .set_job("example-product", "draft_calls", None)
        .unwrap();
    assert_eq!(document.job("example-product", "draft_calls"), None);
    document.save(&path).unwrap();
    assert_eq!(read(&path), "[example-product]\njudge_calls = \"local\"\n");
}

#[test]
fn changing_a_value_keeps_its_comment() {
    let folder = Folder::new();
    let path = folder.file(HAND_EDITED);
    let mut document = Document::load(&path).unwrap();
    document
        .set_provider_command(
            "coreweave",
            &words(&["/opt/coreweave/bin/coreweave-provider"]),
        )
        .unwrap();
    document.set_default(Some("coreweave")).unwrap();
    document.save(&path).unwrap();
    assert_eq!(
        read(&path),
        HAND_EDITED
            .replace(
                "~/.local/share/eevee/coreweave/bin/coreweave-provider",
                "/opt/coreweave/bin/coreweave-provider"
            )
            .replace("default = \"local\"", "default = \"coreweave\"")
    );
}

#[test]
fn a_missing_file_starts_empty_and_saving_writes_it() {
    let folder = Folder::new();
    let path = folder.0.join("eevee/config.toml");
    let mut document = Document::load(&path).unwrap();
    assert_eq!(document.default_provider(), None);
    assert_eq!(document.job("example-product", "tool_calls"), None);
    document
        .set_provider_command(
            "coreweave",
            &words(&["/opt/coreweave/bin/coreweave-provider"]),
        )
        .unwrap();
    document
        .set_job("example-product", "tool_calls", Some("coreweave"))
        .unwrap();
    document
        .set_setting(
            "example-product",
            "tools_image",
            Some("ghcr.io/example/tools:1"),
        )
        .unwrap();
    document.set_default(Some("local")).unwrap();
    document.save(&path).unwrap();

    assert_eq!(
        read(&path),
        "default = \"local\"\n\n\
         [providers.coreweave]\n\
         command = \"/opt/coreweave/bin/coreweave-provider\"\n\n\
         [example-product]\n\
         tool_calls = \"coreweave\"\n\
         tools_image = \"ghcr.io/example/tools:1\"\n"
    );
    let document = Document::load(&path).unwrap();
    assert_eq!(document.default_provider(), Some("local".to_string()));
    assert_eq!(
        document.setting("example-product", "tools_image"),
        Some("ghcr.io/example/tools:1".to_string())
    );
    let config = Config::load_from(&path).unwrap();
    let spec = config
        .provider_for("example-product", "tool_calls")
        .unwrap()
        .unwrap();
    assert_eq!(spec.command, ["/opt/coreweave/bin/coreweave-provider"]);
}

#[test]
fn clearing_the_default_and_a_setting_removes_their_keys() {
    let folder = Folder::new();
    let path = folder.file("default = \"coreweave\"\n\n[example-product]\ncalls_image = \"x:1\"\n");
    let mut document = Document::load(&path).unwrap();
    document.set_default(None).unwrap();
    document
        .set_setting("example-product", "calls_image", None)
        .unwrap();
    document.save(&path).unwrap();
    assert_eq!(
        read(&path),
        "",
        "the emptied table, which had no comments, goes too"
    );
}

#[test]
fn a_file_that_is_not_toml_is_refused() {
    let folder = Folder::new();
    let path = folder.file("default = \n");
    let error = Document::load(&path).unwrap_err();
    assert!(
        error.message.contains("can't parse"),
        "unexpected error: {error}"
    );
}

#[test]
fn saving_through_a_link_writes_the_file_it_points_to() {
    let folder = Folder::new();
    let target = folder.file("[example-product]\nfoo = 1\n");
    let link = folder.0.join("link.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut document = Document::load(&link).unwrap();
    document
        .set_job("example-product", "review", Some("coreweave"))
        .unwrap();
    document.save(&link).unwrap();
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(
        read(&target),
        "[example-product]\nfoo = 1\nreview = \"coreweave\"\n"
    );
}

/// `items` as owned strings, as a command is passed.
fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// Loads `text`, changes it, saves it, and returns what was written.
fn edited(text: &str, change: impl FnOnce(&mut Document)) -> String {
    let folder = Folder::new();
    let path = folder.file(text);
    let mut document = Document::load(&path).unwrap();
    change(&mut document);
    document.save(&path).unwrap();
    read(&path)
}

#[test]
fn clearing_a_job_keeps_the_comment_above_it_on_the_next_key() {
    let text = "[example-product]\n# Drafts run in the sandbox for now.\n\
                draft_calls = \"coreweave\"\njudge_calls = \"local\"\n";
    assert_eq!(
        edited(text, |document| document
            .set_job("example-product", "draft_calls", None)
            .unwrap()),
        "[example-product]\n# Drafts run in the sandbox for now.\njudge_calls = \"local\"\n"
    );
}

#[test]
fn clearing_a_tables_last_key_keeps_its_comment_before_the_next_table() {
    let text = "[example-product]\nkeep = \"x\"\n# The last one.\nlast = \"y\"\n\n\
                [other-product]\nk = \"z\"\n";
    assert_eq!(
        edited(text, |document| document
            .set_setting("example-product", "last", None)
            .unwrap()),
        "[example-product]\nkeep = \"x\"\n# The last one.\n\n[other-product]\nk = \"z\"\n"
    );
}

#[test]
fn clearing_the_files_last_key_keeps_its_comment_at_the_end() {
    let text = "[example-product]\nkeep = \"x\"\n# The last one.\nlast = \"y\"\n";
    assert_eq!(
        edited(text, |document| document
            .set_setting("example-product", "last", None)
            .unwrap()),
        "[example-product]\nkeep = \"x\"\n# The last one.\n"
    );
}

#[test]
fn clearing_the_default_keeps_the_comment_above_it() {
    assert_eq!(
        edited(HAND_EDITED, |document| document.set_default(None).unwrap()),
        HAND_EDITED.replace("default = \"local\"\n", "")
    );
    let text = "# The default.\ndefault = \"local\"\nother = \"x\"\n";
    assert_eq!(
        edited(text, |document| document.set_default(None).unwrap()),
        "# The default.\nother = \"x\"\n"
    );
}

#[test]
fn an_emptied_table_goes_only_when_it_has_no_comments() {
    let text = "default = \"local\"\n\n[example-product]\nreview = \"coreweave\"\n";
    let cleared =
        |document: &mut Document| document.set_job("example-product", "review", None).unwrap();
    assert_eq!(edited(text, cleared), "default = \"local\"\n");
    let text =
        "default = \"local\"\n\n# My product's jobs.\n[example-product]\nreview = \"coreweave\"\n";
    assert_eq!(
        edited(text, cleared),
        "default = \"local\"\n\n# My product's jobs.\n[example-product]\n"
    );
    let text = "[example-product]  # jobs\nreview = \"coreweave\"\n";
    assert_eq!(edited(text, cleared), "[example-product]  # jobs\n");
    let text = "[example-product]\n# Reviews.\nreview = \"coreweave\"\n";
    assert_eq!(edited(text, cleared), "[example-product]\n# Reviews.\n");
    let text = "[example-product]\nreview = \"coreweave\"\n\n[example-product.more]\nx = \"y\"\n";
    assert_eq!(
        edited(text, cleared),
        "[example-product]\n\n[example-product.more]\nx = \"y\"\n",
        "a table holding another table stays"
    );
}

#[test]
fn a_provider_command_with_arguments_is_an_array_and_keeps_its_comment() {
    let folder = Folder::new();
    let path = folder.file(HAND_EDITED);
    let mut document = Document::load(&path).unwrap();
    document
        .set_provider_command("coreweave", &words(&["/opt/cw/bin/provider", "--verbose"]))
        .unwrap();
    document.save(&path).unwrap();
    assert_eq!(
        read(&path),
        HAND_EDITED.replace(
            "\"~/.local/share/eevee/coreweave/bin/coreweave-provider\"",
            "[\"/opt/cw/bin/provider\", \"--verbose\"]"
        )
    );
    document.set_default(Some("coreweave")).unwrap();
    document.save(&path).unwrap();
    assert_eq!(
        Config::load_from(&path)
            .unwrap()
            .provider_for("example-product", "review")
            .unwrap()
            .unwrap()
            .command,
        ["/opt/cw/bin/provider", "--verbose"]
    );
}

#[test]
fn a_documents_provider_command_is_the_one_eevee_would_run() {
    let folder = Folder::new();
    let path = folder.file(
        r#"default = "a"
[providers.a]
command = ["~/bin/provider", "--verbose"]
[providers.bad]
command = ["x", 7]
[providers.nocommand]
team = "t"
"#,
    );
    let mut document = Document::load(&path).unwrap();
    let config = Config::load_from(&path).unwrap();
    let home = std::env::var("HOME").unwrap();
    assert_eq!(
        document.provider_command("a").unwrap(),
        Some(vec![format!("{home}/bin/provider"), "--verbose".into()])
    );
    assert_eq!(
        document.provider_command("a").unwrap(),
        config.provider_command("a").unwrap()
    );
    assert_eq!(document.provider_command("missing").unwrap(), None);
    for name in ["bad", "nocommand"] {
        let error = document.provider_command(name).unwrap_err();
        assert!(error.message.contains(name), "unexpected error: {error}");
        assert!(config.provider_command(name).is_err());
    }
    // A change not yet saved counts.
    document
        .set_provider_command("b", &words(&["/opt/b/provider"]))
        .unwrap();
    assert_eq!(
        document.provider_command("b").unwrap(),
        Some(words(&["/opt/b/provider"]))
    );
    assert!(Document::default().provider_command("a").unwrap().is_none());
}

#[test]
fn an_empty_provider_command_is_refused() {
    let mut document = Document::default();
    let error = document.set_provider_command("coreweave", &[]).unwrap_err();
    assert!(error.message.contains("empty"), "unexpected error: {error}");
    assert_eq!(document.to_string(), "");
}

#[test]
fn values_with_control_characters_are_refused() {
    let mut document = Document::default();
    for value in [
        "core\nweave",
        "core\tweave",
        "core\u{7}weave",
        "core\u{7f}weave",
    ] {
        let refused = [
            document.set_default(Some(value)),
            document.set_job("example-product", "review", Some(value)),
            document.set_setting("example-product", "image", Some(value)),
            document.set_provider_command("coreweave", &words(&["/bin/p", value])),
        ];
        for result in refused {
            let error = result.unwrap_err();
            assert!(
                error.message.contains("control character"),
                "unexpected error: {error}"
            );
            assert!(
                !error.message.contains(value),
                "the value is not quoted raw"
            );
        }
    }
    assert_eq!(document.to_string(), "", "nothing was written");
}

#[test]
fn saving_through_a_dangling_link_is_refused_and_keeps_the_link() {
    let folder = Folder::new();
    let link = folder.0.join("link.toml");
    std::os::unix::fs::symlink(folder.0.join("missing.toml"), &link).unwrap();
    let mut document = Document::default();
    document.set_default(Some("local")).unwrap();
    let error = document.save(&link).unwrap_err();
    assert!(
        error.message.contains("doesn't exist"),
        "unexpected error: {error}"
    );
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(!folder.0.join("missing.toml").exists());
    assert_eq!(files(&folder.0), ["link.toml"]);
}

#[test]
fn a_provider_named_local_or_an_empty_name_is_refused() {
    // Each of these would write a file `Config` refuses, or a setting that fails only when a
    // job is resolved; the document stays as it was.
    let text = "default = \"local\"\n";
    let folder = Folder::new();
    let path = folder.file(text);
    let mut document = Document::load(&path).unwrap();
    let refused = [
        (
            "local",
            document.set_provider_command("local", &words(&["/bin/p"])),
        ),
        (
            "name",
            document.set_provider_command("", &words(&["/bin/p"])),
        ),
        ("program", document.set_provider_command("p", &words(&[""]))),
        (
            "program",
            document.set_provider_command("p", &words(&[" "])),
        ),
        (
            "name",
            document.set_provider_command(" ", &words(&["/bin/p"])),
        ),
        ("name", document.set_default(Some(""))),
        ("name", document.set_default(Some(" "))),
        (
            "name",
            document.set_job("example-product", "review", Some("  ")),
        ),
        (
            "name",
            document.set_job("example-product", "review", Some("")),
        ),
        (
            "providers",
            document.set_job("providers", "local", Some("x")),
        ),
        (
            "providers",
            document.set_setting("providers", "x", Some("y")),
        ),
        ("default", document.set_setting("default", "x", Some("y"))),
        ("product", document.set_setting("", "x", Some("y"))),
        (
            "key",
            document.set_setting("example-product", "", Some("y")),
        ),
    ];
    for (why, result) in refused {
        let error = result.expect_err(why);
        assert_eq!(
            error.kind,
            eevee_sandbox::error::ErrorKind::Invalid,
            "{why}"
        );
        assert!(error.message.contains(why), "{why}: {error}");
    }
    assert_eq!(document.to_string(), text);
    document.save(&path).unwrap();
    assert_eq!(read(&path), text);
    Config::load_from(&path).unwrap();
}

#[test]
fn a_save_keeps_what_another_document_saved_since_it_was_loaded() {
    // Two products' settings screens open on the same file: each save writes its own changes
    // into the file as it is then, so neither loses the other's.
    let folder = Folder::new();
    let path = folder.file(HAND_EDITED);
    let mut golem = Document::load(&path).unwrap();
    let mut whooper = Document::load(&path).unwrap();
    golem
        .set_job("golem", "experiments", Some("coreweave"))
        .unwrap();
    golem.save(&path).unwrap();
    whooper
        .set_job("whooper", "review", Some("coreweave"))
        .unwrap();
    whooper.set_default(Some("coreweave")).unwrap();
    whooper.save(&path).unwrap();
    // Golem's next save keeps Whooper's default, which it never set.
    golem
        .set_setting("golem", "image", Some("ghcr.io/example/golem:1"))
        .unwrap();
    golem.save(&path).unwrap();
    let text = read(&path);
    let config = Config::load_from(&path).unwrap();
    assert_eq!(
        config.setting("golem", "experiments").unwrap().as_deref(),
        Some("coreweave"),
        "{text}"
    );
    assert_eq!(
        config.setting("golem", "image").unwrap().as_deref(),
        Some("ghcr.io/example/golem:1"),
        "{text}"
    );
    assert_eq!(
        config.setting("whooper", "review").unwrap().as_deref(),
        Some("coreweave"),
        "{text}"
    );
    assert!(
        text.starts_with("# Where my jobs run; edited by hand.\ndefault = \"coreweave\"\n"),
        "{text}"
    );
    assert!(text.contains("# installed by hand"), "{text}");
    // A document shows what its save wrote, others' changes included.
    assert_eq!(golem.default_provider().as_deref(), Some("coreweave"));
    assert_eq!(golem.job("whooper", "review").as_deref(), Some("coreweave"));
    assert_eq!(golem.to_string(), text);
    assert_eq!(files(&folder.0), ["config.toml"]);
}

#[test]
fn documents_saving_at_once_all_succeed_and_keep_every_change() {
    let folder = Folder::new();
    let path = folder.file("default = \"local\"\n");
    let threads = 8;
    let rounds = 40;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|thread| {
            let (path, barrier) = (path.clone(), std::sync::Arc::clone(&barrier));
            std::thread::spawn(move || {
                let mut errors = Vec::new();
                for round in 0..rounds {
                    let mut document = Document::load(&path).unwrap();
                    document
                        .set_setting("golem", &format!("k{thread}-{round}"), Some("v"))
                        .unwrap();
                    if round == 0 {
                        barrier.wait();
                    }
                    if let Err(error) = document.save(&path) {
                        errors.push(error.message);
                    }
                }
                errors
            })
        })
        .collect();
    let errors: Vec<String> = handles
        .into_iter()
        .flat_map(|handle| handle.join().unwrap())
        .collect();
    assert!(
        errors.is_empty(),
        "{} saves failed, such as {:?}",
        errors.len(),
        errors.first()
    );
    let config = Config::load_from(&path).unwrap();
    for thread in 0..threads {
        for round in 0..rounds {
            assert_eq!(
                config
                    .setting("golem", &format!("k{thread}-{round}"))
                    .unwrap()
                    .as_deref(),
                Some("v"),
                "k{thread}-{round} was lost"
            );
        }
    }
    assert_eq!(files(&folder.0), ["config.toml"]);
}

#[test]
fn a_document_saved_to_another_path_writes_its_whole_text_there() {
    // Moving a config: the document loaded from one path is written whole at the other,
    // replacing what was there, and saves its later changes to it.
    let folder = Folder::new();
    let old = folder.file(HAND_EDITED);
    let new = folder.0.join("eevee/config.toml");
    let mut document = Document::load(&old).unwrap();
    document.save(&new).unwrap();
    assert_eq!(read(&new), HAND_EDITED);
    let over = folder.0.join("over.toml");
    std::fs::write(&over, "default = \"elsewhere\"\n[other]\nk = \"v\"\n").unwrap();
    let mut document = Document::load(&old).unwrap();
    document.set_default(Some("coreweave")).unwrap();
    document.save(&over).unwrap();
    assert_eq!(
        read(&over),
        HAND_EDITED.replace("\"local\"", "\"coreweave\"")
    );
    assert_eq!(read(&old), HAND_EDITED);
    // Now `over` is the document's file: a change saved there meanwhile stays.
    let mut other = Document::load(&over).unwrap();
    other.set_setting("other", "k", Some("w")).unwrap();
    other.save(&over).unwrap();
    document.set_default(Some("local")).unwrap();
    document.save(&over).unwrap();
    let config = Config::load_from(&over).unwrap();
    assert_eq!(config.setting("other", "k").unwrap().as_deref(), Some("w"));
    // A document no file was loaded into writes its whole text.
    let mut fresh = Document::default();
    fresh.set_default(Some("local")).unwrap();
    fresh.save(&over).unwrap();
    assert_eq!(read(&over), "default = \"local\"\n");
}

#[test]
fn a_save_replaces_the_temporary_file_a_crashed_save_left() {
    // A process that crashed mid-save left its temporary file, maybe under the pid this one
    // now has: the folder's lock is the operating system's, so it went with the process, and
    // the next save succeeds without touching what a link there points to.
    let folder = Folder::new();
    let path = folder.file("default = \"a\"\n");
    for n in 0..256 {
        std::fs::write(
            folder
                .0
                .join(format!(".config.toml.{}.{n}.tmp", std::process::id())),
            "half",
        )
        .unwrap();
    }
    let elsewhere = folder.0.join("elsewhere");
    std::fs::write(&elsewhere, "keep").unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.0.join(".config.toml.tmp")).unwrap();
    for round in 0..4 {
        let mut document = Document::load(&path).unwrap();
        document.set_default(Some(&format!("p{round}"))).unwrap();
        document.save(&path).unwrap();
        assert_eq!(read(&path), format!("default = \"p{round}\"\n"));
    }
    assert_eq!(read(&elsewhere), "keep");
    assert!(!folder.0.join(".config.toml.tmp").exists());
}
