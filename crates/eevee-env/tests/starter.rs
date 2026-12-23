//! A repository's starter environment file ([`eevee_env::starter`]) from each ecosystem's
//! lockfiles on its default branch, written by `eevee-env env init` from eevee's clone of a local
//! origin.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use eevee_env::starter::{self, IMAGE_PLACEHOLDER};
use eevee_env::stores::Git;
use eevee_env::{Format, Tool};
use eevee_sandbox::spawn::Spawn;
use serde_json::{Value, json};

/// A folder of the test's own: eevee's config and state, and the origins of its repositories.
struct World(PathBuf);

impl World {
    fn new(name: &str) -> World {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eevee-env-starter-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(
            dir.join("config/config.toml"),
            format!(
                "[stores]\nremote = \"file://{}/origin/{{repo}}\"\n",
                dir.display()
            ),
        )
        .unwrap();
        World(dir)
    }

    /// The origin of repo with files on a commit of its default branch.
    fn origin(&self, repo: &str, files: &[&str]) -> PathBuf {
        let origin = self.0.join("origin").join(repo);
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--initial-branch=main"]);
        for path in files {
            let path = origin.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "lock\n").unwrap();
        }
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "commit"]);
        origin
    }

    fn eevee_env(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_eevee-env"))
            .args(args)
            .env("EEVEE_CONFIG", self.0.join("config/config.toml"))
            .env("EEVEE_STATE", self.0.join("state"))
            .env("PATH", "/usr/bin:/bin")
            .output_locked()
            .unwrap()
    }

    fn written(&self, repo: &str) -> Value {
        let path = self
            .0
            .join("config/environments")
            .join(format!("{repo}.json"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output_locked()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// For each ecosystem: its project's files in a folder of the repository, the store's lockfile
/// glob, and the folder it archives, if any.
fn fixture(tool: Tool) -> (Vec<&'static str>, &'static str, Option<&'static str>) {
    match tool {
        Tool::Npm => (
            vec!["web/package.json", "web/package-lock.json"],
            "**/package-lock.json",
            Some("head/web/node_modules"),
        ),
        Tool::Pnpm => (
            vec!["app/package.json", "app/pnpm-lock.yaml"],
            "**/pnpm-lock.yaml",
            Some("head/app/node_modules"),
        ),
        Tool::Yarn => (
            vec!["package.json", "yarn.lock"],
            "**/yarn.lock",
            Some("head/node_modules"),
        ),
        Tool::Bun => (
            vec!["ui/package.json", "ui/bun.lock"],
            "**/bun.lock",
            Some("head/ui/node_modules"),
        ),
        Tool::Go => (vec!["svc/go.mod", "svc/go.sum"], "**/go.sum", None),
        Tool::Uv => (
            vec!["py/pyproject.toml", "py/uv.lock"],
            "**/uv.lock",
            Some("head/py/.venv"),
        ),
        Tool::Pip => (
            vec!["scripts/requirements.txt"],
            "**/requirements.txt",
            Some("head/scripts/.venv"),
        ),
        Tool::Cargo => (
            vec!["rs/Cargo.toml", "rs/Cargo.lock"],
            "**/Cargo.lock",
            None,
        ),
    }
}

#[test]
fn env_init_writes_each_ecosystems_starter_from_the_default_branch() {
    let world = World::new("each");
    for tool in Tool::ALL {
        let repo = format!("example-org/{}-repo", tool.name());
        let (mut files, glob, archive) = fixture(tool);
        // A sample's lockfile, under a fixture folder, which no project of the repository's is.
        files.extend(["tests/fixtures/case/uv.lock", "README.md"]);
        world.origin(&repo, &files);
        let out = world.eevee_env(&["env", "init", &repo]);
        assert!(out.status.success(), "{}: {}", tool.name(), text(&out));
        assert!(text(&out).contains("Name your image"), "{}", text(&out));
        let file = world.written(&repo);
        assert_eq!(file["image"], IMAGE_PLACEHOLDER);
        assert_eq!(
            file["setup"],
            json!({"steps": [{"uses": tool.name()}]}),
            "{}",
            tool.name()
        );
        let mut hosts = tool.hosts().to_vec();
        hosts.sort();
        assert_eq!(file["setup_network"]["hosts"], json!(hosts));
        assert_eq!(file["store"]["lockfiles"], json!([glob]));
        let mut archives = vec![".cache"];
        archives.extend(archive);
        assert_eq!(file["store"]["archive"], json!(archives), "{}", tool.name());
        assert_eq!(file["work_network"], json!({"mode": "off"}));
        assert!(
            file["generated"]["note"]
                .as_str()
                .unwrap()
                .starts_with(&format!("eevee-env wrote this file for {repo}")),
            "{file}"
        );
        // Products read it, the note taken out and saying the file is unchecked.
        let read = world_stores(&world)
            .environment(&repo, &Format::default())
            .unwrap()
            .unwrap();
        assert!(read.generated);
        assert_eq!(read.file.setup.unwrap().tools(), [tool]);
    }
}

fn world_stores(world: &World) -> eevee_env::shared::Stores {
    eevee_env::shared::Stores::new(
        &world.0.join("state"),
        eevee_sandbox::config::Config::load_from(&world.0.join("config/config.toml")).unwrap(),
    )
}

#[test]
fn env_init_takes_an_image_and_never_writes_over_a_file() {
    let world = World::new("again");
    let repo = "example-org/example-repo";
    world.origin(
        repo,
        &["go.mod", "go.sum", "web/bun.lock", "vendor/x/Cargo.lock"],
    );
    let out = world.eevee_env(&[
        "env",
        "init",
        repo,
        "--image",
        "registry.example.com/tools:2",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("Check it,"), "{}", text(&out));
    let file = world.written(repo);
    assert_eq!(file["image"], "registry.example.com/tools:2");
    assert_eq!(
        file["setup"],
        json!({"steps": [{"uses": "bun"}, {"uses": "go"}]})
    );
    // An edit stays: a second init refuses, naming the file.
    let path = world
        .0
        .join("config/environments/example-org/example-repo.json");
    std::fs::write(&path, "{\"image\": \"edited\"}").unwrap();
    let out = world.eevee_env(&["env", "init", repo]);
    assert!(!out.status.success());
    assert!(text(&out).contains("exists already"), "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"image\": \"edited\"}"
    );

    // A repository with no lockfile a step installs from gets no file.
    world.origin("example-org/docs", &["README.md", "examples/app/go.mod"]);
    let out = world.eevee_env(&["env", "init", "example-org/docs"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("found no lockfile"), "{}", text(&out));
    assert!(
        !world
            .0
            .join("config/environments/example-org/docs.json")
            .exists()
    );
}

#[test]
fn a_products_clone_gives_the_starter_as_the_library_call() {
    let world = World::new("library");
    let origin = world.origin("example-org/example-repo", &["svc/go.mod", "web/yarn.lock"]);
    let clone = world.0.join("clone");
    let out = Command::new("git")
        .args(["clone", "-q", "--filter=blob:none", "--no-checkout"])
        .arg(format!("file://{}", origin.display()))
        .arg(&clone)
        .output_locked()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let git = Git::new(&clone);
    let files = starter::default_branch_files(&git).unwrap();
    assert_eq!(files, ["svc/go.mod", "web/yarn.lock"]);
    let made = starter::starter(&files, "i", "example-org/example-repo", "Example Tool");
    assert_eq!(made.tools, [Tool::Yarn, Tool::Go]);
    assert_eq!(made.file.image, "i");
    let path = world.0.join("out/example-repo.json");
    made.write_new(&path).unwrap();
    assert!(
        made.write_new(&path)
            .unwrap_err()
            .contains("exists already")
    );
    let read = eevee_env::shared::read_environment(&path, &Format::default()).unwrap();
    assert!(read.generated);
    assert_eq!(read.file, made.file);
}
