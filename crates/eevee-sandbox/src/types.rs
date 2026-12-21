//! The contract's messages. Each method's params and result is one type here; `docs/contract.md`
//! shows an example of each.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A provider's name for an environment, returned by `create`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EnvironmentId(pub String);

/// A provider's name for a snapshot of an environment's `workdir`, returned by `snapshot`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(pub String);

/// The params or result of a method that carries nothing, written `{}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

/// `initialize` params: the contract versions the client speaks, and the provider's options from
/// the client's config.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub contract_versions: Vec<u32>,
    pub options: serde_json::Value,
}

/// `initialize` result: the contract versions the provider speaks, and what it can do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub contract_versions: Vec<u32>,
    pub capabilities: Capabilities,
}

/// What a provider can do, so a client refuses a job the provider can't run before starting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub snapshots: bool,
    pub network_allowlist: bool,
    pub services: bool,
    pub stdin: bool,
    pub max_lifetime_seconds: u64,
    /// The most CPU one environment may ask for, as a Kubernetes quantity such as `"8"`; `None`
    /// when the provider doesn't know.
    pub max_cpu: Option<String>,
    /// The most memory one environment may ask for, such as `"32Gi"`; `None` when unknown.
    pub max_memory: Option<String>,
    /// `snapshot` takes `labels` and `list_snapshots` finds snapshots by them. A provider that
    /// doesn't report it, written before it existed, has it `false`.
    #[serde(default)]
    pub snapshot_labels: bool,
}

/// What a job asks a provider to create.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentDefinition {
    /// A registry reference, such as `python:3.12-slim`.
    pub image: String,
    /// A script the client runs once after `create`; the provider doesn't run it.
    pub install: Option<String>,
    /// The absolute folder commands start in, and the one `snapshot` captures.
    pub workdir: String,
    pub resources: Resources,
    /// How long the environment may live; the provider ends it then even if the client is gone.
    pub lifetime_seconds: u64,
    pub network: Network,
    /// Names of secrets the provider resolves at `create`; never their values.
    pub secrets: Vec<String>,
    /// The text of a Docker Compose file for extra containers, for a provider with `services`.
    pub services: Option<String>,
}

/// CPU and memory as Kubernetes quantities, such as `"2"` and `"4Gi"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    pub cpu: String,
    pub memory: String,
}

/// Which hosts commands in the environment may reach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Network {
    /// No network.
    Off,
    /// Only these DNS names.
    Allow { hosts: Vec<String> },
    /// Any host.
    Open,
}

/// Where [`Network::dead_proxy`] sends a blocked request: the discard port on loopback, where
/// nothing listens, so the connection is refused at once.
pub const DEAD_PROXY: &str = "http://127.0.0.1:9";

impl Network {
    /// The proxy variables that make a request to a host this network doesn't allow fail at
    /// once, rather than hang: a provider may drop such a connection silently (CoreWeave's does),
    /// so a program that fetches something it can't reach, such as a CLI's plugin downloads or a
    /// package manager following a registry's redirect to a host the list lacks, waits out its
    /// own timeout. `HTTPS_PROXY` and `HTTP_PROXY`, in both cases, point at [`DEAD_PROXY`], and
    /// `NO_PROXY` and `no_proxy` name every allowed host and the environment's own addresses
    /// (`localhost`, `127.0.0.1`, `::1`, and `0.0.0.0`, which a server listening on every address
    /// prints as its own), which go direct, so a service there, such as a database's HTTP port,
    /// still answers. The environment's own host name isn't known here, so a request to it goes
    /// to the dead proxy.
    ///
    /// With `allow` that is its hosts plus those addresses; with `off`, which reaches nothing,
    /// those alone; with `open`, which reaches everything, nothing is set, since no request is
    /// blocked. A program that ignores the variables, as Node's own `fetch` does, still waits; a
    /// program that honours them reaches an allowed host direct, as it would without them.
    pub fn dead_proxy(&self) -> Vec<(String, String)> {
        let hosts: &[String] = match self {
            Network::Allow { hosts } => hosts,
            Network::Off => &[],
            Network::Open => return Vec::new(),
        };
        let mut direct: Vec<&str> = hosts.iter().map(String::as_str).collect();
        direct.extend(["localhost", "127.0.0.1", "::1", "0.0.0.0"]);
        let direct = direct.join(",");
        let mut env: Vec<(String, String)> =
            ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"]
                .into_iter()
                .map(|key| (key.to_string(), DEAD_PROXY.to_string()))
                .collect();
        env.push(("NO_PROXY".to_string(), direct.clone()));
        env.push(("no_proxy".to_string(), direct));
        env
    }
}

/// `create` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRequest {
    pub definition: EnvironmentDefinition,
    pub labels: BTreeMap<String, String>,
    /// A second `create` with the same key returns the first one's environment.
    pub idempotency_key: String,
    /// A snapshot whose files the provider restores into `definition.workdir`.
    pub from_snapshot: Option<SnapshotId>,
}

/// The most characters a label's key and value may have together.
pub const LABEL_MAX_CHARS: usize = 58;

/// What's wrong with the label `key` = `value`, or `None` when it fits the contract's rule: the
/// key and the value use only ASCII letters, digits, `_`, and `-`; neither is empty; the value
/// ends in a letter or digit; and the two together are at most [`LABEL_MAX_CHARS`] characters.
/// A provider refuses any other label with `invalid` and this message.
pub fn label_problem(key: &str, value: &str) -> Option<String> {
    let allowed = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let problem = if key.is_empty() {
        "its key is empty"
    } else if value.is_empty() {
        "its value is empty"
    } else if !allowed(key) || !allowed(value) {
        "a label may use only letters, digits, '_', and '-'"
    } else if !value.ends_with(|c: char| c.is_ascii_alphanumeric()) {
        "its value must end in a letter or digit"
    } else if key.len() + value.len() > LABEL_MAX_CHARS {
        "its key and value are over 58 characters together"
    } else {
        return None;
    };
    Some(format!(
        "the label {key:?} = {value:?} is refused: {problem}"
    ))
}

/// The first label in `labels` that breaks the rule of [`label_problem`], with what's wrong.
pub fn labels_problem(labels: &BTreeMap<String, String>) -> Option<String> {
    labels
        .iter()
        .find_map(|(key, value)| label_problem(key, value))
}

/// `create` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateResult {
    pub id: EnvironmentId,
}

/// A command to run in an environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    /// The absolute folder to run in; `None` is the definition's `workdir`.
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_seconds: u64,
    /// Keep the command's stdin open for `exec/stdin` notifications.
    pub stdin: bool,
}

/// `exec` params: the environment and the command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecParams {
    pub id: EnvironmentId,
    #[serde(flatten)]
    pub request: ExecRequest,
}

/// `exec` result, sent when the command ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
}

/// Which of a command's output streams a chunk came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// The `exec/output` notification, provider to client: a chunk of a running command's output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    /// The JSON-RPC id of the `exec` request.
    pub request_id: u64,
    pub stream: Stream,
    pub data_base64: String,
}

/// The `exec/stdin` notification, client to provider: bytes for a running command's stdin, and
/// whether to close it after them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecStdin {
    /// The JSON-RPC id of the `exec` request.
    pub request_id: u64,
    pub data_base64: String,
    pub close: bool,
}

/// `cancel` params: the JSON-RPC id of the `exec` request to stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelParams {
    pub request_id: u64,
}

/// `put` params: a tar to unpack into the folder `path`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutParams {
    pub id: EnvironmentId,
    pub path: String,
    pub tar_base64: String,
}

/// `get` params: the file or folder to pack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetParams {
    pub id: EnvironmentId,
    pub path: String,
}

/// `get` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetResult {
    pub tar_base64: String,
}

/// `delete` params: the environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentParams {
    pub id: EnvironmentId,
}

/// `snapshot` params: the environment, and the labels the snapshot carries, which
/// `list_snapshots` matches. No labels is written as none, so a snapshot request without labels
/// is the same message a provider without `snapshot_labels` reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotParams {
    pub id: EnvironmentId,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// `snapshot` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotResult {
    pub snapshot_id: SnapshotId,
}

/// `delete_snapshot` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSnapshotParams {
    pub snapshot_id: SnapshotId,
}

/// `list_snapshots` params: the labels every listed snapshot carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSnapshotsParams {
    pub labels: BTreeMap<String, String>,
}

/// `list_snapshots` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSnapshotsResult {
    pub snapshots: Vec<ListedSnapshot>,
}

/// One snapshot `list_snapshots` found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedSnapshot {
    pub snapshot_id: SnapshotId,
    pub labels: BTreeMap<String, String>,
    /// When `snapshot` captured it, in whole seconds since the Unix epoch.
    pub created_unix_seconds: u64,
    /// How many bytes the provider stores it in, which may be compressed; `None` when the
    /// provider doesn't know.
    pub size_bytes: Option<u64>,
    /// `ready` when `create` can restore it; any other word is the provider's own, such as
    /// `creating` or `failed`, for people to read.
    pub state: String,
}

/// `list` params: the labels every listed environment carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListParams {
    pub labels: BTreeMap<String, String>,
}

/// `list` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResult {
    pub environments: Vec<Listed>,
}

/// One environment `list` found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    pub id: EnvironmentId,
    pub labels: BTreeMap<String, String>,
    /// The provider's word for the environment's state, such as `running`, for people to read.
    pub state: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dead_proxy_sends_only_the_environments_own_addresses_direct_with_no_network_and_isnt_set_when_open()
     {
        let off: BTreeMap<_, _> = Network::Off.dead_proxy().into_iter().collect();
        assert_eq!(off["NO_PROXY"], "localhost,127.0.0.1,::1,0.0.0.0");
        assert_eq!(off["no_proxy"], off["NO_PROXY"]);
        for key in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            assert_eq!(off[key], DEAD_PROXY, "{key}");
        }
        let allow: BTreeMap<_, _> = Network::Allow {
            hosts: vec!["registry.example.com".into()],
        }
        .dead_proxy()
        .into_iter()
        .collect();
        assert_eq!(
            allow["NO_PROXY"],
            "registry.example.com,localhost,127.0.0.1,::1,0.0.0.0"
        );
        assert!(Network::Open.dead_proxy().is_empty());
    }
}
