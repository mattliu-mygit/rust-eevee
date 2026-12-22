//! The config loader: which provider, if any, runs a product's job.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use eevee_sandbox::config::{Config, ProviderSpec};
use eevee_sandbox::error::{Error, ErrorKind};
use eevee_sandbox::spawn::Spawn;
use serde_json::json;

/// The design's example config.
const EXAMPLE: &str = r#"
default = "local"

[providers.coreweave]
command = "~/.local/share/eevee/coreweave/bin/coreweave-provider"
team = "my-forge-team"        # the Forge team whose secrets and billing it uses

[another-product]
review = "coreweave"            # Asks and swarms stay on the default

[example-product]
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
            "eevee-sandbox-config-{}-{}",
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

    let review = config
        .provider_for("another-product", "review")
        .unwrap()
        .unwrap();
    assert_eq!(
        review,
        ProviderSpec {
            name: "coreweave".into(),
            command: vec![format!(
                "{}/.local/share/eevee/coreweave/bin/coreweave-provider",
                home()
            )],
            options: json!({"team": "my-forge-team"}),
        }
    );
    assert_eq!(config.provider_for("another-product", "ask").unwrap(), None);
    assert_eq!(
        config
            .provider_for("example-product", "judge_calls")
            .unwrap(),
        None
    );
    assert_eq!(
        config
            .provider_for("example-product", "draft_calls")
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
    assert_eq!(
        config.provider_for("another-product", "review").unwrap(),
        None
    );
    assert_eq!(
        config
            .provider_for("example-product", "draft_calls")
            .unwrap(),
        None
    );
}

#[test]
fn the_product_default_applies_to_jobs_without_their_own_setting() {
    let (_folder, _path, config) = load(
        r#"
default = "local"
[providers.fake]
command = ["fake-provider", "serve"]
[another-product]
default = "fake"
ask = "local"
"#,
    );
    let spec = config
        .provider_for("another-product", "review")
        .unwrap()
        .unwrap();
    assert_eq!(spec.name, "fake");
    assert_eq!(spec.command, vec!["fake-provider", "serve"]);
    assert_eq!(spec.options, json!({}));
    assert_eq!(config.provider_for("another-product", "ask").unwrap(), None);
    assert_eq!(
        config.provider_for("example-product", "review").unwrap(),
        None
    );
}

#[test]
fn the_top_level_default_applies_to_products_without_a_setting() {
    let (_folder, _path, config) = load(
        r#"
default = "fake"
[providers.fake]
command = "/opt/fake-provider"
[example-product]
judge_calls = "local"
"#,
    );
    let spec = config
        .provider_for("another-product", "review")
        .unwrap()
        .unwrap();
    assert_eq!(spec.command, vec!["/opt/fake-provider"]);
    assert_eq!(
        config
            .provider_for("example-product", "draft_calls")
            .unwrap()
            .map(|spec| spec.name),
        Some("fake".into())
    );
    assert_eq!(
        config
            .provider_for("example-product", "judge_calls")
            .unwrap(),
        None
    );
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
[example-product]
judge_calls = "b"
"#,
    );
    let a = config
        .provider_for("example-product", "draft_calls")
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
        .provider_for("example-product", "judge_calls")
        .unwrap()
        .unwrap();
    assert_eq!(b.command, vec![home()]);
}

#[test]
fn provider_command_is_the_command_a_job_on_the_provider_runs() {
    let (_folder, _path, config) = load(
        r#"
default = "a"
[providers.a]
command = ["~/bin/provider", "--verbose", "~"]
[providers.b]
command = "~/b"
team = "t"
[example-product]
judge_calls = "b"
"#,
    );
    assert_eq!(
        config.provider_command("a").unwrap(),
        Some(vec![
            format!("{}/bin/provider", home()),
            "--verbose".into(),
            home()
        ])
    );
    assert_eq!(
        config.provider_command("b").unwrap(),
        Some(vec![format!("{}/b", home())])
    );
    for (job, name) in [("draft_calls", "a"), ("judge_calls", "b")] {
        let spec = config
            .provider_for("example-product", job)
            .unwrap()
            .unwrap();
        assert_eq!(Some(spec.command), config.provider_command(name).unwrap());
    }
    // No table, no command; that isn't an error until a job names the provider.
    assert_eq!(config.provider_command("c").unwrap(), None);
    let (_folder, _path, empty) = load("");
    assert_eq!(empty.provider_command("a").unwrap(), None);
}

#[test]
fn a_malformed_provider_command_is_invalid_as_when_a_job_names_it() {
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
"#,
    );
    for name in ["nocommand", "emptycommand", "badcommand", "badarg"] {
        assert_invalid(config.provider_command(name).unwrap_err(), &path, name);
    }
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
        .provider_for("example-product", "draft_calls")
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
fn provider_options_and_names_are_what_a_job_on_the_provider_gets() {
    let (_folder, _path, config) = load(
        r#"
default = "cw"
providers.inline = { command = "i", team = "u" }
[providers.cw]
command = "cw"
team = "t"
since = 2026-12-16T00:00:00Z
[providers.nocommand]
team = "n"
"#,
    );
    let spec = config
        .provider_for("example-product", "draft_calls")
        .unwrap()
        .unwrap();
    assert_eq!(config.provider_options("cw").unwrap(), Some(spec.options));
    assert_eq!(
        config.provider_options("nocommand").unwrap(),
        Some(json!({"team": "n"}))
    );
    assert_eq!(
        config.provider_options("inline").unwrap(),
        Some(json!({"team": "u"}))
    );
    assert_eq!(config.provider_options("missing").unwrap(), None);
    assert_eq!(
        config.provider_names().unwrap(),
        ["inline", "cw", "nocommand"],
        "the file's order"
    );
    let (_folder, _path, empty) = load("");
    assert_eq!(empty.provider_names().unwrap(), Vec::<String>::new());
    assert_eq!(empty.provider_options("cw").unwrap(), None);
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
[another-product]
review = 3
[example-product]
a = "nocommand"
b = "emptycommand"
c = "badcommand"
d = "badarg"
[third-product]
chats = "local"
"#,
    );
    assert_invalid(
        config
            .provider_for("another-product", "review")
            .unwrap_err(),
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
            config.provider_for("example-product", job).unwrap_err(),
            &path,
            provider,
        );
    }
    // A product whose own settings are fine isn't stopped by another's mistakes.
    assert_eq!(config.provider_for("third-product", "chats").unwrap(), None);
}

#[test]
fn a_product_section_that_is_not_a_table_is_invalid() {
    let (_folder, path, config) = load("another-product = \"coreweave\"\n");
    assert_invalid(
        config
            .provider_for("another-product", "review")
            .unwrap_err(),
        &path,
        "another-product",
    );
}

#[test]
fn setting_reads_a_string_from_the_products_table() {
    let (_folder, path, config) = load(
        r#"
calls_image = "top-level, not example-product's"
[example-product]
calls_image = "registry.example/example-product-calls:1"
tools_image = 7
[another-product]
review = "local"
"#,
    );
    assert_eq!(
        config
            .setting("example-product", "calls_image")
            .unwrap()
            .as_deref(),
        Some("registry.example/example-product-calls:1")
    );
    assert_eq!(config.setting("example-product", "missing").unwrap(), None);
    assert_eq!(
        config.setting("third-product", "calls_image").unwrap(),
        None
    );
    let error = config
        .setting("example-product", "tools_image")
        .unwrap_err();
    assert_invalid(error, &path, "example-product.tools_image");

    let (_folder, path, config) = load("example-product = 3\n");
    assert_invalid(
        config
            .setting("example-product", "tools_image")
            .unwrap_err(),
        &path,
        "example-product",
    );

    let folder = Folder::new();
    let config = Config::load_from(&folder.0.join("config.toml")).unwrap();
    assert_eq!(
        config.setting("example-product", "tools_image").unwrap(),
        None
    );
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
    let output = command.output_locked().unwrap();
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

fn another_product_review_from_load() -> Option<String> {
    let config = Config::load().unwrap();
    config
        .provider_for("another-product", "review")
        .unwrap()
        .map(|spec| spec.name)
}

#[test]
fn load_reads_the_file_eevee_config_names() {
    if in_child() {
        assert_eq!(
            another_product_review_from_load().as_deref(),
            Some("coreweave")
        );
        return;
    }
    assert_eq!(eevee_sandbox::config::CONFIG_VARIABLE, "EEVEE_CONFIG");
    let (_folder, path, _config) = load(EXAMPLE);
    run_in_child(
        "load_reads_the_file_eevee_config_names",
        &[("EEVEE_CONFIG", &path)],
        &[],
    );
}

#[test]
fn load_reads_the_config_under_home_by_default() {
    if in_child() {
        assert_eq!(
            another_product_review_from_load().as_deref(),
            Some("coreweave")
        );
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            Config::load().unwrap().path(),
            Path::new(&home).join(".config/eevee/config.toml")
        );
        return;
    }
    let home = Folder::new();
    let folder = home.0.join(".config/eevee");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("config.toml"), EXAMPLE).unwrap();
    run_in_child(
        "load_reads_the_config_under_home_by_default",
        &[("HOME", &home.0)],
        &["EEVEE_CONFIG"],
    );
}

#[test]
fn a_config_left_at_the_old_path_is_an_error() {
    if in_child() {
        let home = std::env::var("HOME").unwrap();
        let error = Config::load().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{error:?}");
        let old = Path::new(&home).join(".config/execution-providers/config.toml");
        let new = Path::new(&home).join(".config/eevee/config.toml");
        assert!(
            error.message.contains(&old.display().to_string()),
            "{error:?}"
        );
        assert!(
            error.message.contains(&new.display().to_string()),
            "{error:?}"
        );
        assert!(error.message.contains("move"), "{error:?}");
        // Once the file is at the new path, the old one is ignored.
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, EXAMPLE).unwrap();
        assert_eq!(
            another_product_review_from_load().as_deref(),
            Some("coreweave")
        );
        return;
    }
    let home = Folder::new();
    let old = home.0.join(".config/execution-providers");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("config.toml"), EXAMPLE).unwrap();
    run_in_child(
        "a_config_left_at_the_old_path_is_an_error",
        &[("HOME", &home.0)],
        &["EEVEE_CONFIG"],
    );
}

#[test]
fn the_old_config_variable_is_an_error_until_renamed() {
    if in_child() {
        if std::env::var_os("EEVEE_CONFIG").is_some() {
            // Once EEVEE_CONFIG is set, it is the one read.
            assert_eq!(
                another_product_review_from_load().as_deref(),
                Some("coreweave")
            );
            return;
        }
        let error = Config::load().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{error:?}");
        assert!(
            error.message.contains("EXECUTION_PROVIDERS_CONFIG"),
            "{error:?}"
        );
        assert!(error.message.contains("EEVEE_CONFIG"), "{error:?}");
        assert!(error.message.contains("rename"), "{error:?}");
        return;
    }
    let home = Folder::new();
    let (_folder, path, _config) = load(EXAMPLE);
    run_in_child(
        "the_old_config_variable_is_an_error_until_renamed",
        &[("HOME", &home.0), ("EXECUTION_PROVIDERS_CONFIG", &path)],
        &["EEVEE_CONFIG"],
    );
    run_in_child(
        "the_old_config_variable_is_an_error_until_renamed",
        &[
            ("HOME", &home.0),
            ("EXECUTION_PROVIDERS_CONFIG", &path),
            ("EEVEE_CONFIG", &path),
        ],
        &[],
    );
}

#[test]
fn a_config_path_that_is_a_link_to_nothing_is_an_error() {
    if in_child() {
        // The old file is still there, and the new path links nowhere: neither runs every job
        // locally.
        let error = Config::load().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{error:?}");
        assert!(error.message.contains("link"), "{error:?}");
        return;
    }
    let home = Folder::new();
    let old = home.0.join(".config/execution-providers");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("config.toml"), EXAMPLE).unwrap();
    let new = home.0.join(".config/eevee");
    std::fs::create_dir_all(&new).unwrap();
    std::os::unix::fs::symlink(home.0.join("nowhere.toml"), new.join("config.toml")).unwrap();
    // Read directly, too.
    let error = Config::load_from(&new.join("config.toml")).unwrap_err();
    assert_invalid(error, &new.join("config.toml"), "link");
    run_in_child(
        "a_config_path_that_is_a_link_to_nothing_is_an_error",
        &[("HOME", &home.0)],
        &["EEVEE_CONFIG", "EXECUTION_PROVIDERS_CONFIG"],
    );
}
