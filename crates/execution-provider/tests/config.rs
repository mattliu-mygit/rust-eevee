//! The config loader: which provider, if any, runs a product's job.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use execution_provider::config::{Config, ProviderSpec};
use execution_provider::error::{Error, ErrorKind};
use serde_json::json;

/// The design's example config.
const EXAMPLE: &str = r#"
default = "local"

[providers.coreweave]
command = "~/.local/share/execution-providers/coreweave/bin/coreweave-provider"
team = "my-forge-team"        # the Forge team whose secrets and billing it uses

[whooper]
review = "coreweave"            # Asks and swarms stay on the default

[golem]
draft_calls = "coreweave"
judge_calls = "local"
tool_calls = "coreweave"
"#;

/// A temporary folder, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "execution-provider-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    fn write(&self, text: &str) -> PathBuf {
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

fn load(text: &str) -> (Folder, PathBuf, Config) {
    let folder = Folder::new();
    let path = folder.write(text);
    let config = Config::load_from(&path).unwrap();
    (folder, path, config)
}

fn home() -> String {
    std::env::var("HOME").unwrap()
}

fn assert_invalid(error: Error, path: &Path, mentions: &str) {
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    assert!(
        error.message.contains(&path.display().to_string()),
        "{error} does not name {}",
        path.display()
    );
    assert!(
        error.message.contains(mentions),
        "{error} does not mention {mentions}"
    );
}

#[test]
fn jobs_override_products_which_override_the_default() {
    let (_folder, path, config) = load(&format!("{EXAMPLE}\n[elsewhere]\nreview = \"nowhere\"\n"));

    let review = config.provider_for("whooper", "review").unwrap().unwrap();
    assert_eq!(
        review,
        ProviderSpec {
            name: "coreweave".into(),
            command: vec![format!(
                "{}/.local/share/execution-providers/coreweave/bin/coreweave-provider",
                home()
            )],
            options: json!({"team": "my-forge-team"}),
        }
    );
    assert_eq!(config.provider_for("whooper", "ask").unwrap(), None);
    assert_eq!(config.provider_for("golem", "judge_calls").unwrap(), None);
    assert_eq!(
        config
            .provider_for("golem", "draft_calls")
            .unwrap()
            .map(|spec| spec.name),
        Some("coreweave".into())
    );

    let error = config.provider_for("elsewhere", "review").unwrap_err();
    assert_invalid(error, &path, "nowhere");
}

#[test]
fn a_missing_config_file_means_everything_runs_locally() {
    let folder = Folder::new();
    let config = Config::load_from(&folder.0.join("config.toml")).unwrap();
    assert_eq!(config.provider_for("whooper", "review").unwrap(), None);
    assert_eq!(config.provider_for("golem", "draft_calls").unwrap(), None);
}

#[test]
fn the_product_default_applies_to_jobs_without_their_own_setting() {
    let (_folder, _path, config) = load(
        r#"
default = "local"
[providers.fake]
command = ["fake-provider", "serve"]
[whooper]
default = "fake"
ask = "local"
"#,
    );
    let spec = config.provider_for("whooper", "review").unwrap().unwrap();
    assert_eq!(spec.name, "fake");
    assert_eq!(spec.command, vec!["fake-provider", "serve"]);
    assert_eq!(spec.options, json!({}));
    assert_eq!(config.provider_for("whooper", "ask").unwrap(), None);
    assert_eq!(config.provider_for("golem", "review").unwrap(), None);
}

#[test]
fn the_top_level_default_applies_to_products_without_a_setting() {
    let (_folder, _path, config) = load(
        r#"
default = "fake"
[providers.fake]
command = "/opt/fake-provider"
[golem]
judge_calls = "local"
"#,
    );
    let spec = config.provider_for("whooper", "review").unwrap().unwrap();
    assert_eq!(spec.command, vec!["/opt/fake-provider"]);
    assert_eq!(
        config
            .provider_for("golem", "draft_calls")
            .unwrap()
            .map(|spec| spec.name),
        Some("fake".into())
    );
    assert_eq!(config.provider_for("golem", "judge_calls").unwrap(), None);
}

#[test]
fn only_a_leading_tilde_expands_to_home() {
    let (_folder, _path, config) = load(
        r#"
default = "a"
[providers.a]
command = ["~/bin/provider", "~", "--state=~/state", "~other/x"]
[providers.b]
command = "~"
[golem]
judge_calls = "b"
"#,
    );
    let a = config
        .provider_for("golem", "draft_calls")
        .unwrap()
        .unwrap();
    assert_eq!(
        a.command,
        vec![
            format!("{}/bin/provider", home()),
            home(),
            "--state=~/state".into(),
            "~other/x".into()
        ]
    );
    let b = config
        .provider_for("golem", "judge_calls")
        .unwrap()
        .unwrap();
    assert_eq!(b.command, vec![home()]);
}

#[test]
fn options_are_the_rest_of_the_provider_table_as_json() {
    let (_folder, _path, config) = load(
        r#"
default = "cw"
[providers.cw]
command = "cw"
team = "t"
cpus = 4
ratio = 0.5
spot = true
regions = ["us-east", "us-west"]
since = 2026-12-16T00:00:00Z
[providers.cw.limits]
memory_gib = 8
"#,
    );
    let spec = config
        .provider_for("golem", "draft_calls")
        .unwrap()
        .unwrap();
    assert_eq!(
        spec.options,
        json!({
            "team": "t",
            "cpus": 4,
            "ratio": 0.5,
            "spot": true,
            "regions": ["us-east", "us-west"],
            "since": "2026-12-16T00:00:00Z",
            "limits": {"memory_gib": 8},
        })
    );
}

#[test]
fn a_provider_named_local_is_invalid() {
    let folder = Folder::new();
    let path = folder.write("[providers.local]\ncommand = \"x\"\n");
    let error = Config::load_from(&path).unwrap_err();
    assert_invalid(error, &path, "local");
}

#[test]
fn an_unparsable_file_is_invalid() {
    let folder = Folder::new();
    let path = folder.write("default = \n");
    let error = Config::load_from(&path).unwrap_err();
    assert_invalid(error, &path, "line 1");
}

#[test]
fn an_unreadable_file_is_invalid() {
    let folder = Folder::new();
    // A folder where the file should be can't be read as one.
    let path = folder.0.join("config.toml");
    std::fs::create_dir(&path).unwrap();
    let error = Config::load_from(&path).unwrap_err();
    assert_invalid(error, &path, "");
}

#[test]
fn malformed_settings_are_invalid_when_a_product_reads_them() {
    let (_folder, path, config) = load(
        r#"
[providers.nocommand]
team = "t"
[providers.emptycommand]
command = []
[providers.badcommand]
command = 7
[providers.badarg]
command = ["x", 7]
[whooper]
review = 3
[golem]
a = "nocommand"
b = "emptycommand"
c = "badcommand"
d = "badarg"
[prompting-time]
chats = "local"
"#,
    );
    assert_invalid(
        config.provider_for("whooper", "review").unwrap_err(),
        &path,
        "review",
    );
    for (job, provider) in [
        ("a", "nocommand"),
        ("b", "emptycommand"),
        ("c", "badcommand"),
        ("d", "badarg"),
    ] {
        assert_invalid(
            config.provider_for("golem", job).unwrap_err(),
            &path,
            provider,
        );
    }
    // A product whose own settings are fine isn't stopped by another's mistakes.
    assert_eq!(
        config.provider_for("prompting-time", "chats").unwrap(),
        None
    );
}

#[test]
fn a_product_section_that_is_not_a_table_is_invalid() {
    let (_folder, path, config) = load("whooper = \"coreweave\"\n");
    assert_invalid(
        config.provider_for("whooper", "review").unwrap_err(),
        &path,
        "whooper",
    );
}

#[test]
fn setting_reads_a_string_from_the_products_table() {
    let (_folder, path, config) = load(
        r#"
calls_image = "top-level, not golem's"
[golem]
calls_image = "registry.example/golem-calls:1"
tools_image = 7
[whooper]
review = "local"
"#,
    );
    assert_eq!(
        config.setting("golem", "calls_image").unwrap().as_deref(),
        Some("registry.example/golem-calls:1")
    );
    assert_eq!(config.setting("golem", "missing").unwrap(), None);
    assert_eq!(
        config.setting("prompting-time", "calls_image").unwrap(),
        None
    );
    let error = config.setting("golem", "tools_image").unwrap_err();
    assert_invalid(error, &path, "golem.tools_image");

    let (_folder, path, config) = load("golem = 3\n");
    assert_invalid(
        config.setting("golem", "tools_image").unwrap_err(),
        &path,
        "golem",
    );

    let folder = Folder::new();
    let config = Config::load_from(&folder.0.join("config.toml")).unwrap();
    assert_eq!(config.setting("golem", "tools_image").unwrap(), None);
}

/// Runs `test` again in a child run of this test binary with `env` set, and checks that it ran and
/// passed. Changing the environment of a running test is unsafe, so tests that need a different
/// environment run in a child.
fn run_in_child(test: &str, env: &[(&str, &Path)], remove: &[&str]) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--test-threads=1"])
        .env("CONFIG_TEST_CHILD", "1");
    for (key, value) in env {
        command.env(key, value);
    }
    for key in remove {
        command.env_remove(key);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn in_child() -> bool {
    std::env::var_os("CONFIG_TEST_CHILD").is_some()
}

fn whooper_review_from_load() -> Option<String> {
    let config = Config::load().unwrap();
    config
        .provider_for("whooper", "review")
        .unwrap()
        .map(|spec| spec.name)
}

#[test]
fn load_reads_the_file_execution_providers_config_names() {
    if in_child() {
        assert_eq!(whooper_review_from_load().as_deref(), Some("coreweave"));
        return;
    }
    let (_folder, path, _config) = load(EXAMPLE);
    run_in_child(
        "load_reads_the_file_execution_providers_config_names",
        &[("EXECUTION_PROVIDERS_CONFIG", &path)],
        &[],
    );
}

#[test]
fn load_reads_the_config_under_home_by_default() {
    if in_child() {
        assert_eq!(whooper_review_from_load().as_deref(), Some("coreweave"));
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            Config::load().unwrap().path(),
            Path::new(&home).join(".config/execution-providers/config.toml")
        );
        return;
    }
    let home = Folder::new();
    let folder = home.0.join(".config/execution-providers");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("config.toml"), EXAMPLE).unwrap();
    run_in_child(
        "load_reads_the_config_under_home_by_default",
        &[("HOME", &home.0)],
        &["EXECUTION_PROVIDERS_CONFIG"],
    );
}
