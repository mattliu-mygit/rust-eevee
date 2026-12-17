//! Cursor's print-mode command line (`agent -p`) for a run spec.
//!
//! The only form is level `none` with `settings: none` ([`crate::spec::RunSpec::check`] refuses
//! every other but `ask`, which runs only as a session, and [`refuse`] refuses that): Cursor's
//! tools are off only by its settings, so `none` is four things: its read-only ask mode
//! (`--mode ask`); an isolated home that links only Cursor's login and holds the user's own
//! `cli-config.json` with permissions that deny every shell command, read, and write
//! ([`none_config`]); an empty workdir; and a prompt that opens by saying there are no tools
//! ([`NO_TOOLS`]). Every run prints its stream (`--output-format stream-json`), takes its prompt on
//! stdin, with the system prompt opening it, trusts its workdir (`--trust`), which print mode
//! would otherwise ask about, and turns auto-update off (`--disable-auto-update`): a fresh home
//! has no installed version, so Cursor would download one into it every run and start it in a
//! process group of its own, which outlives the run. Cursor keeps its chat in its home, which goes
//! when the run ends, a timeout or a cancel included.
//!
//! Cursor takes no answer schema: the product's prompt says what to answer, and eevee checks the
//! answer, without a code fence around it, against the schema.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{CommandLine, NO_TOOLS};
use crate::error::{Error, Kind};
use crate::spec::{CursorOptions, Level, RunSpec};

/// Cursor's settings, under a home.
const CONFIG: &str = ".cursor/cli-config.json";

/// Level `none`'s settings: the user's (`user`, an object, or anything else for none), which may
/// hold its sign-in details, with permissions that deny every shell command, read, and write.
/// Ask mode already turns writes and commands off; the deny rules also keep reads, as of files
/// outside the workdir, from running.
fn none_config(user: &Value) -> Value {
    let mut config = match user {
        Value::Object(fields) => fields.clone(),
        _ => Map::from_iter([("version".to_string(), json!(1))]),
    };
    config.insert(
        "permissions".into(),
        json!({"allow": [], "deny": ["Shell(*)", "Read(**)", "Write(**)"]}),
    );
    Value::Object(config)
}

/// Level `none`'s settings file in the run's isolated `home`, from the user's own (`user`, as
/// [`user_settings`] reads them): its path and contents.
pub(crate) fn none_home_file(home: &Path, user: &Value) -> Result<(PathBuf, Vec<u8>), Error> {
    let text = serde_json::to_string(&none_config(user))
        .map_err(|e| failed(format!("can't write Cursor's settings: {e}")))?;
    Ok((home.join(CONFIG), text.into_bytes()))
}

/// Refuses what a one-shot Cursor run can't do, before anything is written: every level but
/// `none` ([`crate::spec::RunSpec::check`] allows `ask` for a session).
pub(crate) fn refuse(spec: &RunSpec) -> Result<(), Error> {
    match spec.profile.level {
        Level::None => Ok(()),
        level => Err(Error::new(
            Kind::Refused,
            format!(
                "cursor runs only level none in run_once, not {}; ask runs as a session",
                level.name()
            ),
        )),
    }
}

/// The user's own Cursor settings under `user_home`; settings that are missing or aren't JSON
/// count as none (`null`).
pub(crate) fn user_settings(user_home: &Path) -> Value {
    std::fs::read_to_string(user_home.join(CONFIG))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

/// Cursor's command line for `spec`, with level `none`'s settings to write into the run's
/// isolated `home`, from the user's own (`user`, as [`user_settings`] reads them).
pub(crate) fn command_line(
    model: Option<&str>,
    options: &CursorOptions,
    home: &Path,
    user: &Value,
) -> Result<CommandLine, Error> {
    let files = vec![none_home_file(home, user)?];

    let mut args: Vec<String> = vec!["-p".into(), "--output-format".into(), "stream-json".into()];
    if let Some(model) = model {
        args.extend(["--model".into(), model.to_string()]);
    }
    args.extend(
        ["--mode", "ask", "--trust", "--disable-auto-update"]
            .into_iter()
            .map(String::from),
    );
    args.extend(options.extra_args_unchecked.iter().cloned());
    Ok(CommandLine {
        args,
        files,
        ..CommandLine::default()
    })
}

/// The prompt on stdin: the no-tools line, the system prompt when there is one, then the prompt,
/// a blank line apart.
pub(crate) fn stdin(spec: &RunSpec, prompt: &str) -> String {
    let mut parts: Vec<&str> = vec![NO_TOOLS];
    if let Some(system) = spec.system_prompt.as_deref().filter(|s| !s.is_empty()) {
        parts.push(system);
    }
    parts.push(prompt);
    parts.join("\n\n")
}

fn failed(message: String) -> Error {
    Error::new(Kind::Failed, message)
}
