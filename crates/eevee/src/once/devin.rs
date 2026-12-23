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
//! run's `HOME`) with [`DevinOptions::deny`] and [`DevinOptions::reject`] added to its deny rules,
//! and with `reject`'s hook added to its `PreToolUse` hooks, written to the run's folder, since
//! Devin rewrites the file it is given. The hook is `exec perl '<folder>/devin-reject.pl'`:
//! the file ([`reject_file`]), beside the config wherever it goes, holds the rules and
//! [`REJECT_SCRIPT`], so the command Devin shows when the hook rejects a call is short; a user's config that isn't a JSON object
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
use eevee_sandbox::spawn::Spawn;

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

/// The hook script of [`DevinOptions::reject`]: the tool call's JSON on stdin and the rules as
/// arguments; it exits 2, naming the rule, for a call a rule names, and 0 for any other.
pub(crate) const REJECT_SCRIPT: &str = include_str!("devin_reject.pl");
/// The file [`DevinOptions::reject`]'s hook runs, beside the config that names it.
const REJECT_FILE: &str = "devin-reject.pl";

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
    let path = home.join(NONE_CONFIG);
    let config = with_rules(tools_config(), spec, options, &path, &|why| {
        failed(format!("can't write Devin's config: {why}"))
    })?;
    Ok((path, json_text(&config)?))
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
            let path = folder.join(CONFIG_FILE);
            let config = user_config(&user_home.join(USER_CONFIG), &path, spec, options)?;
            let mut text = serde_json::to_string_pretty(&config)
                .map_err(|e| failed(format!("can't write Devin's config: {e}")))?;
            text.push('\n');
            (path, text)
        }
    };
    let prompt_file = folder.join(PROMPT_FILE);
    let mut files = vec![
        (config.clone(), text.into_bytes()),
        (prompt_file.clone(), prompt_text(spec, prompt).into_bytes()),
    ];
    files.extend(reject_file(&config, &options.reject).map(|(path, text)| (path, text.into())));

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

/// The user's config at `path` (none when it doesn't exist) with the run's rules, to be written
/// at `written`: at `read_only` only [`DevinOptions::allow`] allowed (and fetches with `web`), at
/// `auto` and `full` those added to the user's; [`DevinOptions::deny`] and
/// [`DevinOptions::reject`] added to the user's deny rules, and `reject`'s hook to its hooks, which
/// runs the [`reject_file`] beside `written`.
pub(crate) fn user_config(
    path: &Path,
    written: &Path,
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
    with_rules(config, spec, options, written, &unusable)
}

/// `config`, to be written at `written`, with the run's rules: at `read_only` only
/// [`DevinOptions::allow`] allowed (and fetches with `web`), at `auto` and `full` those added to
/// the config's own; [`DevinOptions::deny`] and [`DevinOptions::reject`] added to its deny rules,
/// and `reject`'s hook, which runs the [`reject_file`] beside `written`, to its `PreToolUse`
/// hooks. `unusable` says why a config can't take them.
fn with_rules(
    mut config: Value,
    spec: &RunSpec,
    options: &DevinOptions,
    written: &Path,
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
    let hook = written.with_file_name(REJECT_FILE);
    add_reject(&mut config, &options.reject, Some(&hook), unusable)?;
    Ok(config)
}

/// Adds [`DevinOptions::reject`]'s `rules` to the JSON object `config`: to its deny rules, and
/// their hook to its `PreToolUse` hooks, which runs the [`reject_file`] at `hook`, else the
/// script and the rules all in its command. Devin runs hooks first, so the hook rejects their
/// calls and the turn goes on; as deny rules they still stop a call the hook lets through, such
/// as every call when `perl` can't run it. `unusable` says why a config can't take them.
pub(crate) fn add_reject(
    config: &mut Value,
    rules: &[String],
    hook: Option<&Path>,
    unusable: &dyn Fn(String) -> Error,
) -> Result<(), Error> {
    if rules.is_empty() {
        return Ok(());
    }
    let Some(object) = config.as_object_mut() else {
        return Err(unusable("isn't a JSON object".into()));
    };
    let Some(permissions) = (object.entry("permissions"))
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return Err(unusable("has permissions that aren't an object".into()));
    };
    let Some(deny) = (permissions.entry("deny"))
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return Err(unusable("has permissions.deny that isn't a list".into()));
    };
    deny.extend(rules.iter().map(|rule| json!(rule)));
    let Some(hooks) = (object.entry("hooks"))
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return Err(unusable("has hooks that aren't an object".into()));
    };
    let Some(pre) = (hooks.entry("PreToolUse"))
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return Err(unusable("has hooks.PreToolUse that isn't a list".into()));
    };
    pre.push(reject_hook(rules, hook));
    Ok(())
}

/// The `PreToolUse` hook that rejects the calls [`DevinOptions::reject`]'s `rules` name: `perl`
/// running the [`reject_file`] at `hook`, else Perl's [`REJECT_SCRIPT`] with the rules as its
/// arguments, all in the command, for a config eevee doesn't write (`add_devin_reject`). Devin
/// shows the command in its notice when the hook rejects a call, which the agent's chat may
/// show, so eevee's own configs name a file.
fn reject_hook(rules: &[String], hook: Option<&Path>) -> Value {
    let command = match hook {
        Some(file) => format!("exec perl {}", sh_quote(&file.display().to_string())),
        None => {
            let mut command = format!("exec perl -e {} --", sh_quote(REJECT_SCRIPT));
            for rule in rules {
                command.push(' ');
                command.push_str(&sh_quote(rule));
            }
            command
        }
    };
    json!({"matcher": "", "hooks": [{"type": "command", "command": command}]})
}

/// The file the hook of [`DevinOptions::reject`]'s `rules` runs, beside the Devin config at
/// `config`: its path, and [`REJECT_SCRIPT`] after a line that gives it the rules as its
/// arguments. None without rules.
pub(crate) fn reject_file(config: &Path, rules: &[String]) -> Option<(PathBuf, String)> {
    if rules.is_empty() {
        return None;
    }
    // In Perl's single quotes only `\` and `'` need a backslash.
    let quoted: Vec<String> = (rules.iter())
        .map(|rule| format!("'{}'", rule.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    let text = format!(
        "# The rules of a Devin run's reject hook, written by eevee, then the hook.\n\
         @ARGV = ({});\n{REJECT_SCRIPT}",
        quoted.join(", ")
    );
    Some((config.with_file_name(REJECT_FILE), text))
}

/// `text` as one word of `sh`.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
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
        .spawn_locked()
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

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use serde_json::json;

    use super::REJECT_SCRIPT;
    use eevee_sandbox::spawn::Spawn;

    /// A folder of this test's own, removed when it is dropped.
    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let path =
                std::env::temp_dir().join(format!("eevee-reject-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The hook's exit code and stderr for the tool call `call` under `rules`, run in `cwd` with
    /// `home` as `HOME`.
    fn hook(rules: &[&str], call: &str, home: &Path, cwd: &Path) -> (i32, String) {
        let mut child = Command::new("perl")
            .args(["-e", REJECT_SCRIPT, "--"])
            .args(rules)
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(call.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.stdout.is_empty(), "{out:?}");
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    fn exec(command: &str) -> String {
        json!({"hook_event_name": "PreToolUse", "tool_name": "exec",
               "tool_input": {"command": command}, "session_id": "s", "prompt_id": "p"})
        .to_string()
    }

    fn file(tool: &str, path: &Path) -> String {
        json!({"hook_event_name": "PreToolUse", "tool_name": tool,
               "tool_input": {"file_path": path, "content": "hi"}})
        .to_string()
    }

    const COMMANDS: [&str; 5] = [
        "Exec(pkill)",
        "Exec(git push)",
        "Exec(rm -rf /)",
        "Exec(rm -rf $HOME)",
        "Exec(sudo)",
    ];

    #[test]
    fn a_command_a_rule_starts_is_rejected_naming_the_rule() {
        let folder = Temp::new("1");
        let (code, stderr) = hook(&COMMANDS, &exec("pkill -f x"), folder.path(), folder.path());
        assert_eq!(code, 2);
        assert_eq!(
            stderr,
            "The command `pkill -f x` is not allowed in this run: Exec(pkill). Skip it and \
             continue.\n"
        );
    }

    #[test]
    fn each_command_of_a_compound_command_is_checked() {
        let folder = Temp::new("2");
        for (command, rule) in [
            ("echo a && pkill x", "Exec(pkill)"),
            ("echo a || pkill x", "Exec(pkill)"),
            ("echo a; pkill x", "Exec(pkill)"),
            ("echo a\npkill x", "Exec(pkill)"),
            ("ps aux | pkill x", "Exec(pkill)"),
            ("sleep 1 & pkill x", "Exec(pkill)"),
            ("(cd /tmp && pkill x)", "Exec(pkill)"),
            ("echo $(pkill x)", "Exec(pkill)"),
            ("echo \"before $(echo a; pkill x) after\"", "Exec(pkill)"),
            ("echo `pkill x`", "Exec(pkill)"),
            ("cat <(pkill x)", "Exec(pkill)"),
            ("ls 2>/dev/null; pkill x", "Exec(pkill)"),
            ("ls >&2 && pkill x", "Exec(pkill)"),
            ("doas pkill x", "Exec(pkill)"),
            ("sudo pkill x", "Exec(sudo)"),
            ("doas -n env FOO=1 nohup pkill x", "Exec(pkill)"),
            // An option's value, which the hook can't tell from the command.
            ("doas -u root pkill x", "Exec(pkill)"),
            ("nice -n 10 pkill x", "Exec(pkill)"),
            ("env -u FOO pkill x", "Exec(pkill)"),
            ("timeout 5 pkill x", "Exec(pkill)"),
            ("ps | xargs pkill", "Exec(pkill)"),
            ("FOO=1 BAR=2 pkill x", "Exec(pkill)"),
            ("/usr/bin/pkill x", "Exec(pkill)"),
            ("'pkill' x", "Exec(pkill)"),
            ("p\"kill\" x", "Exec(pkill)"),
            ("bash -c 'echo a; pkill x'", "Exec(pkill)"),
            ("sh -lc \"pkill x\"", "Exec(pkill)"),
            ("if true; then pkill x; fi", "Exec(pkill)"),
            // A heredoc's body is text, but an unquoted one's substitutions run, and so does
            // what follows it.
            ("cat <<EOF\nsome $(pkill x) text\nEOF", "Exec(pkill)"),
            ("cat <<'EOF'\nhi\nEOF\npkill x", "Exec(pkill)"),
            (
                "echo \"$(cat <<'EOF'\nit's (fine)\nEOF\n)\" && pkill x",
                "Exec(pkill)",
            ),
            ("cd repo && git push origin main", "Exec(git push)"),
            ("git   push", "Exec(git push)"),
            ("rm -rf /", "Exec(rm -rf /)"),
            ("rm -rf $HOME", "Exec(rm -rf $HOME)"),
        ] {
            let (code, stderr) = hook(&COMMANDS, &exec(command), folder.path(), folder.path());
            assert_eq!(code, 2, "{command:?}");
            assert!(
                stderr.contains(&format!(": {rule}. Skip")),
                "{command:?}: {stderr}"
            );
        }
    }

    #[test]
    fn a_command_no_rule_starts_is_left_to_devin() {
        let folder = Temp::new("3");
        for command in [
            "echo hi",
            "pkillall x",
            "echo pkill x",
            "echo 'a && pkill x'",
            "echo \"a; pkill x\"",
            "grep -r pkill .",
            "git pull",
            "git push-notes",
            "rm -rf /tmp/x",
            "rm -rf build",
            "cat file # && pkill x",
            "ls > pkill",
            // Heredocs' bodies, such as a commit message's or a file's.
            "cat > DEPLOY.md <<'EOF'\ngit push origin main\nEOF",
            "git commit -m \"$(cat <<'EOF'\nsudo is gone; it's fine (really)\nEOF\n)\"",
            "cat <<-EOF\n\tpkill x\n\tEOF\necho done",
            "cat <<\\EOF\n$(pkill x)\nEOF",
            "cat <<< 'pkill x'",
            "echo sudo pkill x",
            "git log --author pkill",
            // A command that only names the rule's word after a wrapper.
            "find . -name '*.rs' | xargs grep -l pkill",
            "xargs -n 1 grep pkill",
            "timeout 60 grep -rn pkill src/",
            "command -v pkill || echo missing",
        ] {
            let (code, stderr) = hook(&COMMANDS, &exec(command), folder.path(), folder.path());
            assert_eq!((code, stderr.as_str()), (0, ""), "{command:?}");
        }
    }

    #[test]
    fn a_path_a_rule_names_is_rejected_to_the_tools_the_rule_binds() {
        let folder = Temp::new("4");
        let home = folder.path().join("home");
        let work = folder.path().join("work");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let rules = [
            "Write(~/.ssh/**)",
            "Write(~/.gitconfig)",
            "Read(~/.secrets)",
            "Write(build/*.lock)",
        ];
        let check = |tool: &str, path: &Path| hook(&rules, &file(tool, path), &home, &work);
        // Write rules bind the tools that write, not those that read.
        assert_eq!(check("write", &home.join(".ssh/id")).0, 2);
        assert_eq!(check("edit", &home.join(".ssh/new/key")).0, 2);
        assert_eq!(check("read", &home.join(".ssh/id")), (0, String::new()));
        assert_eq!(check("notebook_read", &home.join(".ssh/a.ipynb")).0, 0);
        let (code, stderr) = check("write", &home.join(".gitconfig"));
        assert_eq!(code, 2);
        assert_eq!(
            stderr,
            format!(
                "Writing {} is not allowed in this run: Write(~/.gitconfig). Skip it and \
                 continue.\n",
                home.join(".gitconfig").display()
            )
        );
        assert_eq!(check("write", &home.join(".gitconfig.bak")).0, 0);
        // A rule naming a file or folder covers what is in it.
        assert_eq!(check("write", &home.join(".gitconfig/x")).0, 2);
        // Read rules bind every tool's path.
        assert_eq!(check("read", &home.join(".secrets")).0, 2);
        assert_eq!(check("write", &home.join(".secrets")).0, 2);
        // A relative rule is in the hook's folder, the workdir; `*` stays in one folder.
        assert_eq!(check("write", &work.join("build/Cargo.lock")).0, 2);
        assert_eq!(check("write", Path::new("build/Cargo.lock")).0, 2);
        assert_eq!(check("write", &work.join("build/x/Cargo.lock")).0, 0);
        // A patch's files are its paths.
        let patch = |body: &str| {
            json!({"tool_name": "apply_patch", "tool_input": {"input": body}}).to_string()
        };
        let ssh = home.join(".ssh/config").display().to_string();
        for body in [
            format!("*** Begin Patch\n*** Update File: {ssh}\n@@\n-a\n+b\n*** End Patch"),
            "*** Begin Patch\n*** Add File: build/x.lock\n+a\n*** End Patch".to_string(),
            format!("*** Begin Patch\n*** Update File: x\n*** Move to: {ssh}\n*** End Patch"),
        ] {
            assert_eq!(hook(&rules, &patch(&body), &home, &work).0, 2, "{body}");
        }
        let other = "*** Begin Patch\n*** Update File: src/x.rs\n+ *** Update File: ~/.ssh/x\n";
        assert_eq!(
            hook(&rules, &patch(other), &home, &work),
            (0, String::new())
        );
        // Only apply_patch's text is a patch: a file or command that holds one isn't.
        let notes = json!({"tool_name": "write", "tool_input": {
            "file_path": work.join("notes.md"),
            "content": format!("*** Update File: {ssh}\n"),
        }});
        assert_eq!(
            hook(&rules, &notes.to_string(), &home, &work),
            (0, String::new())
        );
        // `..` is resolved before matching.
        assert_eq!(check("write", &work.join("../home/.ssh/id")).0, 2);
    }

    #[test]
    fn a_path_matches_through_links() {
        // Devin gives its tools' paths with links resolved, such as macOS's /private/tmp for
        // /tmp; the rule may name either.
        let folder = Temp::new("5");
        let real = folder.path().join("real");
        std::fs::create_dir_all(real.join(".ssh")).unwrap();
        let link = folder.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = real.canonicalize().unwrap();
        let rule = format!("Write({}/.ssh/**)", link.display());
        let (code, _) = hook(
            &[&rule],
            &file("write", &real.join(".ssh/id")),
            &real,
            &real,
        );
        assert_eq!(code, 2);
        let rule = format!("Write({}/.ssh/**)", real.display());
        let (code, _) = hook(
            &[&rule],
            &file("write", &link.join(".ssh/id")),
            &real,
            &real,
        );
        assert_eq!(code, 2);
    }

    #[test]
    fn other_calls_are_left_to_devin_and_unreadable_input_is_rejected() {
        let folder = Temp::new("6");
        let rules = ["Exec(pkill)", "Write(/etc/**)"];
        for call in [
            json!({"tool_name": "ask_user_question", "tool_input": {"question": "pkill?"}}),
            json!({"tool_name": "exec", "tool_input": {"command": ["pkill"]}}),
            json!({"tool_name": "write", "tool_input": {"file_path": "/tmp/etc/x"}}),
            json!({"tool_name": "exec"}),
        ] {
            let (code, stderr) = hook(&rules, &call.to_string(), folder.path(), folder.path());
            assert_eq!((code, stderr.as_str()), (0, ""), "{call}");
        }
        // JSON escapes are read: \u006b is k.
        let escaped =
            r#"{"tool_name":"exec","tool_input":{"command":"echo \"\u00e9\" && p\u006bill x"}}"#;
        assert_eq!(hook(&rules, escaped, folder.path(), folder.path()).0, 2);
        // A file's content can pass Perl's regex recursion limit, about 65,000 characters.
        let long = json!({"tool_name": "write", "tool_input": {
            "file_path": folder.path().join("big.txt"),
            "content": "a\\\"".repeat(40_000) + &"b".repeat(80_000),
        }});
        assert_eq!(
            hook(&rules, &long.to_string(), folder.path(), folder.path()),
            (0, String::new())
        );
        let (code, stderr) = hook(&rules, "not json", folder.path(), folder.path());
        assert_eq!(code, 2);
        assert!(stderr.contains("is not allowed in this run"), "{stderr}");
    }
}
