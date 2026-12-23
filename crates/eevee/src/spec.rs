//! The run spec: everything a product says about one run of an agent CLI.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eevee_sandbox::client::Provider;
use eevee_sandbox::types::labels_problem;

use crate::error::Error;

/// One run: which agent, how much it may do, where it runs, and what the product adds.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpec {
    pub agent: Agent,
    pub profile: Profile,
    /// The folder the run starts in.
    pub workdir: PathBuf,
    pub placement: Placement,
    pub login: Login,
    pub additions: Additions,
    /// The system prompt, replacing the CLI's own (Claude's `--system-prompt`).
    pub system_prompt: Option<String>,
    /// A JSON Schema the run's answer must fit. Claude and Codex are given it; Devin and Cursor
    /// have no way to take one, so eevee only checks their answer against it, and the product's
    /// prompt must tell them what to answer.
    pub answer_schema: Option<serde_json::Value>,
    /// The CLI's session id to continue.
    pub resume: Option<String>,
    /// How long the run, or each session turn, may take; a run's includes its CLI's version
    /// check (`<cli> --version`, when not cached), while a session's start, not a turn, has the
    /// check's own limit ([`crate::version::TIMEOUT`]). One too far off to add to the clock,
    /// such as `Duration::MAX`, is no deadline. On a provider it covers only the CLI's command,
    /// and the setup before it has [`ProviderPlacement::setup_timeout`]; the environment must
    /// be allowed to live both plus 5 minutes.
    pub timeout: Duration,
    /// Where a run's transcript goes: each run gets a folder of its own inside it. Empty means
    /// the workdir's parent, which [`RunSpec::check`] then needs to be outside the workdir: the
    /// workdir an absolute path without `..`, and not `/`.
    pub transcript_dir: PathBuf,
    /// Lets level `full` run on this machine ([`Placement::Local`]), which is otherwise refused.
    /// A product sets it only from an explicit setting of the user's, never by default.
    pub allow_full_locally: bool,
    /// The environment the run is filtered from, in place of this process's: `None` is this
    /// process's environment. eevee keeps only the platform essentials and the login variables
    /// of it, as from its own, and its `HOME` names the user's home for everything eevee reads
    /// there: the stored logins an isolated home links (Codex's in its `CODEX_HOME` when this
    /// sets one), the home Claude and a run with `settings: user` get, Devin's and Cursor's user
    /// settings, and on a provider the servers Devin's stored login names. With it set, nothing of this process's environment or home
    /// reaches the run, in `run_once`, sessions, and provider runs. A `HOME` missing or empty
    /// names `/`, as for this process. eevee's own temporary folders, such as isolated homes,
    /// still go in this process's temporary folder.
    pub parent_env: Option<BTreeMap<String, String>>,
    /// Shell commands run in a provider's environment, in order, before the CLI, such as one
    /// installing what the agent's tests need: each as `sh -c <command>` in the folder the CLI
    /// starts in there, with the run's environment (its home, `additions.env`, and what the CLI's
    /// command line sets) minus the login's variable. They run after the run's files are put
    /// and its socket bridges listen, and count against the run's setup timeout
    /// ([`ProviderPlacement::setup_timeout`]) and honour its cancel. Nothing a command starts
    /// outlives it: when it ends, eevee stops every process still in its session, such as one
    /// it left in the background, and only then runs the next command or the check below; so
    /// a service the agent needs, such as a database, goes in [`RunSpec::services`] instead (a
    /// process that leaves the session, as a daemon does with `setsid`, isn't stopped). A
    /// command that left processes running doesn't fail the run: an
    /// [`crate::events::Event::Status`] names it, says they were stopped, and points to
    /// `services`. What they leave can't loosen the run: after them, eevee checks the folder
    /// the CLI starts in, as it does a start folder in the snapshot
    /// ([`ProviderPlacement::start_in`]), and refuses the run ([`Kind::Refused`](crate::error::Kind::Refused)) at the project
    /// config the CLI would load there, a link, an answer file already there, or, for a CLI
    /// that needs one, a workdir no longer empty. Their output goes to a file there, never
    /// streamed back; one that exits non-zero fails the run with [`Kind::Failed`](crate::error::Kind::Failed), quoting the last 4 KiB of their output as the
    /// redaction prints it. A provider's `no_response` or `quota` on one is retried in a new
    /// environment, as for the other steps before the CLI starts. On this machine
    /// they are refused: run them before `run_once` instead.
    pub before: Vec<String>,
    /// Shell commands that start services the agent needs for the whole run, such as the
    /// database a repository's tests use, run in a provider's environment after the before
    /// commands, in order: each as `sh -c <command>` in the run's workdir there, with the same
    /// environment as a before command (no login variable), as a command of its own that eevee
    /// keeps running until the run ends, when it is stopped with the environment. A command
    /// starts its service and returns, leaving it running in the background, such as
    /// `(postgres -D "$PGDATA" &) && until pg_isready -q; do sleep 0.2; done`; eevee waits
    /// for each to return before starting the next, so a command that waits until its service
    /// is ready makes the run wait too. What it leaves running is kept, unlike a before
    /// command's. Their output goes to a file there, never streamed back; one that exits
    /// non-zero fails the run with [`Kind::Failed`](crate::error::Kind::Failed), quoting the last 4 KiB of the services'
    /// output as the redaction prints it. They count against the run's setup timeout
    /// ([`ProviderPlacement::setup_timeout`]): one that hasn't returned by then ends the run as
    /// its setup's timeout. On this machine they are refused: start them before `run_once`.
    ///
    /// The start check (see [`RunSpec::before`]) runs once every service's command has
    /// returned, and again just before the CLI's command starts. A service still runs code the
    /// product chose (for a review, the repository's own scripts) while the CLI runs, and could
    /// write project config the CLI loads after either check: a product puts in `services`
    /// only what it accepts that risk for. On the fake provider (macOS), stopping a service
    /// stops only its command's process group: a process that leaves it, as a daemon does,
    /// runs on there until it exits; a real provider's delete ends it.
    pub services: Vec<String>,
    /// Shell commands run in a provider's environment, in order, once the CLI has exited, such
    /// as one packing what the agent changed into a file named in
    /// [`ProviderPlacement::outputs`]: each as `sh -c <command>` in the folder the CLI started
    /// in, with the same environment as a before command (no login variable), in a session of
    /// its own whose processes are all stopped when it ends. They run before the CLI's output
    /// and the outputs are read back, so what they write comes back through the redaction like
    /// the CLI's own files. They share the run's [`RunSpec::timeout`] with the CLI's command
    /// and honour its cancel; a CLI that timed out or was cancelled runs none, and commands
    /// that run out of that time fail the run with [`Kind::Timeout`](crate::error::Kind::Timeout) at
    /// [`crate::error::Stage::Readback`], saying so. Their output goes to a file there, never
    /// streamed back; one that exits non-zero fails the run with
    /// [`Kind::Failed`](crate::error::Kind::Failed) at [`crate::error::Stage::Readback`], naming it and quoting the last
    /// 4 KiB of their output as the redaction prints it, and is never retried, as the CLI has
    /// acted. On this machine they are refused: run them after `run_once`. A session with
    /// session carry runs them before each save instead, as its agent's user, within the
    /// session's `timeout` (see [`SessionCarry`]); one without carry refuses them.
    pub after: Vec<String>,
}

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
    /// none can carry, is refused, naming its field.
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
        check_isolated_env(self)
    }
}

/// No command, path, name, or variable eevee passes on holds a NUL byte, which no command
/// line, path, or environment can carry: one that does is refused, naming its field, before
/// anything starts, rather than failing as if the provider or the CLI couldn't run. (File
/// contents in `additions.files` may hold any byte.)
fn check_nul(spec: &RunSpec) -> Result<(), Error> {
    use std::os::unix::ffi::OsStrExt;
    let mut texts: Vec<(&str, &[u8])> = vec![
        ("workdir", spec.workdir.as_os_str().as_bytes()),
        ("transcript_dir", spec.transcript_dir.as_os_str().as_bytes()),
    ];
    type Texts<'a> = Vec<(&'static str, &'a [u8])>;
    fn strings<'a>(field: &'static str, values: &'a [String]) -> Texts<'a> {
        values
            .iter()
            .map(|value| (field, value.as_bytes()))
            .collect()
    }
    fn paths<'a>(field: &'static str, values: &'a [PathBuf]) -> Texts<'a> {
        (values.iter())
            .map(|value| (field, value.as_os_str().as_bytes()))
            .collect()
    }
    // Variables and labels, checked apart so that a refusal can name the variable.
    let mut maps: Vec<(&'static str, &BTreeMap<String, String>)> = Vec::new();
    texts.extend(spec.resume.iter().map(|id| ("resume", id.as_bytes())));
    texts.extend((spec.system_prompt.iter()).map(|prompt| ("system_prompt", prompt.as_bytes())));
    texts.extend(strings("before", &spec.before));
    texts.extend(strings("services", &spec.services));
    texts.extend(strings("after", &spec.after));
    texts.extend(paths("profile.folders", &spec.profile.folders));
    maps.extend(spec.parent_env.iter().map(|env| ("parent_env", env)));
    match &spec.agent {
        Agent::Claude { model, options } => {
            texts.extend(model.iter().map(|model| ("model", model.as_bytes())));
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
        Agent::Codex { model, options } => {
            texts.extend(model.iter().map(|model| ("model", model.as_bytes())));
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
        Agent::Devin { model, options } => {
            texts.extend(model.iter().map(|model| ("model", model.as_bytes())));
            texts.extend(strings("options.allow", &options.allow));
            texts.extend(strings("options.deny", &options.deny));
            texts.extend(strings("options.reject", &options.reject));
            texts.extend(paths("options.answer_file", options.answer_file.as_slice()));
            texts.extend(paths(
                "options.sessions_dir",
                options.sessions_dir.as_slice(),
            ));
            texts.extend(strings(
                "options.extra_args_unchecked",
                &options.extra_args_unchecked,
            ));
        }
        Agent::Cursor { model, options } => {
            texts.extend(model.iter().map(|model| ("model", model.as_bytes())));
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
        texts.extend(paths("placement.read_only", &placement.read_only));
        texts.extend(paths("placement.outputs", &placement.outputs));
        texts.extend((placement.mounts.iter()).flat_map(|mount| {
            [
                ("placement.mounts", mount.local.as_os_str().as_bytes()),
                ("placement.mounts", mount.at.as_os_str().as_bytes()),
            ]
        }));
        texts.extend(
            (placement.from_snapshot.iter())
                .map(|snapshot| ("placement.from_snapshot", snapshot.as_bytes())),
        );
        texts.extend((placement.session.iter()).flat_map(|session| {
            (session.restore.iter())
                .chain([&session.save])
                .chain(session.outputs.iter())
                .map(|path| ("placement.session", path.as_os_str().as_bytes()))
        }));
        texts.extend(paths("placement.start_in", placement.start_in.as_slice()));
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
    let model = match &spec.agent {
        Agent::Claude { model, .. }
        | Agent::Codex { model, .. }
        | Agent::Devin { model, .. }
        | Agent::Cursor { model, .. } => model.as_deref(),
        Agent::Acp { .. } => None,
    };
    if let Some(model) = model {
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
/// provider's messages, is valid UTF-8: one that isn't would crash the encoding or change on the
/// way, so it is refused, by name.
fn check_utf8(spec: &RunSpec) -> Result<(), Error> {
    let mut paths: Vec<(&str, &Path)> = vec![
        ("workdir", &spec.workdir),
        ("transcript_dir", &spec.transcript_dir),
    ];
    paths.extend(
        spec.profile
            .folders
            .iter()
            .map(|p| ("profile.folders", p.as_path())),
    );
    if let Agent::Devin { options, .. } = &spec.agent {
        paths.extend(
            options
                .answer_file
                .iter()
                .map(|p| ("options.answer_file", p.as_path())),
        );
        paths.extend(
            options
                .sessions_dir
                .iter()
                .map(|p| ("options.sessions_dir", p.as_path())),
        );
    }
    if let Placement::Provider(placement) = &spec.placement {
        paths.extend(
            placement
                .read_only
                .iter()
                .map(|p| ("placement.read_only", p.as_path())),
        );
        paths.extend(
            placement
                .outputs
                .iter()
                .map(|p| ("placement.outputs", p.as_path())),
        );
        paths.extend(
            placement
                .mounts
                .iter()
                .map(|m| ("placement.mounts", m.at.as_path())),
        );
    }
    match paths.into_iter().find(|(_, path)| path.to_str().is_none()) {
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
            check_session(spec, placement)?;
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
fn check_session(spec: &RunSpec, placement: &ProviderPlacement) -> Result<(), Error> {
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
pub(crate) fn mount_putting<'a>(
    placement: &'a ProviderPlacement,
    path: &Path,
) -> Option<&'a Mount> {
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

/// The variables that say where a CLI keeps its login, settings, and sessions: an isolated
/// home sets `HOME` (and Codex's `CODEX_HOME`) and leaves the others unset, so any of them in
/// `additions.env` would point the CLI back at the user's files. [`RunSpec::check`] refuses
/// them there for Codex, Devin, and Cursor with `settings: none`; a product passing its own
/// environment on takes them out first.
pub const ISOLATED_HOME_ENV: [&str; 5] = [
    "HOME",
    "CODEX_HOME",
    "DEVIN_SESSIONS_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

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

/// Claude's built-in tools that run commands.
const CLAUDE_COMMAND_TOOLS: [&str; 2] = ["Bash", "PowerShell"];
/// The context windows, in tokens, a Claude session's auto-compaction can keep it within.
pub(crate) const CONTEXT_BUDGETS: [u32; 4] = [200_000, 300_000, 400_000, 500_000];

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
    if let Some(tokens) = options.context_budget
        && !CONTEXT_BUDGETS.contains(&tokens)
    {
        return Err(Error::refused(format!(
            "claude: context_budget must be 200000, 300000, 400000, or 500000 tokens, not {tokens}"
        )));
    }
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
    let (profile, resume) = (&spec.profile, spec.resume.is_some());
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
    // An isolated home, where Codex keeps its sessions, is removed when the run ends, unless
    // the run carries its session.
    let carried = carries_session(spec);
    if !settings_user && profile.keep_session && !carried {
        return Err(Error::refused(
            "codex can't keep_session with settings: none: its isolated home, where it keeps \
             sessions, is removed when the run ends",
        ));
    }
    if !settings_user && resume && !carried {
        return Err(Error::refused(
            "codex can't resume with settings: none: its isolated home holds no session",
        ));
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
    if let Some(tokens) = options.context_budget
        && !CONTEXT_BUDGETS.contains(&tokens)
    {
        return Err(Error::refused(format!(
            "codex: context_budget must be 200000, 300000, 400000, or 500000 tokens, not {tokens}"
        )));
    }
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
    // An isolated home, where Devin keeps its sessions, is removed when the run ends, unless
    // the run carries its session.
    let carried = carries_session(spec);
    if settings_none && profile.keep_session && !carried {
        return Err(Error::refused(
            "devin can't keep_session with settings: none: its isolated home, where it keeps \
             sessions, is removed when the run ends",
        ));
    }
    if settings_none && spec.resume.is_some() && !carried {
        return Err(Error::refused(
            "devin can't resume with settings: none: its isolated home holds no session",
        ));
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
    // An isolated home, where Cursor keeps its chat, is removed when the run ends.
    if profile.keep_session {
        return Err(Error::refused(
            "cursor can't keep_session with settings: none: its isolated home, where it keeps \
             its chat, is removed when the run ends",
        ));
    }
    if spec.resume.is_some() {
        return Err(Error::refused(
            "cursor can't resume with settings: none: its isolated home holds no chat",
        ));
    }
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
pub(crate) fn project_config(folder: &Path, relative: &str) -> Option<String> {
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

/// The agent CLI to run, with that CLI's own options. `model` `None` means the CLI's default
/// model.
#[derive(Clone, Debug, PartialEq)]
pub enum Agent {
    Claude {
        model: Option<String>,
        options: ClaudeOptions,
    },
    Codex {
        model: Option<String>,
        options: CodexOptions,
    },
    Devin {
        model: Option<String>,
        options: DevinOptions,
    },
    Cursor {
        model: Option<String>,
        options: CursorOptions,
    },
    /// Any agent that speaks ACP (Agent Client Protocol) over stdio: its command line and the
    /// variables it needs. It runs only as a session, in its own default mode whatever the
    /// level, and eevee can enforce none of the shared settings on it, so [`RunSpec::check`]
    /// refuses any that would need turning something off: it needs `settings: user`,
    /// `network: true`, `web: true`, no `folders`, no `effort`, and `keep_session: true`.
    Acp {
        command: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

/// What the agent may do: a level, and the settings every CLI honors in some form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub level: Level,
    pub settings: Settings,
    /// Folders the run may use besides its workdir: Claude's `--add-dir`, Codex's writable
    /// roots at `auto` (`--add-dir`); Devin and Cursor have no flag for them and refuse any. On
    /// a provider each must be a plain absolute path in the snapshot
    /// ([`SNAPSHOT_FOLDER`], with [`ProviderPlacement::from_snapshot`]) or at or under a
    /// mount's `at`, such as a folder of findings the run writes.
    pub folders: Vec<PathBuf>,
    /// Whether the agent's commands, and the tools of the MCP servers it loads, may reach the
    /// network.
    pub network: bool,
    /// Whether its web search and fetch tools are on.
    pub web: bool,
    /// The model's reasoning effort; `None` is the CLI's default.
    pub effort: Option<Effort>,
    /// Whether the CLI keeps the session, so a later run can resume it. Devin keeps every
    /// session, so without this eevee deletes the one the run's export names; a Devin run with
    /// `settings: user` stopped before it exported anything names none, and its session is left
    /// in the store.
    pub keep_session: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// No tools at all.
    None,
    /// Reading tools, plus what the CLI's own options allow by name; everything else is refused
    /// without asking.
    ReadOnly,
    /// A person approves what the agent's default mode doesn't run on its own: commands and
    /// anything outside the workspace always, and on Claude and Codex workspace edits too (Devin's
    /// and Cursor's default modes edit the workspace without asking). Sessions only.
    Ask,
    /// The CLI's own safe mode; anything it doesn't allow becomes an approval request, or is
    /// refused when nobody can answer.
    Auto,
    /// Everything allowed. Runs on a provider (Claude, Codex, and Devin; Cursor has no such
    /// mode); on this machine only Devin's, and only with [`RunSpec::allow_full_locally`].
    Full,
}

impl Level {
    /// The level's name as the spec writes it, such as `read_only`.
    pub fn name(self) -> &'static str {
        match self {
            Level::None => "none",
            Level::ReadOnly => "read_only",
            Level::Ask => "ask",
            Level::Auto => "auto",
            Level::Full => "full",
        }
    }
}

/// Whose settings load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settings {
    /// The user's own settings, rules, MCP servers, and plugins.
    User,
    /// None of them: Codex, Devin, and Cursor get an isolated home holding only the stored
    /// login; Claude, which always runs in the user's home here, turns them off by flags. On a
    /// provider every CLI runs in a fresh home of the environment's own. A Claude `run_once` at
    /// a level with tools still loads the workdir's own project
    /// settings (`--setting-sources project`, so a product can give it skills), so it needs a
    /// workdir without `.claude/settings.json` or `.claude/settings.local.json` (refused
    /// otherwise); a Claude session loads no settings files (`--setting-sources=`) and starts in
    /// any workdir. Claude refuses `settings: none` at `auto` on this machine; on a provider,
    /// where the user's MCP servers don't exist, it runs `auto` and `full` with none
    /// (`--strict-mcp-config`). Codex's isolated home, where it keeps its sessions, goes when
    /// the run ends, so Codex refuses `settings: none` with `keep_session` or `resume`, and in a
    /// workdir holding `.codex/config.toml`, which would still load. Devin runs
    /// `settings: none` on this machine only at level `none`, which needs an empty workdir; on a
    /// provider, whose home holds nothing of the user's, at every level `run_once` runs, with
    /// no other tool's config imported. Below `full` it refuses a workdir holding its own
    /// `.devin` config, which would load whatever `--config` says. At `full` that config loads:
    /// Devin already runs every call but those the run's deny rules name, which a project's
    /// allow rules don't override, so it has nothing to loosen; its rules, skills, hooks, and
    /// MCP servers load, the hooks and stdio servers running as commands the deny rules don't
    /// bind, and a server that needs a host the environment doesn't reach fails to connect
    /// while the run goes on (README's "Levels on a provider"). It refuses `keep_session`,
    /// `resume`, or a `sessions_dir`. Cursor runs level
    /// `none` only with `settings: none`, in an empty workdir with no project config of
    /// Cursor's or Claude's between it and its repository's root, and refuses it with `keep_session` or `resume`; its other level, `ask`
    /// (a session), runs only with the user's settings and `keep_session`, since its chat stays
    /// in the user's home. A custom ACP agent runs only with the user's settings.
    None,
}

/// The model's reasoning effort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    /// Codex's lowest; only Codex takes it.
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    /// Claude's highest, and Codex's `max` on the models whose efforts list it.
    Max,
    /// Codex's `ultra`, on the models whose efforts list it ([`crate::session::ModelInfo`],
    /// which a Codex session and `once::run_once_on` check); only Codex takes it.
    Ultra,
}

/// Claude Code's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeOptions {
    /// The built-in tools the run has (`--tools`, the entries joined with commas), replacing
    /// the level's list. [`RunSpec::check`] reads it as Claude does: split on commas and on
    /// spaces outside parentheses, and `default` or `preset:default` as Claude's default set,
    /// shell and web tools included; an empty name between commas, another preset, and
    /// parentheses that don't balance are refused.
    pub tools: Option<Vec<String>>,
    /// Tool rules allowed without asking (`--allowedTools`), such as `Bash(my-tool read *)`;
    /// an empty rule, or one with whitespace around it, is refused.
    pub allowed_tools: Vec<String>,
    /// Tool rules denied (`--disallowedTools`), such as `mcp__chat__*`; an empty rule, or one
    /// with whitespace around it, is refused.
    pub disallowed_tools: Vec<String>,
    /// The run's spending limit in US dollars (`--max-budget-usd`).
    pub budget_usd: Option<f64>,
    /// Turns auto memory off (`CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`).
    pub disable_auto_memory: bool,
    /// Turns the project instructions, `CLAUDE.md`, off (`CLAUDE_CODE_DISABLE_CLAUDE_MDS=1`).
    pub disable_project_instructions: bool,
    /// Streams each message as it is written (`--include-partial-messages`).
    pub partial_messages: bool,
    /// The context window auto-compaction keeps a session within, in tokens: 200 000, 300 000,
    /// 400 000, or 500 000, as the source offers (`--settings` turning auto-compaction on with
    /// that window, and the variables that would turn it off cleared). Sessions only; `run_once`
    /// refuses it, since no print-mode run uses it.
    pub context_budget: Option<u32>,
    /// Reads Claude's settings (`get_settings`) before each turn's message, so
    /// [`crate::session::Session::claude_settings`] reports the model and effort Claude applied.
    /// Off, a turn asks only when its own [`crate::session::TurnOptions`] need checking, and
    /// `claude_settings` stays `None`. Sessions only; `run_once` refuses it.
    pub report_settings: bool,
    /// A new session's id (`--session-id`), in place of one eevee makes: a lowercase UUID, such
    /// as `0b1d6c56-4f2a-4c3e-9a51-2f7e8d9c0a1b`. Claude saves a session only once a message is
    /// sent to it, so a product that stopped a session before its first message opens it again
    /// under the id it already keeps. Anything else, or one with `resume`, is refused. Sessions
    /// only; `run_once` refuses it.
    pub session_id: Option<String>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Codex's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexOptions {
    /// MCP servers of the user's config to turn off, by name (`-c mcp_servers.<name>.enabled=false`).
    /// Only with `settings: user`, and only names of letters, digits, `-`, and `_`, which Codex
    /// reads as one server; anything else is refused.
    pub disabled_mcp_servers: Vec<String>,
    /// The product's MCP servers ([`Additions::mcp_servers`]), by name, whose tools Codex calls
    /// without asking: each one's table in the thread's config gets
    /// `default_tools_approval_mode = "approve"`. Without it, Codex at `ask` asks before each of
    /// the server's tool calls with a request eevee doesn't take yet, which fails the turn. A name that isn't one of
    /// `additions.mcp_servers` is refused, so it is refused in `run_once`, which starts none.
    pub approved_mcp_servers: Vec<String>,
    /// Lets Codex run outside a Git repository (`--skip-git-repo-check`), as in an empty workdir.
    /// `run_once` only: a session's app-server doesn't check for a repository.
    pub skip_git_repo_check: bool,
    /// The context window auto-compaction keeps a session within, in tokens: 200 000, 300 000,
    /// 400 000, or 500 000, as the source offers (the thread's
    /// `model_auto_compact_token_limit`). Sessions only, and only on Codex 0.153.4, the version
    /// the source sets it on, through Codex's last tested version
    /// ([`crate::registry::Cli::last_tested_version`]); `run_once` refuses it.
    pub context_budget: Option<u32>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Devin's own options. The default adds nothing to the command line or the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevinOptions {
    /// Permission rules allowed without asking, in Devin's syntax, such as `Exec(gh pr view)`:
    /// at `read_only` the only ones (the user's own allow rules are dropped), at `auto` and
    /// `full` (which gets the same config as `auto`) added to the user's, and in a session at
    /// any level added to the user's. An empty rule, or one with whitespace around it, is
    /// refused.
    pub allow: Vec<String>,
    /// Permission rules denied, in Devin's syntax, such as `mcp__chat__*`, added to the user's;
    /// an empty rule, or one with whitespace around it, is refused. A call a deny rule names
    /// ends the agent's whole turn, with no answer; use [`DevinOptions::reject`] for the rules
    /// it can take.
    pub deny: Vec<String>,
    /// Rules whose calls are rejected while the turn goes on: `Exec(prefix)`, `Write(glob)`
    /// (which binds the `write` and `edit` tools), and `Read(glob)`, matched as Devin matches its
    /// deny rules. eevee writes them as a `PreToolUse` hook (`perl`, with its base modules) in the
    /// run's config, running a file beside it (`exec perl '<folder>/devin-reject.pl'`, the
    /// command Devin shows when the hook rejects a call), which tells the agent the call isn't
    /// allowed, naming the rule, so it skips
    /// the call and goes on, where a deny rule would end the turn. Devin runs hooks before its
    /// deny rules; the rules are added to [`DevinOptions::deny`] too, which stops what the hook
    /// lets through, such as every call when the hook can't run, by ending the turn. A command
    /// is rejected when any command in it starts with the rule's words: each of a list or
    /// pipeline (`a && pkill x`), of a substitution (`$(pkill x)`), and of `sh -c '...'`, with
    /// or without the words that run another command before it and their options (`sudo -u root`,
    /// `env`, `timeout 5`, `NAME=value`); a heredoc's body is text, such as a commit message's,
    /// but for an unquoted one's `$(...)`.
    /// A path is a tool's own path argument, or a file its patch names (`apply_patch`'s `*** Update
    /// File: <path>`), never a shell command's paths, matched
    /// with `~` expanded, relative to the workdir, and with links resolved. Any other form, or
    /// one empty inside its parentheses, is refused, as is an empty rule or one with whitespace
    /// around it.
    pub reject: Vec<String>,
    /// The file the prompt asks Devin to write its answer to, relative to the workdir or
    /// absolute: its text is the run's answer, and the run has none without it. `None`: what
    /// Devin prints is the answer. Devin has no flag for an answer file, so the prompt must name
    /// it, and say what to write: eevee doesn't give Devin the answer schema. A file that already
    /// exists when the run starts is refused, since it could become the run's answer. On a
    /// provider an absolute one is a path in the environment, read back through the redaction
    /// like [`ProviderPlacement::outputs`], and refused, as they are, in the run's folder or
    /// where a mount puts something. One holding `..`, relative or absolute, is refused
    /// everywhere.
    pub answer_file: Option<PathBuf>,
    /// Where Devin keeps the run's session (`DEVIN_SESSIONS_DIR`: its session store at
    /// `<dir>/cli/sessions.db`, the login and plugins staying where they are); `None` is the
    /// home's own store. Only with `settings: user`. A run that doesn't keep its session deletes
    /// it from there when its export names it; one stopped before exporting leaves it.
    pub sessions_dir: Option<PathBuf>,
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Cursor's `agent`'s own options. The default adds nothing to the command line or the
/// environment. Cursor runs level `none` with `settings: none`, and in a session level `ask`
/// with the user's settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CursorOptions {
    /// Appended to the command line as given, for a flag eevee doesn't support yet. On a
    /// provider, a run with any never streams its output back, even at level `none`, where
    /// streaming assumes eevee's own flags are the only ones given: since these could turn the
    /// CLI's tools back on, its output comes back only through the redaction.
    pub extra_args_unchecked: Vec<String>,
}

/// Where the run happens. More placements may come, so a `match` on it needs a `_` arm.
// One placement per run: its size costs nothing, and boxing it would make every product box it.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Placement {
    /// A process on this machine.
    Local,
    /// An environment a provider creates for the run, which is deleted when the run ends. Runs
    /// with [`Login::Secret`]; for a session, only Devin's.
    Provider(ProviderPlacement),
}

/// A provider's environment: the started provider, the image the environment comes from, the
/// labels it carries, and its resources.
///
/// eevee deletes the environment when its run ends, on every path. A provider that can't answer
/// that delete, such as one whose process died mid-run, leaves the environment until its
/// lifetime ends (its `setup_timeout` plus the run's timeout plus 5 minutes), when the provider
/// ends it; a product sweeps
/// such environments by their labels (`list`, then `delete`), so give each run labels a sweep
/// can find, such as the product's name.
#[derive(Clone)]
pub struct ProviderPlacement {
    /// The provider, started by the product, which may share it between runs.
    pub provider: Arc<Provider>,
    /// A registry reference holding the CLI, such as `registry.example.com/agents:1`.
    pub image: String,
    /// The environment's labels, such as the product and the job, so a product can list and
    /// clean up its environments. Each must fit the contract's label rule
    /// ([`eevee_sandbox::types::labels_problem`]); [`RunSpec::check`] refuses one that doesn't.
    pub labels: BTreeMap<String, String>,
    /// CPU as a Kubernetes quantity, such as `"2"`.
    pub cpu: String,
    /// Memory as a Kubernetes quantity, such as `"4Gi"`.
    pub memory: String,
    /// Paths in the workdir, relative to it, that arrive in the environment read-only, such as
    /// inputs a `full` run must not change: their files without write bits and their folders
    /// 0555, by the modes in the put's tar. Each must be a regular file, a folder, or a link in
    /// the workdir, as a plain relative path through no link; [`RunSpec::check`] refuses one
    /// that isn't. Modes are a guard, not a wall: a command running as root ignores them, and
    /// the files' owner, usually the agent's user, can `chmod` them back. A listed file's folder
    /// stays writable, so the file can be removed or replaced; list the folder to keep it. A
    /// listed link is locked only as a link: what it points to keeps its own mode.
    pub read_only: Vec<PathBuf>,
    /// Files and folders of this machine put at absolute paths in the environment, outside the
    /// workdir, such as inputs a product's prompt names by absolute path. See [`Mount`].
    pub mounts: Vec<Mount>,
    /// Absolute paths of files the CLI may write in the environment, outside the run's folder,
    /// which come back redacted in [`crate::once::Outcome::outputs`], read only through the
    /// redaction, as every output is: each must end up a plain file or missing, and a link or a
    /// folder there fails the run. [`RunSpec::check`] refuses a path that isn't absolute, holds
    /// `..`, is in the run's folder (`/tmp/eevee-run-…`), that a mount puts, or that is a folder
    /// above a mount. A session with session carry reads them back at each save, into
    /// [`SessionCarry::outputs`]; one without carry reads them back once, at
    /// [`crate::session::Session::finish`], into [`crate::session::Finished::outputs`], in the
    /// product's own environment ([`ProviderPlacement::environment`]), and refuses them
    /// elsewhere.
    pub outputs: Vec<PathBuf>,
    /// A snapshot (`eevee_sandbox`'s `snapshot`) the environment is created from: the provider
    /// restores its files into [`SNAPSHOT_FOLDER`], the environment's workdir, so the snapshot
    /// of a setup environment whose workdir was that folder finds each file, and each absolute
    /// path in them, where the setup left it. The CLI starts in the run's own workdir, which
    /// holds the local workdir's contents, unless [`ProviderPlacement::start_in`] names a
    /// folder of the snapshot; a prompt names the snapshot's files by their paths there. A
    /// provider without snapshots refuses it before anything is created.
    pub from_snapshot: Option<String>,
    /// An environment the product already made from `from_snapshot` and keeps, which the run uses
    /// instead of creating its own, so several runs, and the product's own commands, can share
    /// one restore of a snapshot. `None` creates one, as before. Make it with
    /// [`crate::once::environment_request`]'s request, and delete it once its runs end. Its
    /// network, secrets, image, and resources are the request's it was made with, not each run's:
    /// make one per CLI and per set of hosts, and give each run there the request's
    /// [`ProviderPlacement::secrets`], which its redaction replaces. A run there names, in `NO_PROXY`, the hosts that
    /// request allows (README's "Hosts"), so one made with other hosts sends those through a
    /// proxy that refuses them.
    ///
    /// Runs there take turns: two at once that name the same output or mount would take each
    /// other's for their own.
    ///
    /// eevee neither creates nor deletes it, and never retries a run in another environment; a
    /// provider error before the CLI's command is retried in the same one, where what a before
    /// command already did stays, so give such a run only before commands that can run twice.
    ///
    /// When the run ends eevee removes:
    /// - the run's folder (`/tmp/eevee-run-…`), the login's file with it;
    /// - the outputs and mounts the run made, the CLI's own outputs (Devin's answer file) too.
    ///
    /// The run is refused when:
    /// - an output, or an answer file, is already there outside the snapshot's folder (an earlier
    ///   run's whose removal failed; inside it, such a leftover can't be told from the snapshot's
    ///   own file, and comes back as the run's output);
    /// - a mount would go over a file or folder already there;
    /// - [`RunSpec::check`]: there is no `from_snapshot`, a session is carried (`session`), whose
    ///   folder is the same in every run and which pauses by deleting its environment, a mount is
    ///   in the snapshot's folder, or there are `services`, which only an environment's delete
    ///   stops.
    ///
    /// A [`crate::session::Session`] without carry may run there too: it never pauses, its
    /// after commands run and its outputs come back once, at
    /// [`crate::session::Session::finish`], and its end stops every process of its agent's user
    /// (uid 10001) there, so sessions and runs there take turns too. Its setup gives that user
    /// the snapshot's folder, which it keeps owning afterwards.
    ///
    /// What stays: what the CLI left running, as what the product's own commands start, until the
    /// product deletes the environment, which can change the snapshot's folder after a later run's
    /// start check, so share one only between runs the product trusts alike. The environment
    /// holds the CLI's login secret, which the provider gives every command there as a variable:
    /// eevee's own commands run without it, and the product's own should too
    /// (`env -u <secret>`), as they may run a repository's code.
    pub environment: Option<String>,
    /// How long the run's setup may take before its CLI starts: creating the environment,
    /// writing the login, putting the run's files and mounts, starting the socket bridges,
    /// running the before commands, starting the services, and the start checks, across every
    /// attempt, not counting the waits between them.
    /// The run's [`RunSpec::timeout`] then covers only the CLI's command, so a slow image pull
    /// never eats into the agent's time, and a run ends by `setup_timeout` plus `timeout` (and
    /// the waits between attempts, the redaction, and the delete). A setup that runs past it
    /// ends the run as [`crate::error::Kind::Timeout`] at [`crate::error::Stage::Setup`],
    /// saying so. The environment lives both
    /// plus 5 minutes. [`DEFAULT_SETUP_TIMEOUT`] is 10 minutes.
    pub setup_timeout: Duration,
    /// Where the CLI starts, and the before commands and services run, instead of the run's
    /// own workdir: a
    /// folder in the snapshot ([`SNAPSHOT_FOLDER`] or one in it), such as a checkout's, so a
    /// level that writes, such as `auto`, writes there. `None` starts in the run's own workdir,
    /// which holds the local workdir's contents. [`RunSpec::check`] refuses one that isn't a
    /// plain absolute path at or under [`SNAPSHOT_FOLDER`], one without `from_snapshot`, and one
    /// for Devin at `none` or `read_only`, or Cursor, which need an empty folder to start in.
    ///
    /// The snapshot's files are on the provider, where eevee's checks of the local workdir
    /// can't see them, so eevee checks the start folder in the environment, just before the
    /// CLI's command, after the before commands and the services: it refuses the run ([`Kind::Refused`](crate::error::Kind::Refused)) when
    /// the start folder is missing or isn't a plain folder, when any folder from it up to
    /// [`SNAPSHOT_FOLDER`] is a link, when project config the CLI loads at the run's level and
    /// that would loosen the run is in any of them (Claude's `.claude/settings.json` and
    /// `.claude/settings.local.json` for a `run_once` at the levels with tools, never for a
    /// session, which loads no settings files, unless it has `extra_args_unchecked`; Codex's
    /// `.codex/config.toml`; Devin's `.devin/` below `full`, which at the levels with tools
    /// imports no other tool's config), or when Devin's answer file is there already. Devin at `full` starts in a
    /// checkout holding its own `.devin/`, which loads: it already runs every call but those the
    /// run's deny rules name, which a project's allow rules don't override, so the repository's
    /// hooks and MCP servers start as its scripts would, and one that needs a host the
    /// environment doesn't reach, as in a review's environment without network, fails while the
    /// run goes on ([`Settings::None`]). That check reads only the step's exit
    /// code. What it doesn't cover stays the product's: instructions the CLI reads from the
    /// snapshot (`CLAUDE.md`, `AGENTS.md`) and anything a folder of `profile.folders` holds.
    pub start_in: Option<PathBuf>,
    /// Carries the CLI's session across runs, each in an environment of its own: `None` keeps
    /// nothing, and `resume` and `keep_session` are refused on a provider. See
    /// [`SessionCarry`].
    pub session: Option<SessionCarry>,
    /// How long a [`crate::session::Session`] with session carry (`session`) may sit between
    /// turns before it pauses: eevee stops its agent, saves its session to the carry's
    /// archive, and deletes its environment, and the next turn starts a new one from that
    /// archive. `None` is [`DEFAULT_IDLE`]. A session pauses too, between turns, when less than
    /// its turn `timeout` and 5 minutes of its environment's lifetime is left. Unused without
    /// `session`, and by `run_once`.
    pub idle: Option<Duration>,
    /// Names of more provider secrets the environment gets besides the CLI's login
    /// ([`crate::registry::Cli::secret`]), such as `GH_TOKEN` for an agent that pushes its
    /// branch; empty for none. The create request names them with the login and the provider
    /// resolves each, so their values never reach eevee: not in a command's arguments or
    /// variables, a file eevee puts, or a message. A name the provider can't resolve fails the
    /// create (`invalid`, naming it), and the run fails with nothing left behind.
    ///
    /// Every command there gets them as variables of the same names, as the provider gives
    /// every command its secrets: the CLI, at every level, and the before commands, services,
    /// and after commands, which run without only the login's. The redaction and a session's
    /// line redactor replace their values as they do the login's in everything they read back:
    /// the CLI's output, a session's stream, the outputs, and the commands' logs; and a carried
    /// session holding one fails its save, as one holding the login does. The redaction's limits are the login's: a value under 8
    /// characters, or one written in another form, passes.
    ///
    /// Refused before anything is created: a name that isn't a variable name (letters, digits,
    /// and `_`, not starting with a digit), the CLI's own secret, a name given twice, and one
    /// the run's variables set ([`Additions::env`], or eevee's own, such as `HOME` and the dead
    /// proxy's), which the provider would refuse.
    ///
    /// In the product's own environment ([`ProviderPlacement::environment`]) the secrets are
    /// those of the request it was made with, as its login is, and every command there has them
    /// whatever a run names. The redaction replaces only the values of the secrets the run names,
    /// so each run there names every secret that request named: one it leaves out comes back in
    /// the clear wherever the CLI prints it.
    pub secrets: Vec<String>,
}

/// The usual [`ProviderPlacement::idle`]: 15 minutes.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(15 * 60);

/// A CLI's session carried across provider runs as an archive on this machine, so a
/// conversation can go on one message per environment, with nothing left on the provider in
/// between. Before the CLI starts, eevee puts the files of `restore`, when given, in the run's
/// home; after it, and after the after commands, eevee reads the CLI's session files back
/// through the redaction and writes them to `save` as a new archive (a gzip tar; replaced
/// whole, never partly), which [`crate::once::Outcome::session_archive`] then names. It does
/// so whenever the CLI exited and its session was read back whole, even when the run then
/// fails, as the CLI's own store would keep the turn; an archive that can't be written sends
/// an [`crate::events::Event::Status`] instead and names none. `save` may be `restore`.
///
/// The session files are the CLI's own, relative to the run's home (Codex's `CODEX_HOME`):
/// Claude's `.claude/projects`, Codex's `sessions`, and Devin's session store
/// (`.local/share/devin/cli/sessions.db` and its `-wal`, and `summaries`). Never the login:
/// none of them holds the login's file, a restore refuses an archive holding anything else
/// (the login's file, a link, a path with `..`), and a session holding the login's value, or a
/// value of it the redaction would replace, fails the run ([`Kind::Unreadable`](crate::error::Kind::Unreadable)) with no
/// archive, as the session can't be redacted without breaking it. A session the next run
/// couldn't restore fails the run too, saying so: one over 256 MiB as a tar. The next run puts
/// the restored session in parts of its own, after its other files, so one put's 64 MiB doesn't
/// bound it, and unpacks it with the image's `cat` and `tar`. Cursor's can't carry, and is
/// refused.
///
/// With it the run's folder in the environment is the same in every run,
/// `/tmp/eevee-run-session`, so the session's own record of its home and workdir (Claude's
/// project folder, Codex's and Devin's working folder) names the same paths in the next run;
/// give each run of one conversation the same `start_in` too. The run must keep its session
/// (`keep_session: true`), and a run that resumes one must restore it.
///
/// A [`crate::session::Session`] saves at each checkpoint, pause, and stop instead. Before each
/// save it runs the spec's after commands, as the agent's user, and reads the placement's
/// `outputs` back with the session into `outputs`, so a product can carry what the agent left
/// outside the session, such as its edits, across a pause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCarry {
    /// The archive an earlier run saved, put in this run's home before the CLI starts.
    pub restore: Option<PathBuf>,
    /// Where this run's archive goes, once the CLI and the after commands have ended and the
    /// session was read back whole.
    pub save: PathBuf,
    /// For a session: the folder on this machine each save writes the placement's `outputs`
    /// into, each by its file name, replacing it, and removing it when the environment had none.
    /// It must exist, and the outputs' file names must differ. `None` for a run, whose outputs
    /// come back in [`crate::once::Outcome::outputs`], and for a session without outputs.
    pub outputs: Option<PathBuf>,
}

/// The usual [`ProviderPlacement::setup_timeout`]: 10 minutes.
pub const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Where a run from a snapshot ([`ProviderPlacement::from_snapshot`]) finds the snapshot's
/// files: the environment's workdir, which the provider restores the snapshot into. A setup
/// environment whose snapshot a run starts from uses it as its workdir, and keeps everything a
/// run needs, caches included, in it: a snapshot holds only its environment's workdir.
pub const SNAPSHOT_FOLDER: &str = "/workspace";

/// A file or folder of this machine (`local`) put at the absolute path `at` in a provider's
/// environment, after the run's other files, before the CLI starts. A folder's contents go as
/// the workdir's do: folders, files, and links kept as links, each with its own mode. The
/// placement's mounts go together as one tar of at most 256 MiB, put in parts of one put's 64
/// MiB each and unpacked at `/` by one of eevee's steps with the image's `cat` and `tar`,
/// keeping each entry's mode, as a provider's put does; a larger one is refused before
/// anything is created. With `read_only` they arrive read-only by the modes in that tar, as
/// [`ProviderPlacement::read_only`] inputs do: files without write bits, folders 0555 (set after
/// their contents), with the same limits: modes are a guard, not a wall. Folders above `at`
/// that don't exist there are made with the environment's default mode. [`RunSpec::check`]
/// refuses an `at` that isn't absolute, holds `..`, is `/` or a folder holding the run's
/// folder, or is in it (`/tmp/eevee-run-…`); two mounts where one's `at` is at or under the
/// other's; and a `local` that is missing or isn't a file or a folder (a link to one is put as
/// what it points to).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub local: PathBuf,
    pub at: PathBuf,
    pub read_only: bool,
}

/// Two placements are equal when they name the same started provider (the same `Arc`) and the
/// same image, labels, resources, read-only inputs, mounts, outputs, snapshot, environment, setup
/// timeout, start folder, session carry, idle time, and secrets.
impl PartialEq for ProviderPlacement {
    fn eq(&self, other: &ProviderPlacement) -> bool {
        Arc::ptr_eq(&self.provider, &other.provider)
            && self.image == other.image
            && self.labels == other.labels
            && self.cpu == other.cpu
            && self.memory == other.memory
            && self.read_only == other.read_only
            && self.mounts == other.mounts
            && self.outputs == other.outputs
            && self.from_snapshot == other.from_snapshot
            && self.environment == other.environment
            && self.setup_timeout == other.setup_timeout
            && self.start_in == other.start_in
            && self.session == other.session
            && self.idle == other.idle
            && self.secrets == other.secrets
    }
}

impl Eq for ProviderPlacement {}

/// Shows the provider by its process id, since a started provider has nothing else to show.
impl fmt::Debug for ProviderPlacement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderPlacement")
            .field("provider_pid", &self.provider.pid())
            .field("image", &self.image)
            .field("labels", &self.labels)
            .field("cpu", &self.cpu)
            .field("memory", &self.memory)
            .field("read_only", &self.read_only)
            .field("mounts", &self.mounts)
            .field("outputs", &self.outputs)
            .field("from_snapshot", &self.from_snapshot)
            .field("environment", &self.environment)
            .field("setup_timeout", &self.setup_timeout)
            .field("start_in", &self.start_in)
            .field("session", &self.session)
            .field("idle", &self.idle)
            .field("secrets", &self.secrets)
            .finish()
    }
}

/// Which login the CLI uses. More logins may come, so a `match` on it needs a `_` arm.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Login {
    /// The CLI's login stored on this machine. Only with [`Placement::Local`].
    Stored,
    /// The provider secret the CLI's [`crate::registry::Cli::secret`] names, which the provider
    /// resolves when it creates the environment, so its value never reaches eevee: Claude and
    /// Cursor read their variable themselves, and Codex's and Devin's login file is written from
    /// it ([`crate::registry::Cli::login_script`]). Only with [`Placement::Provider`].
    Secret,
}

/// What the product adds to the run's minimal environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Additions {
    /// Variables set for the CLI, on top of the platform essentials and the login's. In an
    /// isolated home (Codex, Devin, and Cursor with `settings: none`) a variable saying where
    /// the CLI keeps its files (`HOME`, `CODEX_HOME`, `DEVIN_SESSIONS_DIR`, `XDG_CONFIG_HOME`,
    /// `XDG_DATA_HOME`) is refused, since it would undo the isolation.
    pub env: BTreeMap<String, String>,
    /// Files written before the run: path, contents, and Unix mode (such as `0o644`).
    pub files: Vec<(PathBuf, Vec<u8>, u32)>,
    pub mcp_servers: Vec<McpServer>,
    /// Hosts a provider's environment may reach besides its CLI's own
    /// ([`crate::registry::Cli::hosts`]), such as a package registry: plain host names, such as
    /// `pypi.org`, which a provider placement refuses otherwise. A run on this machine has
    /// no allowlist, so it ignores them, which is never weaker: a product keeps one `Additions`
    /// for both placements.
    pub hosts: Vec<String>,
    /// Unix sockets of this machine the CLI reaches in a provider's environment, such as a
    /// local service the product runs for the agent. See [`SocketBridge`]. On this machine a
    /// bridge does nothing: the product points its own variable at `local_path` there, and at
    /// `env_path` on a provider.
    pub sockets: Vec<SocketBridge>,
}

/// A Unix socket at `env_path` in a provider's environment that carries each connection made
/// to it to a new connection to the socket `local_path` on this machine, and back.
///
/// eevee runs a relay there (a `perl` script using only core modules,
/// `crate::provider::bridge`'s `RELAY_SCRIPT`) as one long-running command, without the
/// login's variable, which listens at `env_path` and multiplexes every connection over that
/// command's stdin and stdout; on this machine eevee connects to `local_path`, and only to it,
/// for each. Bytes go both ways as they come, in frames of at most 64 KiB, with at most 256
/// KiB unacknowledged per connection each way, so one slow connection holds up no other; at
/// most 32 connections are open at once, and one more is closed as it comes. A connection
/// `local_path` refuses is closed. A `local_path` too long for a socket's address (about 104
/// bytes on macOS) is connected to through a short link in a folder of eevee's own in `/tmp`,
/// removed when the bridges end. Every connection here closes, and the relay ends, when the
/// CLI ends, the run is cancelled, or it times out. A relay that ends before the CLI starts,
/// such as during the before commands, fails the run, and the CLI doesn't run.
///
/// What the agent sends through a bridge reaches `local_path` as it sent it: it is the
/// agent's, as anything it sends to a host it may reach, and may hold the login, which a CLI
/// that reads its login from its variable has; a product treats it as untrusted input. eevee
/// keeps none of it: not in an event, a transcript, or an error.
///
/// [`RunSpec::check`] refuses, on a provider, an `env_path` that isn't a plain absolute path
/// spelled plainly (no `//`, `/./`, or `/` at its end), is over 108 bytes (Linux's limit for a
/// socket's path), is or holds the run's folder (`/tmp/eevee-run-…`), or appears twice or
/// above or under another bridge's, and a `local_path` that isn't absolute; more than 32
/// bridges in one run; and an `env_path` where the relay's socket would stand in the way: at, above, or under one of
/// [`ProviderPlacement::outputs`] or Devin's answer file ([`DevinOptions::answer_file`]), at
/// or above a mount's `at`, or at something a folder mount puts.
///
/// A relay that can't listen fails the run before the CLI starts ([`Kind::Failed`](crate::error::Kind::Failed)), naming
/// the `env_path` and the relay's exit code; exit 127 is an image without `perl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketBridge {
    pub env_path: String,
    pub local_path: PathBuf,
}

/// An MCP server the agent may use: its name, command line, and variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
}
