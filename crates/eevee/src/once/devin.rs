//! Devin's print-mode command line (`devin -p`) for a run spec, and the deletion of the run's
//! session once it ends.
//!
//! `devin -p` ignores stdin, and a prompt can pass the argument limit, so every run's prompt is
//! a file (`--prompt-file`) in the run's own folder, outside its workdir, beside the session's
//! export (`--export`, ATIF), which is the run's events ([`crate::streams::devin`]). Every run
//! skips the workspace trust check (`--respect-workspace-trust false`), which print mode can't
//! ask about. Devin prints only its answer; Devin has no flag for an answer file, so a run whose
//! prompt names one says so in [`DevinOptions::answer_file`], and that file's text is its answer.
//! The levels:
//!
//! - `none`: Devin can't turn its tools off, so `none` is four things: a config in the run's
//!   isolated home (`--config`) that denies every tool, turns subagents and the account's
//!   personal plugins off, and rejects any other tool call with a `PreToolUse` hook; Devin's
//!   default mode (`--permission-mode auto`), which runs only reads, all denied; an empty workdir
//!   ([`crate::spec::RunSpec::check`]); and a prompt that opens by saying there are no tools
//!   ([`super::NO_TOOLS`]), since a denied tool request ends the turn with no answer. Only with
//!   `settings: none`.
//! - `read_only`: `accept-edits`, which runs reads and edits in the workdir, which must be empty
//!   and where the run writes its answer file; the user's config without the user's allow rules,
//!   so only [`DevinOptions::allow`] runs anything else (and, with `web`, fetches of any https
//!   URL), and nobody approves the rest.
//! - `auto`: smart mode, where a fast model runs the calls it judges safe, and nobody approves
//!   the rest; the user's config with [`DevinOptions::allow`] added.
//! - `full`: Devin's dangerous mode, which approves every call but those the deny rules name,
//!   with the config `auto` gets; on this machine only with
//!   [`crate::spec::RunSpec::allow_full_locally`], the user's own opt-in. On a provider it is
//!   the command line tool-using calls already run there with (`-p --permission-mode dangerous
//!   --respect-workspace-trust false`), plus eevee's own `--config`, `--prompt-file`, and
//!   `--export`. There, with `settings: none`, a workdir's own `.devin/` loads (its rules,
//!   skills, allow and deny rules, hooks, and MCP servers): its allow rules loosen nothing, as
//!   the run's deny rules still win over them, and its hooks and stdio MCP servers start as
//!   commands the deny rules don't bind, as the repository's own scripts run at `full`.
//! - `ask` needs someone to answer approvals, which a one-shot run hasn't, and is refused.
//!
//! With `settings: user` the config is the user's own `~/.config/devin/config.json` (under the
//! run's `HOME`) with [`DevinOptions::deny`] added to its deny rules, written to the run's
//! folder, since Devin rewrites the file it is given; a user's config that isn't a JSON object
//! is refused rather than dropped. `settings: none` runs in an isolated home holding only
//! Devin's login; above level `none` (only on a provider, whose home is fresh) its config is in
//! that home, holding only the run's rules as `settings: user` adds them to an empty config,
//! with Devin's first-run banner and the account's personal plugins off, and no import of the
//! other tools' config that can start MCP servers or hooks (Claude's, Cursor's, Windsurf's,
//! OpenCode's, Zed's), whose rules and skills (`CLAUDE.md`, `.claude/skills`) go with it;
//! `AGENTS.md` and Copilot's, Codex's, and Kiro's skill folders still load.
//!
//! Devin keeps every session. A run with `keep_session: false` deletes the one its export names
//! once it ends, after a timeout or a cancel too ([`forget_session`]). A run stopped before Devin
//! exported anything has named none: with `settings: none` its sessions are those its isolated
//! home holds, found with `devin list`; with `settings: user` its session is left in the store.
//!
//! eevee doesn't tell Devin the answer schema: the product's prompt must say what to answer.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{CommandLine, NO_TOOLS};
use crate::error::{Error, Kind};
use crate::spec::{DevinOptions, Level, RunSpec, Settings};

/// The prompt file, in the run's folder.
pub(crate) const PROMPT_FILE: &str = "prompt.txt";
/// The session's export, in the run's folder.
pub(crate) const EXPORT_FILE: &str = "export.json";
/// The config of a run with the user's settings, in the run's folder.
pub(crate) const CONFIG_FILE: &str = "devin-config.json";
/// Where level `none`'s config goes in the run's isolated home.
const NONE_CONFIG: &str = ".config/devin/config.json";
/// The user's config, under the user's home.
pub(crate) const USER_CONFIG: &str = ".config/devin/config.json";
/// The variable that moves Devin's session store.
pub(crate) const SESSIONS_DIR: &str = "DEVIN_SESSIONS_DIR";

/// How long `devin rm` and `devin list` may take.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Level `none`'s config: every tool denied, `setup_complete` keeping Devin's first-run banner
/// off stdout, subagents and the account's personal plugins off, and a hook that rejects every
/// tool call the deny rules can't name, such as `skill` or `ask_user_question`.
fn none_config() -> Value {
    json!({
        "version": 1,
        "shell": {"setup_complete": true},
        "subagents_enabled": false,
        "read_config_from": {"cloud": false},
        "permissions": {"deny": ["read", "edit", "grep", "glob", "exec", "Fetch(*)", "mcp__*"]},
        "hooks": {"PreToolUse": [{"matcher": ".*", "hooks": [
            {"type": "command", "command": "echo 'This call has no tools.' >&2; exit 2"},
        ]}]},
    })
}

/// Level `none`'s config file in the run's isolated `home`, as `--config` names it: its path and
/// text.
pub(crate) fn none_home_file(home: &Path) -> Result<(PathBuf, String), Error> {
    Ok((home.join(NONE_CONFIG), json_text(&none_config())?))
}

/// The config file of a level with tools with `settings: none` ([`tools_config`] with the run's
/// rules) in the run's `home`, as `--config` names it: its path and text. Only on a provider.
pub(crate) fn tools_home_file(
    home: &Path,
    spec: &RunSpec,
    options: &DevinOptions,
) -> Result<(PathBuf, String), Error> {
    let config = with_rules(tools_config(), spec, options, &|why| {
        failed(format!("can't write Devin's config: {why}"))
    })?;
    Ok((home.join(NONE_CONFIG), json_text(&config)?))
}

/// The config of a level with tools with `settings: none`, which runs only on a provider: none
/// of the user's rules, `setup_complete` keeping Devin's first-run banner off stdout, the
/// account's personal plugins and MCP servers off (`cloud`), and no import of the tools whose
/// config can start MCP servers or hooks (Claude's `.mcp.json`, `.claude/settings.json`,
/// `.claude/settings.local.json`; Cursor's `.cursor/mcp.json`; Windsurf's; OpenCode's
/// `opencode.json`; Zed's `.zed/settings.json`), which the put workdir may hold and Devin would
/// start under `--respect-workspace-trust false`. That also drops their rules and skills
/// (`CLAUDE.md`, `.claude/skills`, `.cursor/rules`, `.windsurf/rules` and skills). The imports
/// that are only text stay: `AGENTS.md` and the like (`agents_standard`), and the skill folders
/// of Copilot, Codex, and Kiro. The run's rules go in [`with_rules`].
fn tools_config() -> Value {
    json!({
        "version": 1,
        "shell": {"setup_complete": true},
        "read_config_from": {
            "cloud": false,
            "claude": false,
            "cursor": false,
            "windsurf": false,
            "opencode": false,
            "zed": false,
        },
    })
}

/// Refuses what a one-shot Devin run can't do, before anything is written.
pub(crate) fn refuse(spec: &RunSpec) -> Result<(), Error> {
    match spec.profile.level {
        Level::Ask => Err(refused(
            "devin: level ask needs someone to answer approvals, which run_once hasn't; use a \
             session"
                .into(),
        )),
        // Whether full may run here is RunSpec::check's to say.
        Level::None | Level::ReadOnly | Level::Auto | Level::Full => Ok(()),
    }
}

/// Devin's command line for `spec`, starting in `workdir`, with its prompt file and config to
/// write: the prompt in the run's `folder`, the config in `home` with `settings: none`, else in
/// `folder` from the user's config under `user_home`. Its outputs are the export, in `folder`,
/// and the answer file, when the spec names one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &DevinOptions,
    prompt: &str,
    folder: &Path,
    home: &Path,
    workdir: &Path,
    user_home: &Path,
) -> Result<CommandLine, Error> {
    refuse(spec)?;
    let profile = &spec.profile;
    let (config, text) = match (profile.settings, profile.level) {
        (Settings::None, Level::None) => none_home_file(home)?,
        (Settings::None, _) => tools_home_file(home, spec, options)?,
        (Settings::User, _) => {
            let config = user_config(&user_home.join(USER_CONFIG), spec, options)?;
            let mut text = serde_json::to_string_pretty(&config)
                .map_err(|e| failed(format!("can't write Devin's config: {e}")))?;
            text.push('\n');
            (folder.join(CONFIG_FILE), text)
        }
    };
    let prompt_file = folder.join(PROMPT_FILE);
    let files = vec![
        (config.clone(), text.into_bytes()),
        (prompt_file.clone(), prompt_text(spec, prompt).into_bytes()),
    ];

    let mode = match profile.level {
        Level::None => "auto",
        Level::ReadOnly => "accept-edits",
        Level::Auto => "smart",
        Level::Full => "dangerous",
        Level::Ask => unreachable!("refused above"),
    };
    let mut args: Vec<String> = vec!["-p".into()];
    if let Some(model) = model {
        args.push(format!("--model={model}"));
    }
    args.extend([
        "--config".into(),
        config.display().to_string(),
        "--permission-mode".into(),
        mode.into(),
        "--respect-workspace-trust".into(),
        "false".into(),
        "--prompt-file".into(),
        prompt_file.display().to_string(),
        "--export".into(),
        folder.join(EXPORT_FILE).display().to_string(),
    ]);
    if let Some(session) = &spec.resume {
        args.push(format!("--resume={session}"));
    }
    args.extend(options.extra_args_unchecked.iter().cloned());
    let mut env = BTreeMap::new();
    if let Some(dir) = &options.sessions_dir {
        env.insert(SESSIONS_DIR.into(), dir.display().to_string());
    }
    let answer_file = options.answer_file.as_ref().map(|f| workdir.join(f));
    let mut outputs = vec![folder.join(EXPORT_FILE)];
    outputs.extend(answer_file.clone());
    Ok(CommandLine {
        args,
        env,
        answer_file,
        files,
        outputs,
    })
}

/// The prompt file's text: level `none`'s no-tools line, the system prompt when there is one,
/// then the prompt, a blank line apart.
fn prompt_text(spec: &RunSpec, prompt: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if spec.profile.level == Level::None {
        parts.push(NO_TOOLS);
    }
    if let Some(system) = spec.system_prompt.as_deref().filter(|s| !s.is_empty()) {
        parts.push(system);
    }
    parts.push(prompt);
    parts.join("\n\n")
}

/// The user's config at `path` (none when it doesn't exist) with the run's rules: at
/// `read_only` only [`DevinOptions::allow`] allowed (and fetches with `web`), at `auto` and
/// `full` those added to the user's; [`DevinOptions::deny`] added to the user's deny rules.
pub(crate) fn user_config(
    path: &Path,
    spec: &RunSpec,
    options: &DevinOptions,
) -> Result<Value, Error> {
    let unusable = |why: String| {
        refused(format!(
            "devin can't keep the user's settings: {} {why}, so eevee can't add the run's rules \
             to it",
            path.display()
        ))
    };
    let config = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => return Err(unusable("isn't a JSON object".into())),
            Err(e) => return Err(unusable(format!("isn't plain JSON ({e})"))),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(unusable(format!("can't be read ({e})"))),
    };
    with_rules(config, spec, options, &unusable)
}

/// `config` with the run's rules: at `read_only` only [`DevinOptions::allow`] allowed (and
/// fetches with `web`), at `auto` and `full` those added to the config's own;
/// [`DevinOptions::deny`] added to its deny rules. `unusable` says why a config can't take them.
fn with_rules(
    mut config: Value,
    spec: &RunSpec,
    options: &DevinOptions,
    unusable: &dyn Fn(String) -> Error,
) -> Result<Value, Error> {
    let permissions = config
        .as_object_mut()
        .expect("an object")
        .entry("permissions")
        .or_insert_with(|| json!({}));
    if !permissions.is_object() {
        return Err(unusable("has permissions that aren't an object".into()));
    }
    let rules = |key: &str| -> Result<Vec<Value>, Error> {
        match &permissions[key] {
            Value::Null => Ok(Vec::new()),
            Value::Array(rules) => Ok(rules.clone()),
            _ => Err(unusable(format!("has permissions.{key} that isn't a list"))),
        }
    };
    let mut allow = match spec.profile.level {
        // None of the user's allow rules, any of which could approve more than reads.
        Level::ReadOnly => Vec::new(),
        _ => rules("allow")?,
    };
    allow.extend(options.allow.iter().map(|rule| json!(rule)));
    if spec.profile.level == Level::ReadOnly && spec.profile.web {
        allow.push(json!("Fetch(https://*/*)"));
    }
    let mut deny = rules("deny")?;
    deny.extend(options.deny.iter().map(|rule| json!(rule)));
    permissions["allow"] = Value::Array(allow);
    permissions["deny"] = Value::Array(deny);
    Ok(config)
}

/// Deletes the run's session: the one its export names, or, when it exported none (a run
/// stopped mid-turn) and `listed` (the run's isolated home holds no session but its own), each
/// one `devin list` names in its workdir. Runs `devin` (`binary`) with the run's environment,
/// `devin rm` in the run's `folder`; a failed deletion never fails the run.
pub(crate) fn forget_session(
    binary: &Path,
    env: &BTreeMap<String, String>,
    folder: &Path,
    workdir: &Path,
    listed: bool,
) {
    let exported = std::fs::read_to_string(folder.join(EXPORT_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|export| export["session_id"].as_str().map(str::to_string));
    let sessions = match exported {
        Some(session) => vec![session],
        None if listed => listed_sessions(binary, env, workdir),
        None => Vec::new(),
    };
    for session in sessions {
        let _ = quietly(binary, &["rm", &session, "--force"], env, folder);
    }
}

/// The sessions `devin list` names whose working folder is `workdir`.
fn listed_sessions(binary: &Path, env: &BTreeMap<String, String>, workdir: &Path) -> Vec<String> {
    let Some(listed) = quietly(binary, &["list", "--format", "json"], env, workdir) else {
        return Vec::new();
    };
    let folders = [Some(workdir.to_path_buf()), workdir.canonicalize().ok()];
    serde_json::from_str::<Vec<Value>>(&listed)
        .unwrap_or_default()
        .into_iter()
        .filter(|session| {
            session["working_directory"]
                .as_str()
                .is_some_and(|w| folders.iter().flatten().any(|f| Path::new(w) == f))
        })
        .filter_map(|session| session["id"].as_str().map(str::to_string))
        .collect()
}

/// Runs `devin args` in `cwd`, in a process group of its own, for at most
/// [`CLEANUP_TIMEOUT`]; its stdout when it exits 0.
pub(crate) fn quietly(
    binary: &Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Option<String> {
    let mut child = Command::new(binary)
        .args(args)
        .env_clear()
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    // Until it is reaped its id can't be reused, so the signal reaches only its group.
    let pid = child.id();
    let in_time = loop {
        if crate::process::exited(pid) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Whatever it left running goes with it.
    crate::process::kill_tree(pid);
    let status = child.wait().ok().filter(|_| in_time);
    let out = reader.join().unwrap_or_default();
    status.filter(|s| s.success()).map(|_| out)
}

/// The compact JSON of `value`, in its own key order.
fn json_text(value: &Value) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|e| failed(format!("can't write Devin's config: {e}")))
}

fn refused(message: String) -> Error {
    Error::new(Kind::Refused, message)
}

fn failed(message: String) -> Error {
    Error::new(Kind::Failed, message)
}
