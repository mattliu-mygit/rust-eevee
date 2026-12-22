//! A setup: a shell command, or built-in steps the crate turns into one.
//!
//! ```json
//! {"steps": [
//!   {"uses": "bun", "token": "NPM_TOKEN"},
//!   {"uses": "go", "where": ["services/api", "tools"]},
//!   {"uses": "uv", "where": "all", "timeout": 600},
//!   {"run": "make generate"}
//! ]}
//! ```
//!
//! A `uses` step installs one ecosystem's dependencies, `npm`, `pnpm`, `yarn`, `bun`, `go`, `uv`,
//! `pip`, or `cargo`, in each project it picks: a folder of the checkout holding the tool's
//! lockfile ([`Tool::lockfiles`]). `where` picks them:
//!
//! - `"changed"` (the default): for each changed file, the nearest folder at or above it that
//!   holds a lockfile, once each, but none in a skipped folder: a changed file under one counts
//!   as one in the folder above it. A store build, which has no changes, takes every project.
//! - `"all"`: every folder of the checkout holding a lockfile, outside folders that hold no
//!   project of the repository's own ([`skipped_folder`]): vendored or generated ones (`.git`,
//!   `node_modules`, `.venv`, `target`, `vendor`), and test fixtures, test data, and examples
//!   (a name with `fixture` in it, `testdata`, `test-data`, `test_data`, `example`, `examples`,
//!   `sample`, or `samples`, in any case), whose lockfiles are samples.
//! - `["dir", ...]`: these folders, relative to the checkout (`"."` is its root); one holding no
//!   lockfile is skipped, saying so.
//!
//! Each install runs in its project with a time limit (`timeout`, 900 seconds by default), its
//! output on standard error, and one line on standard output saying how it went: `setup: bun in
//! web: installed in 12 s`. A failed install is reported and the setup goes on, so the work can
//! still run without that project's dependencies. Each install is idempotent on top of
//! dependencies already installed, so a setup can run on top of an older store and fetch only the
//! difference. Caches go under the root's `.cache` ([`Tool::caches`]), so the snapshot keeps them,
//! and the script writes the settings later steps need to run offline, such as `GOPROXY` pointing
//! at the module cache, to a settings file ([`Context::settings_file`]).
//!
//! `token` names a setup secret the install needs. The install sees that secret alone of the
//! setup's secrets, and is skipped, saying so, when it is missing. npm, pnpm, Yarn 1, and bun get
//! it as the `_authToken` of each registry the project's `.npmrc` names (the default registry
//! when it names none) through a user config outside the checkout that refers to the variable
//! and holds no value; Yarn 2 and later as `YARN_NPM_AUTH_TOKEN`. The other tools read it under
//! its own name, so name the secret after the variable the tool reads, such as
//! `UV_INDEX_INTERNAL_PASSWORD` or `CARGO_REGISTRIES_INTERNAL_TOKEN`.
//!
//! A `run` step runs its bash where the setup runs, with every setup secret; one that fails stops
//! the setup with its exit code. A string setup is a shell command run as it is.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{Map, Value};

use crate::file::Error;

/// A setup: a shell command, or steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setup {
    Script(String),
    Steps(Vec<Step>),
}

/// One step of a setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Installs one ecosystem's dependencies.
    Uses(Install),
    /// Runs bash where the setup runs, within timeout seconds when given.
    Run {
        script: String,
        timeout: Option<u64>,
    },
}

impl Step {
    /// The setup secret the step takes.
    pub fn token(&self) -> Option<&str> {
        match self {
            Step::Uses(install) => install.token.as_deref(),
            Step::Run { .. } => None,
        }
    }
}

/// A `uses` step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub tool: Tool,
    pub place: Where,
    pub token: Option<String>,
    /// Each project's install's time limit, in seconds.
    pub timeout: u64,
}

/// An install's time limit when its step names none.
pub const INSTALL_TIMEOUT: u64 = 900;

/// The longest time limit a step may name: a day.
const MOST_SECONDS: u64 = 24 * 60 * 60;

/// Which projects a `uses` step installs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Where {
    Changed,
    All,
    Dirs(Vec<String>),
}

/// The ecosystems a `uses` step installs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tool {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Go,
    Uv,
    Pip,
    Cargo,
}

impl Tool {
    pub const ALL: [Tool; 8] = [
        Tool::Npm,
        Tool::Pnpm,
        Tool::Yarn,
        Tool::Bun,
        Tool::Go,
        Tool::Uv,
        Tool::Pip,
        Tool::Cargo,
    ];

    /// Its name in a step's `uses`.
    pub fn name(self) -> &'static str {
        match self {
            Tool::Npm => "npm",
            Tool::Pnpm => "pnpm",
            Tool::Yarn => "yarn",
            Tool::Bun => "bun",
            Tool::Go => "go",
            Tool::Uv => "uv",
            Tool::Pip => "pip",
            Tool::Cargo => "cargo",
        }
    }

    fn named(name: &str) -> Option<Tool> {
        Tool::ALL.into_iter().find(|t| t.name() == name)
    }

    /// The files that make a folder one of its projects.
    pub fn lockfiles(self) -> &'static [&'static str] {
        match self {
            Tool::Npm => &["package-lock.json", "npm-shrinkwrap.json"],
            Tool::Pnpm => &["pnpm-lock.yaml"],
            Tool::Yarn => &["yarn.lock"],
            Tool::Bun => &["bun.lock", "bun.lockb"],
            Tool::Go => &["go.mod"],
            Tool::Uv => &["uv.lock"],
            Tool::Pip => &["requirements.txt"],
            Tool::Cargo => &["Cargo.lock"],
        }
    }

    /// The tool whose project a file of this name marks ([`Tool::lockfiles`]), such as `npm` for
    /// `package-lock.json`.
    pub fn for_lockfile(name: &str) -> Option<Tool> {
        Tool::ALL
            .into_iter()
            .find(|t| t.lockfiles().contains(&name))
    }

    /// The hosts its install reaches on the public registries, for a setup network's allowlist:
    /// a project whose `.npmrc`, index, or proxy names a private registry needs that host too,
    /// and any host it redirects downloads to.
    pub fn hosts(self) -> &'static [&'static str] {
        match self {
            Tool::Npm | Tool::Pnpm | Tool::Bun => &["registry.npmjs.org"],
            Tool::Yarn => &[
                "registry.npmjs.org",
                "registry.yarnpkg.com",
                "repo.yarnpkg.com",
            ],
            Tool::Go => &[
                "proxy.golang.org",
                "sum.golang.org",
                "storage.googleapis.com",
            ],
            Tool::Uv | Tool::Pip => &["pypi.org", "files.pythonhosted.org"],
            Tool::Cargo => &["index.crates.io", "static.crates.io", "crates.io"],
        }
    }

    /// The program it runs, which the image must hold.
    fn program(self) -> &'static str {
        match self {
            Tool::Pip => "python3",
            tool => tool.name(),
        }
    }

    /// The variables that put its caches under root, as (name, folder under root): set while it
    /// installs and for the steps after.
    pub fn caches(self) -> &'static [(&'static str, &'static str)] {
        const COREPACK: (&str, &str) = ("COREPACK_HOME", ".cache/corepack");
        match self {
            Tool::Npm => &[("npm_config_cache", ".cache/npm"), COREPACK],
            Tool::Pnpm => &[
                ("npm_config_store_dir", ".cache/pnpm-store"),
                ("npm_config_cache_dir", ".cache/pnpm"),
                COREPACK,
            ],
            Tool::Yarn => &[
                ("YARN_CACHE_FOLDER", ".cache/yarn"),
                ("YARN_GLOBAL_FOLDER", ".cache/yarn-global"),
                COREPACK,
            ],
            Tool::Bun => &[("BUN_INSTALL_CACHE_DIR", ".cache/bun")],
            Tool::Go => &[("GOMODCACHE", ".cache/go-mod")],
            Tool::Uv => &[
                ("UV_CACHE_DIR", ".cache/uv"),
                ("UV_PYTHON_INSTALL_DIR", ".cache/uv-python"),
            ],
            Tool::Pip => &[("PIP_CACHE_DIR", ".cache/pip")],
            Tool::Cargo => &[("CARGO_HOME", ".cache/cargo")],
        }
    }

    /// The settings the steps after the setup need to use what it installed without a network, as
    /// (name, value), root being where the caches are.
    fn offline(self, root: &str) -> Vec<(String, String)> {
        let pair = |k: &str, v: String| (k.to_string(), v);
        match self {
            Tool::Npm | Tool::Pnpm => vec![pair("npm_config_prefer_offline", "true".into())],
            Tool::Yarn => vec![pair("YARN_ENABLE_OFFLINE_MODE", "1".into())],
            Tool::Bun | Tool::Pip => vec![],
            Tool::Go => vec![
                pair(
                    "GOPROXY",
                    format!("file://{root}/.cache/go-mod/cache/download"),
                ),
                pair("GOSUMDB", "off".into()),
            ],
            Tool::Uv => vec![pair("UV_OFFLINE", "1".into())],
            Tool::Cargo => vec![pair("CARGO_NET_OFFLINE", "true".into())],
        }
    }

    /// The bash function, `ee_<name>`, that installs one project, run in the project's folder
    /// with the time limit as `$1` and the token's variable's name, or nothing, as `$2`.
    fn function(self) -> &'static str {
        match self {
            Tool::Npm => {
                "ee_npm() { ee_npmrc \"$2\" || return; ee_limit \"$1\" npm ci --no-audit --no-fund --prefer-offline; }"
            }
            Tool::Pnpm => {
                "ee_pnpm() { ee_npmrc \"$2\" || return; ee_limit \"$1\" pnpm install --frozen-lockfile --prefer-offline; }"
            }
            Tool::Yarn => {
                r#"ee_yarn() {
  local ee_v
  ee_v=$(yarn --version) || return
  case $ee_v in
    0.* | 1.*)
      ee_npmrc "$2" || return
      ee_limit "$1" yarn install --frozen-lockfile --prefer-offline --non-interactive ;;
    *)
      if [ -n "$2" ]; then export YARN_NPM_AUTH_TOKEN="${!2}"; fi
      ee_limit "$1" yarn install --immutable ;;
  esac
}"#
            }
            Tool::Bun => {
                r#"ee_bun() {
  ee_npmrc "$2" || return
  if [ -n "$2" ]; then
    # bun before 1.4.4 reads a user .npmrc only in $XDG_CONFIG_HOME or $HOME, not where
    # NPM_CONFIG_USERCONFIG says: give it a home of the config's own, with the user's bunfig.
    local ee_bunfig=${XDG_CONFIG_HOME:-$HOME}/.bunfig.toml
    if [ -f "$ee_bunfig" ]; then cp "$ee_bunfig" "$ee_npmrc_dir/.bunfig.toml" || return; fi
    cp "$NPM_CONFIG_USERCONFIG" "$ee_npmrc_dir/.npmrc" || return
    export HOME="$ee_npmrc_dir" XDG_CONFIG_HOME="$ee_npmrc_dir"
  fi
  ee_limit "$1" bun install --frozen-lockfile
}"#
            }
            Tool::Go => "ee_go() { ee_limit \"$1\" go mod download; }",
            Tool::Uv => "ee_uv() { ee_limit \"$1\" uv sync --frozen; }",
            Tool::Pip => {
                r#"ee_pip() {
  if [ ! -x .venv/bin/python ]; then
    if ! python3 -m venv .venv; then
      rm -rf .venv
      echo "python3 -m venv failed; making .venv without pip, for another pip to install into" >&2
      python3 -m venv --without-pip .venv || { rm -rf .venv; return 1; }
    fi
  fi
  if .venv/bin/python -m pip --version >/dev/null 2>&1; then
    ee_limit "$1" .venv/bin/python -m pip install --disable-pip-version-check -r requirements.txt
  elif python3 -m pip --version >/dev/null 2>&1; then
    ee_limit "$1" python3 -m pip --python .venv/bin/python install --disable-pip-version-check -r requirements.txt
  elif command -v uv >/dev/null 2>&1; then
    ee_limit "$1" uv pip install --python .venv/bin/python -r requirements.txt
  else
    echo "neither .venv nor the image has pip, and the image has no uv" >&2
    return 1
  fi
}"#
            }
            Tool::Cargo => "ee_cargo() { ee_limit \"$1\" cargo fetch --locked; }",
        }
    }

    /// Whether it reads registry tokens from an npm user config.
    fn npm_family(self) -> bool {
        matches!(self, Tool::Npm | Tool::Pnpm | Tool::Yarn | Tool::Bun)
    }
}

/// The folders whose lockfiles belong to something vendored or generated, by exact name.
pub const VENDORED: [&str; 5] = [".git", "node_modules", ".venv", "target", "vendor"];
/// The names of folders of test data and examples, in any case, whose lockfiles are samples.
pub const SAMPLES: [&str; 7] = [
    "testdata",
    "test-data",
    "test_data",
    "example",
    "examples",
    "sample",
    "samples",
];
/// A folder whose name holds this, in any case, holds test fixtures (`fixtures`, `__fixtures__`,
/// `test-fixtures`), whose lockfiles are samples.
pub const FIXTURE: &str = "fixture";

/// Whether a folder of this name holds no project of the repository's own, so nothing under it is
/// one: vendored or generated ([`VENDORED`]), or test fixtures, test data, or examples
/// ([`SAMPLES`], [`FIXTURE`]), such as a skill's `evals/fixtures/<case>/uv.lock`. `"all"` and
/// `"changed"` steps install no project under one, a store's lockfile globs match no lockfile
/// under one they don't name ([`stores::Git::lockfiles_at`](crate::stores::Git::lockfiles_at)),
/// and a product that writes a starter file for a repository can leave theirs out.
pub fn skipped_folder(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VENDORED.contains(&name) || SAMPLES.contains(&lower.as_str()) || lower.contains(FIXTURE)
}

/// Whether path, relative to the checkout, is under a [`skipped_folder`]: one of its folders,
/// not its own last name, is one.
pub fn in_skipped_folder(path: &str) -> bool {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir.split('/').any(skipped_folder),
        None => false,
    }
}

/// dir, a folder relative to the checkout (`.` its root), cut above its first skipped folder, so
/// the nearest project of a file in it is never one under a skipped folder.
fn above_skipped(dir: &str) -> String {
    let parts: Vec<&str> = dir.split('/').collect();
    match parts.iter().position(|p| skipped_folder(p)) {
        Some(0) => ".".to_string(),
        Some(n) => parts[..n].join("/"),
        None => dir.to_string(),
    }
}

/// find's test, in `\( ... \)`, for a folder [`skipped_folder`] skips.
fn find_skipped() -> String {
    let mut tests: Vec<String> = VENDORED.iter().map(|n| format!("-name {n}")).collect();
    tests.extend(SAMPLES.iter().map(|n| format!("-iname {n}")));
    tests.push(format!("-iname '*{FIXTURE}*'"));
    tests.join(" -o ")
}

/// Whether path is a plain relative path: parts that aren't empty, `.`, or `..`, with no control
/// characters.
pub(crate) fn plain_relative(path: &str) -> bool {
    !path.starts_with('/')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// What a setup must be, for key.
fn setup_form(key: &str) -> String {
    format!(
        r#"{key} must be a command, a string that isn't empty, or {{"steps": [...]}}, at least one step, each {{"uses": "npm" | "pnpm" | "yarn" | "bun" | "go" | "uv" | "pip" | "cargo", "where": "changed" | "all" | ["dir", ...], "token": "<setup secret>", "timeout": <seconds>}} with uses alone required, or {{"run": "<bash>", "timeout": <seconds>}}, dirs relative to the checkout ("." its root) and timeouts from 1 to 86400"#
    )
}

/// The setup at key.
pub(crate) fn parse_setup(value: &Value, key: &str) -> Result<Setup, Error> {
    let bad = |step: Option<usize>| {
        Error::new(match step {
            Some(n) => format!("{}; step {} isn't", setup_form(key), n + 1),
            None => setup_form(key),
        })
    };
    match value {
        Value::String(s) if !s.trim().is_empty() => Ok(Setup::Script(s.clone())),
        Value::Object(object) if object.len() == 1 => {
            let Some(Value::Array(steps)) = object.get("steps") else {
                return Err(bad(None));
            };
            if steps.is_empty() {
                return Err(bad(None));
            }
            let steps = steps
                .iter()
                .enumerate()
                .map(|(n, step)| step.as_object().and_then(parse_step).ok_or(bad(Some(n))))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Setup::Steps(steps))
        }
        _ => Err(bad(None)),
    }
}

fn parse_step(object: &Map<String, Value>) -> Option<Step> {
    let timeout = match object.get("timeout") {
        None => None,
        Some(v) => Some(v.as_u64().filter(|s| (1..=MOST_SECONDS).contains(s))?),
    };
    if let Some(script) = object.get("run") {
        if !object.keys().all(|k| k == "run" || k == "timeout") {
            return None;
        }
        let script = script.as_str().filter(|s| !s.trim().is_empty())?;
        return Some(Step::Run {
            script: script.to_string(),
            timeout,
        });
    }
    let known = ["uses", "where", "token", "timeout"];
    if !object.keys().all(|k| known.contains(&k.as_str())) {
        return None;
    }
    let tool = Tool::named(object.get("uses")?.as_str()?)?;
    let place = match object.get("where") {
        None => Where::Changed,
        Some(Value::String(s)) if s == "changed" => Where::Changed,
        Some(Value::String(s)) if s == "all" => Where::All,
        Some(Value::Array(dirs)) if !dirs.is_empty() => Where::Dirs(
            dirs.iter()
                .map(|d| {
                    d.as_str()
                        .filter(|d| *d == "." || plain_relative(d))
                        .map(String::from)
                })
                .collect::<Option<Vec<_>>>()?,
        ),
        Some(_) => return None,
    };
    let token = match object.get("token") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|t| crate::secrets::variable_name(t))?
                .to_string(),
        ),
    };
    Some(Step::Uses(Install {
        tool,
        place,
        token,
        timeout: timeout.unwrap_or(INSTALL_TIMEOUT),
    }))
}

/// Which projects a `changed` step installs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Changes {
    /// The files that changed, relative to the checkout: a change's work.
    Files(Vec<String>),
    /// Every project, as `all`: a store build.
    Everything,
}

/// Where a setup's script runs and what it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    checkout: String,
    root: String,
    changes: Changes,
    secrets: Vec<String>,
    settings_file: Option<String>,
}

/// Whether path is safe to write into a script and a settings file unquoted: letters, digits,
/// and `_./+-`, not empty.
fn simple_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b))
}

impl Context {
    /// checkout is the repository's folder, absolute or relative to where the setup runs; root,
    /// absolute, is the folder the snapshot keeps, which caches go under. Both use only letters,
    /// digits, and `_./+-`. Changes start as none, with no secrets and no settings file.
    pub fn new(checkout: &str, root: &str) -> Result<Context, Error> {
        if !simple_path(checkout) || !simple_path(root) || !root.starts_with('/') {
            return Err(Error::new(format!(
                "a setup's checkout ({checkout}) and root ({root}) must use only letters, digits, and _./+-, the root absolute"
            )));
        }
        Ok(Context {
            checkout: checkout.trim_end_matches('/').to_string(),
            root: root.trim_end_matches('/').to_string(),
            changes: Changes::Files(vec![]),
            secrets: vec![],
            settings_file: None,
        })
    }

    /// Which projects `changed` steps install.
    pub fn changes(mut self, changes: Changes) -> Context {
        self.changes = changes;
        self
    }

    /// The names of every setup secret, of which each install sees only its own token.
    pub fn secrets(mut self, names: Vec<String>) -> Context {
        self.secrets = names;
        self
    }

    /// The file, absolute, the script writes the settings later steps need into, as `NAME=value`
    /// lines with nothing to quote: a shell can source it (`set -a; . FILE`), and Go reads it as
    /// a `GOENV` file. The script replaces it each time it runs.
    pub fn settings_file(mut self, path: &str) -> Result<Context, Error> {
        if !simple_path(path) || !path.starts_with('/') {
            return Err(Error::new(format!(
                "a setup's settings file ({path}) must be absolute and use only letters, digits, and _./+-"
            )));
        }
        self.settings_file = Some(path.to_string());
        Ok(self)
    }
}

/// text as one bash word.
pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

impl Setup {
    /// It as the file writes it, with every default spelled out, so two setups that run alike
    /// give the same value: what a store's recipe key hashes (`crate::stores::recipe_key`).
    pub fn to_value(&self) -> Value {
        let steps = match self {
            Setup::Script(script) => return Value::String(script.clone()),
            Setup::Steps(steps) => steps,
        };
        let steps: Vec<Value> = steps
            .iter()
            .map(|step| match step {
                Step::Uses(install) => {
                    let mut object = Map::new();
                    object.insert("uses".into(), install.tool.name().into());
                    object.insert(
                        "where".into(),
                        match &install.place {
                            Where::Changed => "changed".into(),
                            Where::All => "all".into(),
                            Where::Dirs(dirs) => dirs.clone().into(),
                        },
                    );
                    if let Some(token) = &install.token {
                        object.insert("token".into(), token.clone().into());
                    }
                    object.insert("timeout".into(), install.timeout.into());
                    Value::Object(object)
                }
                Step::Run { script, timeout } => {
                    let mut object = Map::new();
                    object.insert("run".into(), script.clone().into());
                    if let Some(timeout) = timeout {
                        object.insert("timeout".into(), (*timeout).into());
                    }
                    Value::Object(object)
                }
            })
            .collect();
        let mut object = Map::new();
        object.insert("steps".into(), steps.into());
        Value::Object(object)
    }

    /// The tools its steps use, once each.
    pub fn tools(&self) -> Vec<Tool> {
        let Setup::Steps(steps) = self else {
            return vec![];
        };
        let tools: BTreeSet<Tool> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Uses(install) => Some(install.tool),
                Step::Run { .. } => None,
            })
            .collect();
        tools.into_iter().collect()
    }

    /// The variables that put its tools' caches under root, which its script sets as it starts.
    pub fn caches(&self, root: &str) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = vec![];
        for tool in self.tools() {
            for (name, folder) in tool.caches() {
                if !pairs.iter().any(|(n, _)| n == name) {
                    pairs.push((name.to_string(), format!("{root}/{folder}")));
                }
            }
        }
        pairs
    }

    /// The settings later steps need, the caches' and the offline ones, which the script writes
    /// to the settings file.
    pub fn settings(&self, root: &str) -> Vec<(String, String)> {
        let mut pairs = self.caches(root);
        for tool in self.tools() {
            for (name, value) in tool.offline(root) {
                if !pairs.iter().any(|(n, _)| *n == name) {
                    pairs.push((name, value));
                }
            }
        }
        pairs
    }

    /// The shell command that runs it: a string setup as it is; steps as a POSIX shell preamble
    /// that exports the caches' variables, so the shell that runs it sees them after, and a bash
    /// script, written to a temporary file, that runs the steps. Its exit status is the bash
    /// script's. It lists each changed folder once, so for a large change it can pass the 128 KiB
    /// one argument may hold on Linux: run it from a file or standard input (`sh -s`), or `eval`
    /// it, rather than passing it as `sh -c`'s argument.
    pub fn script(&self, cx: &Context) -> String {
        let steps = match self {
            Setup::Script(script) => return script.clone(),
            Setup::Steps(steps) => steps,
        };
        let mut outer = String::from(
            "# The environment file's setup steps, as eevee-env wrote them: one line per project on\n\
             # standard output, the installs' own output on standard error.\n",
        );
        let caches = self.caches(&cx.root);
        if !caches.is_empty() {
            let assigned: Vec<String> = caches
                .iter()
                .map(|(name, value)| format!("{name}={}", quote(value)))
                .collect();
            let _ = writeln!(outer, "export {}", assigned.join(" "));
        }
        // The body goes to bash in a file, not as an argument: it lists every changed folder,
        // which for a large change passes the 128 KiB an argument may hold.
        let body = self.body(steps, cx);
        let mut end = String::from("EEVEE_ENV_SETUP");
        while body.lines().any(|line| line == end) {
            end.push('_');
        }
        let _ = write!(
            outer,
            "ee_setup=$(mktemp \"${{TMPDIR:-/tmp}}/eevee-env-setup.XXXXXX\") &&\n\
             cat > \"$ee_setup\" <<'{end}' &&\n{body}{end}\n\
             bash \"$ee_setup\"\n\
             ee_status=$?\n\
             rm -f \"$ee_setup\"\n\
             unset ee_setup\n\
             (exit \"$ee_status\")\n"
        );
        outer
    }

    fn body(&self, steps: &[Step], cx: &Context) -> String {
        let mut s = String::from("set -uo pipefail\n");
        let _ = writeln!(s, "ee_checkout={}", quote(&cx.checkout));
        let secrets: Vec<String> = cx.secrets.iter().map(|n| quote(n)).collect();
        let _ = writeln!(s, "ee_secrets=({})", secrets.join(" "));
        s.push_str(&PRELUDE.replace("@SKIPPED@", &find_skipped()));
        let tools = self.tools();
        if tools.iter().any(|t| t.npm_family()) {
            s.push_str(NPMRC);
        }
        for tool in &tools {
            s.push_str(tool.function());
            s.push('\n');
        }
        // The caches' locations go in the settings file first, and the offline settings only after
        // every step: a tool that reads the file while the setup runs, as an image's wrapper may,
        // would otherwise install offline from caches that are still empty. A run step may add
        // lines of its own in between.
        let caches = self.caches(&cx.root);
        let offline: Vec<(String, String)> = self
            .settings(&cx.root)
            .into_iter()
            .filter(|pair| !caches.contains(pair))
            .collect();
        let lines = |pairs: &[(String, String)]| -> Vec<String> {
            pairs
                .iter()
                .map(|(name, value)| quote(&format!("{name}={value}")))
                .collect()
        };
        if let Some(file) = &cx.settings_file {
            let _ = writeln!(s, "mkdir -p {}", quote(parent(file)));
            match lines(&caches) {
                l if l.is_empty() => {
                    let _ = writeln!(s, ": > {}", quote(file));
                }
                l => {
                    let _ = writeln!(s, "printf '%s\\n' {} > {}", l.join(" "), quote(file));
                }
            }
        }
        let changed: BTreeSet<String> = match &cx.changes {
            Changes::Everything => BTreeSet::new(),
            Changes::Files(files) => files
                .iter()
                .filter(|f| plain_relative(f))
                .map(|f| match f.rsplit_once('/') {
                    Some((dir, _)) => above_skipped(dir),
                    None => ".".to_string(),
                })
                .collect(),
        };
        let changed: Vec<String> = changed.iter().map(|d| quote(d)).collect();
        let _ = writeln!(s, "ee_changed=({})", changed.join(" "));
        for (n, step) in steps.iter().enumerate() {
            let n = n + 1;
            match step {
                Step::Run { script, timeout } => {
                    let _ = writeln!(s, "# Step {n}: run");
                    let timeout = timeout.map(|t| t.to_string()).unwrap_or_default();
                    let _ = writeln!(s, "ee_run {n} {} {}", quote(&timeout), quote(script));
                }
                Step::Uses(install) => {
                    let tool = install.tool;
                    let lockfiles = tool.lockfiles().join(" ");
                    let _ = writeln!(s, "# Step {n}: {}", tool.name());
                    let (projects, none) = match (&install.place, &cx.changes) {
                        (Where::All, _) | (Where::Changed, Changes::Everything) => (
                            format!("\"$(ee_all {})\"", quote(&lockfiles)),
                            format!("no folder holds {}", tool.lockfiles().join(" or ")),
                        ),
                        (Where::Changed, Changes::Files(_)) => (
                            format!(
                                "\"$(ee_nearest {} ${{ee_changed[@]+\"${{ee_changed[@]}}\"}})\"",
                                quote(&lockfiles)
                            ),
                            format!(
                                "no changed file is in a project, a folder holding {}",
                                tool.lockfiles().join(" or ")
                            ),
                        ),
                        (Where::Dirs(dirs), _) => {
                            let dirs: Vec<String> = dirs.iter().map(|d| quote(d)).collect();
                            (
                                format!("\"$(printf '%s\\n' {})\"", dirs.join(" ")),
                                String::new(),
                            )
                        }
                    };
                    let _ = writeln!(
                        s,
                        "ee_each {} {} {} {} {} {projects} {}",
                        tool.name(),
                        install.timeout,
                        quote(install.token.as_deref().unwrap_or("")),
                        tool.program(),
                        quote(&lockfiles),
                        quote(&none),
                    );
                }
            }
        }
        if let Some(file) = &cx.settings_file
            && !offline.is_empty()
        {
            // A file it can't write leaves later steps to reach the network, as one it couldn't
            // make as it started does: said, not a failed setup.
            let _ = writeln!(
                s,
                "printf '%s\\n' {} >> {} || ee_note {}",
                lines(&offline).join(" "),
                quote(file),
                quote(&format!(
                    "couldn't write the offline settings to {file}, so later steps reach the network for what the setup installed"
                ))
            );
        }
        s
    }
}

/// path's folder.
fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((dir, _)) => dir,
        None => ".",
    }
}

/// The functions every steps script defines. ee_each TOOL SECONDS TOKEN PROGRAM LOCKFILES
/// PROJECTS NONE installs each project of the newline-separated list, saying NONE when there is
/// none; ee_install installs one; ee_nearest and ee_all list projects; ee_run runs a run step.
/// Written for bash 3.2 and later.
const PRELUDE: &str = r#"ee_note() { printf 'setup: %s\n' "$*"; }
ee_limit() {
  local ee_seconds=$1
  shift
  if command -v timeout >/dev/null 2>&1; then timeout -k 10 "$ee_seconds" "$@"; else "$@"; fi
}
ee_nearest() {
  local ee_files=$1 ee_out= ee_d ee_f
  shift
  for ee_d in "$@"; do
    while :; do
      for ee_f in $ee_files; do
        if [ -f "$ee_checkout/$ee_d/$ee_f" ]; then
          case $'\n'"$ee_out" in
            *$'\n'"$ee_d"$'\n'*) ;;
            *) ee_out="$ee_out$ee_d"$'\n' ;;
          esac
          break 2
        fi
      done
      [ "$ee_d" = . ] && break
      case $ee_d in
        */*) ee_d=${ee_d%/*} ;;
        *) ee_d=. ;;
      esac
    done
  done
  printf '%s' "$ee_out"
}
ee_all() {
  local ee_names=() ee_f ee_p
  for ee_f in $1; do ee_names+=(-o -name "$ee_f"); done
  find "$ee_checkout" -mindepth 1 \( @SKIPPED@ \) -prune \
    -o -type f \( "${ee_names[@]:1}" \) -print 2>/dev/null |
    while IFS= read -r ee_p; do
      ee_p=${ee_p#"$ee_checkout"}
      ee_p=${ee_p#/}
      dirname "$ee_p"
    done | LC_ALL=C sort -u
}
ee_install() {
  local ee_tool=$1 ee_dir=$2 ee_seconds=$3 ee_token=$4 ee_program=$5 ee_where ee_f ee_found= ee_status ee_started
  if [ "$ee_dir" = . ]; then ee_where="at the checkout's root"; else ee_where="in $ee_dir"; fi
  for ee_f in $6; do
    if [ -f "$ee_checkout/$ee_dir/$ee_f" ]; then ee_found=1; fi
  done
  if [ -z "$ee_found" ]; then
    ee_note "$ee_tool $ee_where: skipped, the folder holds no ${6// / or }"
    return 0
  fi
  if ! command -v "$ee_program" >/dev/null 2>&1; then
    ee_note "$ee_tool $ee_where: skipped, the image has no $ee_program"
    return 0
  fi
  if [ -n "$ee_token" ] && [ -z "${!ee_token:-}" ]; then
    ee_note "$ee_tool $ee_where: skipped, setup secret $ee_token is missing"
    return 0
  fi
  ee_started=$SECONDS
  (
    cd "$ee_checkout/$ee_dir" || exit 1
    for ee_s in ${ee_secrets[@]+"${ee_secrets[@]}"}; do
      if [ "$ee_s" != "$ee_token" ]; then unset "$ee_s" 2>/dev/null; fi
    done
    "ee_$ee_tool" "$ee_seconds" "$ee_token"
  ) </dev/null >&2
  ee_status=$?
  case $ee_status in
    0) ee_note "$ee_tool $ee_where: installed in $((SECONDS - ee_started)) s" ;;
    124 | 137) ee_note "$ee_tool $ee_where: stopped after $ee_seconds s, so its dependencies may be missing" ;;
    *) ee_note "$ee_tool $ee_where: failed, exiting $ee_status (its output is on standard error), so its dependencies may be missing" ;;
  esac
  return 0
}
ee_each() {
  local ee_dir ee_any=
  while IFS= read -r ee_dir; do
    [ -n "$ee_dir" ] || continue
    ee_any=1
    ee_install "$1" "$ee_dir" "$2" "$3" "$4" "$5"
  done <<EE_PROJECTS
$6
EE_PROJECTS
  if [ -z "$ee_any" ]; then ee_note "$1: $7"; fi
}
ee_run() {
  local ee_status
  if [ -n "$2" ]; then ee_limit "$2" bash -c "$3" </dev/null; else bash -c "$3" </dev/null; fi
  ee_status=$?
  if [ "$ee_status" -ne 0 ]; then
    if [ -n "$2" ] && { [ "$ee_status" = 124 ] || [ "$ee_status" = 137 ]; }; then
      ee_note "step $1 (run): stopped after $2 s; the setup stops here"
    else
      ee_note "step $1 (run): failed, exiting $ee_status; the setup stops here"
    fi
    exit "$ee_status"
  fi
}
"#;

/// ee_npmrc TOKEN, run in a project's folder in the install's subshell: when TOKEN names a
/// variable, points npm, pnpm, Yarn 1, and bun at a user config outside the checkout that keeps
/// the user's own and adds `//<registry>/:_authToken=${TOKEN}` for each registry the project's
/// `.npmrc` names, or the default registry when it names none. The config holds the variable's
/// name, never its value, and goes when the subshell ends.
const NPMRC: &str = r#"ee_npmrc() {
  [ -n "$1" ] || return 0
  local ee_rc ee_own ee_registries ee_r
  # Not local: the trap runs as the install's subshell ends, after this function returned.
  ee_npmrc_dir=$(mktemp -d "${TMPDIR:-/tmp}/eevee-env.XXXXXX") || return
  trap 'rm -rf "$ee_npmrc_dir"' EXIT
  ee_rc="$ee_npmrc_dir/npmrc"
  ee_own=${NPM_CONFIG_USERCONFIG:-${npm_config_userconfig:-$HOME/.npmrc}}
  if [ -f "$ee_own" ]; then cat "$ee_own" > "$ee_rc"; else : > "$ee_rc"; fi
  ee_registries=$(sed -n -E 's/^[[:space:]]*(@[^:=[:space:]]+:)?registry[[:space:]]*=[[:space:]]*([^[:space:];#]+).*/\2/p' .npmrc 2>/dev/null)
  if [ -z "$ee_registries" ]; then
    ee_registries=${npm_config_registry:-${NPM_CONFIG_REGISTRY:-https://registry.npmjs.org/}}
  fi
  while IFS= read -r ee_r; do
    [ -n "$ee_r" ] || continue
    ee_r=${ee_r#*:}
    ee_r=${ee_r%/}
    printf '%s/:_authToken=${%s}\n' "$ee_r" "$1" >> "$ee_rc"
  done <<EE_REGISTRIES
$ee_registries
EE_REGISTRIES
  unset npm_config_userconfig
  export NPM_CONFIG_USERCONFIG="$ee_rc"
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skipped_folder_is_vendored_or_holds_fixtures_test_data_or_examples() {
        for name in [
            ".git",
            "node_modules",
            ".venv",
            "target",
            "vendor",
            "testdata",
            "Test_Data",
            "test-data",
            "example",
            "Examples",
            "sample",
            "SAMPLES",
            "fixtures",
            "__fixtures__",
            "test-Fixtures",
        ] {
            assert!(skipped_folder(name), "{name}");
        }
        for name in ["src", "web", "exampled", "Vendor", "tests", "data", "docs"] {
            assert!(!skipped_folder(name), "{name}");
        }
        assert!(in_skipped_folder("evals/fixtures/case-1/uv.lock"));
        assert!(!in_skipped_folder("examples"));
        assert!(!in_skipped_folder("web/bun.lock"));
        assert_eq!(above_skipped("svc/a/test-data/m"), "svc/a");
        assert_eq!(above_skipped("Examples/demo"), ".");
        assert_eq!(above_skipped("svc/a"), "svc/a");
    }

    fn steps(json: &str) -> Setup {
        parse_setup(&serde_json::from_str(json).unwrap(), "setup").unwrap()
    }

    #[test]
    fn each_lockfile_names_its_tool_and_each_tool_its_registry_hosts() {
        assert_eq!(Tool::for_lockfile("bun.lockb"), Some(Tool::Bun));
        assert_eq!(Tool::for_lockfile("go.mod"), Some(Tool::Go));
        assert_eq!(Tool::for_lockfile("go.sum"), None);
        assert_eq!(Tool::for_lockfile("Cargo.lock"), Some(Tool::Cargo));
        for tool in Tool::ALL {
            assert!(!tool.hosts().is_empty(), "{}", tool.name());
            for name in tool.lockfiles() {
                assert_eq!(Tool::for_lockfile(name), Some(tool));
            }
        }
    }

    #[test]
    fn steps_parse_with_their_defaults() {
        let setup = steps(
            r#"{"steps": [{"uses": "bun"}, {"uses": "go", "where": "all", "token": "T", "timeout": 60},
                {"uses": "uv", "where": [".", "py/app"]}, {"run": "make", "timeout": 5}]}"#,
        );
        assert_eq!(
            setup,
            Setup::Steps(vec![
                Step::Uses(Install {
                    tool: Tool::Bun,
                    place: Where::Changed,
                    token: None,
                    timeout: 900
                }),
                Step::Uses(Install {
                    tool: Tool::Go,
                    place: Where::All,
                    token: Some("T".into()),
                    timeout: 60
                }),
                Step::Uses(Install {
                    tool: Tool::Uv,
                    place: Where::Dirs(vec![".".into(), "py/app".into()]),
                    token: None,
                    timeout: 900
                }),
                Step::Run {
                    script: "make".into(),
                    timeout: Some(5)
                },
            ])
        );
        assert_eq!(setup.tools(), [Tool::Bun, Tool::Go, Tool::Uv]);
        assert_eq!(steps(r#""make deps""#), Setup::Script("make deps".into()));
    }

    #[test]
    fn a_step_not_as_the_docs_say_is_refused() {
        for (setup, step) in [
            (r#"{"steps": []}"#, None),
            (r#"{"steps": "x"}"#, None),
            (r#"{"steps": [{"uses": "npm"}], "other": 1}"#, None),
            (r#""""#, None),
            (r#"1"#, None),
            (r#"{"steps": [{"uses": "maven"}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "where": "some"}]}"#, Some(1)),
            (
                r#"{"steps": [{"uses": "npm"}, {"uses": "npm", "where": []}]}"#,
                Some(2),
            ),
            (
                r#"{"steps": [{"uses": "npm", "where": ["../x"]}]}"#,
                Some(1),
            ),
            (r#"{"steps": [{"uses": "npm", "where": ["/x"]}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "where": ["a/"]}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "token": "A-B"}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "timeout": 0}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "timeout": 86401}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "run": "x"}]}"#, Some(1)),
            (r#"{"steps": [{"run": ""}]}"#, Some(1)),
            (r#"{"steps": [{"run": "x", "token": "T"}]}"#, Some(1)),
            (r#"{"steps": [{"uses": "npm", "env": {}}]}"#, Some(1)),
            (r#"{"steps": ["npm ci"]}"#, Some(1)),
        ] {
            let e = parse_setup(&serde_json::from_str(setup).unwrap(), "setup").unwrap_err();
            assert!(
                e.message.starts_with("setup must be a command"),
                "{setup}: {e}"
            );
            match step {
                Some(n) => assert!(e.message.ends_with(&format!("; step {n} isn't")), "{e}"),
                None => assert!(!e.message.contains("; step"), "{e}"),
            }
        }
    }

    #[test]
    fn a_string_setup_passes_through_unchanged() {
        let cx = Context::new("repo", "/work").unwrap();
        assert_eq!(
            steps(r#""make deps && echo 'x'""#).script(&cx),
            "make deps && echo 'x'"
        );
    }

    #[test]
    fn a_context_refuses_paths_a_script_would_have_to_quote() {
        assert!(Context::new("repo dir", "/work").is_err());
        assert!(Context::new("repo", "work").is_err());
        assert!(Context::new("repo", "/wo$rk").is_err());
        assert!(
            Context::new("repo", "/work")
                .unwrap()
                .settings_file("rel")
                .is_err()
        );
        assert!(Context::new("/abs/repo/", "/work/").is_ok());
    }

    #[test]
    fn a_steps_script_exports_caches_and_writes_offline_settings() {
        let setup = steps(
            r#"{"steps": [{"uses": "go"}, {"uses": "cargo"}, {"uses": "npm"}, {"uses": "pnpm"}]}"#,
        );
        let cx = Context::new("repo", "/work")
            .unwrap()
            .settings_file("/work/.setup/env")
            .unwrap();
        let script = setup.script(&cx);
        let first = script.lines().find(|l| l.starts_with("export ")).unwrap();
        assert_eq!(
            first,
            "export npm_config_cache='/work/.cache/npm' COREPACK_HOME='/work/.cache/corepack' \
             npm_config_store_dir='/work/.cache/pnpm-store' npm_config_cache_dir='/work/.cache/pnpm' \
             GOMODCACHE='/work/.cache/go-mod' CARGO_HOME='/work/.cache/cargo'"
        );
        let start = "cat > \"$ee_setup\" <<'EEVEE_ENV_SETUP' &&\nset -uo pipefail\n";
        assert!(script.contains(start), "{script}");
        let end = "\nEEVEE_ENV_SETUP\nbash \"$ee_setup\"\nee_status=$?\nrm -f \"$ee_setup\"\n\
                   unset ee_setup\n(exit \"$ee_status\")\n";
        assert!(script.ends_with(end), "{script}");
        assert_eq!(
            setup.settings("/work")[6..],
            [
                ("npm_config_prefer_offline".to_string(), "true".to_string()),
                (
                    "GOPROXY".into(),
                    "file:///work/.cache/go-mod/cache/download".into()
                ),
                ("GOSUMDB".into(), "off".into()),
                ("CARGO_NET_OFFLINE".into(), "true".into()),
            ]
        );
        let body = &script[script.find(start).unwrap()..];
        assert!(
            body.contains("printf '%s\\n' 'npm_config_cache=/work/.cache/npm'"),
            "{body}"
        );
        assert!(body.contains("> '/work/.setup/env'"), "{body}");
        for tool in [
            "ee_go()",
            "ee_cargo()",
            "ee_npm()",
            "ee_pnpm()",
            "ee_npmrc()",
        ] {
            assert!(body.contains(tool), "{tool}");
        }
        assert!(!body.contains("ee_uv()") && !body.contains("ee_bun()"));
    }

    #[test]
    fn the_body_ends_at_a_line_no_run_step_holds() {
        let setup = steps(r#"{"steps": [{"run": "cat <<X\nEEVEE_ENV_SETUP\nX"}]}"#);
        let script = setup.script(&Context::new("repo", "/work").unwrap());
        assert!(script.contains("<<'EEVEE_ENV_SETUP_' &&\n"), "{script}");
        assert!(script.contains("\nEEVEE_ENV_SETUP_\nbash "), "{script}");
    }

    #[test]
    fn changed_steps_look_up_from_each_changed_folder_once() {
        let setup = steps(r#"{"steps": [{"uses": "bun", "token": "NPM_TOKEN"}, {"uses": "go"}]}"#);
        let cx = Context::new("repo", "/work")
            .unwrap()
            .secrets(vec!["NPM_TOKEN".into(), "OTHER".into()])
            .changes(Changes::Files(vec![
                "web/app/src/a.ts".into(),
                "web/app/src/b.ts".into(),
                "README.md".into(),
                "../outside".into(),
            ]));
        let body = setup.script(&cx);
        assert!(body.contains("ee_secrets=('NPM_TOKEN' 'OTHER')"), "{body}");
        assert_eq!(body.matches("ee_changed=(").count(), 1, "{body}");
        assert!(
            body.contains("\nee_changed=('.' 'web/app/src')\n"),
            "{body}"
        );
        let nearest = r#""$(ee_nearest 'bun.lock bun.lockb' ${ee_changed[@]+"${ee_changed[@]}"})""#;
        assert!(
            body.contains(&format!(
                "ee_each bun 900 'NPM_TOKEN' bun 'bun.lock bun.lockb' {nearest}"
            )),
            "{body}"
        );
        assert!(!body.contains("outside"));
        let all = setup.script(&cx.clone().changes(Changes::Everything));
        assert!(all.contains(r#""$(ee_all 'bun.lock bun.lockb')""#), "{all}");
        let none = setup.script(&cx.changes(Changes::Files(vec![])));
        assert!(none.contains("\nee_changed=()\n"), "{none}");
    }
}
