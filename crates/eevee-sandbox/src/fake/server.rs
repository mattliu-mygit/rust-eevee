//! The JSON-RPC loop: one thread reads requests from stdin, each request runs on a thread of its
//! own, and every line out goes through one lock, so concurrent commands' output never
//! interleaves inside a line.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::commands::Commands;
use super::environments::Store;
use super::{invalid, unsupported};
use crate::error::Error;
use crate::types::*;

/// Serves the contract on stdin and stdout until stdin closes, with its environments and
/// snapshots in the folder `state`. It then stops every running command and returns.
///
/// `FAKE_PROVIDER_CONTRACT_VERSIONS` (a JSON list, default `[1]`) sets the contract versions
/// `initialize` reports, and `FAKE_PROVIDER_CAPABILITIES` (a JSON object) overrides any of the
/// capabilities, which default to all `true` and a 30-day `max_lifetime_seconds`.
/// `FAKE_PROVIDER_PUT_DELAY_MS` makes each `put` wait that long before it unpacks, as a large
/// tar would, for tests of what happens meanwhile.
pub fn serve(state: &Path) -> io::Result<()> {
    let provider = Arc::new(Provider {
        store: Store::open(state)?,
        commands: Commands::default(),
        output: Arc::new(Output(Mutex::new(io::stdout()))),
        contract_versions: contract_versions()?,
        capabilities: capabilities()?,
    });
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Incoming>(&line) {
            Err(e) => provider.output.respond(
                Value::Null,
                Err(invalid(format!("can't read the message: {e}"))),
            ),
            // `exec/stdin` is handled on this thread, so one command's chunks keep their order.
            Ok(Incoming {
                id: None,
                method,
                params,
            }) => provider.notification(&method, params),
            Ok(Incoming {
                id: Some(id),
                method,
                params,
            }) => {
                if let (Some(request_id), "exec") = (id.as_u64(), method.as_str()) {
                    provider.commands.register(request_id);
                }
                let provider = provider.clone();
                std::thread::spawn(move || {
                    let result = provider.call(&method, &id, params);
                    provider.output.respond(id, result);
                });
            }
        }
    }
    provider.commands.stop_all();
    Ok(())
}

/// A request, or a notification when `id` is absent.
#[derive(Deserialize)]
struct Incoming {
    id: Option<Value>,
    method: String,
    #[serde(default = "no_params")]
    params: Value,
}

fn no_params() -> Value {
    json!({})
}

/// The provider's stdout, which every outgoing line is written to whole.
pub(super) struct Output(Mutex<io::Stdout>);

impl Output {
    fn line(&self, message: Value) {
        let mut stdout = self.0.lock().unwrap();
        // A client that has gone away can't read the line anyway.
        let _ = writeln!(stdout, "{message}").and_then(|()| stdout.flush());
    }

    pub(super) fn notify(&self, method: &str, params: impl Serialize) {
        self.line(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn respond(&self, id: Value, result: Result<Value, Error>) {
        self.line(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        });
    }
}

struct Provider {
    store: Store,
    commands: Commands,
    output: Arc<Output>,
    contract_versions: Vec<u32>,
    capabilities: Capabilities,
}

impl Provider {
    fn call(&self, method: &str, id: &Value, params: Value) -> Result<Value, Error> {
        let capabilities = &self.capabilities;
        match method {
            "initialize" => {
                let _: InitializeParams = parse(params)?;
                reply(InitializeResult {
                    contract_versions: self.contract_versions.clone(),
                    capabilities: capabilities.clone(),
                })
            }
            "check" => {
                let _: Empty = parse(params)?;
                reply(Empty {})
            }
            "create" => {
                let request: CreateRequest = parse(params)?;
                let id = self.store.create(&request, capabilities)?;
                reply(CreateResult { id })
            }
            "exec" => {
                let request_id = id
                    .as_u64()
                    .ok_or_else(|| invalid("a request id must be a non-negative integer"))?;
                let result = self.exec(request_id, params);
                // The command never started when the request failed before running it.
                self.commands.finish(request_id);
                reply(result?)
            }
            "cancel" => {
                let params: CancelParams = parse(params)?;
                self.commands.cancel(params.request_id);
                reply(Empty {})
            }
            "put" => {
                let params: PutParams = parse(params)?;
                let environment = self.store.environment(&params.id)?;
                self.store
                    .put(&environment, &params.path, &params.tar_base64)?;
                reply(Empty {})
            }
            "get" => {
                let params: GetParams = parse(params)?;
                let environment = self.store.environment(&params.id)?;
                let tar_base64 = environment.get(&params.path)?;
                reply(GetResult { tar_base64 })
            }
            "snapshot" => {
                let params: SnapshotParams = parse(params)?;
                if !capabilities.snapshots {
                    return Err(unsupported("this provider has no snapshots"));
                }
                if !params.labels.is_empty() && !capabilities.snapshot_labels {
                    return Err(unsupported("this provider has no snapshot labels"));
                }
                if let Some(problem) = labels_problem(&params.labels) {
                    return Err(invalid(problem));
                }
                let environment = self.store.environment(&params.id)?;
                let snapshot_id = self.store.snapshot(&environment, &params.labels)?;
                reply(SnapshotResult { snapshot_id })
            }
            "list_snapshots" => {
                let params: ListSnapshotsParams = parse(params)?;
                if !capabilities.snapshots || !capabilities.snapshot_labels {
                    return Err(unsupported("this provider has no snapshot labels"));
                }
                let snapshots = self.store.list_snapshots(&params.labels)?;
                reply(ListSnapshotsResult { snapshots })
            }
            "delete_snapshot" => {
                let params: DeleteSnapshotParams = parse(params)?;
                if !capabilities.snapshots {
                    return Err(unsupported("this provider has no snapshots"));
                }
                self.store.delete_snapshot(&params.snapshot_id)?;
                reply(Empty {})
            }
            "delete" => {
                let params: EnvironmentParams = parse(params)?;
                let trashed = self.store.trash(&params.id)?;
                self.commands.stop_environment(&params.id);
                if let Some(trashed) = trashed {
                    self.store.empty_trash(&trashed);
                }
                reply(Empty {})
            }
            "list" => {
                let params: ListParams = parse(params)?;
                let environments = self.store.list(&params.labels)?;
                reply(ListResult { environments })
            }
            _ => Err(unsupported(format!("unknown method {method}"))),
        }
    }

    fn exec(&self, request_id: u64, params: Value) -> Result<ExecResult, Error> {
        let params: ExecParams = parse(params)?;
        if params.request.stdin && !self.capabilities.stdin {
            return Err(unsupported(
                "this provider can't keep a command's stdin open",
            ));
        }
        self.commands.claim(request_id, &params.id);
        let environment = self.store.environment(&params.id)?;
        self.commands
            .run(request_id, &environment, &params.request, &self.output)
    }

    fn notification(&self, method: &str, params: Value) {
        match (method, serde_json::from_value::<ExecStdin>(params)) {
            ("exec/stdin", Ok(notification)) => self.commands.stdin(notification),
            ("exec/stdin", Err(e)) => eprintln!("fake-provider: dropped exec/stdin: {e}"),
            _ => eprintln!("fake-provider: dropped unknown notification {method}"),
        }
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, Error> {
    serde_json::from_value(params).map_err(|e| invalid(format!("can't read the params: {e}")))
}

fn reply(result: impl Serialize) -> Result<Value, Error> {
    Ok(serde_json::to_value(result).expect("contract types encode to JSON"))
}

fn contract_versions() -> io::Result<Vec<u32>> {
    match std::env::var("FAKE_PROVIDER_CONTRACT_VERSIONS") {
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            bad_setting(format!(
                "FAKE_PROVIDER_CONTRACT_VERSIONS isn't a JSON list of numbers: {e}"
            ))
        }),
        Err(_) => Ok(vec![1]),
    }
}

fn capabilities() -> io::Result<Capabilities> {
    let mut capabilities = json!({
        "snapshots": true,
        "network_allowlist": true,
        "services": true,
        "stdin": true,
        "max_lifetime_seconds": 2_592_000,
        "max_cpu": null,
        "max_memory": null,
        "snapshot_labels": true,
    });
    if let Ok(text) = std::env::var("FAKE_PROVIDER_CAPABILITIES") {
        let overrides: serde_json::Map<String, Value> =
            serde_json::from_str(&text).map_err(|e| {
                bad_setting(format!(
                    "FAKE_PROVIDER_CAPABILITIES isn't a JSON object: {e}"
                ))
            })?;
        for (key, value) in overrides {
            let Some(field) = capabilities.get_mut(&key) else {
                return Err(bad_setting(format!(
                    "FAKE_PROVIDER_CAPABILITIES names {key}, which isn't a capability"
                )));
            };
            *field = value;
        }
    }
    serde_json::from_value(capabilities)
        .map_err(|e| bad_setting(format!("FAKE_PROVIDER_CAPABILITIES: {e}")))
}

fn bad_setting(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
