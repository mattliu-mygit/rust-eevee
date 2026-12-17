//! Every provider's `provider.json` fits `schema/provider-manifest-v1.json`, and the schema refuses
//! what a product can't use.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(root().join(path)).unwrap()).unwrap()
}

fn problems(manifest: &Value) -> Vec<String> {
    let validator = jsonschema::validator_for(&read("schema/provider-manifest-v1.json")).unwrap();
    validator
        .iter_errors(manifest)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect()
}

#[test]
fn the_coreweave_manifest_fits_the_schema_and_matches_its_package() {
    let manifest = read("providers/coreweave/provider.json");
    assert_eq!(problems(&manifest), Vec::<String>::new());
    let package = read("providers/coreweave/package.json");
    assert_eq!(
        manifest["version"], package["version"],
        "provider.json and package.json should carry one version"
    );
}

#[test]
fn the_schema_refuses_unknown_keys_escaping_commands_and_options_that_are_not_schemas() {
    let manifest = read("providers/coreweave/provider.json");
    let with = |key: &str, value: Value| {
        let mut changed = manifest.clone();
        changed[key] = value;
        changed
    };
    for (what, refused) in [
        ("an unknown key", with("extra", json!(true))),
        (
            "an absolute command",
            with("command", json!(["/usr/bin/env"])),
        ),
        (
            "a command outside the folder",
            with("command", json!(["../x"])),
        ),
        (
            "options that are not a schema",
            with("options", json!({"type": 7})),
        ),
        ("a version that is not x.y.z", with("version", json!("1.0"))),
        ("no contract versions", with("contract_versions", json!([]))),
    ] {
        assert!(
            !problems(&refused).is_empty(),
            "the schema should refuse {what}"
        );
    }
}
