//! Runs a steps script with the real tools, in a container, against small projects it makes
//! there: installs with the network, a second run on top (as a setup on an older store runs),
//! and then each project's build or import in a container with no network, reading only the
//! settings file. It reaches package registries, so it is ignored by default; run it with an
//! image that holds bash, git, and the tools:
//!
//! ```bash
//! EEVEE_ENV_LIVE_IMAGE=<image> EEVEE_ENV_LIVE_TOOLS=bun,go,uv \
//!   cargo test -p eevee-env --test live_tools -- --ignored --nocapture
//! ```

use std::path::PathBuf;
use std::process::Command;

use eevee_env::{Changes, Context, EnvironmentFile, Format};
use eevee_sandbox::spawn::Spawn;

/// For each tool: the shell that makes its project in `repo/<folder>` with its lockfile and no
/// installed dependencies, the changed file, and the check that runs offline in the project.
fn project(tool: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match tool {
        "go" => (
            "svc",
            "mkdir -p svc && cd svc && go mod init example.com/svc >/dev/null 2>&1 && \
             printf 'package main\\nimport \"github.com/google/uuid\"\\nfunc main() { println(uuid.NewString()) }\\n' > main.go && \
             GOMODCACHE=/tmp/prep-go go get github.com/google/uuid@v1.6.0 >/dev/null 2>&1",
            "svc/main.go",
            "go build -o /tmp/svc . && /tmp/svc",
        ),
        "uv" => (
            "py",
            "uv init --quiet --no-workspace --vcs none py && cd py && UV_CACHE_DIR=/tmp/prep-uv uv add --quiet six==1.16.0 && rm -rf .venv",
            "py/main.py",
            "uv run python -c 'import six; print(six.__version__)'",
        ),
        "bun" => (
            "web",
            "mkdir -p web && cd web && echo '{\"name\": \"web\", \"dependencies\": {\"is-number\": \"7.0.0\"}}' > package.json && \
             BUN_INSTALL_CACHE_DIR=/tmp/prep-bun bun install >/dev/null 2>&1 && rm -rf node_modules",
            "web/index.js",
            "bun -e 'console.log(require(\"is-number\")(5))'",
        ),
        "npm" => (
            "npmweb",
            "mkdir -p npmweb && cd npmweb && echo '{\"name\": \"npmweb\", \"dependencies\": {\"is-number\": \"7.0.0\"}}' > package.json && \
             npm_config_cache=/tmp/prep-npm npm install --package-lock-only --no-audit --no-fund >/dev/null 2>&1",
            "npmweb/index.js",
            "node -e 'console.log(require(\"is-number\")(5))'",
        ),
        "cargo" => (
            "rs",
            "CARGO_HOME=/tmp/prep-cargo cargo new --quiet --vcs none rs && cd rs && echo 'itoa = \"=1.0.11\"' >> Cargo.toml && \
             printf 'fn main() { println!(\"{}\", itoa::Buffer::new().format(5)); }\\n' > src/main.rs && \
             CARGO_HOME=/tmp/prep-cargo cargo generate-lockfile --quiet",
            "rs/src/main.rs",
            "cargo run --quiet",
        ),
        "pnpm" => (
            "pnpmweb",
            "mkdir -p pnpmweb && cd pnpmweb && echo '{\"name\": \"pnpmweb\", \"dependencies\": {\"is-number\": \"7.0.0\"}}' > package.json && \
             pnpm install --lockfile-only --store-dir /tmp/prep-pnpm >/dev/null 2>&1",
            "pnpmweb/index.js",
            "node -e 'console.log(require(\"is-number\")(5))'",
        ),
        "yarn" => (
            "yarnweb",
            "mkdir -p yarnweb && cd yarnweb && echo '{\"name\": \"yarnweb\", \"dependencies\": {\"is-number\": \"7.0.0\"}}' > package.json && \
             YARN_CACHE_FOLDER=/tmp/prep-yarn yarn install >/dev/null 2>&1 && rm -rf node_modules",
            "yarnweb/index.js",
            "node -e 'console.log(require(\"is-number\")(5))'",
        ),
        "pip" => (
            "pyreq",
            "mkdir -p pyreq && echo 'six==1.16.0' > pyreq/requirements.txt",
            "pyreq/main.py",
            ".venv/bin/python -c 'import six; print(six.__version__)'",
        ),
        other => panic!("no live project for {other}"),
    }
}

fn docker(args: &[&str]) -> (bool, String) {
    let out = Command::new("docker").args(args).output_locked().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
#[ignore = "reaches package registries; set EEVEE_ENV_LIVE_IMAGE and EEVEE_ENV_LIVE_TOOLS"]
fn the_steps_install_with_the_real_tools_and_run_offline_after() {
    let image = std::env::var("EEVEE_ENV_LIVE_IMAGE").expect("EEVEE_ENV_LIVE_IMAGE");
    let tools = std::env::var("EEVEE_ENV_LIVE_TOOLS").expect("EEVEE_ENV_LIVE_TOOLS");
    let tools: Vec<&str> = tools.split(',').collect();
    let dir = std::env::temp_dir().join(format!("eevee-test-env-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("repo")).unwrap();
    let dir: PathBuf = dir.canonicalize().unwrap();
    let _gone = Gone(dir.clone());
    let mount = format!("{}:/workspace", dir.display());
    let run = |network: bool, script: &str| {
        let mut args = vec!["run", "--rm", "-v", &mount, "-w", "/workspace"];
        if !network {
            args.extend(["--network", "none"]);
        }
        args.extend([image.as_str(), "bash", "-c", script]);
        docker(&args)
    };

    let prepare: Vec<String> = tools
        .iter()
        .map(|t| format!("(cd repo && {})", project(t).1))
        .collect();
    let (ok, out) = run(true, &format!("set -e; {}", prepare.join(" && ")));
    assert!(ok, "making the projects failed: {out}");

    let steps: Vec<String> = tools
        .iter()
        .map(|t| format!(r#"{{"uses": "{t}"}}"#))
        .collect();
    let file = EnvironmentFile::parse(
        &format!(
            r#"{{"image": "{image}", "setup": {{"steps": [{}]}}}}"#,
            steps.join(", ")
        ),
        &Format::default(),
    )
    .unwrap();
    let changed: Vec<String> = tools.iter().map(|t| project(t).2.to_string()).collect();
    let cx = Context::new("repo", "/workspace")
        .unwrap()
        .changes(Changes::Files(changed))
        .settings_file("/workspace/.setup-env")
        .unwrap();
    let script = file.setup.as_ref().unwrap().script(&cx);
    std::fs::write(dir.join("setup.sh"), &script).unwrap();

    for round in ["first", "on top"] {
        let (ok, out) = run(
            true,
            "sh -c \"$(cat setup.sh)\" 2>/tmp/err || { cat /tmp/err; exit 1; }",
        );
        println!("--- setup, {round}:\n{out}");
        assert!(ok, "the setup failed: {out}");
        for tool in &tools {
            assert!(
                out.contains(&format!(
                    "setup: {tool} in {}: installed in ",
                    project(tool).0
                )),
                "{tool}, {round}: {out}"
            );
        }
    }

    for tool in &tools {
        let (folder, _, _, check) = project(tool);
        let (ok, out) = run(
            false,
            &format!("set -a; . /workspace/.setup-env; set +a; cd repo/{folder} && {check}"),
        );
        println!("--- {tool} offline: {out}");
        assert!(ok, "{tool} didn't run offline: {out}");
    }
}

/// Removes the folder the container filled, when the test ends, passed or not: Go's module
/// cache is read-only, so it is made writable first.
struct Gone(PathBuf);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .arg("-R")
            .arg("u+w")
            .arg(&self.0)
            .status_locked();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
