//! Every JSON example in `docs/contract.md` decodes into its Rust type, encodes back to the same
//! JSON, and fits `schema/contract-v1.json`, so the document, the schema, and the types agree.

use std::collections::BTreeSet;
use std::path::Path;

use eevee_sandbox::error::{Error, ErrorKind};
use eevee_sandbox::types::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Each message the contract document must show an example of: every method's params and result,
/// each notification, the error object, and each network mode's definition.
const EXPECTED: &[&str] = &[
    "initialize_params",
    "initialize_result",
    "check_params",
    "check_result",
    "create_params",
    "create_result",
    "exec_params",
    "exec_result",
    "exec_output",
    "exec_stdin",
    "cancel_params",
    "cancel_result",
    "put_params",
    "put_result",
    "get_params",
    "get_result",
    "snapshot_params",
    "snapshot_result",
    "delete_snapshot_params",
    "delete_snapshot_result",
    "delete_params",
    "delete_result",
    "list_params",
    "list_result",
    "list_snapshots_params",
    "list_snapshots_result",
    "network",
    "error",
];

#[test]
fn every_example_in_the_contract_round_trips_and_fits_the_schema() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let document = std::fs::read_to_string(root.join("docs/contract.md")).unwrap();
    let schema: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("schema/contract-v1.json")).unwrap(),
    )
    .unwrap();

    let examples = contract_examples(&document);
    let named: BTreeSet<&str> = examples.iter().map(|(name, _)| name.as_str()).collect();
    let expected: BTreeSet<&str> = EXPECTED.iter().copied().collect();
    assert_eq!(
        named, expected,
        "the document's examples should cover every message"
    );

    for (name, example) in &examples {
        assert_eq!(
            round_trip(name, example),
            *example,
            "{name} should round-trip unchanged"
        );

        // Validate against the message's definition: the whole schema, with its root pointing there.
        let mut message_schema = schema.clone();
        message_schema["$ref"] = json!(format!("#/$defs/{name}"));
        let validator = jsonschema::validator_for(&message_schema)
            .unwrap_or_else(|error| panic!("the schema for {name} should compile: {error}"));
        let problems: Vec<String> = validator
            .iter_errors(example)
            .map(|error| error.to_string())
            .collect();
        assert!(
            problems.is_empty(),
            "{name} example {example} breaks the schema: {problems:?}"
        );
    }

    assert_eq!(
        serde_json::to_value(ErrorKind::CommandTimeout).unwrap(),
        json!("command_timeout")
    );
}

/// The examples fenced as ```` ```json contract-example <name> ````, in document order.
fn contract_examples(document: &str) -> Vec<(String, Value)> {
    let mut examples = Vec::new();
    let mut lines = document.lines();
    while let Some(line) = lines.next() {
        let Some(name) = line.strip_prefix("```json contract-example ") else {
            continue;
        };
        let body: Vec<&str> = lines.by_ref().take_while(|line| *line != "```").collect();
        let value = serde_json::from_str(&body.join("\n"))
            .unwrap_or_else(|error| panic!("the {name} example should be JSON: {error}"));
        examples.push((name.trim().to_string(), value));
    }
    examples
}

/// Decodes `example` as the Rust type of message `name` and encodes it again.
fn round_trip(name: &str, example: &Value) -> Value {
    match name {
        "initialize_params" => through::<InitializeParams>(example),
        "initialize_result" => through::<InitializeResult>(example),
        "create_params" => through::<CreateRequest>(example),
        "create_result" => through::<CreateResult>(example),
        "exec_params" => through::<ExecParams>(example),
        "exec_result" => through::<ExecResult>(example),
        "exec_output" => through::<ExecOutput>(example),
        "exec_stdin" => through::<ExecStdin>(example),
        "cancel_params" => through::<CancelParams>(example),
        "put_params" => through::<PutParams>(example),
        "get_params" => through::<GetParams>(example),
        "get_result" => through::<GetResult>(example),
        "snapshot_params" => through::<SnapshotParams>(example),
        "delete_params" => through::<EnvironmentParams>(example),
        "snapshot_result" => through::<SnapshotResult>(example),
        "delete_snapshot_params" => through::<DeleteSnapshotParams>(example),
        "list_params" => through::<ListParams>(example),
        "list_result" => through::<ListResult>(example),
        "list_snapshots_params" => through::<ListSnapshotsParams>(example),
        "list_snapshots_result" => through::<ListSnapshotsResult>(example),
        "network" => through::<Network>(example),
        "error" => through::<Error>(example),
        "check_params"
        | "check_result"
        | "cancel_result"
        | "put_result"
        | "delete_snapshot_result"
        | "delete_result" => through::<Empty>(example),
        other => panic!("no Rust type for the {other} example"),
    }
}

fn through<T: DeserializeOwned + Serialize>(example: &Value) -> Value {
    let decoded: T = serde_json::from_value(example.clone())
        .unwrap_or_else(|error| panic!("{example} should decode: {error}"));
    serde_json::to_value(decoded).unwrap()
}

/// A provider written before `snapshot_labels` existed leaves it out: its capabilities still fit
/// the schema and decode with it `false`. A snapshot without labels is written as such a
/// provider reads it, with no `labels` at all.
#[test]
fn snapshot_labels_left_out_is_false_and_no_labels_are_left_out() {
    let older = json!({
        "snapshots": true,
        "network_allowlist": true,
        "services": false,
        "stdin": true,
        "max_lifetime_seconds": 3600,
        "max_cpu": null,
        "max_memory": null
    });
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut schema: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("schema/contract-v1.json")).unwrap(),
    )
    .unwrap();
    schema["$ref"] = json!("#/$defs/capabilities");
    assert!(jsonschema::validator_for(&schema).unwrap().is_valid(&older));
    let capabilities: Capabilities = serde_json::from_value(older).unwrap();
    assert!(!capabilities.snapshot_labels);

    let unlabeled = SnapshotParams {
        id: EnvironmentId("env-7d41".into()),
        labels: Default::default(),
    };
    assert_eq!(
        serde_json::to_value(&unlabeled).unwrap(),
        json!({"id": "env-7d41"})
    );
}
