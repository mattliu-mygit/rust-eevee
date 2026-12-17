//! The providers installed in a folder, as their manifests describe them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use eevee_sandbox::installed::{self, InstalledProvider};
use serde_json::{Value, json};

/// A temporary folder, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "eevee-sandbox-installed-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    /// Writes `manifest` as `<folder>/provider.json`, or that text when it's a string.
    fn provider(&self, folder: &str, manifest: &Value) -> PathBuf {
        let path = self.0.join(folder);
        std::fs::create_dir_all(&path).unwrap();
        let text = match manifest {
            Value::String(text) => text.clone(),
            manifest => serde_json::to_string_pretty(manifest).unwrap(),
        };
        std::fs::write(path.join("provider.json"), text).unwrap();
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn manifest(name: &str) -> Value {
    json!({
        "manifest_version": 1,
        "name": name,
        "title": "Example Sandboxes",
        "version": "1.2.3",
        "contract_versions": [1],
        "command": ["bin/provider", "--quiet"],
        "options": {"type": "object", "properties": {"team": {"type": "string"}}},
        "needs_key": true
    })
}

fn with(name: &str, key: &str, value: Value) -> Value {
    let mut changed = manifest(name);
    changed[key] = value;
    changed
}

#[test]
fn list_reads_valid_manifests_and_skips_others() {
    let dir = Folder::new();
    let good = dir.provider("example", &manifest("example"));
    let mut other = manifest("other");
    other["contract_versions"] = json!([1, 2]);
    other["needs_key"] = json!(false);
    other["command"] = json!(["provider"]);
    let other_folder = dir.provider("other", &other);
    dir.provider("broken", &json!("{ not json"));
    dir.provider("unknown-key", &with("unknown-key", "extra", json!(true)));
    dir.provider("escapes", &with("escapes", "command", json!(["../x"])));
    dir.provider("absolute", &with("absolute", "command", json!(["/bin/sh"])));
    dir.provider(
        "bad-options",
        &with("bad-options", "options", json!({"type": 7})),
    );
    dir.provider("misnamed", &manifest("somebody-else"));
    dir.provider("local", &manifest("local"));
    dir.provider(".staging", &manifest(".staging"));
    std::fs::create_dir_all(dir.0.join("empty")).unwrap();
    std::fs::write(dir.0.join("loose-file"), "").unwrap();

    let listed = installed::list(&dir.0);
    assert_eq!(
        listed,
        [
            InstalledProvider {
                name: "example".into(),
                title: "Example Sandboxes".into(),
                version: "1.2.3".into(),
                contract_versions: vec![1],
                command: vec![
                    good.join("bin/provider").to_string_lossy().into_owned(),
                    "--quiet".into()
                ],
                options_schema: manifest("example")["options"].clone(),
                needs_key: true,
                folder: good.clone(),
            },
            InstalledProvider {
                name: "other".into(),
                title: "Example Sandboxes".into(),
                version: "1.2.3".into(),
                contract_versions: vec![1, 2],
                command: vec![other_folder.join("provider").to_string_lossy().into_owned()],
                options_schema: manifest("other")["options"].clone(),
                needs_key: false,
                folder: other_folder.clone(),
            },
        ]
    );
    assert!(Path::new(&listed[0].command[0]).is_absolute());
}

#[test]
fn a_missing_folder_lists_nothing() {
    let dir = Folder::new();
    assert_eq!(installed::list(&dir.0.join("nothing-here")), []);
}

#[test]
fn read_names_what_is_wrong_with_a_manifest() {
    let dir = Folder::new();
    let folder = dir.provider("escapes", &with("escapes", "command", json!(["../x"])));
    let error = installed::read(&folder).unwrap_err();
    assert!(
        error.message.contains("provider.json"),
        "unexpected: {error}"
    );
    assert!(error.message.contains("/command/0"), "unexpected: {error}");
}

#[test]
fn read_accepts_a_folder_of_any_name_such_as_a_staging_one() {
    let dir = Folder::new();
    let folder = dir.provider("0193-staging", &manifest("example"));
    let provider = installed::read(&folder).unwrap();
    assert_eq!(provider.name, "example");
    assert_eq!(provider.folder, folder);
}

#[test]
fn providers_dir_is_the_variable_else_under_the_home() {
    // Only this test touches the variable.
    unsafe { std::env::set_var("EEVEE_PROVIDERS_HOME", "/tmp/eevee-providers-test") };
    assert_eq!(
        installed::providers_dir(),
        PathBuf::from("/tmp/eevee-providers-test")
    );
    unsafe { std::env::remove_var("EEVEE_PROVIDERS_HOME") };
    let home = std::env::var("HOME").unwrap();
    assert_eq!(
        installed::providers_dir(),
        Path::new(&home).join(".local/share/eevee")
    );
}

#[test]
fn list_skips_a_link_to_a_provider_folder() {
    let dir = Folder::new();
    let elsewhere = Folder::new();
    elsewhere.provider("linked", &manifest("linked"));
    std::os::unix::fs::symlink(elsewhere.0.join("linked"), dir.0.join("linked")).unwrap();
    dir.provider("example", &manifest("example"));
    let names: Vec<String> = installed::list(&dir.0)
        .into_iter()
        .map(|provider| provider.name)
        .collect();
    assert_eq!(names, ["example"]);
}
