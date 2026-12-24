//! The environment files in `examples/environments/` read as the machine's stores read them, with
//! `examples/config.example.toml` as eevee's config, and their setups turn into scripts.

use std::path::{Path, PathBuf};

use eevee_env::shared::{BUDGET_GB, Stores};
use eevee_env::{Changes, Context, Format};
use eevee_sandbox::config::Config;

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")
}

fn stores() -> Stores {
    let config = Config::load_from(&examples().join("config.example.toml")).unwrap();
    // Nothing here writes state: the folder is never made.
    let state = std::env::temp_dir().join(format!("eevee-env-examples-{}", std::process::id()));
    Stores::new(&state, config)
}

#[test]
fn every_example_environment_file_reads_as_a_repositorys_file() {
    let stores = stores();
    let mut files: Vec<String> = std::fs::read_dir(stores.environments())
        .unwrap()
        .flat_map(|owner| {
            let owner = owner.unwrap().path();
            let name = owner.file_name().unwrap().to_string_lossy().into_owned();
            std::fs::read_dir(&owner).unwrap().map(move |file| {
                let file = file.unwrap().file_name().to_string_lossy().into_owned();
                format!("{name}/{}", file.strip_suffix(".json").unwrap_or(&file))
            })
        })
        .collect();
    files.sort();
    // A file eevee doesn't take for a repository's would be skipped, not refused.
    assert_eq!(stores.repos(), files);
    assert_eq!(files, ["example-org/app", "example-org/rust-app"]);
    for repo in &files {
        let env = stores
            .environment(repo, &Format::default())
            .unwrap_or_else(|why| panic!("{why}"))
            .unwrap();
        assert!(!env.generated, "{repo}");
        assert!(env.file.store.is_some(), "{repo}");
        let context = Context::new("head", "/workspace")
            .unwrap()
            .changes(Changes::Everything)
            .secrets(env.file.secret_names());
        let setup = env.file.store_setup().unwrap().script(&context);
        assert!(!setup.trim().is_empty(), "{repo}");
    }
}

#[test]
fn the_config_examples_stores_build_on_its_provider_within_the_default_budget() {
    let stores = stores();
    assert_eq!(stores.provider().unwrap().unwrap().name, "coreweave");
    assert_eq!(
        stores.budget().unwrap(),
        (BUDGET_GB * 1024.0 * 1024.0 * 1024.0) as u64
    );
}
