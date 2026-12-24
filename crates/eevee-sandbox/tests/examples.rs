//! `examples/config.example.toml` reads with the loader products use, as written and with every
//! commented-out setting turned on, and its provider's options fit that provider's manifest.

use std::path::{Path, PathBuf};

use eevee_sandbox::config::{Config, Document};
use eevee_sandbox::installed;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn example() -> PathBuf {
    root().join("examples/config.example.toml")
}

/// The example's text with each commented-out `key = value` line turned on.
fn uncommented() -> String {
    let text = std::fs::read_to_string(example()).unwrap();
    text.lines()
        .map(|line| match line.strip_prefix("# ") {
            Some(rest)
                if rest.split_once(" = ").is_some_and(|(key, _)| {
                    key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                }) =>
            {
                rest
            }
            _ => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The config [`uncommented`] gives, read from a file of its own.
fn uncommented_config(name: &str) -> Config {
    let dir = std::env::temp_dir().join(format!("eevee-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, uncommented()).unwrap();
    let config = Config::load_from(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    config.unwrap()
}

fn home() -> String {
    std::env::var("HOME").unwrap()
}

#[test]
fn the_config_example_names_a_provider_per_job() {
    let config = Config::load_from(&example()).unwrap();
    assert_eq!(config.provider_names().unwrap(), ["coreweave"]);
    let review = config
        .provider_for("example-product", "review")
        .unwrap()
        .unwrap();
    assert_eq!(review.name, "coreweave");
    assert_eq!(
        review.command,
        [format!(
            "{}/.local/share/eevee/coreweave/bin/coreweave-provider",
            home()
        )]
    );
    assert_eq!(config.provider_for("example-product", "fix").unwrap(), None);
    assert_eq!(
        config.provider_for("example-product", "other").unwrap(),
        None
    );
    assert_eq!(
        config.provider_for("another-product", "review").unwrap(),
        None
    );
    assert_eq!(
        config
            .setting("example-product", "tools_image")
            .unwrap()
            .as_deref(),
        Some("registry.example.com/example-org/agent-tools:1")
    );
    assert_eq!(
        config
            .provider_for("stores", "build")
            .unwrap()
            .unwrap()
            .name,
        "coreweave"
    );
    // A settings screen reads the same file.
    let document = Document::load(&example()).unwrap();
    assert_eq!(
        document.job("example-product", "review").as_deref(),
        Some("coreweave")
    );
}

#[test]
fn every_commented_out_setting_in_the_config_example_reads_as_its_default() {
    let config = uncommented_config("config-example");
    // `default = "local"`, at the top and in the product's table, still runs unnamed jobs here.
    assert_eq!(
        config.provider_for("another-product", "review").unwrap(),
        None
    );
    assert_eq!(
        config.provider_for("example-product", "other").unwrap(),
        None
    );
    assert_eq!(
        config.provider_options("coreweave").unwrap(),
        Some(serde_json::json!({"team": "example-team"}))
    );
    assert_eq!(config.number("stores", "budget_gb").unwrap(), Some(50.0));
    assert_eq!(
        config.setting("stores", "remote").unwrap().as_deref(),
        Some("https://github.com/{repo}.git")
    );
    assert_eq!(
        config.setting("stores", "clones").unwrap().as_deref(),
        Some("/var/cache/eevee-clones")
    );
}

#[test]
fn the_config_examples_provider_options_fit_its_manifest() {
    let provider = installed::read(&root().join("providers/coreweave")).unwrap();
    let validator = jsonschema::validator_for(&provider.options_schema).unwrap();
    for config in [
        Config::load_from(&example()).unwrap(),
        uncommented_config("config-options"),
    ] {
        let options = config.provider_options("coreweave").unwrap().unwrap();
        let problems: Vec<String> = validator
            .iter_errors(&options)
            .map(|e| e.to_string())
            .collect();
        assert_eq!(problems, Vec::<String>::new());
    }
}
