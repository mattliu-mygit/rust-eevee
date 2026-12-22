# eevee provider contract, version 1

A provider is a program that creates environments (containers or sandboxes, locally or on a
cloud), runs commands in them, and moves files in and out. Products start a provider and call it
through this contract, with the `eevee-sandbox` crate, when a job is configured to run somewhere
other than the user's machine. `schema/contract-v1.json` validates every message
below, and the test `crates/eevee-sandbox/tests/schema.rs` checks that every example in this
document decodes into its Rust type, encodes back unchanged, and fits the schema.

## Transport

The client starts the provider once as `<provider> serve` and speaks
[JSON-RPC 2.0](https://www.jsonrpc.org/specification) over the provider's stdin and stdout, one
JSON message per line, for as long as it needs the provider. The provider never writes anything
but these messages to stdout; stderr is its log, which the client may show to people. One provider
process serves many calls at once: the client may send a request before earlier ones are
answered, and the provider answers each when it finishes, in any order.

Request ids are non-negative integers. An `exec` request's id is also the handle for its
command: `exec/output` and `exec/stdin` notifications and `cancel` name it as `request_id`.

Every path in a message is an absolute path inside the environment, such as `/workspace/src`.

### How long a provider has to answer

A provider answers each request within its deadline below, counted from when the client sends it.
A client stops waiting at the deadline and treats the call as failed with `no_response`, so a
provider that hangs can't hang the product; a late answer is ignored. `exec` has no such deadline:
its `timeout_seconds` and `cancel` bound it, and a client stops waiting for its answer, treating it
as `no_response`, a while past the 20 seconds a provider has after either (the Rust client: 30
seconds past the timeout, or after it asks for the cancel).

| Request | Deadline |
| --- | --- |
| `initialize`, `check` | 60 seconds |
| `create` (not counting the `install` script the client runs after it) | 10 minutes |
| `put`, `get`, `snapshot` | 10 minutes |
| `delete`, `delete_snapshot`, `list`, `list_snapshots` | 2 minutes |

`initialize`'s answer carries the capabilities, so they come within its 60 seconds.

A provider keeps reading its stdin while it works, whatever else it is doing. A client may stop
writing a message the provider has read none of for a while (the Rust client: 60 seconds). A
message stopped partway leaves part of a line in the provider's stdin, after which no message can
follow, so the client then closes the provider's stdin and treats every pending and later call
as failed with `no_response`. A caller that stops waiting doesn't stop a message partly out: the
Rust client writes the rest of it on its own, so a provider that only paused keeps its
connection.

## Versioning

The contract has one number, its major version, now `1`. The client lists the versions it speaks
in `initialize`'s params, and the provider lists the versions it speaks in the result. A client
refuses a provider that speaks none of its versions, with a message naming both lists, such as
"the provider speaks contract versions [2]; this client speaks [1]".

## Methods

### `initialize`

The client's first request. `options` is the provider's table from the client's config file,
minus `command`, as a JSON object; the provider decides which keys it reads.

```json contract-example initialize_params
{
  "contract_versions": [1],
  "options": {"team": "my-forge-team"}
}
```

The result lists the versions the provider speaks and what it can do. A client checks the
capabilities a job needs before it starts work and refuses a job the provider can't run, rather
than failing halfway.

- `snapshots`: `snapshot`, `delete_snapshot`, and `create` with `from_snapshot` work.
- `network_allowlist`: a definition's `network` may be `allow`.
- `services`: a definition's `services` may be set.
- `stdin`: an `exec` may set `stdin: true`.
- `max_lifetime_seconds`: the largest `lifetime_seconds` a definition may ask for.
- `max_cpu`, `max_memory`: the largest `resources` one environment may ask for, as Kubernetes
  quantities, or `null` when the provider doesn't know its limit.
- `snapshot_labels`: `snapshot` takes `labels`, and `list_snapshots` works. A provider that leaves
  it out, as one written before it existed does, has it `false`; with it `false`, a `snapshot`
  with labels and `list_snapshots` fail with `unsupported`, and a client sends neither (an older
  provider might otherwise ignore the labels and answer a snapshot that carries none).

A request that needs a capability the provider reports `false` fails with `unsupported`.

```json contract-example initialize_result
{
  "contract_versions": [1],
  "capabilities": {
    "snapshots": true,
    "network_allowlist": true,
    "services": true,
    "stdin": true,
    "max_lifetime_seconds": 2592000,
    "max_cpu": null,
    "max_memory": null,
    "snapshot_labels": true
  }
}
```

### `check`

Checks that the provider's credentials work and that it has capacity for an environment. It
answers `{}` when they do, and otherwise an error saying why, such as `auth` for a rejected key or
`quota` when no environment can start now.

```json contract-example check_params
{}
```

```json contract-example check_result
{}
```

### `create`

Creates an environment and answers its `id` once commands can run in it.

The environment definition holds:

- `image`: a registry reference. Building from a Dockerfile is deferred until a product needs it;
  until then images are built and pushed to a registry by hand. Every command in the environment
  starts with the environment variables the image's config sets (its `Env`), `PATH` above all,
  as `docker run` would give it, so a tool the image puts on its own `PATH`, such as
  `/usr/local/cargo/bin` in `rust:1`, runs by name. A platform that starts commands through a
  login shell, whose `/etc/profile` resets `PATH`, must restore the image's.
- `install`: a script to run once after the environment is created, which must be safe to run
  again. The client runs it, as an `exec` of `["sh", "-c", <install>]` in `workdir`, not the
  provider; a provider ignores this field.
- `workdir`: the absolute folder commands start in, and the only folder `snapshot` captures.
  The provider creates it when the image lacks it.
- `resources`: `cpu` and `memory` as Kubernetes quantities, such as `"2"` and `"4Gi"`.
- `lifetime_seconds`: how long the environment may live, at least 1. The provider ends the
  environment within 30 seconds after that time has passed since `create`, even if the client
  has crashed, so a lost environment costs at most its lifetime and 30 seconds. An environment
  whose lifetime has ended behaves as deleted. A lifetime above `max_lifetime_seconds` is
  `invalid`.
- `network`: which hosts commands may reach: `{"mode": "off"}` for none, `{"mode": "allow",
  "hosts": [...]}` for only those DNS names, or `{"mode": "open"}` for any. `allow` permits HTTPS
  (TCP port 443) to the named hosts; a provider may block their other ports. A mode bounds
  connections; a provider may still answer DNS lookups in any mode, and says so in its own
  documentation, since a lookup can carry data out.
- `secrets`: the names of secrets every command in the environment receives as environment
  variables of the same names. See [Secrets](#secrets).
- `services`: the text of a Docker Compose file describing extra containers, such as MySQL, for a
  provider with `services`; `null` for none.

The three network modes:

```json contract-example network
{"mode": "off"}
```

```json contract-example network
{"mode": "allow", "hosts": ["api.devin.ai", "pypi.org"]}
```

```json contract-example network
{"mode": "open"}
```

The params also hold:

- `labels`: string pairs the environment carries, which `list` matches. Products label every
  environment with at least `owner`, `product`, and `job`, so each can find and delete its own
  leftovers. A label's key and value use only ASCII letters, digits, `_`, and `-`; neither is
  empty; the value ends in a letter or digit; and key and value together are at most 58
  characters. `create` and `list` refuse any other label with `invalid`, naming it. (The rule
  lets a provider store a label as a platform tag such as `owner.a1b2`.)
- `idempotency_key`: a second `create` with the same key answers the environment first created
  with it, whatever the new definition says, instead of creating another, so a client can retry a
  `create` whose answer it lost. Once that environment is deleted or its lifetime has ended, the
  key may create a new one.
- `from_snapshot`: a snapshot whose files the provider restores into `workdir`, or `null`.

```json contract-example create_params
{
  "definition": {
    "image": "python:3.12-slim",
    "install": "pip install -r requirements.txt",
    "workdir": "/workspace",
    "resources": {"cpu": "2", "memory": "4Gi"},
    "lifetime_seconds": 3600,
    "network": {"mode": "allow", "hosts": ["pypi.org", "files.pythonhosted.org"]},
    "secrets": ["DEVIN_TOKEN"],
    "services": null
  },
  "labels": {"owner": "a1b2", "product": "example-product", "job": "draft_calls"},
  "idempotency_key": "example-product-3f9c2e7a",
  "from_snapshot": null
}
```

```json contract-example create_result
{"id": "env-7d41"}
```

### `exec`

Runs a command in an environment. The provider streams the command's output as `exec/output`
notifications while it runs and answers the request with its exit code when it ends.

- `argv`: the program and its arguments, run without a shell.
- `cwd`: the folder to run in, or `null` for the definition's `workdir`.
- `env`: environment variables added to the command's, on top of the image's and the
  environment's secrets; a key here, `PATH` included, wins over the image's. A key naming one of
  the environment's secrets is `invalid`, and the error names the key.
- `timeout_seconds`: at least 1. When the command runs longer, the provider stops it and
  everything it started and fails the request with `command_timeout`, within 20 seconds after the
  timeout.
- `stdin`: when `true`, the command's stdin stays open for `exec/stdin` notifications until one
  closes it; when `false`, the command's stdin is empty.

The client may send `exec/stdin` notifications and `cancel` for the request as soon as it has sent
the request: the provider keeps those that arrive before the command starts and applies them when
it does, and a cancelled command never starts.

```json contract-example exec_params
{
  "id": "env-7d41",
  "argv": ["sh", "-c", "echo out; echo err >&2; exit 3"],
  "cwd": null,
  "env": {"PYTHONUNBUFFERED": "1"},
  "timeout_seconds": 600,
  "stdin": false
}
```

The result comes after every `exec/output` notification for the command. A command killed by a
signal it didn't get from `cancel` or a timeout exits with 128 plus the signal's number, as in a
shell. A command still running when its environment is deleted or its lifetime ends fails with
`not_found`.

```json contract-example exec_result
{"exit_code": 3}
```

### `exec/output` (notification, provider to client)

A chunk of a running command's output, in base64 because output may be binary. Chunks of one
stream arrive in order; the order between stdout and stderr chunks isn't kept. A provider whose
platform carries output as text, such as CoreWeave's, may alter output that isn't UTF-8, so move
binary data with `put` and `get`.

```json contract-example exec_output
{"request_id": 3, "stream": "stdout", "data_base64": "b3V0Cg=="}
```

```json contract-example exec_output
{"request_id": 3, "stream": "stderr", "data_base64": "ZXJyCg=="}
```

### `exec/stdin` (notification, client to provider)

Bytes for the stdin of a command started with `stdin: true`. `close: true` closes its stdin after
these bytes, which may be empty. The provider drops a notification for a command that has ended.
It never logs the bytes ([Secrets](#secrets)).

```json contract-example exec_stdin
{"request_id": 4, "data_base64": "aGVsbG8K", "close": false}
```

```json contract-example exec_stdin
{"request_id": 4, "data_base64": "", "close": true}
```

### `cancel`

Stops the running command of the `exec` request whose id is `request_id`, and everything it
started. That `exec` request then fails with kind `provider` and message `cancelled`, and `cancel`
answers `{}` once the command has stopped, both within 20 seconds after the provider reads the
`cancel`. Cancelling a command that has already ended, or an id the provider doesn't know,
answers `{}` too.

```json contract-example cancel_params
{"request_id": 3}
```

```json contract-example cancel_result
{}
```

### `put`

Unpacks a tar into the folder `path`, creating the folder when it's missing and keeping each
entry's file mode.

```json contract-example put_params
{"id": "env-7d41", "path": "/workspace", "tar_base64": "YS50eHQAAAAAAAAAAAAA"}
```

(The tars in these examples are shortened.)

```json contract-example put_result
{}
```

### `get`

Packs `path` into a tar: a folder's contents, with entry names relative to the folder, or a single
file as one entry named by the file's name. Nothing at `path` is `not_found`.

```json contract-example get_params
{"id": "env-7d41", "path": "/workspace/out"}
```

```json contract-example get_result
{"tar_base64": "YS50eHQAAAAAAAAAAAAA"}
```

#### The 64 MiB limit

One message's decoded tar is at most 64 MiB (67108864 bytes), in `put` and in `get`. A larger
`put`, or a `get` whose tar would be larger, fails with `invalid` and a message naming the
limit as `64 MiB` or `67108864`. To move more, split it across several calls.

### `snapshot`

Captures the files in the environment's `workdir`, and nothing outside it, for `create` with
`from_snapshot` to restore into the new environment's `workdir`. A snapshot outlives the
environment it came from until `delete_snapshot`.

`labels`, which may be left out, are string pairs the snapshot carries, which `list_snapshots`
matches, so a product can find its snapshots again from any machine, without a record of its
own. They follow the rule of an environment's labels ([`create`](#create)), and a label outside it
is `invalid`, naming it. A snapshot doesn't take its environment's labels. On a provider without
`snapshot_labels`, `snapshot` with any label fails with `unsupported`; without labels, or with
`{}`, it works as on any provider with `snapshots`.

```json contract-example snapshot_params
{"id": "env-7d41"}
```

```json contract-example snapshot_params
{"id": "env-7d41", "labels": {"owner": "a1b2", "product": "example-product", "store": "deps"}}
```

```json contract-example snapshot_result
{"snapshot_id": "snap-19c0"}
```

### `delete_snapshot`

Deletes a snapshot. Deleting one that's already gone, or was never made, succeeds.

```json contract-example delete_snapshot_params
{"snapshot_id": "snap-19c0"}
```

```json contract-example delete_snapshot_result
{}
```

### `delete`

Stops an environment and removes it, with its running commands. Deleting one that's already gone,
whose lifetime has ended, or that was never created, succeeds, so cleanup never fails.

```json contract-example delete_params
{"id": "env-7d41"}
```

```json contract-example delete_result
{}
```

### `list`

Lists the environments that carry every given label, for cleanup. `state` is the provider's own
word for the environment's state, such as `running`, for people to read.

`list` may lag: it reflects a `create` or a `delete` within 60 seconds after the provider answers
it. Until then a new environment may be missing from the list, and a deleted one, or one whose
lifetime has ended, may still be listed, with any `state`.

```json contract-example list_params
{"labels": {"owner": "a1b2", "product": "example-product"}}
```

```json contract-example list_result
{
  "environments": [
    {
      "id": "env-7d41",
      "labels": {"owner": "a1b2", "product": "example-product", "job": "draft_calls"},
      "state": "running"
    }
  ]
}
```

### `list_snapshots`

Lists the snapshots that carry every given label, on a provider with `snapshot_labels`; on one
without, it fails with `unsupported`. A label outside the rule is `invalid`, as in `list`. With no
labels it lists every snapshot the provider's credentials can see, labeled or not.

- `snapshot_id`: what `snapshot` answered.
- `labels`: every label the snapshot carries.
- `created_unix_seconds`: when `snapshot` captured it, in whole seconds since the Unix epoch.
- `size_bytes`: how many bytes the provider stores it in, which may be compressed, or `null` when
  the provider doesn't know.
- `state`: `ready` when `create` can restore it with `from_snapshot`; any other word is the
  provider's own, such as `creating` or `failed`, for people to read.

`list_snapshots` may lag as `list` does: it reflects a `snapshot` or a `delete_snapshot` within 60
seconds after the provider answers it.

```json contract-example list_snapshots_params
{"labels": {"owner": "a1b2", "store": "deps"}}
```

```json contract-example list_snapshots_result
{
  "snapshots": [
    {
      "snapshot_id": "snap-19c0",
      "labels": {"owner": "a1b2", "product": "example-product", "store": "deps"},
      "created_unix_seconds": 1767225600,
      "size_bytes": 734003200,
      "state": "ready"
    }
  ]
}
```

## Errors

Every error a provider returns is a JSON-RPC error object with code `-32000`, a message for
people, and `data` holding the error's `kind` and `retry_after_seconds`, a number of seconds to
wait before retrying, or `null`. This includes a method the provider doesn't know (`unsupported`)
and params it can't read (`invalid`). A line that isn't a JSON-RPC message is answered with an
`invalid` error whose `id` is `null`.

```json contract-example error
{
  "code": -32000,
  "message": "the team's occupancy quota is exhausted",
  "data": {"kind": "quota", "retry_after_seconds": 5}
}
```

The kinds, and when each applies:

| Kind | When |
| --- | --- |
| `command_timeout` | A command ran past its `timeout_seconds`, and the provider stopped it. |
| `no_response` | The provider lost contact with the platform running the environment, so the command may still be running. The client also uses this kind for every pending and later call when the provider process exits. |
| `quota` | The platform refused for lack of capacity or quota. `retry_after_seconds` says when to retry, when the platform says. |
| `auth` | The provider's own credentials are missing or rejected. |
| `not_found` | The environment, or the snapshot in `from_snapshot`, doesn't exist or its lifetime has ended, or nothing is at `get`'s `path`. `delete` and `delete_snapshot` never fail this way. |
| `unsupported` | The request needs a capability the provider lacks, or names a method it doesn't know. |
| `invalid` | The request is malformed or breaks a limit: an unknown secret name, a lifetime over the maximum, a tar over 64 MiB, a path outside the environment. |
| `provider` | Anything else, and a cancelled `exec`. |

An id the provider never returned, whatever its form, names an environment or snapshot that
doesn't exist: `not_found`, except in `delete` and `delete_snapshot`, which succeed. A provider
doesn't answer `invalid` for an id it can't parse.

## Secrets

A job names secrets in its definition and never carries their values. The provider resolves each
name at `create`, from wherever it keeps secrets, and every command in that environment receives
it as an environment variable. A name the provider can't resolve fails `create` with `invalid`
naming the secret, and leaves no environment behind.

A secret's value never appears in a command's arguments, in a message of this contract, in the
provider's log, or in a file the environment's commands can read.

A value a product makes itself, which no provider holds, such as a short-lived token it mints for
one command, isn't a secret: it goes on that command's stdin (`exec/stdin`), never in its `argv`
or `env`, which a provider may pass as arguments. A provider passes `exec/stdin` bytes only to the
command's input: it never logs them or keeps them once the command has read them. The
conformance case `stdin_bytes_reach_only_the_command` checks the
first. On a provider whose `initialize` reports `stdin: false`, a product doesn't send such a
value at all: it refuses the job there, or runs it without the value.

## Conformance

Every provider must pass the conformance suite in `crates/conformance`, run as
`conformance [flags] <provider command...>`; `conformance --help` lists the flags. Its test runs
it against the fake provider below; a provider on a cloud runs it by hand with a live account.
The case `a_command_gets_the_images_path` knows the default image's `PATH`; with another
`--image`, pass that image's with `--image-path`, read from its config, for example with
`docker buildx imagetools inspect <image> --format '{{json .Image}}'`.

## The CoreWeave provider

`providers/coreweave` serves this contract on CoreWeave Sandboxes through CoreWeave's SDK
`@coreweave/cwsandbox`; its README says how it maps each method. Where it differs from what the
contract allows:

- It stores label `k` = `v` as the sandbox tag `k.v`.
- Output reaches it as UTF-8 text, so output that isn't UTF-8 may change on the way.
- `allow` grants HTTPS (port 443) to each host and nothing else.
- It reports `services` false.
- It reports `snapshot_labels` false: a CoreWeave snapshot has no tags, name, or other field a
  label could be stored in (`@coreweave/cwsandbox` 1.3.0's `snapshot()` and `listSnapshots`), so
  a `snapshot` with labels and `list_snapshots` fail with `unsupported`.

## The fake provider

`fake-provider serve`, built with the `eevee-sandbox` crate's feature `fake`, serves this
contract for tests, with each environment as a folder on the Mac. A product can build its own test
binary from `eevee_sandbox::fake::serve`.

- Its state lives in the folder `$FAKE_PROVIDER_STATE`. Environment `<id>` is `envs/<id>/`, whose
  `root/` stands for the environment's `/`, so `/workspace/x` is `envs/<id>/root/workspace/x`.
  Snapshot `<id>` is `snapshots/<id>/`, a copy of the environment's `root/<workdir>`, and
  `snapshots/<id>.json` holds its labels, creation time, and size. A deleted or expired
  environment's folder moves to `trash/` and is removed from there, read-only folders a `put`
  made included.
- Commands run on the Mac as the provider's user, in `root/` plus `cwd`, each in a process group
  of its own that `cancel`, a timeout, `delete`, and the end of the lifetime kill; a stopped
  command's answer waits at most 3 seconds more for its output to close, which a process outside
  the group could hold open. Commands see
  the Mac's paths, not the environment's, so they should use paths relative to their folder; a
  test's stand-in that needs an absolute path finds the environment's `root/` in
  `$FAKE_PROVIDER_ROOT`, which every command gets and a request's `env` can't change.
- It doesn't run `image` or `services`, enforce `network` or `resources`, or confine commands to
  `root/`. Commands get the provider's own `PATH` in place of an image's. It checks a path's `..` parts, but a symlink in the environment can point out of it.
- Secret `NAME` comes from `FAKE_PROVIDER_SECRET_NAME` in the provider's environment, read again
  for each command and never written to a file. No other `FAKE_PROVIDER_` variable reaches a
  command.
- `initialize` reports contract versions `[1]`, every capability `true`, `max_lifetime_seconds`
  2592000, and no CPU or memory limit. `FAKE_PROVIDER_CONTRACT_VERSIONS`, a JSON list, and
  `FAKE_PROVIDER_CAPABILITIES`, a JSON object of the fields to change, override them, and a
  request needing a capability set to `false` fails with `unsupported`.
- When its stdin closes, it stops every running command and exits. When it ends any other way,
  even killed with SIGKILL, a process of its own that it starts first, in a group of its own, kills
  the groups of the commands still running, which would otherwise be left with no parent.
