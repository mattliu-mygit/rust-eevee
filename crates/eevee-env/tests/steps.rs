//! Runs steps scripts with stand-in tools on a temporary folder: which projects each step picks,
//! what each install sees, the lines the script prints, and how it ends. The stand-ins record
//! their argv, folder, and variables, and never reach a network.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use eevee_env::{Changes, Context, EnvironmentFile, Format};
use eevee_sandbox::spawn::Spawn;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "eevee-test-env-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path.canonicalize().unwrap())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    write(path, text);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A tool stand-in that appends `name args | folder | NPM_TOKEN OTHER | its npmrc` to the log,
/// then runs extra.
fn stand_in(bin: &Path, name: &str, extra: &str) {
    executable(
        &bin.join(name),
        &format!(
            "#!/bin/sh\n\
             rc=none; [ -n \"${{NPM_CONFIG_USERCONFIG-}}\" ] && rc=$(tr '\\n' ' ' < \"$NPM_CONFIG_USERCONFIG\")\n\
             echo \"{name} $* | $PWD | ${{NPM_TOKEN-unset}} ${{OTHER-unset}} | $rc\" >> \"$LOG\"\n\
             {extra}\n"
        ),
    );
}

struct Ran {
    code: i32,
    out: String,
    log: String,
}

/// The rig: a work folder whose `repo` is the checkout, stand-ins on PATH, and the file.
struct Rig {
    dir: Folder,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let rig = Rig {
            dir: Folder::new(name),
        };
        for tool in ["bun", "npm", "go", "uv", "cargo"] {
            stand_in(&rig.bin(), tool, "");
        }
        std::fs::create_dir_all(rig.dir.0.join("tmp")).unwrap();
        // The system's tools the script and the stand-ins use, and no others, so no real package
        // manager on this machine is found.
        let sys = rig.dir.0.join("sys");
        std::fs::create_dir_all(&sys).unwrap();
        for tool in [
            "bash", "sh", "find", "sed", "sort", "dirname", "mktemp", "timeout", "tr", "cat", "rm",
            "mkdir", "sleep", "cp",
        ] {
            let found = ["/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(tool))
                .find(|path| path.exists());
            if let Some(path) = found {
                std::os::unix::fs::symlink(path, sys.join(tool)).unwrap();
            }
        }
        rig
    }

    fn bin(&self) -> PathBuf {
        self.dir.0.join("bin")
    }

    fn work(&self) -> PathBuf {
        self.dir.0.join("work")
    }

    fn repo(&self, path: &str, text: &str) {
        write(&self.work().join("repo").join(path), text);
    }

    fn run(&self, file: &str, changes: Changes, token: &str) -> Ran {
        self.run_as(file, changes, token, false)
    }

    /// Runs the script as `sh -c SCRIPT`, or from a file when in_file.
    fn run_as(&self, file: &str, changes: Changes, token: &str, in_file: bool) -> Ran {
        let file = EnvironmentFile::parse(file, &Format::default()).unwrap();
        let root = self.work();
        let root = root.to_str().unwrap();
        let cx = Context::new("repo", root)
            .unwrap()
            .changes(changes)
            .secrets(file.secret_names())
            .settings_file(&format!("{root}/.setup/env"))
            .unwrap();
        let script = file.setup.as_ref().unwrap().script(&cx);
        let log = self.dir.0.join("log");
        let _ = std::fs::remove_file(&log);
        let mut sh = Command::new("/bin/sh");
        match in_file {
            true => {
                let path = self.dir.0.join("setup.sh");
                std::fs::write(&path, &script).unwrap();
                sh.arg(path)
            }
            false => sh.arg("-c").arg(&script),
        };
        let out = sh
            .current_dir(root)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin().display(),
                    self.dir.0.join("sys").display()
                ),
            )
            .env("HOME", self.dir.0.join("home"))
            .env("TMPDIR", self.dir.0.join("tmp"))
            .env("LOG", &log)
            .env("NPM_TOKEN", token)
            .env("OTHER", "other-secret-value")
            .output_locked()
            .unwrap();
        Ran {
            code: out.status.code().unwrap_or(-1),
            out: timeless(&String::from_utf8(out.stdout).unwrap()),
            log: std::fs::read_to_string(&log).unwrap_or_default(),
        }
    }
}

/// out with each install's time, `installed in 3 s`, as `installed in N s`.
fn timeless(out: &str) -> String {
    out.lines()
        .map(|line| match line.split_once(": installed in ") {
            Some((head, _)) => format!("{head}: installed in N s\n"),
            None => format!("{line}\n"),
        })
        .collect()
}

const SECRETS: &str = r#""setup_secrets": ["NPM_TOKEN", "OTHER"]"#;

#[test]
fn changed_installs_the_nearest_project_of_each_changed_file_once_with_its_token_alone() {
    let rig = Rig::new("changed");
    rig.repo("web/app/bun.lock", "");
    rig.repo(
        "web/app/.npmrc",
        "@example:registry=https://npm.example.com/team/\n",
    );
    rig.repo("web/lib/bun.lock", "");
    rig.repo("svc/go.mod", "module example.com/svc\n");
    let ran = rig.run(
        &format!(
            r#"{{"image": "i", {SECRETS}, "setup": {{"steps": [{{"uses": "bun", "token": "NPM_TOKEN"}}, {{"uses": "go"}}]}}}}"#
        ),
        Changes::Files(vec![
            "web/app/src/a.ts".into(),
            "web/app/src/deep/b.ts".into(),
            "web/app/bun.lock".into(),
            "svc/cmd/main.go".into(),
            "README.md".into(),
        ]),
        "npm-token-value",
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    let root = rig.work();
    assert_eq!(
        ran.log,
        format!(
            "bun install --frozen-lockfile | {root}/repo/web/app | npm-token-value unset | //npm.example.com/team/:_authToken=${{NPM_TOKEN}} \n\
             go mod download | {root}/repo/svc | unset unset | none\n",
            root = root.display()
        )
    );
    assert_eq!(
        ran.out,
        "setup: bun in web/app: installed in N s\nsetup: go in svc: installed in N s\n"
    );
    // The user config went with the install.
    assert_eq!(std::fs::read_dir(rig.dir.0.join("tmp")).unwrap().count(), 0);
    let settings = std::fs::read_to_string(root.join(".setup/env")).unwrap();
    let root = root.display();
    assert_eq!(
        settings,
        format!(
            "BUN_INSTALL_CACHE_DIR={root}/.cache/bun\nGOMODCACHE={root}/.cache/go-mod\n\
             GOPROXY=file://{root}/.cache/go-mod/cache/download\nGOSUMDB=off\n"
        )
    );
}

#[test]
fn a_token_with_no_registry_in_the_projects_npmrc_goes_to_the_default_registry() {
    let rig = Rig::new("default-registry");
    rig.repo("package-lock.json", "{}");
    write(&rig.dir.0.join("home/.npmrc"), "fund=false\n");
    let ran = rig.run(
        &format!(
            r#"{{"image": "i", {SECRETS}, "setup": {{"steps": [{{"uses": "npm", "where": ["."], "token": "NPM_TOKEN"}}]}}}}"#
        ),
        Changes::Files(vec![]),
        "npm-token-value",
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert!(
        ran.log.ends_with(
            "| npm-token-value unset | fund=false //registry.npmjs.org/:_authToken=${NPM_TOKEN} \n"
        ),
        "{}",
        ran.log
    );
    assert!(
        ran.log
            .starts_with("npm ci --no-audit --no-fund --prefer-offline | ")
    );
    assert_eq!(
        ran.out,
        "setup: npm at the checkout's root: installed in N s\n"
    );
}

#[test]
fn all_and_a_store_build_install_every_project_outside_vendored_and_sample_folders() {
    let rig = Rig::new("all");
    for path in [
        "svc/a/go.mod",
        "svc/b/go.mod",
        "svc/a/vendor/x/go.mod",
        "svc/b/testdata/m/go.mod",
        "node_modules/p/go.mod",
        "skills/review/evals/fixtures/case-1/go.mod",
        "web/__Fixtures__/app/go.mod",
        "Examples/demo/go.mod",
        "svc/a/test-data/go.mod",
        "samples/go.mod",
        "go.mod",
    ] {
        rig.repo(path, "module m\n");
    }
    let file = r#"{"image": "i", "setup": {"steps": [{"uses": "go", "where": "all"}]}}"#;
    let expected = "setup: go at the checkout's root: installed in N s\nsetup: go in svc/a: installed in N s\nsetup: go in svc/b: installed in N s\n";
    let ran = rig.run(file, Changes::Files(vec![]), "");
    assert_eq!((ran.code, ran.out.as_str()), (0, expected));
    let file = r#"{"image": "i", "setup": {"steps": [{"uses": "go"}]}}"#;
    let ran = rig.run(file, Changes::Everything, "");
    assert_eq!((ran.code, ran.out.as_str()), (0, expected));
    let ran = rig.run(file, Changes::Files(vec!["svc/a/x/y.go".into()]), "");
    assert_eq!(ran.out, "setup: go in svc/a: installed in N s\n");
    let ran = rig.run(file, Changes::Files(vec!["docs/x.md".into()]), "");
    assert_eq!(
        ran.out,
        "setup: go at the checkout's root: installed in N s\n"
    );
    // A changed file under a fixture or an example counts as one in the folder above it, whose
    // nearest project is installed, never the sample's.
    let ran = rig.run(
        file,
        Changes::Files(vec![
            "svc/a/test-data/x.go".into(),
            "Examples/demo/main.go".into(),
        ]),
        "",
    );
    assert_eq!(
        ran.out,
        "setup: go at the checkout's root: installed in N s\nsetup: go in svc/a: installed in N s\n"
    );
}

#[test]
fn each_project_says_how_it_went_and_a_failed_install_lets_the_setup_go_on() {
    let rig = Rig::new("lines");
    rig.repo("py/uv.lock", "");
    rig.repo("rs/Cargo.lock", "");
    rig.repo("js/yarn.lock", "");
    rig.repo("js/package-lock.json", "{}");
    stand_in(&rig.bin(), "uv", "exit 3");
    stand_in(&rig.bin(), "cargo", "exec sleep 5");
    let ran = rig.run(
        &format!(
            r#"{{"image": "i", {SECRETS}, "setup": {{"steps": [
                {{"uses": "uv", "where": ["py", "missing"]}},
                {{"uses": "cargo", "where": ["rs"], "timeout": 1}},
                {{"uses": "yarn", "where": ["js"]}},
                {{"uses": "npm", "where": ["js"], "token": "NPM_TOKEN"}},
                {{"run": "echo ran; echo \"$NPM_TOKEN-$OTHER\" >> \"$LOG\""}}]}}}}"#
        ),
        Changes::Files(vec![]),
        "",
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    let timed = rig.dir.0.join("sys/timeout").exists();
    let cargo = match timed {
        true => "setup: cargo in rs: stopped after 1 s, so its dependencies may be missing\n",
        false => "setup: cargo in rs: installed in N s\n",
    };
    assert_eq!(
        ran.out,
        format!(
            "setup: uv in py: failed, exiting 3 (its output is on standard error), so its dependencies may be missing\n\
             setup: uv in missing: skipped, the folder holds no uv.lock\n\
             {cargo}\
             setup: yarn in js: skipped, the image has no yarn\n\
             setup: npm in js: skipped, setup secret NPM_TOKEN is missing\n\
             ran\n"
        )
    );
    assert!(ran.log.ends_with("-other-secret-value\n"), "{}", ran.log);
}

#[test]
fn a_failed_run_step_stops_the_setup_with_its_code() {
    let rig = Rig::new("run");
    rig.repo("go.mod", "module m\n");
    let ran = rig.run(
        r#"{"image": "i", "setup": {"steps": [{"run": "echo first; exit 7"}, {"uses": "go", "where": ["."]}]}}"#,
        Changes::Files(vec![]),
        "",
    );
    assert_eq!(ran.code, 7);
    assert_eq!(
        ran.out,
        "first\nsetup: step 1 (run): failed, exiting 7; the setup stops here\n"
    );
    assert_eq!(ran.log, "");
    let ran = rig.run(
        r#"{"image": "i", "setup": {"steps": [{"run": "echo 'it'\"'\"'s' \"$0\""}, {"uses": "go", "where": ["."]}]}}"#,
        Changes::Files(vec![]),
        "",
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(
        ran.out,
        "it's bash\nsetup: go at the checkout's root: installed in N s\n"
    );
}

#[test]
fn the_offline_settings_reach_the_settings_file_only_after_every_step() {
    let rig = Rig::new("settings");
    rig.repo("go.mod", "module m\n");
    // A run step between installs sees the caches but not the offline settings, which a tool that
    // reads the file during the setup would install from caches still empty; its own line stays.
    let ran = rig.run(
        r#"{"image": "i", "setup": {"steps": [
            {"run": "cat .setup/env; echo FROM_RUN=1 >> .setup/env"},
            {"uses": "go", "where": ["."]}]}}"#,
        Changes::Files(vec![]),
        "",
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    let root = rig.work();
    let root = root.display();
    assert!(
        ran.out
            .starts_with(&format!("GOMODCACHE={root}/.cache/go-mod\n")),
        "{}",
        ran.out
    );
    assert!(!ran.out.contains("GOPROXY"), "{}", ran.out);
    let file = std::fs::read_to_string(rig.work().join(".setup/env")).unwrap();
    assert_eq!(
        file,
        format!(
            "GOMODCACHE={root}/.cache/go-mod\nFROM_RUN=1\nGOPROXY=file://{root}/.cache/go-mod/cache/download\nGOSUMDB=off\n"
        )
    );
}

#[test]
fn a_changed_path_with_odd_characters_stays_one_word() {
    let rig = Rig::new("odd");
    rig.repo("we'b $x/bun.lock", "");
    let ran = rig.run(
        r#"{"image": "i", "setup": {"steps": [{"uses": "bun"}]}}"#,
        Changes::Files(vec!["we'b $x/a b.ts".into(), "$(touch pwned)/x".into()]),
        "",
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.out, "setup: bun in we'b $x: installed in N s\n");
    assert!(!rig.work().join("pwned").exists());
}

#[test]
fn a_change_of_thousands_of_folders_lists_them_once_and_runs() {
    let rig = Rig::new("large");
    rig.repo("web/bun.lock", "");
    rig.repo("svc/go.mod", "module m\n");
    let changed: Vec<String> = (0..4000)
        .map(|n| format!("web/src/a-rather-long-folder-name-for-a-component-{n:05}/index.ts"))
        .collect();
    let ran = rig.run_as(
        r#"{"image": "i", "setup": {"steps": [{"uses": "bun"}, {"uses": "go"}, {"uses": "bun", "where": "changed"}]}}"#,
        Changes::Files(changed),
        "",
        true,
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(
        ran.out,
        "setup: bun in web: installed in N s\n\
         setup: go: no changed file is in a project, a folder holding go.mod\n\
         setup: bun in web: installed in N s\n"
    );
}
