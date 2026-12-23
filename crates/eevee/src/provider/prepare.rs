//! What a provider run or session works out on this machine before anything is created: what
//! it refuses, where its files go in the environment ([`Layout`]) and their tars, the CLI's
//! variables there, and the create request ([`prepare`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eevee_sandbox::types::{CreateRequest, EnvironmentDefinition, Network, Resources, SnapshotId};

use super::full;
use super::session::{self, SessionFile};
use super::{now_seconds, path_text, random_hex, refused, whole_seconds};
use crate::env::parent_of;
use crate::error::{Error, Kind};
use crate::home::user_home_in;
use crate::once::CommandLine;
use crate::registry::Cli;
use crate::spec::{Placement, ProviderPlacement, RunSpec, SNAPSHOT_FOLDER, Settings};

/// Where each run's files go in its environment, followed by a random name.
pub(crate) const ROOT_PREFIX: &str = "/tmp/eevee-run-";

/// How much longer than its run's setup timeout and timeout an environment may live, so one
/// whose run's process died ends soon after the run would have.
const LIFETIME_GRACE_SECONDS: u64 = 5 * 60;

/// The most one `put`'s tar may hold, as the contract says: 64 MiB.
const PUT_LIMIT: usize = 64 * 1024 * 1024;

/// The most the placement's mounts may take as a tar, which goes in parts of one put each: 256
/// MiB, as a carried session (`session::SESSION_LIMIT`), the other tar eevee puts in parts. The
/// whole tar is held in memory here while the run sets up, and a session packs and puts it again
/// in each environment it resumes in, so the limit bounds both; a mount larger than that, such as
/// a store's pack for a change far from the store, belongs in the snapshot instead.
const MOUNT_LIMIT: usize = 256 * 1024 * 1024;

/// What a run or a session sets its environment up from, all of it worked out before anything is
/// created ([`prepare`]).
pub(super) struct Prepared {
    pub(super) layout: Layout,
    /// Where the CLI starts: the placement's `start_in`, a folder of the snapshot, else the
    /// run's own workdir.
    pub(super) start: PathBuf,
    pub(super) line: CommandLine,
    /// The run's files ([`Layout::pack`]).
    pub(super) tar: Vec<u8>,
    /// The restored session's files ([`Layout::pack_session`]); `None` without any.
    pub(super) session: Option<Vec<u8>>,
    /// The placement's mounts ([`pack_mounts`]); `None` without any.
    pub(super) mounts: Option<Vec<u8>>,
    pub(super) request: CreateRequest,
    /// The CLI's variables there, the command line's among them ([`environment`]).
    pub(super) env: BTreeMap<String, String>,
}

/// Works out what `spec`'s CLI, `cli`, needs on `placement`, once its refusals passed: the
/// archive it restores, read and checked here; its layout there, with a carried session's at
/// the same place in every run; its command line, which `line` gives for the layout and the
/// folder the CLI starts in; the tars of its files, its restored session, and the mounts; the
/// create request for an environment living `lifetime` seconds; and the CLI's variables there,
/// refused when they would set a secret of the placement's.
pub(super) fn prepare(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    cli: Cli,
    lifetime: u64,
    line: impl FnOnce(&Layout, &Path) -> Result<CommandLine, Error>,
) -> Result<Prepared, Error> {
    let restored = match (placement.session.as_ref()).and_then(|s| s.restore.as_deref()) {
        Some(archive) => session::restore(cli, archive)?,
        None => Vec::new(),
    };
    let layout = Layout::new(placement.session.is_some())?;
    let start = (placement.start_in.clone()).unwrap_or_else(|| layout.workdir());
    let line = line(&layout, &start)?;
    let tar = layout.pack(spec, placement, cli, &line)?;
    let session = layout.pack_session(&restored)?;
    drop(restored);
    let mounts = pack_mounts(placement)?;
    let request = create_request(spec, placement, cli, &layout, lifetime)?;
    let env = environment(spec, cli, &layout, &line, &request.definition.network);
    secrets_clash(&env, placement, cli)?;
    Ok(Prepared {
        layout,
        start,
        line,
        tar,
        session,
        mounts,
        request,
        env,
    })
}

/// Refuses a session's after commands and outputs it can't run or bring back: they run at each
/// save ([`SessionEnvironment::save_session`](super::session_env::SessionEnvironment::save_session)), so only with session carry, or once, at its
/// finish, in the product's own environment ([`SessionEnvironment::finish`](super::session_env::SessionEnvironment::finish)); and the outputs need
/// a folder that exists to come back into ([`SessionCarry::outputs`](crate::spec::SessionCarry::outputs)), each under a file name of
/// its own.
pub(super) fn check_saved_outputs(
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
            return Err(refused(format!(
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
        return Err(refused(format!(
            "{name}: a session's outputs come back at each save into SessionCarry::outputs, \
             which names no folder"
        )));
    };
    if !folder.is_dir() {
        return Err(refused(format!(
            "{name}: the session's outputs can't come back into {}: it isn't a folder",
            folder.display()
        )));
    }
    // By name in lower case: a folder that ignores case, as macOS's do, holds Notes.md and
    // notes.md as one file.
    let mut names = std::collections::BTreeMap::new();
    for output in &placement.outputs {
        let Some(file) = output.file_name() else {
            return Err(refused(format!(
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
            return Err(refused(format!(
                "{name}: two of the session's outputs are named {named}"
            )));
        }
    }
    Ok(())
}

/// Refuses what a provider run can't keep, before anything is created.
pub(super) fn refuse(spec: &RunSpec, placement: &ProviderPlacement, cli: Cli) -> Result<(), Error> {
    let provider = &placement.provider;
    let name = cli.binary();
    if spec.profile.settings == Settings::User {
        return Err(refused(format!(
            "{name} can't keep settings: user on a provider: the user's settings, rules, MCP \
             servers, and plugins exist only on this machine; use settings: none"
        )));
    }
    let carried = placement.session.is_some();
    if spec.profile.keep_session && !carried {
        return Err(refused(format!(
            "{name} can't keep_session on a provider without session carry \
             (ProviderPlacement::session): its environment, and the session in it, is deleted \
             when the run ends"
        )));
    }
    if spec.resume.is_some() && !carried {
        return Err(refused(format!(
            "{name} can't resume on a provider without session carry \
             (ProviderPlacement::session): a new environment holds no session"
        )));
    }
    if carried && cli.session_paths().is_none() {
        return Err(refused(format!(
            "{name} can't carry a session on a provider: eevee doesn't know its session store"
        )));
    }
    if spec.additions.env.contains_key(cli.secret()) {
        return Err(refused(format!(
            "additions.env sets {}, which the provider sets from {name}'s login secret",
            cli.secret()
        )));
    }
    refuse_secrets(spec, placement, cli)?;
    let capabilities = provider.capabilities();
    if !capabilities.network_allowlist {
        return Err(refused(format!(
            "the provider has no network allowlist, so it can't keep {name} to its hosts"
        )));
    }
    let lifetime = lifetime_seconds(spec, placement.setup_timeout);
    if lifetime > capabilities.max_lifetime_seconds {
        return Err(refused(format!(
            "{name}'s environment would live {lifetime} seconds (its setup_timeout of {} \
             seconds and the run's timeout of {} seconds, plus {LIFETIME_GRACE_SECONDS}), over \
             the provider's longest lifetime of {} seconds",
            whole_seconds(placement.setup_timeout),
            whole_seconds(spec.timeout),
            capabilities.max_lifetime_seconds
        )));
    }
    if reads_stdin(cli) && !capabilities.stdin {
        return Err(refused(format!(
            "the provider can't give a command stdin, where {name} reads its prompt"
        )));
    }
    if !spec.additions.sockets.is_empty() && !capabilities.stdin {
        return Err(refused(
            "the provider can't give a command stdin, which a socket bridge's relay reads".into(),
        ));
    }
    if placement.from_snapshot.is_some() && !capabilities.snapshots {
        return Err(refused(
            "the provider has no snapshots, so it can't create the run's environment from one"
                .into(),
        ));
    }
    Ok(())
}

/// Refuses the placement's other secrets (`ProviderPlacement::secrets`) that the provider couldn't
/// give, or that would take a variable the run sets: a name that isn't a variable's, the CLI's
/// own login, a name given twice, and one `additions.env` sets. [`secrets_clash`] refuses those
/// eevee's own variables set, once they are known.
fn refuse_secrets(spec: &RunSpec, placement: &ProviderPlacement, cli: Cli) -> Result<(), Error> {
    let name = cli.binary();
    let mut seen = std::collections::BTreeSet::new();
    for secret in &placement.secrets {
        if !variable_name(secret) {
            return Err(refused(format!(
                "placement.secrets: {secret:?} isn't a variable name (letters, digits, and `_`, \
                 not starting with a digit), which the provider gives it as"
            )));
        }
        if secret == cli.secret() {
            return Err(refused(format!(
                "placement.secrets names {secret}, {name}'s login secret, which the run names \
                 already"
            )));
        }
        if !seen.insert(secret.as_str()) {
            return Err(refused(format!("placement.secrets names {secret} twice")));
        }
        if spec.additions.env.contains_key(secret) {
            return Err(refused(format!(
                "additions.env sets {secret}, which the provider sets from the secret \
                 placement.secrets names"
            )));
        }
    }
    Ok(())
}

/// Refuses a secret of the placement's (`ProviderPlacement::secrets`) that one of the CLI's
/// variables there, `env`, would set, such as `HOME` or the dead proxy's: the provider refuses a
/// command's variable that names a secret.
fn secrets_clash(
    env: &BTreeMap<String, String>,
    placement: &ProviderPlacement,
    cli: Cli,
) -> Result<(), Error> {
    match placement
        .secrets
        .iter()
        .find(|secret| env.contains_key(*secret))
    {
        Some(secret) => Err(refused(format!(
            "placement.secrets names {secret}, a variable eevee sets for {}'s commands there",
            cli.binary()
        ))),
        None => Ok(()),
    }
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

/// The secrets whose values the redaction replaces, as its `<secret>` argument takes them: the
/// CLI's login, then the placement's other secrets (`ProviderPlacement::secrets`), each after a
/// comma. Only names: the values stay in the environment.
pub(super) fn redacted_secrets(cli: Cli, spec: &RunSpec) -> String {
    let mut names = cli.secret().to_string();
    if let Placement::Provider(placement) = &spec.placement {
        for secret in &placement.secrets {
            names.push(',');
            names.push_str(secret);
        }
    }
    names
}

/// How long the run's environment may live: its setup timeout and its timeout, each in whole
/// seconds, plus 5 minutes.
pub(super) fn lifetime_seconds(spec: &RunSpec, setup_timeout: Duration) -> u64 {
    whole_seconds(setup_timeout)
        .saturating_add(whole_seconds(spec.timeout))
        .saturating_add(LIFETIME_GRACE_SECONDS)
}

/// Whether the CLI reads its prompt on stdin; Devin's is a file.
pub(super) fn reads_stdin(cli: Cli) -> bool {
    cli != Cli::Devin
}

/// The CLI's name in a label and the run's messages.
fn job_name(cli: Cli) -> &'static str {
    match cli {
        Cli::Claude => "claude",
        Cli::Codex => "codex",
        Cli::Devin => "devin",
        Cli::Cursor => "cursor",
    }
}

/// [`crate::once::environment_request`]: the request [`create_request`] makes for a run from a
/// snapshot, whose workdir is the snapshot's folder whatever the run's layout.
pub(crate) fn environment_request(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    cli: Cli,
    lifetime: u64,
) -> Result<CreateRequest, Error> {
    refuse_secrets(spec, placement, cli)?;
    create_request(spec, placement, cli, &Layout::new(false)?, lifetime)
}

/// The create request: the placement's image and resources, the CLI's hosts (Devin's from the
/// user's own login, which names its servers) and the spec's, the CLI's secret and the
/// placement's others, and the caller's
/// labels with `job` when they have none; living `lifetime` seconds.
fn create_request(
    spec: &RunSpec,
    placement: &ProviderPlacement,
    cli: Cli,
    layout: &Layout,
    lifetime: u64,
) -> Result<CreateRequest, Error> {
    let mut hosts = cli.hosts(&user_home_in(&parent_of(spec)))?;
    for host in &spec.additions.hosts {
        if !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    let mut labels = placement.labels.clone();
    labels
        .entry("job".into())
        .or_insert_with(|| job_name(cli).into());
    // A snapshot is restored into the environment's workdir, so its files keep the paths they
    // had in the setup environment; the CLI starts in the run's own, or in `start_in`.
    let workdir = match placement.from_snapshot {
        Some(_) => SNAPSHOT_FOLDER.to_string(),
        None => path_text(&layout.workdir()),
    };
    Ok(CreateRequest {
        definition: EnvironmentDefinition {
            image: placement.image.clone(),
            install: None,
            workdir,
            resources: Resources {
                cpu: placement.cpu.clone(),
                memory: placement.memory.clone(),
            },
            lifetime_seconds: lifetime,
            network: Network::Allow { hosts },
            secrets: std::iter::once(cli.secret().to_string())
                .chain(placement.secrets.iter().cloned())
                .collect(),
            services: None,
        },
        labels,
        idempotency_key: idempotency_key(),
        from_snapshot: placement.from_snapshot.clone().map(SnapshotId),
    })
}

/// The CLI's environment there: its home (and Codex's own), the dead proxy for `network`
/// ([`Network::dead_proxy`]), the spec's additions, then what its command line sets. Nothing of this
/// machine's: the image's `PATH` and locale apply.
pub(super) fn environment(
    spec: &RunSpec,
    cli: Cli,
    layout: &Layout,
    line: &CommandLine,
    network: &Network,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), path_text(&layout.home(cli)));
    if cli == Cli::Codex {
        env.insert("CODEX_HOME".to_string(), path_text(&layout.home_root()));
    }
    let own_proxy = (spec.additions.env.keys())
        .chain(line.env.keys())
        .any(|key| PROXY_VARIABLES.contains(&key.to_ascii_lowercase().as_str()));
    if !own_proxy {
        env.extend(network.dead_proxy());
    }
    env.extend(spec.additions.env.clone());
    env.extend(line.env.clone());
    env
}

/// The variables, lowercased, that name a proxy: one in `additions.env` or the command line's
/// means the product chose its own, and eevee sets none of [`Network::dead_proxy`]'s.
const PROXY_VARIABLES: [&str; 4] = ["https_proxy", "http_proxy", "no_proxy", "all_proxy"];

/// Where a run's files go in its environment, under `/tmp/eevee-run-<random>`, or for a run
/// that carries its session `/tmp/eevee-run-session` ([`SESSION_ROOT`]).
pub(super) struct Layout {
    pub(super) root: PathBuf,
}

/// The run's folder of a run that carries its session, the same in every run: a session
/// records its home and working folder by their absolute paths (Claude's project folder is
/// named after the working folder; Codex's rollout and Devin's store record it), and the next
/// run's CLI, in a new environment, looks for them there. Each environment is fresh, so no
/// other run's folder is there.
const SESSION_ROOT: &str = "session";

/// The workdir of a run that carries its session ([`SESSION_ROOT`]'s `work/`), the same in every
/// run: where its CLI starts unless the placement's `start_in` names a folder of the snapshot
/// (`crate::archive::RunsIn::Provider`).
pub(crate) fn carried_workdir() -> PathBuf {
    PathBuf::from(format!("{ROOT_PREFIX}{SESSION_ROOT}")).join("work")
}

impl Layout {
    /// A run's layout: at a random folder, or with `carry` at [`SESSION_ROOT`].
    fn new(carry: bool) -> Result<Layout, Error> {
        let name = match carry {
            true => SESSION_ROOT.to_string(),
            false => random_hex()?,
        };
        Ok(Layout {
            root: PathBuf::from(format!("{ROOT_PREFIX}{name}")),
        })
    }

    pub(super) fn workdir(&self) -> PathBuf {
        self.root.join("work")
    }

    /// The run's folder there.
    pub(super) fn folder(&self) -> PathBuf {
        self.root.join("run")
    }

    /// The run's own home: Codex's `CODEX_HOME`, holding its login, for Codex.
    pub(super) fn home_root(&self) -> PathBuf {
        self.root.join("home")
    }

    /// The run's `HOME`: for Codex a folder inside its own home, as on this machine, so a command
    /// reading `$HOME` doesn't find the login there.
    pub(super) fn home(&self, cli: Cli) -> PathBuf {
        match cli {
            Cli::Codex => self.home_root().join("home"),
            _ => self.home_root(),
        }
    }

    /// Where the CLI's login file is written, relative to `/`: Codex's `auth.json` in its own
    /// home, Devin's credentials in its home; `None` for Claude and Cursor, whose login is their
    /// variable.
    pub(super) fn login_file(&self, cli: Cli) -> Option<PathBuf> {
        cli.login_file().map(|file| self.home_root().join(file))
    }

    /// The CLI's session paths there ([`Cli::session_paths`]), in its own home.
    pub(super) fn session_paths(&self, cli: Cli) -> Vec<PathBuf> {
        (cli.session_paths().unwrap_or_default().iter())
            .map(|session| self.home_root().join(session.path))
            .collect()
    }

    /// A tar of the run's files, to put at the root: the local workdir's contents as `work/`, the
    /// placement's read-only inputs among them by their modes ([`full::append_workdir`]), the
    /// run's folder and home, and the files the CLI's command line names, each at its path
    /// relative to the root. Links are kept as links, never followed. Refused once it would
    /// pass the contract's 64 MiB for one put, before the file that would pass it is read. A
    /// restored session goes in a tar of its own ([`Layout::pack_session`]).
    fn pack(
        &self,
        spec: &RunSpec,
        placement: &ProviderPlacement,
        cli: Cli,
        line: &CommandLine,
    ) -> Result<Vec<u8>, Error> {
        let too_large = |size: u64| {
            refused(format!(
                "the run's files are at least {size} bytes as a tar, over the contract's limit \
                 of 64 MiB ({PUT_LIMIT} bytes) for one put: the workdir {} is too large to put",
                spec.workdir.display()
            ))
        };
        let failed = |e: std::io::Error| match full::too_large(&e) {
            Some(over) => too_large(over.size),
            None => Error::new(
                Kind::Failed,
                format!(
                    "can't pack the workdir {} for the provider: {e}",
                    spec.workdir.display()
                ),
            ),
        };
        let mut builder = tar::Builder::new(Vec::new());
        builder.follow_symlinks(false);
        full::append_workdir(&mut builder, &spec.workdir, &placement.read_only, PUT_LIMIT)
            .map_err(failed)?;
        let mut folders = vec![self.folder(), self.home_root(), self.home(cli)];
        let mut files = Vec::new();
        for (path, contents) in &line.files {
            let relative = path.strip_prefix(&self.root).map_err(|_| {
                Error::new(
                    Kind::Failed,
                    format!(
                        "{} isn't in the run's folder {}",
                        path.display(),
                        self.root.display()
                    ),
                )
            })?;
            for ancestor in path.ancestors().skip(1) {
                if ancestor == self.root {
                    break;
                }
                folders.push(ancestor.to_path_buf());
            }
            files.push((relative.to_path_buf(), contents));
        }
        // Each folder's own folders above it, up to the root.
        let above: Vec<PathBuf> = (folders.iter())
            .flat_map(|folder| {
                (folder.ancestors().skip(1)).take_while(|ancestor| {
                    *ancestor != self.root && ancestor.starts_with(&self.root)
                })
            })
            .map(Path::to_path_buf)
            .collect();
        folders.extend(above);
        folders.sort();
        folders.dedup();
        for folder in folders {
            let relative = folder.strip_prefix(&self.root).expect("under the root");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o700);
            header.set_size(0);
            header.set_mtime(now_seconds());
            builder
                .append_data(&mut header, relative, std::io::empty())
                .map_err(failed)?;
        }
        for (relative, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o600);
            header.set_size(contents.len() as u64);
            header.set_mtime(now_seconds());
            builder
                .append_data(&mut header, relative, contents.as_slice())
                .map_err(failed)?;
        }
        let tar = builder.into_inner().map_err(failed)?;
        if tar.len() > PUT_LIMIT {
            return Err(too_large(tar.len() as u64));
        }
        Ok(tar)
    }

    /// The tar of the `restored` session's files in the run's home, relative to the root, or
    /// `None` without any: put in parts, as it may pass one put's 64 MiB, and unpacked there
    /// ([`UNPACK_PARTS`](super::scripts::UNPACK_PARTS)).
    fn pack_session(&self, restored: &[SessionFile]) -> Result<Option<Vec<u8>>, Error> {
        if restored.is_empty() {
            return Ok(None);
        }
        let home = self.home_root();
        let home = home.strip_prefix(&self.root).expect("under the root");
        let tar = session::put_tar(restored, home, now_seconds()).map_err(|e| {
            Error::new(
                Kind::Failed,
                format!("can't pack the restored session for the provider: {e}"),
            )
        })?;
        Ok(Some(tar))
    }
}

/// The tar of the placement's mounts, to put in parts and unpack at `/`, or `None` without any;
/// refused over [`MOUNT_LIMIT`].
fn pack_mounts(placement: &ProviderPlacement) -> Result<Option<Vec<u8>>, Error> {
    if placement.mounts.is_empty() {
        return Ok(None);
    }
    let too_large = |size: u64| {
        refused(format!(
            "the run's mounts are at least {size} bytes as a tar, over the {MOUNT_LIMIT} bytes \
             (256 MiB) eevee puts of them"
        ))
    };
    let mut builder = tar::Builder::new(Vec::new());
    builder.follow_symlinks(false);
    for mount in &placement.mounts {
        full::append_mount(
            &mut builder,
            &mount.local,
            &mount.at,
            mount.read_only,
            MOUNT_LIMIT,
        )
        .map_err(|e| match full::too_large(&e) {
            Some(over) => too_large(over.size),
            None => Error::new(
                Kind::Failed,
                format!(
                    "can't pack the mount of {} at {} for the provider: {e}",
                    mount.local.display(),
                    mount.at.display()
                ),
            ),
        })?;
    }
    let tar = builder.into_inner().map_err(|e| {
        Error::new(
            Kind::Failed,
            format!("can't pack the mounts for the provider: {e}"),
        )
    })?;
    if tar.len() > MOUNT_LIMIT {
        return Err(too_large(tar.len() as u64));
    }
    Ok(Some(tar))
}

/// A create request's idempotency key: `eevee-` and 16 random hex digits.
pub(super) fn idempotency_key() -> String {
    format!(
        "eevee-{}",
        random_hex().unwrap_or_else(|_| now_seconds().to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_carried_runs_workdir_is_the_one_archives_move_sessions_to() {
        let layout = Layout::new(true).unwrap();
        assert_eq!(layout.workdir(), carried_workdir());
        assert_eq!(carried_workdir(), Path::new("/tmp/eevee-run-session/work"));
    }
}
