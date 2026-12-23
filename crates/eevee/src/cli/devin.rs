//! Devin's ACP command line, which a session runs on this machine and on a provider:
//! `devin [--config <file>] acp [--model=M] <extra args>`; and the variable that moves Devin's
//! session store, which `run_once` sets too.

use std::collections::BTreeMap;
use std::path::Path;

use crate::spec::DevinOptions;

/// The variable that moves Devin's session store.
const SESSIONS_DIR: &str = "DEVIN_SESSIONS_DIR";

/// `devin acp`'s arguments, with the run's config `config` when it has one. `--config`, which
/// `devin acp` doesn't take, goes before `acp`, where its server reads it; `--model`, after:
/// `devin --model=M acp` takes it as the interactive command's, and its ACP server then opens
/// sessions on Devin's default model.
pub(crate) fn acp_args(
    config: Option<&Path>,
    model: Option<&str>,
    options: &DevinOptions,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(config) = config {
        args.extend(["--config".into(), config.display().to_string()]);
    }
    args.push("acp".into());
    args.extend(model.map(|model| format!("--model={model}")));
    args.extend(options.extra_args_unchecked.iter().cloned());
    args
}

/// The variables the options set: the session store [`DevinOptions::sessions_dir`] names.
pub(crate) fn env(options: &DevinOptions) -> BTreeMap<String, String> {
    (options.sessions_dir.iter())
        .map(|dir| (SESSIONS_DIR.to_string(), dir.display().to_string()))
        .collect()
}
