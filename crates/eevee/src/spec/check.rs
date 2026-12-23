//! What eevee refuses of a run spec, rather than run it with a weaker restriction than it asks
//! for: every rule for an option, once. [`RunSpec::check`] holds the rules that depend only on
//! the spec, its workdir, and its placement, whatever runs it; [`RunSpec::check_for`] adds those
//! of what runs it ([`Usage`]): `run_once`, a session, or a session on a shared Codex
//! app-server. What depends on the CLI's version, a provider's capabilities, or a running
//! agent is refused where that is known.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eevee_sandbox::types::labels_problem;

use super::{
    Agent, ClaudeOptions, CodexOptions, DevinOptions, Effort, ISOLATED_HOME_ENV, Level, Login,
    Mount, Placement, Profile, ProviderPlacement, RunSpec, SNAPSHOT_FOLDER, Settings,
};
use crate::error::Error;
use crate::registry::Cli;

impl RunSpec {
    /// Refuses what the spec's placement doesn't allow (level `Full` runs only on a provider,
    /// unless [`RunSpec::allow_full_locally`] says the user chose it on this machine; a provider
    /// needs [`Login::Secret`] and labels that fit the contract's rule, and this machine
    /// [`Login::Stored`]), and any setting the chosen CLI can't enforce, naming the CLI and the
    /// setting, rather than running with a weaker restriction than the spec asks for. A local
    /// run ignores `additions.hosts`, which only widen a provider's allowlist. Its workdir checks
    /// read the local workdir, which a provider run puts in its environment, and a provider's
    /// `read_only` inputs must be in it. Two refusals don't apply on a provider, whose
    /// environment holds nothing of the user's: Devin's `settings: none` above level `none`, and
    /// Claude's `auto` with `settings: none`. A path it would turn into text that isn't valid
    /// UTF-8, and a permission rule that is empty or padded with whitespace, are refused, by
    /// name, rather than guessed at; so are a session id, model name, folder, or rule a CLI
    /// would read as a flag, and a `transcript_dir` that is relative or goes through `..` (or, when it is empty, a
    /// workdir that is, or is `/`). A NUL byte in any command, path, name, or variable, which
    /// none can carry, is refused, naming its field. On a provider, what only this machine holds
    /// is refused too: the user's settings, and a session to resume without session carry; and
    /// so is a variable the provider sets from a secret in `additions.env`, and a placement
    /// secret it can't give.
    pub fn check(&self) -> Result<(), Error> {
        check_nul(self)?;
        check_utf8(self)?;
        check_transcript_dir(self)?;
        check_cli_values(self)?;
        check_placement(self)?;
        if let (Level::Full, Placement::Local) = (self.profile.level, &self.placement)
            && !self.allow_full_locally
        {
            return Err(Error::refused(
                "full needs a provider placement, or allow_full_locally from the user's own \
                 setting",
            ));
        }
        let provider = matches!(self.placement, Placement::Provider(_));
        match &self.agent {
            Agent::Claude { options, .. } => check_claude(&self.profile, options, provider),
            Agent::Codex { options, .. } => check_codex(self, options),
            Agent::Devin { options, .. } => check_devin(self, options),
            Agent::Cursor { .. } => check_cursor(self),
            Agent::Acp { .. } => check_acp(&self.profile),
        }?;
        check_isolated_env(self)?;
        match &self.placement {
            Placement::Provider(placement) => check_on_provider(self, placement),
            Placement::Local => Ok(()),
        }
    }

    /// [`RunSpec::check`], then what `usage` can't do of the spec ([`Usage`] says what each
    /// refuses).
    pub(crate) fn check_for(&self, usage: Usage) -> Result<(), Error> {
        self.check()?;
        match usage {
            Usage::Once => check_once(self),
            Usage::Session => check_session(self),
            Usage::Shared => check_shared(self).and_then(|()| check_session(self)),
        }
    }
}

/// What runs a spec, whose own refusals [`RunSpec::check_for`] adds to [`RunSpec::check`]'s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Usage {
    /// `run_once`: one print-mode run ([`check_once`]).
    Once,
    /// A session whose agent is its own ([`check_session`]).
    Session,
    /// A shared Codex app-server (`CodexServer`), or a session on one ([`check_shared`], then
    /// [`check_session`]).
    Shared,
}

/// What `run_once` can't do: an ACP agent, which runs only as a session; files and MCP
/// servers; level `ask`, which needs someone to answer approvals; Claude's and Codex's `full` on
/// this machine, even with `allow_full_locally`; Cursor's levels but `none`; a session's own
/// options (a context budget, Claude's session id and its settings report); and, on a provider,
/// `keep_session` without session carry, and session carry's outputs folder.
fn check_once(spec: &RunSpec) -> Result<(), Error> {
    let Some(cli) = spec.agent.cli() else {
        return Err(Error::refused(
            "run_once runs Claude, Codex, Devin, and Cursor; an ACP agent runs as a session",
        ));
    };
    let name = cli.name();
    if !spec.additions.files.is_empty() || !spec.additions.mcp_servers.is_empty() {
        return Err(Error::refused(
            "run_once doesn't write additions.files or start additions.mcp_servers yet",
        ));
    }
    match &spec.agent {
        Agent::Claude { options, .. } => {
            if options.context_budget.is_some() {
                return Err(Error::refused(
                    "claude: run_once takes no context_budget; a session's auto-compaction \
                     window needs a session",
                ));
            }
            if options.session_id.is_some() {
                return Err(Error::refused(
                    "claude: run_once takes no session_id; only a session opens one under its id",
                ));
            }
            if options.report_settings {
                return Err(Error::refused(
                    "claude: run_once takes no report_settings; only a session's turns read \
                     Claude's settings",
                ));
            }
        }
        Agent::Codex { options, .. } if options.context_budget.is_some() => {
            return Err(Error::refused(
                "codex: run_once takes no context_budget; a thread's auto-compaction limit needs \
                 a session",
            ));
        }
        _ => {}
    }
    match (cli, spec.profile.level) {
        (Cli::Cursor, Level::None) => {}
        (Cli::Cursor, level) => {
            return Err(Error::refused(format!(
                "cursor runs only level none in run_once, not {}; ask runs as a session",
                level.name()
            )));
        }
        (_, Level::Ask) => {
            return Err(Error::refused(format!(
                "{name}: level ask needs someone to answer approvals, which run_once hasn't; use \
                 a session"
            )));
        }
        // Their flags that allow everything have no sandbox; Devin's dangerous mode keeps its
        // deny rules, and runs here with the user's own allow_full_locally.
        (Cli::Claude | Cli::Codex, Level::Full) if spec.placement == Placement::Local => {
            return Err(Error::refused(format!(
                "{name}: run_once runs level full only on a provider, even with \
                 allow_full_locally"
            )));
        }
        _ => {}
    }
    // Above level none, `settings: none` is `--setting-sources project`, which loads a workdir's
    // own settings: their allow rules would approve commands and their hooks would run. (A
    // session's `--setting-sources=` loads none.)
    if cli == Cli::Claude
        && spec.profile.settings == Settings::None
        && spec.profile.level != Level::None
    {
        for file in CLAUDE_PROJECT_SETTINGS {
            if let Some(found) = project_config(&spec.workdir, file) {
                return Err(Error::refused(format!(
                    "claude can't keep settings: none in a workdir with settings of its own: \
                     {found}, with its allow rules and hooks"
                )));
            }
        }
    }
    if let Placement::Provider(placement) = &spec.placement {
        check_kept_on_provider(spec, placement, name)?;
        if (placement.session.as_ref()).is_some_and(|carry| carry.outputs.is_some()) {
            return Err(Error::refused(format!(
                "{name}: SessionCarry::outputs is a session's: a run's outputs come back in \
                 Outcome::outputs"
            )));
        }
    }
    Ok(())
}

/// What a session can't do: levels `none` and `read_only`, an answer schema, files, Devin's
/// answer file, an ACP command naming no program, Claude without `keep_session` (each turn's
/// Claude resumes the session the turn before saved), Claude's session id with `resume` or
/// other than a UUID, Codex's MCP servers it can't name ([`check_codex_session`]); and on a
/// provider, Cursor and custom ACP agents, `keep_session` without session carry but Claude's,
/// and after commands and outputs with nowhere to run or come back ([`check_saved_outputs`]).
fn check_session(spec: &RunSpec) -> Result<(), Error> {
    match &spec.agent {
        Agent::Devin { options, .. } if options.answer_file.is_some() => {
            return Err(Error::refused(
                "devin: a session has no answer file; its turns' messages are its answers",
            ));
        }
        Agent::Acp { command, .. }
            if command
                .first()
                .is_none_or(|program| program.trim().is_empty()) =>
        {
            return Err(Error::refused("an ACP agent's command must name a program"));
        }
        Agent::Claude { .. } if !spec.profile.keep_session => {
            return Err(Error::refused(
                "claude: a session needs keep_session: true: each turn runs a Claude of its own, \
                 which resumes the session the turn before saved",
            ));
        }
        Agent::Claude { options, .. } => match (&spec.resume, &options.session_id) {
            (Some(_), Some(_)) => {
                return Err(Error::refused(
                    "claude: session_id names a new session's id; it can't go with resume",
                ));
            }
            (None, Some(id)) if !is_uuid(id) => {
                return Err(Error::refused(format!(
                    "claude: session_id must be a lowercase UUID, not {id:?}"
                )));
            }
            _ => {}
        },
        Agent::Codex { options, .. } => check_codex_session(spec, options)?,
        Agent::Devin { .. } | Agent::Cursor { .. } | Agent::Acp { .. } => {}
    }
    if matches!(spec.profile.level, Level::None | Level::ReadOnly) {
        return Err(Error::refused(format!(
            "a session runs levels ask, auto, and full; {} has no session yet",
            spec.profile.level.name()
        )));
    }
    if spec.answer_schema.is_some() {
        return Err(Error::refused(
            "a session takes no answer_schema: its turns' messages are its answers",
        ));
    }
    if !spec.additions.files.is_empty() {
        return Err(Error::refused(
            "a session doesn't write additions.files yet",
        ));
    }
    if let Placement::Provider(placement) = &spec.placement {
        let cli = match spec.agent.cli() {
            Some(cli @ (Cli::Devin | Cli::Claude | Cli::Codex)) => cli,
            other => {
                return Err(Error::refused(format!(
                    "{}: its sessions run only on this machine yet; on a provider, Devin's, \
                     Claude's, and Codex's do",
                    other.map_or("a custom ACP agent", Cli::name)
                )));
            }
        };
        // Claude's turns each resume the session the turn before saved there, which lives as
        // long as the session's environment.
        if cli != Cli::Claude {
            check_kept_on_provider(spec, placement, cli.name())?;
        }
        check_saved_outputs(spec, placement, cli.name())?;
    }
    Ok(())
}

/// Refuses a session's after commands and outputs it can't run or bring back: they run at each
/// save (`SessionEnvironment::save_session`), so only with session carry, or once, at its
/// finish, in the product's own environment (`SessionEnvironment::finish`); and the outputs need
/// a folder that exists to come back into ([`super::SessionCarry::outputs`]), each under a file name of
/// its own.
fn check_saved_outputs(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    name: &str,
) -> Result<(), Error> {
    let Some(carry) = &placement.session else {
        // In the product's own environment they come back once, at the session's finish.
        if placement.environment.is_some() {
            return Ok(());
        }
        if !placement.outputs.is_empty() || !spec.after.is_empty() {
            return Err(Error::refused(format!(
                "{name}: a session on a provider runs its after commands and reads back its \
                 outputs at each save of its session, so they need session carry \
                 (ProviderPlacement::session), or the product's own environment \
                 (ProviderPlacement::environment), where they come back at Session::finish"
            )));
        }
        return Ok(());
    };
    if placement.outputs.is_empty() {
        return Ok(());
    }
    let Some(folder) = &carry.outputs else {
        return Err(Error::refused(format!(
            "{name}: a session's outputs come back at each save into SessionCarry::outputs, \
             which names no folder"
        )));
    };
    if !folder.is_dir() {
        return Err(Error::refused(format!(
            "{name}: the session's outputs can't come back into {}: it isn't a folder",
            folder.display()
        )));
    }
    // By name in lower case: a folder that ignores case, as macOS's do, holds Notes.md and
    // notes.md as one file.
    let mut names = std::collections::BTreeMap::new();
    for output in &placement.outputs {
        let Some(file) = output.file_name() else {
            return Err(Error::refused(format!(
                "{name}: the session's output {} has no file name to come back under",
                output.display()
            )));
        };
        let file = file.to_string_lossy();
        if let Some(earlier) = names.insert(file.to_lowercase(), file.clone()) {
            let named = if earlier == file {
                format!("{file}, and each comes back under its file name")
            } else {
                format!(
                    "{earlier} and {file}, and each comes back under its file name, which a \
                     folder that ignores case holds as one"
                )
            };
            return Err(Error::refused(format!(
                "{name}: two of the session's outputs are named {named}"
            )));
        }
    }
    Ok(())
}

/// What a run or session on a provider can't have there, which only this machine holds: the
/// user's settings, and a session to resume without session carry; and a variable the provider
/// sets from a secret, the CLI's login or the placement's others ([`check_secrets`]), in
/// `additions.env`. An ACP agent, which has no secret to sign in with, was refused before.
fn check_on_provider(spec: &RunSpec, placement: &ProviderPlacement) -> Result<(), Error> {
    let Some(cli) = spec.agent.cli() else {
        return Ok(());
    };
    let name = cli.name();
    if spec.profile.settings == Settings::User {
        return Err(Error::refused(format!(
            "{name} can't keep settings: user on a provider: the user's settings, rules, MCP \
             servers, and plugins exist only on this machine; use settings: none"
        )));
    }
    if spec.resume.is_some() && placement.session.is_none() {
        return Err(Error::refused(format!(
            "{name} can't resume on a provider without session carry \
             (ProviderPlacement::session): a new environment holds no session"
        )));
    }
    if spec.additions.env.contains_key(cli.secret()) {
        return Err(Error::refused(format!(
            "additions.env sets {}, which the provider sets from {name}'s login secret",
            cli.secret()
        )));
    }
    check_secrets(spec, placement, cli)
}

/// Refuses the placement's other secrets (`ProviderPlacement::secrets`) that the provider couldn't
/// give, or that would take a variable the run sets: a name that isn't a variable's, the CLI's
/// own login, a name given twice, and one `additions.env` sets. `provider::prepare`'s
/// `secrets_clash` refuses those eevee's own variables set, once they are known.
fn check_secrets(spec: &RunSpec, placement: &ProviderPlacement, cli: Cli) -> Result<(), Error> {
    let name = cli.name();
    let mut seen = std::collections::BTreeSet::new();
    for secret in &placement.secrets {
        if !variable_name(secret) {
            return Err(Error::refused(format!(
                "placement.secrets: {secret:?} isn't a variable name (letters, digits, and `_`, \
                 not starting with a digit), which the provider gives it as"
            )));
        }
        if secret == cli.secret() {
            return Err(Error::refused(format!(
                "placement.secrets names {secret}, {name}'s login secret, which the run names \
                 already"
            )));
        }
        if !seen.insert(secret.as_str()) {
            return Err(Error::refused(format!(
                "placement.secrets names {secret} twice"
            )));
        }
        if spec.additions.env.contains_key(secret) {
            return Err(Error::refused(format!(
                "additions.env sets {secret}, which the provider sets from the secret \
                 placement.secrets names"
            )));
        }
    }
    Ok(())
}

/// Whether `name` is a variable's name: ASCII letters, digits, and `_`, not starting with a
/// digit.
fn variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What a shared Codex app-server can't do: another agent, and a provider, where each session
/// runs an app-server of its own.
fn check_shared(spec: &RunSpec) -> Result<(), Error> {
    if !matches!(spec.agent, Agent::Codex { .. }) {
        return Err(Error::refused(
            "a shared app-server runs Codex; this spec runs another agent",
        ));
    }
    if spec.placement != Placement::Local {
        return Err(Error::refused(
            "codex: a shared app-server runs only on this machine; on a provider each session \
             runs its own",
        ));
    }
    Ok(())
}

/// What a Codex session can't keep: an MCP server of the spec's that its thread's config can't
/// name (a name other than letters, digits, `-`, and `_`, as a dotted path holds it unquoted),
/// that `disabled_mcp_servers` also names, or that has no command; and resuming a thread with
/// `keep_session: false`, since a resumed thread is kept.
fn check_codex_session(spec: &RunSpec, options: &CodexOptions) -> Result<(), Error> {
    for server in &spec.additions.mcp_servers {
        if server.name.is_empty()
            || !(server.name.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::refused(format!(
                "codex: a session starts only MCP servers named with letters, digits, - and _, \
                 not {:?}",
                server.name
            )));
        }
        if options.disabled_mcp_servers.contains(&server.name) {
            return Err(Error::refused(format!(
                "codex: the MCP server {} is both in additions.mcp_servers and \
                 options.disabled_mcp_servers",
                server.name
            )));
        }
        if server.command.is_empty() {
            return Err(Error::refused(format!(
                "codex: the MCP server {} has no command",
                server.name
            )));
        }
    }
    if spec.resume.is_some() && !spec.profile.keep_session {
        return Err(Error::refused(
            "codex can't resume a thread with keep_session: false: a resumed thread is kept",
        ));
    }
    Ok(())
}

/// Whether `id` is a lowercase UUID, as [`ClaudeOptions::session_id`] takes.
fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(at, c)| match at {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_digit() || ('a'..='f').contains(&c),
        })
}

/// A run, or a session (but Claude's), on a provider keeps its session only with session carry:
/// its environment, and the session in it, is deleted when it ends.
fn check_kept_on_provider(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    name: &str,
) -> Result<(), Error> {
    if spec.profile.keep_session && placement.session.is_none() {
        return Err(Error::refused(format!(
            "{name} can't keep_session on a provider without session carry \
             (ProviderPlacement::session): its environment, and the session in it, is deleted \
             when the run ends"
        )));
    }
    Ok(())
}

/// No command, path, name, or variable eevee passes on holds a NUL byte, which no command
/// line, path, or environment can carry: one that does is refused, naming its field, before
/// anything starts, rather than failing as if the provider or the CLI couldn't run. (File
/// contents in `additions.files` may hold any byte.)
fn check_nul(spec: &RunSpec) -> Result<(), Error> {
    use std::os::unix::ffi::OsStrExt;
    type Texts<'a> = Vec<(&'static str, &'a [u8])>;
    fn strings<'a>(field: &'static str, values: &'a [String]) -> Texts<'a> {
        values
            .iter()
            .map(|value| (field, value.as_bytes()))
            .collect()
    }
    let mut texts: Texts = (text_paths(spec).into_iter())
        .chain(local_paths(spec))
        .map(|(field, path)| (field, path.as_os_str().as_bytes()))
        .collect();
    // Variables and labels, checked apart so that a refusal can name the variable.
    let mut maps: Vec<(&'static str, &BTreeMap<String, String>)> = Vec::new();
    texts.extend(spec.resume.iter().map(|id| ("resume", id.as_bytes())));
    texts.extend((spec.system_prompt.iter()).map(|prompt| ("system_prompt", prompt.as_bytes())));
    texts.extend(strings("before", &spec.before));
    texts.extend(strings("services", &spec.services));
    texts.extend(strings("after", &spec.after));
    maps.extend(spec.parent_env.iter().map(|env| ("parent_env", env)));
    texts.extend(spec.agent.model().map(|model| ("model", model.as_bytes())));
    match &spec.agent {
        Agent::Claude { options, .. } => {
            texts.extend(strings(
                "options.tools",
                options.tools.as_deref().unwrap_or_default(),
            ));
            texts.extend(strings("options.allowed_tools", &options.allowed_tools));
            texts.extend(strings(
                "options.disallowed_tools",
                &options.disallowed_tools,
            ));
            texts.extend(strings(
                "options.extra_args_unchecked",
                &options.extra_args_unchecked,
            ));
        }
        Agent::Codex { options, .. } => {
            texts.extend(strings(
                "options.disabled_mcp_servers",
                &options.disabled_mcp_servers,
            ));
            texts.extend(strings(
                "options.approved_mcp_servers",
                &options.approved_mcp_servers,
            ));
            texts.extend(strings(
                "options.extra_args_unchecked",
                &options.extra_args_unchecked,
            ));
        }
        Agent::Devin { options, .. } => {
            texts.extend(strings("options.allow", &options.allow));
            texts.extend(strings("options.deny", &options.deny));
            texts.extend(strings("options.reject", &options.reject));
            texts.extend(strings(
                "options.extra_args_unchecked",
                &options.extra_args_unchecked,
            ));
        }
        Agent::Cursor { options, .. } => {
            texts.extend(strings(
                "options.extra_args_unchecked",
                &options.extra_args_unchecked,
            ));
        }
        Agent::Acp { command, env } => {
            texts.extend(strings("agent.command", command));
            maps.push(("agent.env", env));
        }
    }
    if let Placement::Provider(placement) = &spec.placement {
        texts.extend([
            ("placement.image", placement.image.as_bytes()),
            ("placement.cpu", placement.cpu.as_bytes()),
            ("placement.memory", placement.memory.as_bytes()),
        ]);
        maps.push(("placement.labels", &placement.labels));
        texts.extend(
            (placement.from_snapshot.iter())
                .map(|snapshot| ("placement.from_snapshot", snapshot.as_bytes())),
        );
    }
    let additions = &spec.additions;
    maps.push(("additions.env", &additions.env));
    texts.extend(
        (additions.files.iter())
            .map(|(path, _, _)| ("additions.files", path.as_os_str().as_bytes())),
    );
    for server in &additions.mcp_servers {
        texts.push(("additions.mcp_servers", server.name.as_bytes()));
        texts.extend(strings("additions.mcp_servers", &server.command));
        maps.push(("additions.mcp_servers", &server.env));
    }
    texts.extend(strings("additions.hosts", &additions.hosts));
    texts.extend((additions.sockets.iter()).flat_map(|socket| {
        [
            ("additions.sockets", socket.env_path.as_bytes()),
            (
                "additions.sockets",
                socket.local_path.as_os_str().as_bytes(),
            ),
        ]
    }));
    // The refusal names the field, and a variable by its name, never quoting a value: a
    // variable's value can be a token, and any value can be megabytes long.
    let carry = "which no command line, path, or variable can carry";
    if let Some((field, _)) = texts.into_iter().find(|(_, text)| text.contains(&0)) {
        return Err(Error::refused(format!(
            "{field}: a value holds a NUL byte, {carry}"
        )));
    }
    for (field, values) in maps {
        for (key, value) in values {
            if key.contains('\0') {
                return Err(Error::refused(format!(
                    "{field}: a name holds a NUL byte, {carry}"
                )));
            }
            if value.contains('\0') {
                return Err(Error::refused(format!(
                    "{field}: the value of {key:?} holds a NUL byte, {carry}"
                )));
            }
        }
    }
    Ok(())
}

/// Every path eevee turns into text, for a CLI's flags, config, or environment, or for a
/// provider's messages, by its field.
fn text_paths(spec: &RunSpec) -> Vec<(&'static str, &Path)> {
    let mut paths: Vec<(&'static str, &Path)> = vec![
        ("workdir", &spec.workdir),
        ("transcript_dir", &spec.transcript_dir),
    ];
    paths.extend(named("profile.folders", &spec.profile.folders));
    if let Agent::Devin { options, .. } = &spec.agent {
        paths.extend(named("options.answer_file", &options.answer_file));
        paths.extend(named("options.sessions_dir", &options.sessions_dir));
    }
    if let Placement::Provider(placement) = &spec.placement {
        paths.extend(named("placement.read_only", &placement.read_only));
        paths.extend(named("placement.outputs", &placement.outputs));
        paths.extend(
            (placement.mounts.iter()).map(|mount| ("placement.mounts", mount.at.as_path())),
        );
        paths.extend(named("placement.start_in", &placement.start_in));
    }
    paths
}

/// Each of `paths`, by its `field`.
fn named<'a>(
    field: &'static str,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> impl Iterator<Item = (&'static str, &'a Path)> {
    paths.into_iter().map(move |path| (field, path.as_path()))
}

/// The paths eevee only opens on this machine, by their field: a mount's file or folder, and a
/// carried session's archives and the folder its outputs come back into.
fn local_paths(spec: &RunSpec) -> Vec<(&'static str, &Path)> {
    let Placement::Provider(placement) = &spec.placement else {
        return Vec::new();
    };
    let mut paths: Vec<(&'static str, &Path)> = (placement.mounts.iter())
        .map(|mount| ("placement.mounts", mount.local.as_path()))
        .collect();
    paths.extend((placement.session.iter()).flat_map(|session| {
        (session.restore.iter())
            .chain([&session.save])
            .chain(session.outputs.iter())
            .map(|path| ("placement.session", path.as_path()))
    }));
    paths
}

/// The values a CLI's command line carries after a flag, or as a positional argument, are read as
/// values: a session id or model name is refused when empty, starting with `-`, or holding
/// whitespace or a control character; a folder or Claude tool name starting with `-` is refused.
/// (Those that a CLI takes as `--flag=value` go that way too.)
fn check_cli_values(spec: &RunSpec) -> Result<(), Error> {
    let word = |field: &str, value: &str| {
        if value.is_empty()
            || value.starts_with('-')
            || value.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(Error::refused(format!(
                "{field} {value:?} is empty, starts with -, or holds whitespace or a control \
                 character; the CLI could read it as a flag"
            )));
        }
        Ok(())
    };
    if let Some(id) = &spec.resume {
        word("resume", id)?;
    }
    if let Some(model) = spec.agent.model() {
        word("model", model)?;
    }
    let dashed = |field: &str, value: &str| {
        if value.starts_with('-') {
            return Err(Error::refused(format!(
                "{field} {value:?} starts with -, which the CLI would read as a flag"
            )));
        }
        Ok(())
    };
    dashed("workdir", &spec.workdir.to_string_lossy())?;
    for folder in &spec.profile.folders {
        dashed("profile.folders", &folder.to_string_lossy())?;
    }
    if let Agent::Claude { options, .. } = &spec.agent {
        for tool in options.tools.iter().flatten() {
            dashed("claude: options.tools", tool.trim())?;
        }
    }
    Ok(())
}

/// The spec's `transcript_dir` is an absolute path without `..`, or empty with a workdir that is
/// one and isn't `/`.
fn check_transcript_dir(spec: &RunSpec) -> Result<(), Error> {
    // The run folder is made under it, which checks that it is outside the workdir by
    // comparing paths: a relative one, or one through `..`, could land it inside. An empty
    // one means the workdir's parent, so the workdir must then be such a path, not `/`.
    let plain = |path: &Path| {
        path.is_absolute()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
    };
    if spec.transcript_dir.as_os_str().is_empty() {
        if !plain(&spec.workdir) || spec.workdir.parent().is_none() {
            return Err(Error::refused(format!(
                "transcript_dir is empty, which means the workdir's parent, so workdir {} \
                 must be an absolute path without .., and not /",
                spec.workdir.display()
            )));
        }
    } else if !plain(&spec.transcript_dir) {
        return Err(Error::refused(format!(
            "transcript_dir {} must be an absolute path without ..",
            spec.transcript_dir.display()
        )));
    }
    Ok(())
}

/// Every path eevee turns into text for a CLI's flags, config, or environment, or for a
/// provider's messages ([`text_paths`]), is valid UTF-8: one that isn't would crash the encoding
/// or change on the way, so it is refused, by name.
fn check_utf8(spec: &RunSpec) -> Result<(), Error> {
    match text_paths(spec)
        .into_iter()
        .find(|(_, path)| path.to_str().is_none())
    {
        Some((field, path)) => Err(Error::refused(format!(
            "{field}: {} isn't valid UTF-8, which a CLI's flags and config need",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// Each permission rule in `rules`, the list `field`, is neither empty nor padded with
/// whitespace: whether a CLI trims one is its own, so eevee doesn't guess.
fn check_rules(cli: &str, field: &str, rules: &[String]) -> Result<(), Error> {
    match rules
        .iter()
        .find(|rule| rule.is_empty() || rule.trim() != rule.as_str() || rule.starts_with('-'))
    {
        Some(rule) => Err(Error::refused(format!(
            "{cli}: {field} holds the rule {rule:?}, which is empty, has whitespace around it, \
             or starts with -, which the CLI would read as a flag"
        ))),
        None => Ok(()),
    }
}

/// Refuses [`DevinOptions::reject`] rules its hook can't evaluate, or that are empty or padded.
pub(crate) fn check_reject(rules: &[String]) -> Result<(), Error> {
    check_rules("devin", "options.reject", rules)?;
    match rules.iter().find(|rule| !rejectable(rule)) {
        Some(rule) => Err(Error::refused(format!(
            "devin: options.reject holds the rule {rule:?}; its hook takes only Exec(prefix), \
             Write(glob), and Read(glob), so give any other rule as options.deny"
        ))),
        None => Ok(()),
    }
}

/// Whether a [`DevinOptions::reject`] rule is one its hook evaluates: `Exec`, `Write`, or `Read`,
/// with something inside its parentheses. Not `Edit`, which Devin's deny rules don't know, so a
/// call the hook let through would run.
fn rejectable(rule: &str) -> bool {
    ["Exec", "Write", "Read"].iter().any(|kind| {
        (rule.strip_prefix(kind))
            .and_then(|rest| rest.strip_prefix('('))
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|inside| !inside.trim().is_empty())
    })
}

/// A login fits its placement: a secret exists only in a provider's environment, which can't
/// reach the login stored on this machine; a custom ACP agent has no secret to sign in with; and
/// a provider's labels fit the contract's rule, and its `additions.hosts` are plain host names.
fn check_placement(spec: &RunSpec) -> Result<(), Error> {
    match (&spec.placement, &spec.login) {
        (Placement::Local, _) if !spec.before.is_empty() => Err(Error::refused(
            "before commands run only in a provider's environment; on this machine, run them \
             before the run",
        )),
        (Placement::Local, _) if !spec.services.is_empty() => Err(Error::refused(
            "services run only in a provider's environment; on this machine, start them before \
             the run",
        )),
        (Placement::Local, _) if !spec.after.is_empty() => Err(Error::refused(
            "after commands run on a provider only; on this machine, run them after the run",
        )),
        (Placement::Local, Login::Secret) => Err(Error::refused(
            "a secret login needs a provider placement: the provider holds the secret, and this \
             machine has none to give the CLI",
        )),
        (Placement::Provider(_), Login::Stored) => Err(Error::refused(
            "a provider placement needs a secret login: the login stored on this machine doesn't \
             reach a provider's environment",
        )),
        (Placement::Provider(_), Login::Secret) if matches!(spec.agent, Agent::Acp { .. }) => {
            Err(Error::refused(
                "an ACP agent has no provider secret to sign in with; it runs only on this machine",
            ))
        }
        (Placement::Provider(placement), _) => {
            if let Some(problem) = labels_problem(&placement.labels) {
                return Err(Error::refused(format!("placement.labels: {problem}")));
            }
            if let Some(host) = spec
                .additions
                .hosts
                .iter()
                .find(|host| !crate::provider::login::plain_host(host))
            {
                return Err(Error::refused(format!(
                    "additions.hosts: {host:?} isn't a plain host name (lowercase letters, \
                     digits, `.`, and `-`, with a dot; no scheme, port, path, or wildcard), as \
                     the provider's allowlist takes it"
                )));
            }
            if placement.setup_timeout.is_zero() {
                return Err(Error::refused(
                    "placement.setup_timeout is zero, which leaves no time to create the \
                     environment",
                ));
            }
            if placement.from_snapshot.as_deref() == Some("") {
                return Err(Error::refused("placement.from_snapshot is empty"));
            }
            match placement.environment.as_deref() {
                Some("") => return Err(Error::refused("placement.environment is empty")),
                Some(_) if placement.from_snapshot.is_none() => {
                    return Err(Error::refused(
                        "placement.environment names an environment, but from_snapshot names \
                         no snapshot it was made from",
                    ));
                }
                Some(_) if placement.session.is_some() => {
                    return Err(Error::refused(
                        "placement.environment can't carry a session (placement.session): a \
                         carried run's folder is the same in every run, so two in one \
                         environment would share it, and a carried session pauses by deleting \
                         its environment",
                    ));
                }
                Some(_)
                    if (placement.mounts.iter())
                        .any(|mount| mount.at.starts_with(SNAPSHOT_FOLDER)) =>
                {
                    return Err(Error::refused(format!(
                        "placement.environment can't take a mount in {SNAPSHOT_FOLDER}: what it \
                         put over the snapshot's files would stay for the next run there"
                    )));
                }
                Some(_) if !spec.services.is_empty() => {
                    return Err(Error::refused(
                        "placement.environment can't start services: one that detaches, as a \
                         database server does, would outlive the run there, and the next run's \
                         would fail to start; start them in the environment before its runs",
                    ));
                }
                _ => {}
            }
            check_read_only(&spec.workdir, &placement.read_only)?;
            check_mounts(placement)?;
            check_start(spec, placement)?;
            check_carry(spec, placement)?;
            check_sockets(spec, placement)
        }
        _ => Ok(()),
    }
}

/// Each read-only input is a plain relative path (no `..`, no root, not empty) through no link
/// to a regular file, a folder, or a link in the workdir: what the put's tar carries, with the
/// mode it says (anything else isn't put, and a path through a link isn't where the tar puts
/// it).
fn check_read_only(workdir: &Path, paths: &[PathBuf]) -> Result<(), Error> {
    for path in paths {
        let plain = path.components().next().is_some()
            && path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
        if !plain {
            return Err(Error::refused(format!(
                "placement.read_only: {:?} must be a plain path relative to the workdir, \
                 without `..`",
                path.display().to_string()
            )));
        }
        // Every folder on the way is a folder, not a link to one.
        let mut here = workdir.to_path_buf();
        let parts: Vec<_> = path.components().collect();
        for (at, part) in parts.iter().enumerate() {
            here.push(part);
            let kind = match here.symlink_metadata() {
                Ok(metadata) => metadata.file_type(),
                Err(_) => {
                    return Err(Error::refused(format!(
                        "placement.read_only: {} isn't in the workdir {}",
                        path.display(),
                        workdir.display()
                    )));
                }
            };
            let last = at + 1 == parts.len();
            if !last && kind.is_symlink() {
                return Err(Error::refused(format!(
                    "placement.read_only: {} goes through the link {}, which the put keeps as \
                     a link, so nothing arrives at {}",
                    path.display(),
                    here.display(),
                    path.display()
                )));
            }
            if last && !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
                return Err(Error::refused(format!(
                    "placement.read_only: {} isn't a regular file, a folder, or a link, so the \
                     put doesn't carry it",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Whether `path` is a plain absolute path: `/`, then only names, without `..`.
fn plain_absolute(path: &Path) -> bool {
    let mut parts = path.components();
    parts.next() == Some(std::path::Component::RootDir)
        && parts.all(|part| matches!(part, std::path::Component::Normal(_)))
}

/// Session carry ([`ProviderPlacement::session`]) fits the run: a CLI whose session store eevee
/// knows on a provider (not Cursor's), a run that keeps its session, and a resume only from an
/// archive it restores.
fn check_carry(spec: &RunSpec, placement: &ProviderPlacement) -> Result<(), Error> {
    let Some(session) = &placement.session else {
        return Ok(());
    };
    if let Agent::Cursor { .. } = spec.agent {
        return Err(Error::refused(
            "cursor can't carry a session on a provider: run_once runs it only at level none, \
             which keeps no chat, and eevee doesn't know where its agent keeps chats there",
        ));
    }
    if !spec.profile.keep_session {
        return Err(Error::refused(
            "session carry saves the CLI's session, so the run must keep it: keep_session: true",
        ));
    }
    if spec.resume.is_some() && session.restore.is_none() {
        return Err(Error::refused(
            "resume on a provider needs a session archive to restore (session.restore): a new \
             environment holds no session",
        ));
    }
    Ok(())
}

/// `cli`, with `settings: none`, runs in an isolated home, where it keeps `kept` (`sessions`,
/// or Cursor's `its chat`), removed when the run ends: so it can't keep its session, or resume
/// one (a `held`), unless the run carries its session ([`ProviderPlacement::session`]), whose
/// archive keeps it.
fn check_isolated_session(spec: &RunSpec, cli: &str, kept: &str, held: &str) -> Result<(), Error> {
    if carries_session(spec) {
        return Ok(());
    }
    if spec.profile.keep_session {
        return Err(Error::refused(format!(
            "{cli} can't keep_session with settings: none: its isolated home, where it keeps \
             {kept}, is removed when the run ends"
        )));
    }
    if spec.resume.is_some() {
        return Err(Error::refused(format!(
            "{cli} can't resume with settings: none: its isolated home holds no {held}"
        )));
    }
    Ok(())
}

/// Whether the run carries its CLI's session across provider runs
/// ([`ProviderPlacement::session`]), so its home, though fresh, can keep and resume one.
fn carries_session(spec: &RunSpec) -> bool {
    matches!(&spec.placement, Placement::Provider(placement) if placement.session.is_some())
}

/// A provider run's start folder ([`ProviderPlacement::start_in`]) is a plain absolute path at
/// or under [`SNAPSHOT_FOLDER`], with the snapshot it is in, and not for a CLI that needs an
/// empty folder to start in; each of the profile's `folders` is a plain absolute path in the
/// snapshot's folder, with a snapshot, or at or under a mount's `at`: nothing else of this
/// machine is put in the environment.
fn check_start(spec: &RunSpec, placement: &ProviderPlacement) -> Result<(), Error> {
    let snapshot = Path::new(SNAPSHOT_FOLDER);
    if let Some(start) = &placement.start_in {
        if !plain_absolute(start) {
            return Err(Error::refused(format!(
                "placement.start_in: {:?} must be a plain absolute path, without `..`",
                start.display().to_string()
            )));
        }
        if !start.starts_with(snapshot) {
            return Err(Error::refused(format!(
                "placement.start_in: {} must be {SNAPSHOT_FOLDER} or a folder in it, where the \
                 snapshot is",
                start.display()
            )));
        }
        if placement.from_snapshot.is_none() {
            return Err(Error::refused(format!(
                "placement.start_in: {} is in the snapshot's folder, but from_snapshot names no \
                 snapshot",
                start.display()
            )));
        }
        let empty = match (&spec.agent, spec.profile.level) {
            (Agent::Devin { .. }, Level::None | Level::ReadOnly) => Some("devin"),
            (Agent::Cursor { .. }, _) => Some("cursor"),
            _ => None,
        };
        if let Some(cli) = empty {
            return Err(Error::refused(format!(
                "{cli} can't start in placement.start_in at level {}: it needs an empty folder \
                 to start in, as it can't turn its reading tools off",
                spec.profile.level.name()
            )));
        }
    }
    for folder in &spec.profile.folders {
        if !plain_absolute(folder) {
            return Err(Error::refused(format!(
                "profile.folders: {:?} must be a plain absolute path, without `..`, on a provider",
                folder.display().to_string()
            )));
        }
        let in_snapshot = placement.from_snapshot.is_some() && folder.starts_with(snapshot);
        let on_mount = (placement.mounts.iter()).any(|mount| folder.starts_with(&mount.at));
        if !in_snapshot && !on_mount {
            return Err(Error::refused(format!(
                "profile.folders: {} must be in the snapshot ({SNAPSHOT_FOLDER}, with \
                 from_snapshot) or on a mount: nothing else of this machine is put in the \
                 environment",
                folder.display()
            )));
        }
    }
    Ok(())
}

/// Whether the plain absolute `path` is `/`, the folder holding the run's folders (`/tmp`), or
/// in a run's folder (`/tmp/eevee-run-…`), where eevee puts the run's own files.
fn holds_or_in_run_folder(path: &Path) -> bool {
    let prefix = Path::new(crate::provider::prepare::ROOT_PREFIX);
    let parent = prefix.parent().expect("the run's folder has a parent");
    let name = prefix
        .file_name()
        .expect("the run's folder has a name")
        .to_string_lossy();
    if parent.starts_with(path) {
        return true;
    }
    match path.strip_prefix(parent) {
        Ok(rest) => rest
            .components()
            .next()
            .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with(&*name)),
        Err(_) => false,
    }
}

/// The mount that puts something at `path` in the environment: one at `path`, or a folder
/// mount holding something at `path`'s place in it.
fn mount_putting<'a>(placement: &'a ProviderPlacement, path: &Path) -> Option<&'a Mount> {
    placement
        .mounts
        .iter()
        .find(|mount| match path.strip_prefix(&mount.at) {
            Ok(rest) if rest.as_os_str().is_empty() => true,
            Ok(rest) => mount.local.join(rest).symlink_metadata().is_ok(),
            Err(_) => false,
        })
}

/// Each socket bridge's `env_path` is a plain absolute path of at most 108 bytes, spelled
/// plainly (no `//`, `/./`, or `/` at its end, so no two spellings name one socket), outside
/// the run's folder, at, above, or under no other bridge's, and its `local_path` absolute. The
/// relay's socket would stand where the run reads a file back, or where a mount puts something, so an
/// `env_path` at, above, or under an output or Devin's answer file is refused, as is one at or
/// above a mount's `at`, or at something a folder mount puts.
fn check_sockets(spec: &RunSpec, placement: &ProviderPlacement) -> Result<(), Error> {
    let sockets = &spec.additions.sockets;
    // Devin's answer file there: absolute, or relative to where it starts, which is the run's
    // own workdir, where no socket can be, unless it starts in the snapshot.
    let answer = match &spec.agent {
        Agent::Devin { options, .. } => (options.answer_file.as_ref()).and_then(|file| {
            match (file.is_absolute(), &placement.start_in) {
                (true, _) => Some(file.clone()),
                (false, Some(start)) => Some(start.join(file)),
                (false, None) => None,
            }
        }),
        _ => None,
    };
    let reads_back = (placement.outputs.iter().map(|output| ("output", output)))
        .chain(answer.iter().map(|answer| ("Devin's answer file", answer)));
    let reads_back: Vec<_> = reads_back.collect();
    if sockets.len() > crate::provider::bridge::MAX_BRIDGES {
        return Err(Error::refused(format!(
            "additions.sockets: {} bridges, over the {} one relay serves",
            sockets.len(),
            crate::provider::bridge::MAX_BRIDGES
        )));
    }
    for (index, socket) in sockets.iter().enumerate() {
        let env_path = Path::new(&socket.env_path);
        let plainly =
            env_path.components().collect::<PathBuf>().as_os_str() == env_path.as_os_str();
        if !plain_absolute(env_path) || !plainly || socket.env_path.chars().any(char::is_control) {
            return Err(Error::refused(format!(
                "additions.sockets: {:?} must be a plain absolute path, without `..`, `//`, \
                 `/./`, a `/` at its end, or control characters",
                socket.env_path
            )));
        }
        if socket.env_path.len() > crate::provider::bridge::MAX_ENV_PATH {
            return Err(Error::refused(format!(
                "additions.sockets: {} is too long for a socket's path: over {} bytes",
                socket.env_path,
                crate::provider::bridge::MAX_ENV_PATH
            )));
        }
        if holds_or_in_run_folder(env_path) {
            return Err(Error::refused(format!(
                "additions.sockets: {} is, holds, or is in the run's folder ({}…), whose files \
                 are eevee's own",
                socket.env_path,
                crate::provider::prepare::ROOT_PREFIX
            )));
        }
        if sockets[..index]
            .iter()
            .any(|other| other.env_path == socket.env_path)
        {
            return Err(Error::refused(format!(
                "additions.sockets: {} is given twice",
                socket.env_path
            )));
        }
        if let Some(other) = sockets[..index].iter().find(|other| {
            let other = Path::new(&other.env_path);
            other.starts_with(env_path) || env_path.starts_with(other)
        }) {
            return Err(Error::refused(format!(
                "additions.sockets: {} is above or under the bridge at {}, where one socket \
                 would stand in place of the other's folder",
                socket.env_path, other.env_path
            )));
        }
        if !socket.local_path.is_absolute() {
            return Err(Error::refused(format!(
                "additions.sockets: the local path {} must be absolute",
                socket.local_path.display()
            )));
        }
        if let Some((what, path)) = (reads_back.iter())
            .find(|(_, path)| path.starts_with(env_path) || env_path.starts_with(path))
        {
            return Err(Error::refused(format!(
                "additions.sockets: {} is at, above, or under the {what} {}, which the run \
                 reads back after its CLI, where the relay's socket would stand",
                socket.env_path,
                path.display()
            )));
        }
        let mount = (placement.mounts.iter())
            .find(|mount| mount.at.starts_with(env_path))
            .or_else(|| mount_putting(placement, env_path));
        if let Some(mount) = mount {
            return Err(Error::refused(format!(
                "additions.sockets: {} is at or above the mount at {}, or at something it \
                 puts, where the relay can't listen",
                socket.env_path,
                mount.at.display()
            )));
        }
    }
    Ok(())
}

/// Each mount's `at` is a plain absolute path outside the run's folder and no other mount's, and
/// its `local` a file or a folder; each output a plain absolute path outside the run's folder
/// that no mount puts.
fn check_mounts(placement: &ProviderPlacement) -> Result<(), Error> {
    for (index, mount) in placement.mounts.iter().enumerate() {
        let at = &mount.at;
        if !plain_absolute(at) {
            return Err(Error::refused(format!(
                "placement.mounts: {:?} must be a plain absolute path, without `..`",
                at.display().to_string()
            )));
        }
        if holds_or_in_run_folder(at) {
            return Err(Error::refused(format!(
                "placement.mounts: {} is, holds, or is in the run's folder ({}…), where eevee \
                 puts the run's own files",
                at.display(),
                crate::provider::prepare::ROOT_PREFIX
            )));
        }
        if let Some(other) = placement.mounts[..index]
            .iter()
            .find(|other| at.starts_with(&other.at) || other.at.starts_with(at))
        {
            return Err(Error::refused(format!(
                "placement.mounts: {} and {} overlap: one is at or under the other",
                at.display(),
                other.at.display()
            )));
        }
        match std::fs::metadata(&mount.local) {
            Ok(metadata) if metadata.is_file() || metadata.is_dir() => {}
            Ok(_) => {
                return Err(Error::refused(format!(
                    "placement.mounts: {} isn't a file or a folder, so the put doesn't carry it",
                    mount.local.display()
                )));
            }
            Err(e) => {
                return Err(Error::refused(format!(
                    "placement.mounts: {} is missing or can't be read: {e}",
                    mount.local.display()
                )));
            }
        }
    }
    for output in &placement.outputs {
        if !plain_absolute(output) {
            return Err(Error::refused(format!(
                "placement.outputs: {:?} must be a plain absolute path, without `..`",
                output.display().to_string()
            )));
        }
        if holds_or_in_run_folder(output) {
            return Err(Error::refused(format!(
                "placement.outputs: {} is, holds, or is in the run's folder ({}…), whose files \
                 are eevee's own",
                output.display(),
                crate::provider::prepare::ROOT_PREFIX
            )));
        }
        if let Some(mount) = placement
            .mounts
            .iter()
            .find(|mount| mount.at.starts_with(output) && mount.at != *output)
        {
            return Err(Error::refused(format!(
                "placement.outputs: {} is a folder above the mount at {}, so it can't be a \
                 file the CLI writes",
                output.display(),
                mount.at.display()
            )));
        }
        if let Some(mount) = mount_putting(placement, output) {
            return Err(Error::refused(format!(
                "placement.outputs: {} is put by the mount at {}, so what it put could become \
                 the run's output",
                output.display(),
                mount.at.display()
            )));
        }
    }
    Ok(())
}

/// Codex, Devin, and Cursor with `settings: none` run in an isolated home, which a variable in
/// `additions.env` naming where their files are would undo; with the user's settings a product
/// may name the user's home.
fn check_isolated_env(spec: &RunSpec) -> Result<(), Error> {
    let cli = match &spec.agent {
        Agent::Codex { .. } => "codex",
        Agent::Devin { .. } => "devin",
        Agent::Cursor { .. } => "cursor",
        Agent::Claude { .. } | Agent::Acp { .. } => return Ok(()),
    };
    if spec.profile.settings == Settings::User {
        return Ok(());
    }
    match ISOLATED_HOME_ENV
        .iter()
        .find(|key| spec.additions.env.contains_key(**key))
    {
        Some(key) => Err(Error::refused(format!(
            "{cli}: additions.env sets {key}, but settings: none runs {cli} in an isolated \
             home, which {key} would point back at the user's files"
        ))),
        None => Ok(()),
    }
}

/// A custom ACP agent's settings and modes are its own, so eevee can enforce none of the shared
/// settings: it runs only when they ask for nothing it would have to turn off.
fn check_acp(profile: &Profile) -> Result<(), Error> {
    let cant = |setting: &str| {
        Err(Error::refused(format!(
            "an ACP agent can't enforce {setting}: eevee doesn't know its settings, so it runs \
             only with settings: user, network: true, web: true, no folders, no effort, and \
             keep_session: true"
        )))
    };
    if profile.settings == Settings::None {
        return cant("settings: none");
    }
    if !profile.network {
        return cant("network: false");
    }
    if !profile.web {
        return cant("web: false");
    }
    if !profile.folders.is_empty() {
        return cant("folders");
    }
    if profile.effort.is_some() {
        return cant("effort");
    }
    if !profile.keep_session {
        return cant("keep_session: false");
    }
    Ok(())
}

/// The project settings Claude's `--setting-sources project` loads from a workdir.
const CLAUDE_PROJECT_SETTINGS: [&str; 2] = [".claude/settings.json", ".claude/settings.local.json"];

/// Claude's built-in tools that run commands.
const CLAUDE_COMMAND_TOOLS: [&str; 2] = ["Bash", "PowerShell"];
/// The context windows, in tokens, a session's auto-compaction can keep it within.
const CONTEXT_BUDGETS: [u32; 4] = [200_000, 300_000, 400_000, 500_000];

/// A context budget, `field`, is one of [`CONTEXT_BUDGETS`], or none.
pub(crate) fn check_context_budget(field: &str, tokens: Option<u32>) -> Result<(), Error> {
    match tokens {
        Some(tokens) if !CONTEXT_BUDGETS.contains(&tokens) => Err(Error::refused(format!(
            "{field} must be 200000, 300000, 400000, or 500000 tokens, not {tokens}"
        ))),
        _ => Ok(()),
    }
}

/// Claude's web search and fetch tools.
pub(crate) const CLAUDE_WEB_TOOLS: [&str; 2] = ["WebFetch", "WebSearch"];

/// Claude's default tool set as `--tools default` names it: what matters to the checks, its
/// shell and web tools.
const CLAUDE_DEFAULT_TOOLS: [&str; 4] = ["Bash", "PowerShell", "WebFetch", "WebSearch"];

/// The tool names Claude reads from `tools`, which eevee joins with commas into one `--tools`,
/// as Claude 2.1.314 parses it: split on commas and on spaces outside parentheses, each name
/// the part before any `(` (a rule such as `Bash(git *)` names `Bash`), and `default` or
/// `preset:default` (in any case) as Claude's default set, which holds its shell and web tools.
/// Fails closed: an empty name between commas, another `preset:`, and parentheses that don't
/// balance are refused, so nothing the check can't read reaches Claude. A list that is empty
/// altogether is no tools.
fn claude_tool_names(tools: &[String]) -> Result<Vec<String>, Error> {
    let joined = tools.join(",");
    if joined.trim().is_empty() {
        return Ok(Vec::new());
    }
    let unreadable = |why: &str| Error::refused(format!("claude: options.tools {joined:?} {why}"));
    // The comma-separated parts, then each one's space-separated words, outside parentheses.
    let mut parts: Vec<Vec<String>> = vec![Vec::new()];
    let mut word = String::new();
    let mut depth = 0usize;
    for c in joined.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return Err(unreadable("has parentheses that don't balance")),
            ')' => depth -= 1,
            _ => {}
        }
        let parted = depth == 0 && (c == ',' || c.is_whitespace());
        if !parted {
            word.push(c);
            continue;
        }
        let part = parts.last_mut().expect("one part at least");
        if !word.is_empty() {
            part.push(std::mem::take(&mut word));
        }
        if c == ',' {
            parts.push(Vec::new());
        }
    }
    if depth != 0 {
        return Err(unreadable("has parentheses that don't balance"));
    }
    if !word.is_empty() {
        parts.last_mut().expect("one part at least").push(word);
    }
    if parts.iter().any(Vec::is_empty) {
        return Err(unreadable("holds an empty name between commas"));
    }
    let mut names = Vec::new();
    for word in parts.into_iter().flatten() {
        let name = word.split('(').next().unwrap_or_default().to_string();
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "default" | "preset:default" => names.extend(CLAUDE_DEFAULT_TOOLS.map(String::from)),
            _ if lower.starts_with("preset:") => {
                return Err(unreadable(&format!(
                    "names the preset {name}, which eevee can't check; name the tools instead"
                )));
            }
            _ => names.push(name),
        }
    }
    Ok(names)
}

/// `provider`: whether the run is on a provider, whose environment holds no settings or MCP
/// servers of the user's.
fn check_claude(profile: &Profile, options: &ClaudeOptions, provider: bool) -> Result<(), Error> {
    check_rules("claude", "options.allowed_tools", &options.allowed_tools)?;
    check_rules(
        "claude",
        "options.disallowed_tools",
        &options.disallowed_tools,
    )?;
    let tools = options.tools.as_deref();
    let listed = claude_tool_names(tools.unwrap_or_default())?;
    let names = |set: &[&str]| -> Vec<String> {
        set.iter()
            .filter(|tool| listed.iter().any(|name| name.eq_ignore_ascii_case(tool)))
            .map(|tool| tool.to_string())
            .collect()
    };
    if profile.level == Level::None && tools.is_some() {
        return Err(Error::refused(
            "claude: level none has no tools, but options.tools names some",
        ));
    }
    if profile.effort == Some(Effort::Minimal) {
        return Err(Error::refused(
            "claude takes no effort minimal; its lowest is low",
        ));
    }
    if profile.effort == Some(Effort::Ultra) {
        return Err(Error::refused(
            "claude takes no effort ultra; its highest is max",
        ));
    }
    if profile.level == Level::ReadOnly && profile.settings == Settings::User {
        return Err(Error::refused(
            "claude can't keep read_only with settings: user: the user's allow rules would \
             approve more than reads",
        ));
    }
    // Auto mode with settings off has no source here, and `--setting-sources project` without
    // `--strict-mcp-config` would still load the user's and the workdir's MCP servers. On a
    // provider the environment's fresh home holds none of the user's, and the run loads no MCP
    // server at all (`--strict-mcp-config`, as at `read_only`).
    if profile.level == Level::Auto && profile.settings == Settings::None && !provider {
        return Err(Error::refused(
            "claude can't keep auto with settings: none: the user's and the workdir's MCP \
             servers would still load",
        ));
    }
    // A workdir's own project settings matter only to the forms that load them, run_once's
    // `--setting-sources project`, which refuses them there (`once::claude`); a session with
    // settings off loads no settings files at all (`--setting-sources=`).
    check_context_budget("claude: context_budget", options.context_budget)?;
    if let Some(budget) = options.budget_usd
        && !(budget.is_finite() && budget >= 0.0)
    {
        return Err(Error::refused(format!(
            "claude: budget_usd must be a finite amount of at least 0, not {budget}"
        )));
    }
    // Without a list of its own, every level but none and read_only has Claude's default
    // tools, the shell included.
    let commands = match profile.level {
        Level::None => false,
        Level::ReadOnly => !names(&CLAUDE_COMMAND_TOOLS).is_empty(),
        Level::Ask | Level::Auto | Level::Full => {
            tools.is_none() || !names(&CLAUDE_COMMAND_TOOLS).is_empty()
        }
    };
    if commands && !profile.network {
        return Err(Error::refused(format!(
            "claude can't enforce network: false at level {}: its commands can reach the \
             network",
            profile.level.name()
        )));
    }
    // At ask, auto, and full the user's settings load the user's MCP servers (only none and
    // read_only pass `--strict-mcp-config` with them), and their tools can reach the network.
    if !profile.network
        && profile.settings == Settings::User
        && matches!(profile.level, Level::Ask | Level::Auto | Level::Full)
    {
        return Err(Error::refused(format!(
            "claude can't enforce network: false at level {} with settings: user: the user's \
             MCP servers would load, and their tools can reach the network",
            profile.level.name()
        )));
    }
    let web = names(&CLAUDE_WEB_TOOLS);
    if !profile.web && !web.is_empty() {
        return Err(Error::refused(format!(
            "claude: web: false, but options.tools names {}",
            web.join(", ")
        )));
    }
    Ok(())
}

/// The project config Codex reads from a workdir.
const CODEX_PROJECT_CONFIG: &str = ".codex/config.toml";

fn check_codex(spec: &RunSpec, options: &CodexOptions) -> Result<(), Error> {
    let profile = &spec.profile;
    let settings_user = profile.settings == Settings::User;
    // Settings off ignore only the user's config; a project's own would still load, from each
    // folder between the repository's root and the workdir. On a provider only the workdir goes.
    if !settings_user {
        let folders = match spec.placement {
            Placement::Local => project_folders(spec, &[".git"], false),
            Placement::Provider(_) => vec![spec.workdir.clone()],
        };
        if let Some(found) = folders
            .iter()
            .find_map(|folder| project_config(folder, CODEX_PROJECT_CONFIG))
        {
            return Err(Error::refused(format!(
                "codex can't keep settings: none under a project's own config: {found}"
            )));
        }
    }
    // MCP tools run outside Codex's sandbox, and the user's config would load the user's.
    if settings_user && matches!(profile.level, Level::None | Level::ReadOnly) {
        return Err(Error::refused(format!(
            "codex can't keep {} with settings: user: the user's MCP servers would load, and \
             their tools run outside its sandbox",
            profile.level.name()
        )));
    }
    if profile.level == Level::ReadOnly && profile.network {
        return Err(Error::refused(
            "codex can't give network: true at read_only: its read-only sandbox has no network",
        ));
    }
    if profile.level == Level::Full && !profile.network {
        return Err(Error::refused(
            "codex can't enforce network: false at level full: without its sandbox its commands \
             can reach the network",
        ));
    }
    // The user's config loads the user's MCP servers, whose tools run outside Codex's sandbox
    // and can reach the network; `disabled_mcp_servers` turns off only those it names.
    if !profile.network && settings_user {
        return Err(Error::refused(format!(
            "codex can't enforce network: false at level {} with settings: user: the user's MCP \
             servers would load, and their tools run outside its sandbox and can reach the network",
            profile.level.name()
        )));
    }
    if !settings_user {
        check_isolated_session(spec, "codex", "sessions", "session")?;
    }
    if !options.disabled_mcp_servers.is_empty() && !settings_user {
        return Err(Error::refused(
            "codex: disabled_mcp_servers names servers, but settings: none loads none",
        ));
    }
    // Only the spec's own servers' tables in the thread's config can take the approval mode.
    if let Some(name) = (options.approved_mcp_servers.iter())
        .find(|name| !spec.additions.mcp_servers.iter().any(|s| &s.name == *name))
    {
        return Err(Error::refused(format!(
            "codex: options.approved_mcp_servers names {name:?}, which isn't one of \
             additions.mcp_servers"
        )));
    }
    // Codex reads `-c mcp_servers."x".enabled` as another server, named with the quotes, so a
    // name a dotted path can't hold unquoted would stay on.
    if let Some(name) = options.disabled_mcp_servers.iter().find(|name| {
        name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }) {
        return Err(Error::refused(format!(
            "codex can't turn off the MCP server {name:?}: only names of letters, digits, - and _ \
             can be turned off"
        )));
    }
    check_context_budget("codex: context_budget", options.context_budget)?;
    Ok(())
}

/// Devin's project config folder in a workdir: its `config.json` and `config.local.json`
/// (permissions, hooks, and imports), `mcp_config.json` and `mcp_config.local.json`, and
/// `hooks.v1.json`, which load whatever `--config` says.
const DEVIN_PROJECT_CONFIG: &str = ".devin";

/// The project files Devin loads from each folder between the repository's root and its workdir:
/// its config, hooks, and MCP servers, and the files of other tools it imports that can hold
/// hooks or MCP servers (Claude's, Cursor's, OpenCode's, Zed's).
pub(crate) const DEVIN_PROJECT_FILES: [&str; 11] = [
    ".devin/config.json",
    ".devin/config.local.json",
    ".devin/hooks.v1.json",
    ".devin/mcp_config.json",
    ".devin/mcp_config.local.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".mcp.json",
    ".cursor/mcp.json",
    "opencode.json",
    ".zed/settings.json",
];

/// Refuses what Devin can't keep of `spec`: among them a workdir holding Devin's own `.devin`
/// config with `settings: none` below `full`, where its allow rules and hooks would loosen the
/// run. At `full`, which runs `settings: none` only on a provider, it loads: Devin already runs
/// every call but those the deny rules name, and a project's allow rules don't override them.
/// The repository's hooks and MCP servers then start in the environment, and a server that
/// needs a host the environment doesn't reach fails while the run goes on.
fn check_devin(spec: &RunSpec, options: &DevinOptions) -> Result<(), Error> {
    check_rules("devin", "options.allow", &options.allow)?;
    check_rules("devin", "options.deny", &options.deny)?;
    check_reject(&options.reject)?;
    let profile = &spec.profile;
    let level = profile.level.name();
    let settings_none = profile.settings == Settings::None;
    match (profile.level, profile.settings) {
        // Devin can't turn its tools off; with the user's settings, the user's hooks would
        // still run and the user's plugins and MCP servers load.
        (Level::None, Settings::User) => {
            return Err(Error::refused(
                "devin can't keep none with settings: user: the user's hooks, plugins, and MCP \
                 servers would load",
            ));
        }
        // A provider's environment is fresh: it holds none of the user's files, only the
        // workdir eevee puts, whose own config is refused below as here, but at full. At ask,
        // which only a session runs, Devin's permission requests come back over its stream
        // there for the user to answer, as on this machine.
        (Level::ReadOnly | Level::Ask | Level::Auto | Level::Full, Settings::None)
            if matches!(spec.placement, Placement::Provider(_)) => {}
        (Level::ReadOnly | Level::Auto | Level::Ask | Level::Full, Settings::None) => {
            return Err(Error::refused(format!(
                "devin runs settings: none only at level none, not at {level}: no run needs it \
                 yet, and a workdir's own config and the account's team plugins would still load"
            )));
        }
        _ => {}
    }
    if profile.level == Level::None {
        if !options.allow.is_empty() {
            return Err(Error::refused(
                "devin: level none has no tools, but options.allow names some",
            ));
        }
        if options.answer_file.is_some() {
            return Err(Error::refused(
                "devin: level none has no tools to write options.answer_file with; what it \
                 prints is the answer",
            ));
        }
    }
    // Settings off load no config but the run's; a workdir's own would load whatever
    // `--config` says: its allow rules, hooks, and MCP servers. At full, which runs settings:
    // none only on a provider, Devin already runs every call but those the run's deny rules
    // name, and a project's allow rules don't override them, so the workdir's own loads there
    // (its hooks and MCP servers start, as the repository's code would).
    if settings_none
        && profile.level != Level::Full
        && let Some(found) = project_config(&spec.workdir, DEVIN_PROJECT_CONFIG)
    {
        return Err(Error::refused(format!(
            "devin can't keep settings: none in a workdir with a config of its own: {found}, \
             with its allow rules and hooks"
        )));
    }
    // So would a project's, from every folder up to the repository's root (on a provider only
    // the workdir goes).
    if settings_none && spec.placement == Placement::Local {
        for folder in project_folders(spec, &[".git", ".jj"], true) {
            if let Some(found) = DEVIN_PROJECT_FILES
                .iter()
                .find_map(|file| project_config(&folder, file))
            {
                return Err(Error::refused(format!(
                    "devin can't keep settings: none under a project's own config: {found}, \
                     with its allow rules, hooks, or MCP servers"
                )));
            }
        }
    }
    // Level none's tools are off only by its config, its hook, and an empty folder to start in;
    // read_only edits its workdir (accept-edits), where it writes its answer file. Either way the
    // workdir holds nothing.
    if matches!(profile.level, Level::None | Level::ReadOnly) {
        let mut entries = std::fs::read_dir(&spec.workdir).map_err(|e| {
            Error::refused(format!(
                "devin's level {level} needs an empty workdir, and {} can't be read: {e}",
                spec.workdir.display()
            ))
        })?;
        if let Some(entry) = entries.next() {
            let name = entry
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(Error::refused(format!(
                "devin's level {level} needs an empty workdir, since Devin can't turn its \
                 reading tools off{}: {} holds {name}",
                if profile.level == Level::ReadOnly {
                    " and edits its workdir"
                } else {
                    ""
                },
                spec.workdir.display()
            )));
        }
    }
    // The prompt file goes in the run's folder, outside the workdir.
    if transcripts_inside_workdir(spec) {
        return Err(Error::refused(format!(
            "devin's prompt file goes in the run's transcript folder, which would sit inside \
             the workdir {}",
            spec.workdir.display()
        )));
    }
    let rules = |prefixes: &[&str]| -> Vec<String> {
        options
            .allow
            .iter()
            .filter(|rule| {
                let rule = rule.to_ascii_lowercase();
                prefixes.iter().any(|p| rule.starts_with(p))
            })
            .cloned()
            .collect()
    };
    // At read_only only the commands and MCP tools options.allow names run; at auto smart mode
    // runs those it judges safe. Either way they can reach the network: MCP tools run outside
    // Devin.
    if !profile.network {
        match profile.level {
            Level::None => {}
            Level::ReadOnly => {
                let named = rules(&["exec", "mcp__"]);
                if !named.is_empty() {
                    return Err(Error::refused(format!(
                        "devin can't enforce network: false at level read_only: options.allow \
                         names {}, which can reach the network",
                        named.join(", ")
                    )));
                }
            }
            Level::Ask | Level::Auto | Level::Full => {
                return Err(Error::refused(format!(
                    "devin can't enforce network: false at level {level}: its commands can \
                     reach the network"
                )));
            }
        }
    }
    let fetches = rules(&["fetch", "webfetch", "web_search"]);
    if !profile.web && profile.level == Level::ReadOnly && !fetches.is_empty() {
        return Err(Error::refused(format!(
            "devin: web: false, but options.allow names {}",
            fetches.join(", ")
        )));
    }
    if !profile.web && matches!(profile.level, Level::Ask | Level::Auto | Level::Full) {
        return Err(Error::refused(format!(
            "devin can't keep web: false at level {level}: it fetches and searches the web as \
             it does any other call"
        )));
    }
    if !profile.folders.is_empty() {
        return Err(Error::refused(
            "devin can't give folders besides its workdir: it has no flag for them",
        ));
    }
    // An answer file from an earlier run would become this run's answer. On a provider an
    // absolute one is in the environment, where only a mount could have put it.
    if let Some(file) = &options.answer_file {
        let path = spec.workdir.join(file);
        // `..` would reach outside the workdir, here or there: from a provider's workdir
        // (`/tmp/eevee-run-…/work`) eevee's own files and every mount.
        if file
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(Error::refused(format!(
                "devin's answer file {} must not hold `..`",
                file.display()
            )));
        }
        // A relative one is in the environment's workdir there: the mounts are checked at that
        // path, though none may be put in the run's folder, which holds the workdir.
        let there = match (&spec.placement, file.is_absolute()) {
            (Placement::Provider(_), false) => Some(
                Path::new(&format!("{}0", crate::provider::prepare::ROOT_PREFIX))
                    .join("work")
                    .join(file),
            ),
            _ => None,
        };
        if let (Placement::Provider(placement), Some(there)) = (&spec.placement, &there)
            && let Some(mount) = mount_putting(placement, there)
        {
            return Err(Error::refused(format!(
                "devin's answer file {} is put by the mount at {}: what it put could become \
                 this run's answer",
                file.display(),
                mount.at.display()
            )));
        }
        if let (Placement::Provider(placement), true) = (&spec.placement, file.is_absolute()) {
            if !plain_absolute(file) || holds_or_in_run_folder(file) {
                return Err(Error::refused(format!(
                    "devin's answer file {} must be a plain absolute path outside the run's \
                     folder ({}…)",
                    file.display(),
                    crate::provider::prepare::ROOT_PREFIX
                )));
            }
            if let Some(mount) = mount_putting(placement, file) {
                return Err(Error::refused(format!(
                    "devin's answer file {} is put by the mount at {}: what it put could \
                     become this run's answer",
                    file.display(),
                    mount.at.display()
                )));
            }
        } else if path.symlink_metadata().is_ok() {
            return Err(Error::refused(format!(
                "devin's answer file {} already exists: an earlier run's answer could become \
                 this run's",
                path.display()
            )));
        }
    }
    if profile.effort.is_some() {
        return Err(Error::refused(
            "devin takes no effort; its model's name carries it, such as a model ending -high",
        ));
    }
    if settings_none {
        check_isolated_session(spec, "devin", "sessions", "session")?;
    }
    if settings_none && options.sessions_dir.is_some() {
        return Err(Error::refused(
            "devin: sessions_dir with settings: none: the run's isolated home keeps its session, \
             and eevee deletes the sessions it finds there",
        ));
    }
    Ok(())
}

/// Whether the spec's `transcript_dir`, where each run gets a folder, sits inside its workdir,
/// with links resolved as far as the folders exist.
fn transcripts_inside_workdir(spec: &RunSpec) -> bool {
    if spec.transcript_dir.as_os_str().is_empty() {
        return false;
    }
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let workdir = canonical(&spec.workdir);
    let mut inside = spec.transcript_dir.starts_with(&spec.workdir);
    // The nearest folder of it that exists, with links resolved.
    if let Some(existing) = spec.transcript_dir.ancestors().find(|a| a.exists()) {
        let rest = spec
            .transcript_dir
            .strip_prefix(existing)
            .unwrap_or(Path::new(""));
        inside |= canonical(existing).join(rest).starts_with(&workdir);
    }
    inside
}

/// The project files Cursor loads from each folder between the repository's root and its
/// workdir (only the workdir outside a repository): its settings (`cli.json`, whose permissions
/// would add to the run's), MCP servers, and hooks, and Claude's project settings, whose hooks
/// it also runs.
pub(crate) const CURSOR_PROJECT_FILES: [&str; 5] = [
    ".cursor/cli.json",
    ".cursor/mcp.json",
    ".cursor/hooks.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
];

/// Cursor runs level `none` with `settings: none`, the one form a print-mode run takes: its
/// tools are off only by its settings and an empty workdir. A session runs it at `ask`, its
/// `agent` mode, with the user's settings. It has no mode for `auto` (none of its modes runs
/// what it judges safe without asking) or `full`, and `read_only` and anything else would need
/// rules no source has yet.
fn check_cursor(spec: &RunSpec) -> Result<(), Error> {
    let profile = &spec.profile;
    let settings = match profile.settings {
        Settings::User => "user",
        Settings::None => "none",
    };
    match profile.level {
        Level::None if profile.settings == Settings::None => {}
        Level::Ask if profile.settings == Settings::User => return check_cursor_ask(profile),
        Level::Auto => {
            return Err(Error::refused(
                "cursor has no mode for auto: its modes (agent, plan, ask) ask before what its \
                 permissions don't allow, or don't act; use ask",
            ));
        }
        Level::Full => {
            return Err(Error::refused(
                "cursor has no mode for full: none of its modes allows everything",
            ));
        }
        level => {
            return Err(Error::refused(format!(
                "cursor runs level none with settings: none and level ask with settings: user, \
                 not {} with settings: {settings}: no run needs it yet",
                level.name()
            )));
        }
    }
    check_isolated_session(spec, "cursor", "its chat", "chat")?;
    if !profile.folders.is_empty() {
        return Err(Error::refused(
            "cursor at level none has no tools to use folders besides its workdir with",
        ));
    }
    if profile.effort.is_some() {
        return Err(Error::refused(
            "cursor takes no effort; its model's name carries it",
        ));
    }
    for folder in project_folders(spec, &[".git"], false) {
        for file in CURSOR_PROJECT_FILES {
            if let Some(found) = project_config(&folder, file) {
                return Err(Error::refused(format!(
                    "cursor can't keep settings: none under a project's own config: {found}"
                )));
            }
        }
    }
    let mut entries = std::fs::read_dir(&spec.workdir).map_err(|e| {
        Error::refused(format!(
            "cursor's level none needs an empty workdir, and {} can't be read: {e}",
            spec.workdir.display()
        ))
    })?;
    if let Some(entry) = entries.next() {
        let name = entry
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(Error::refused(format!(
            "cursor's level none needs an empty workdir, since only its settings turn its \
             reading tools off: {} holds {name}",
            spec.workdir.display()
        )));
    }
    if transcripts_inside_workdir(spec) {
        return Err(Error::refused(format!(
            "cursor's transcript would sit inside the workdir {}, which it reads",
            spec.workdir.display()
        )));
    }
    Ok(())
}

/// Cursor at `ask` (a session, in its `agent` mode, with the user's settings): what it can't
/// enforce there.
fn check_cursor_ask(profile: &Profile) -> Result<(), Error> {
    if !profile.network {
        return Err(Error::refused(
            "cursor can't enforce network: false at level ask: its commands can reach the network",
        ));
    }
    if !profile.web {
        return Err(Error::refused(
            "cursor can't keep web: false at level ask: it searches and fetches the web as it \
             does any other call",
        ));
    }
    if !profile.folders.is_empty() {
        return Err(Error::refused(
            "cursor can't give folders besides its workdir: it has no flag for them",
        ));
    }
    if profile.effort.is_some() {
        return Err(Error::refused(
            "cursor takes no effort; its model's name carries it",
        ));
    }
    // With the user's settings its chat stays in the user's home, which eevee never cleans.
    if !profile.keep_session {
        return Err(Error::refused(
            "cursor can't keep_session: false at level ask: it keeps its chat in the user's \
             home, and eevee doesn't delete it",
        ));
    }
    Ok(())
}

/// The folders a CLI started in `spec`'s workdir loads project config from: the workdir and
/// each folder above it up to the repository's root, the nearest holding one of `markers` (such
/// as `.git`). Outside a repository, every folder up to `/` when `to_top`, as for a CLI that may
/// look that far, else the workdir alone; either way, under the user's home (the run's, or this
/// process's), none from the home up, whose `.claude`, `.devin`, and `.codex` are the user's own config, which a run with
/// `settings: none` replaces with its isolated home, not a project's.
fn project_folders(spec: &RunSpec, markers: &[&str], to_top: bool) -> Vec<PathBuf> {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let workdir = canonical(&spec.workdir);
    let root = workdir
        .ancestors()
        .find(|a| markers.iter().any(|m| a.join(m).symlink_metadata().is_ok()));
    if let Some(root) = root {
        return workdir
            .ancestors()
            .take_while(|a| a.starts_with(root))
            .map(Path::to_path_buf)
            .collect();
    }
    // The run's user's home, this process's, and the account's, when they differ.
    let homes: Vec<PathBuf> = [
        Some(crate::home::user_home_in(&crate::env::parent_of(spec))),
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from),
        account_home(),
    ]
    .into_iter()
    .flatten()
    .map(|home| canonical(&home))
    .collect();
    let below_home = |folder: &&Path| !homes.iter().any(|home| home == folder);
    let folders = workdir.ancestors().take_while(below_home);
    if to_top {
        folders.map(Path::to_path_buf).collect()
    } else {
        folders.take(1).map(Path::to_path_buf).collect()
    }
}

/// The home folder the user database gives this process's user, whatever `HOME` says.
fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local of the size given, and `pw_dir` is read only
    // while `buffer`, which holds it, is alive.
    unsafe {
        let code = libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        );
        if code != 0 || found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr(entry.pw_dir);
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
    }
}

/// What a project config at `relative` under `folder` (such as `.claude/settings.json`) would
/// load, said for a refusal: the config, when it is there in any form, a link included; or a
/// folder on the way to it that isn't a plain folder, such as a link, which this check can't
/// follow to where the CLI would (a link through `/proc/self/cwd` points at the CLI's own
/// workdir when it runs, and at this process's here). `None` when nothing is there. Every
/// check for a workdir's own config goes through this, never through `symlink_metadata` of the
/// config's path alone, which follows the folders on the way.
fn project_config(folder: &Path, relative: &str) -> Option<String> {
    let mut path = folder.to_path_buf();
    let mut parts = Path::new(relative).components().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("{} can't be checked ({e})", path.display())),
        };
        if parts.peek().is_none() {
            return Some(format!("{} would load", path.display()));
        }
        if !metadata.is_dir() {
            return Some(format!(
                "{} isn't a plain folder, so what would load from it can't be checked",
                path.display()
            ));
        }
    }
    None
}
