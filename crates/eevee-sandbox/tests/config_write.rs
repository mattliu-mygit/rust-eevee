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

[whooper]
foo = 1
"#;

#[test]
fn saving_one_job_keeps_comments_and_unknown_keys() {
    let folder = Folder::new();
    let path = folder.file(HAND_EDITED);
    let mut document = Document::load(&path).unwrap();
    document.set_job("whooper", "review", Some("coreweave"));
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
            .provider_for("whooper", "review")
            .unwrap()
            .map(|p| p.name),
        Some("coreweave".to_string())
    );
    assert_eq!(
        Document::load(&path).unwrap().job("whooper", "review"),
        Some("coreweave".to_string())
    );
}

#[test]
fn clearing_a_job_removes_its_key() {
    let folder = Folder::new();
    let path =
        folder.file("[golem]\ndraft_calls = \"coreweave\"   # for now\njudge_calls = \"local\"\n");
    let mut document = Document::load(&path).unwrap();
    assert_eq!(
        document.job("golem", "draft_calls"),
        Some("coreweave".to_string())
    );
    document.set_job("golem", "draft_calls", None);
    assert_eq!(document.job("golem", "draft_calls"), None);
    document.save(&path).unwrap();
    assert_eq!(read(&path), "[golem]\njudge_calls = \"local\"\n");
}

#[test]
fn changing_a_value_keeps_its_comment() {
    let folder = Folder::new();
    let path = folder.file(HAND_EDITED);
    let mut document = Document::load(&path).unwrap();
    document.set_provider_command("coreweave", "/opt/coreweave/bin/coreweave-provider");
    document.set_default(Some("coreweave"));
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
    assert_eq!(document.job("golem", "tool_calls"), None);
    document.set_provider_command("coreweave", "/opt/coreweave/bin/coreweave-provider");
    document.set_job("golem", "tool_calls", Some("coreweave"));
    document.set_setting("golem", "tools_image", Some("ghcr.io/example/tools:1"));
    document.set_default(Some("local"));
    document.save(&path).unwrap();

    assert_eq!(
        read(&path),
        "default = \"local\"\n\n\
         [providers.coreweave]\n\
         command = \"/opt/coreweave/bin/coreweave-provider\"\n\n\
         [golem]\n\
         tool_calls = \"coreweave\"\n\
         tools_image = \"ghcr.io/example/tools:1\"\n"
    );
    let document = Document::load(&path).unwrap();
    assert_eq!(document.default_provider(), Some("local".to_string()));
    assert_eq!(
        document.setting("golem", "tools_image"),
        Some("ghcr.io/example/tools:1".to_string())
    );
    let config = Config::load_from(&path).unwrap();
    let spec = config.provider_for("golem", "tool_calls").unwrap().unwrap();
    assert_eq!(spec.command, ["/opt/coreweave/bin/coreweave-provider"]);
}

#[test]
fn clearing_the_default_and_a_setting_removes_their_keys() {
    let folder = Folder::new();
    let path = folder.file("default = \"coreweave\"\n\n[golem]\ncalls_image = \"x:1\"\n");
    let mut document = Document::load(&path).unwrap();
    document.set_default(None);
    document.set_setting("golem", "calls_image", None);
    document.save(&path).unwrap();
    assert_eq!(read(&path), "\n[golem]\n");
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
    let target = folder.file("[whooper]\nfoo = 1\n");
    let link = folder.0.join("link.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut document = Document::load(&link).unwrap();
    document.set_job("whooper", "review", Some("coreweave"));
    document.save(&link).unwrap();
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(
        read(&target),
        "[whooper]\nfoo = 1\nreview = \"coreweave\"\n"
    );
}
