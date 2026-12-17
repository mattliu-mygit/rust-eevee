//! Codex's print-mode command line (`codex exec --json`, or `codex exec resume --json` to continue
//! a session) for a run spec.
//!
//! Every run prints its events (`--json`), takes its prompt on stdin (`-`), with the system prompt
//! opening it, and writes its last message to the run's answer file (`-o`), which is the run's
//! answer. A run starts in its workdir, which `codex exec` is also told by `-C` (`codex exec
//! resume` takes no `-C`). Codex can't allow or deny one command by name; its sandbox limits every
//! command instead. The levels:
//!
//! - `none`: a deny-by-default permission profile (`--strict-config` and
//!   `default_permissions`): commands may read only the workdir and the minimal OS runtime paths,
//!   with no network, no login shell, no web search, and no apps.
//! - `read_only`: the read-only sandbox, whose commands can't write or reach the network.
//! - `auto`: the workspace-write sandbox: commands may write in the workdir and the profile's
//!   `folders`, and reach the network only with `network`.
//! - `full`: no sandbox and no approvals (`--dangerously-bypass-approvals-and-sandbox`); only on
//!   a provider ([`crate::spec::Placement::Provider`]), whose environment is the sandbox, even
//!   with `allow_full_locally`.
//! - `read_only` and `auto` ask for no approval (`approval_policy="never"`), which nobody would
//!   give, so a command the sandbox blocks fails. `ask` needs someone to answer approvals, which
//!   a one-shot run hasn't, and is refused.
//!
//! `settings: none` loads none of the user's config or rules (`--ignore-user-config
//! --ignore-rules`) and runs in an isolated home holding only Codex's login; `settings: user`
//! loads the user's config, so it is refused at `none` and `read_only`, where the user's MCP
//! servers, whose tools run outside the sandbox, would load ([`crate::spec::RunSpec::check`]).
//! `web: false` turns web search off; `web: true` turns it on live with `settings: none` and
//! leaves it to the user's config with `settings: user`; `none` has none either way.
//! `keep_session: false` is `--ephemeral`. A run that keeps its session or resumes one passes its
//! sandbox and writable folders as config (`-c sandbox_mode=...`,
//! `-c sandbox_workspace_write.writable_roots=...`), which `codex exec resume`, taking no
//! `--sandbox` or `--add-dir`, also takes, so the run that starts a session and those that resume
//! it run alike.
//!
//! An answer schema goes to Codex as its strict mode takes it ([`strict_schema`]), in a file in the
//! run's folder (`--output-schema`); the answer is checked against the schema as given, after the
//! nulls Codex gives for fields the schema left optional are dropped ([`without_optional_nulls`]).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::CommandLine;
use crate::error::{Error, Kind};
use crate::spec::{Agent, CodexOptions, Effort, Level, Placement, RunSpec, Settings};

/// Level `none`'s deny-by-default permission profile: commands may read only the workdir and
/// the minimal OS runtime paths; `CODEX_HOME` is outside what they may read.
const CONFINED: [&str; 13] = [
    "--strict-config",
    "-c",
    "default_permissions=\"judge\"",
    "-c",
    "permissions.judge.filesystem={\":minimal\"=\"read\",\":workspace_roots\"={\".\"=\"read\"}}",
    "-c",
    "permissions.judge.network.enabled=false",
    "-c",
    "allow_login_shell=false",
    "-c",
    "web_search=\"disabled\"",
    "-c",
    "features.apps=false",
];

/// The answer file, in the run's folder.
pub(crate) const ANSWER_FILE: &str = "answer.txt";
/// The schema file Codex reads, in the run's folder.
pub(crate) const SCHEMA_FILE: &str = "answer-schema.json";

/// Refuses what a one-shot Codex run can't do, before anything is written.
pub(crate) fn refuse(spec: &RunSpec) -> Result<(), Error> {
    if let Agent::Codex { options, .. } = &spec.agent
        && options.context_budget.is_some()
    {
        return Err(refused(
            "codex: run_once takes no context_budget; a thread's auto-compaction limit needs a \
             session",
        ));
    }
    match spec.profile.level {
        Level::Ask => Err(refused(
            "codex: level ask needs someone to answer approvals, which run_once hasn't; use a \
             session",
        )),
        Level::Full if !matches!(spec.placement, Placement::Provider(_)) => Err(refused(
            "codex: run_once runs level full only on a provider, even with allow_full_locally",
        )),
        Level::None | Level::ReadOnly | Level::Auto | Level::Full => Ok(()),
    }
}

/// Codex's command line for `spec`, starting in `workdir`, with its answer and schema files in
/// the run's `folder`: the schema file to write, and the answer file to read.
pub(crate) fn command_line(
    spec: &RunSpec,
    model: Option<&str>,
    options: &CodexOptions,
    folder: &Path,
    workdir: &Path,
) -> Result<CommandLine, Error> {
    refuse(spec)?;
    let profile = &spec.profile;
    let config = |args: &mut Vec<String>, value: String| args.extend(["-c".into(), value]);
    let mut args: Vec<String> = vec!["exec".into()];
    if spec.resume.is_some() {
        args.push("resume".into());
    }
    args.push("--json".into());
    if let Some(model) = model {
        args.extend(["--model".into(), model.to_string()]);
    }
    if let Some(effort) = profile.effort {
        config(
            &mut args,
            format!("model_reasoning_effort=\"{}\"", effort_value(effort)?),
        );
    }
    let settings_none = profile.settings == Settings::None;
    if settings_none {
        args.extend(["--ignore-user-config", "--ignore-rules"].map(String::from));
    }
    if !profile.keep_session {
        args.push("--ephemeral".into());
    }
    if options.skip_git_repo_check {
        args.push("--skip-git-repo-check".into());
    }
    // The sandbox and its folders, by flag for a new run that ends with its session, else as
    // config, which `codex exec resume`, taking no `--sandbox` or `--add-dir`, also takes.
    let as_config = profile.keep_session || spec.resume.is_some();
    let sandbox = |args: &mut Vec<String>, mode: &str| {
        if as_config {
            config(args, format!("sandbox_mode=\"{mode}\""));
        } else {
            args.extend(["--sandbox".into(), mode.into()]);
        }
    };
    match profile.level {
        Level::None => args.extend(CONFINED.map(String::from)),
        Level::ReadOnly => {
            sandbox(&mut args, "read-only");
            config(&mut args, "approval_policy=\"never\"".into());
        }
        Level::Auto => {
            sandbox(&mut args, "workspace-write");
            config(&mut args, "approval_policy=\"never\"".into());
            config(
                &mut args,
                format!("sandbox_workspace_write.network_access={}", profile.network),
            );
            if !profile.folders.is_empty() {
                if as_config {
                    config(
                        &mut args,
                        format!(
                            "sandbox_workspace_write.writable_roots={}",
                            json!(profile.folders)
                        ),
                    );
                } else {
                    for folder in &profile.folders {
                        args.extend(["--add-dir".into(), folder.display().to_string()]);
                    }
                }
            }
        }
        // Its sandbox off: a provider's environment is the sandbox.
        Level::Full => args.push("--dangerously-bypass-approvals-and-sandbox".into()),
        Level::Ask => unreachable!("refused above"),
    }
    for name in &options.disabled_mcp_servers {
        config(&mut args, format!("mcp_servers.{name}.enabled=false"));
    }
    if profile.level != Level::None {
        match (profile.web, settings_none) {
            (false, _) => config(&mut args, "web_search=\"disabled\"".into()),
            (true, true) => config(&mut args, "web_search=\"live\"".into()),
            // The user's config decides.
            (true, false) => {}
        }
    }
    let mut files = Vec::new();
    if let Some(schema) = &spec.answer_schema {
        let path = folder.join(SCHEMA_FILE);
        let text = serde_json::to_string(&strict_schema(schema)).map_err(|e| {
            Error::new(
                Kind::Refused,
                format!("answer_schema can't be written as JSON: {e}"),
            )
        })?;
        args.extend(["--output-schema".into(), path.display().to_string()]);
        files.push((path, text.into_bytes()));
    }
    let answer = folder.join(ANSWER_FILE);
    args.extend(["-o".into(), answer.display().to_string()]);
    args.extend(options.extra_args_unchecked.iter().cloned());
    match &spec.resume {
        Some(session) => args.extend([session.clone(), "-".into()]),
        None => args.extend(["-C".into(), workdir.display().to_string(), "-".into()]),
    }
    Ok(CommandLine {
        args,
        env: BTreeMap::new(),
        answer_file: Some(answer.clone()),
        files,
        outputs: vec![answer],
    })
}

/// What Codex reads on stdin: the system prompt, when there is one, then the prompt.
pub(crate) fn stdin(spec: &RunSpec, prompt: &str) -> String {
    match spec.system_prompt.as_deref().filter(|s| !s.is_empty()) {
        Some(system) => format!("{system}\n\n{prompt}"),
        None => prompt.to_string(),
    }
}

/// The value Codex's `model_reasoning_effort` takes for `effort`; Codex has no `max`, which
/// [`crate::spec::RunSpec::check`] refuses.
fn effort_value(effort: Effort) -> Result<&'static str, Error> {
    Ok(match effort {
        Effort::Minimal => "minimal",
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
        Effort::Max => return Err(refused("codex takes no effort max; its highest is xhigh")),
    })
}

/// `schema` as Codex's strict structured output takes it: no `uniqueItems` (which the answer's
/// check still applies), `additionalProperties` false where an object schema leaves it out,
/// every property of an object required, and each the schema left optional allowed to be null.
/// Keys keep their order; `required` lists the names sorted.
pub(crate) fn strict_schema(schema: &Value) -> Value {
    all_required(&strict_compatible(schema))
}

fn strict_compatible(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut strict: Map<String, Value> = map
                .iter()
                .filter(|(key, _)| *key != "uniqueItems")
                .map(|(key, value)| {
                    // `properties` maps names to schemas; a property may be named `uniqueItems`.
                    let value = match (key.as_str(), value) {
                        ("properties", Value::Object(properties)) => Value::Object(
                            properties
                                .iter()
                                .map(|(name, s)| (name.clone(), strict_compatible(s)))
                                .collect(),
                        ),
                        _ => strict_compatible(value),
                    };
                    (key.clone(), value)
                })
                .collect();
            if strict.contains_key("properties") && !strict.contains_key("additionalProperties") {
                strict.insert("additionalProperties".into(), Value::Bool(false));
            }
            Value::Object(strict)
        }
        Value::Array(items) => Value::Array(items.iter().map(strict_compatible).collect()),
        other => other.clone(),
    }
}

fn all_required(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out: Map<String, Value> = map
                .iter()
                .map(|(key, value)| {
                    let value = match (key.as_str(), value) {
                        ("properties", Value::Object(properties)) => Value::Object(
                            properties
                                .iter()
                                .map(|(name, s)| (name.clone(), all_required(s)))
                                .collect(),
                        ),
                        _ => all_required(value),
                    };
                    (key.clone(), value)
                })
                .collect();
            if let Some(Value::Object(properties)) = out.get("properties").cloned() {
                let required = required_names(map);
                let mut names: Vec<String> = properties.keys().cloned().collect();
                names.sort();
                let properties: Map<String, Value> = properties
                    .into_iter()
                    .map(|(name, s)| {
                        let s = if required.contains(&name) {
                            s
                        } else {
                            nullable(s)
                        };
                        (name, s)
                    })
                    .collect();
                out.insert("properties".into(), Value::Object(properties));
                out.insert("required".into(), json!(names));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(all_required).collect()),
        other => other.clone(),
    }
}

/// The names an object schema's `required` lists.
fn required_names(schema: &Map<String, Value>) -> Vec<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect()
}

/// `schema` that also allows null: "null" added to its type and to its `enum`, since a value
/// must fit both; or, for one with no type or with a `const`, either it or null.
fn nullable(mut schema: Value) -> Value {
    if schema.get("const").is_some() {
        return json!({"anyOf": [schema, {"type": "null"}]});
    }
    if let Some(Value::Array(values)) = schema.get_mut("enum")
        && !values.contains(&Value::Null)
    {
        values.push(Value::Null);
    }
    match schema.get_mut("type") {
        Some(Value::String(kind)) if kind == "null" => {}
        Some(kind @ Value::String(_)) => *kind = json!([kind.clone(), "null"]),
        Some(Value::Array(kinds)) => {
            if !kinds.contains(&json!("null")) {
                kinds.push(json!("null"));
            }
        }
        _ => return json!({"anyOf": [schema, {"type": "null"}]}),
    }
    schema
}

/// `answer` less the nulls [`strict_schema`] let Codex give for fields `schema` (as given) left
/// optional, which it would have left out. It follows what [`strict_schema`] changed: a local
/// `$ref` (`#`, `#/$defs/…`, `#/definitions/…`) and `allOf`, `anyOf`, and `oneOf`. Of the
/// schemas that apply to an object, under every branch of a union, first a null is dropped where
/// none of those that list its field requires it; when that answer doesn't `fit` the schema, as
/// when the branch Codex chose leaves optional a field another requires, a null is dropped where
/// any of them leaves it optional. When neither fits, the first is the answer, whose check then
/// says why.
pub(crate) fn without_optional_nulls(
    answer: Value,
    schema: &Value,
    fits: &dyn Fn(&Value) -> bool,
) -> Value {
    let mut kept = answer.clone();
    drop_nulls(&mut kept, &[schema], schema, NullRule::OptionalInAll);
    if fits(&kept) {
        return kept;
    }
    let mut dropped = answer;
    drop_nulls(&mut dropped, &[schema], schema, NullRule::OptionalInAny);
    if fits(&dropped) { dropped } else { kept }
}

/// Which nulls [`drop_nulls`] drops: of a field that every schema listing it leaves optional, or
/// that any does.
#[derive(Clone, Copy)]
enum NullRule {
    OptionalInAll,
    OptionalInAny,
}

/// Drops `answer`'s nulls by `rule`, with `schemas` applying to it, `$ref`s resolved in `root`.
fn drop_nulls(answer: &mut Value, schemas: &[&Value], root: &Value, rule: NullRule) {
    let mut applying = Vec::new();
    for schema in schemas {
        applicable(schema, root, &mut applying, 0);
    }
    match answer {
        Value::Object(fields) => {
            let listing = |name: &str| {
                applying
                    .iter()
                    .filter(|schema| {
                        schema
                            .get("properties")
                            .is_some_and(|properties| properties.get(name).is_some())
                    })
                    .copied()
                    .collect::<Vec<&Value>>()
            };
            let requires = |schema: &Value, name: &str| {
                schema
                    .as_object()
                    .is_some_and(|schema| required_names(schema).iter().any(|r| r == name))
            };
            fields.retain(|name, value| {
                let listing = listing(name);
                let optional = match rule {
                    NullRule::OptionalInAll => listing.iter().all(|schema| !requires(schema, name)),
                    NullRule::OptionalInAny => listing.iter().any(|schema| !requires(schema, name)),
                };
                !(value.is_null() && !listing.is_empty() && optional)
            });
            for (name, value) in fields.iter_mut() {
                let properties: Vec<&Value> = applying
                    .iter()
                    .filter_map(|schema| schema.get("properties")?.get(name.as_str()))
                    .collect();
                if !properties.is_empty() {
                    drop_nulls(value, &properties, root, rule);
                }
            }
        }
        Value::Array(items) => {
            let item_schemas: Vec<&Value> = applying
                .iter()
                .filter_map(|schema| schema.get("items"))
                .collect();
            if !item_schemas.is_empty() {
                for item in items.iter_mut() {
                    drop_nulls(item, &item_schemas, root, rule);
                }
            }
        }
        _ => {}
    }
}

/// Adds `schema` and every schema it brings in, through a local `$ref` and `allOf`, `anyOf`,
/// and `oneOf`, to `into`, once each; `depth` bounds the walk.
fn applicable<'a>(schema: &'a Value, root: &'a Value, into: &mut Vec<&'a Value>, depth: usize) {
    if depth > 32 || into.iter().any(|seen| std::ptr::eq(*seen, schema)) {
        return;
    }
    into.push(schema);
    if let Some(target) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| local_ref(root, reference))
    {
        applicable(target, root, into, depth + 1);
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        for branch in schema
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            applicable(branch, root, into, depth + 1);
        }
    }
}

/// The schema a local `$ref` names in `root`: `#` itself, or `#/$defs/…` or `#/definitions/…`, a
/// JSON pointer.
fn local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    if !(pointer.starts_with("/$defs/") || pointer.starts_with("/definitions/")) {
        return None;
    }
    root.pointer(pointer)
}

fn refused(message: &str) -> Error {
    Error::new(Kind::Refused, message.into())
}
