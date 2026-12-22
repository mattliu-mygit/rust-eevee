# coreweave-provider

Serves the eevee provider contract (`docs/contract.md`) on CoreWeave Sandboxes. It is a
TypeScript program for Node 22 or later, and CoreWeave's official SDK `@coreweave/cwsandbox` is its
only runtime dependency, pinned to an exact version. When CoreWeave's API changes, bump the pinned
SDK; no product needs to change.

## Install

`scripts/build-release coreweave`, from the repository root, writes
`release/coreweave-provider-<version>.tar.gz` and prints its SHA-256. The archive holds the folder
`coreweave-provider/` with `provider.json`, `bin/coreweave-provider`, and
`dist/coreweave-provider.mjs`, a single file that bundles the SDK, so it runs with only Node 22 or
later on `PATH`. Unpack it anywhere; a product can install it this way.

Store the Forge API key in the macOS Keychain (service `eevee.coreweave`, account
`forge-api-key`). `set-key` reads it from stdin, never from an argument, so no process list or
shell history shows it:

```bash
pbpaste | coreweave-provider/bin/coreweave-provider set-key
```

The provider reads `WANDB_API_KEY` first when it is set, then the Keychain. A key stored before the
rename, under service `execution-providers.coreweave`, isn't read: the provider fails with `auth`
saying to run `set-key` again, which stores it under the new name. Then point a product at it in
`~/.config/eevee/config.toml`:

```toml
[providers.coreweave]
command = ["/path/to/coreweave-provider/bin/coreweave-provider"]
team = "my-forge-team"   # optional: the Forge team; the key's default team when left out
```

| Option | Meaning |
| --- | --- |
| `team` | The Forge team whose sandboxes and secrets the provider uses (the SDK's `entity`). The key's default team when left out. |

## Commands

- `coreweave-provider serve` speaks the contract on stdin and stdout; products start this.
- `coreweave-provider check [--team TEAM]` prints `ok` when the key works. It creates nothing.
- `coreweave-provider list [--team TEAM] [--label KEY=VALUE]...` prints one line per environment
  with every label given: its id, its CoreWeave state, and its labels as `key=value`.
- `coreweave-provider delete [--team TEAM] ID` deletes an environment.
- `coreweave-provider set-key` stores the key from the first line of stdin in the Keychain.

A failure prints `coreweave-provider: <kind>: <message>` on stderr and exits 1; a usage error
exits 2.

## Develop

```bash
npm ci
npx vitest run      # unit tests over an in-memory double of CoreWeave; none call CoreWeave
npx tsc --noEmit
npm run build       # dist/coreweave-provider.mjs, which bin/coreweave-provider runs
```

`src/sdk.ts` is the only file that imports the SDK. It exports the `Sandboxes` interface, which has
what `src/methods.ts` needs from CoreWeave. `src/methods.ts` maps each contract method onto that
interface, `src/errors.ts` maps SDK errors onto the contract's error kinds, `src/serve.ts` runs the
JSON-RPC loop, `src/key.ts` finds and stores the Forge API key, `src/cli.ts` runs each command, and
`src/main.ts` runs `cli.ts` over the process. `test/sdk.test.ts` runs `sdk.ts` over a stand-in
for the SDK's client whose command process is shaped like the SDK's. No test touches the Keychain: they pass `key.ts` and
`cli.ts` a stand-in for running `security`.

`security add-generic-password -w` reads the key from stdin twice, the second time to confirm it,
and only when it has no terminal; with one, it reads the terminal and ignores stdin. So `set-key`
runs it in a session of its own, writes the key twice, and reads the key back, because when the two
readings differ `security` stores an empty password and still exits 0.

## SDK version

The SDK is pinned to `1.3.0`. Tried live with it:

- A command's stdin is still never closed: once it is, CoreWeave fails a command that neither exits
  nor writes within 5 seconds (`STDIN_CLOSE_GRACE_EXPIRED`), so any quiet command, such as a fetch
  waiting on a blocked host, would fail. A command without the contract's `stdin` reads
  `/dev/null`; one with it reads a decoder that ends its input at an end frame (see Commands).
  Every command starts with `stdin: true`. 1.3.0 keeps stdin open without it too, but its
  changelog says it does so "currently"; 1.2.0 sent `stdin: false` instead, which hit a server bug
  that lost later output.
- Files move whole: `put` and `get` use one `files.write` or `files.read` of the tar, which the SDK
  streams above CoreWeave's 32 MiB cap for one call. Under 1.2.0 the streamed path lost output (2
  of 15 small reads), so the provider moved tars in 16 MiB parts. Under 1.3.0, all 40 small
  `readStream`s and all 6 `readStream`s of 40 MiB and 64 MiB files came back intact, as did `write`
  and `read` of 40 MiB and 64 MiB files.
- Output is still decoded as text by the SDK's public API, so the provider still takes the raw
  bytes through an internal hook (see Commands).

To update the SDK:

1. Set the exact version in `package.json` and run `npm install`. Check that every package the
   lockfile adds is at least 7 days old.
2. `npm ci`, `npx vitest run`, `npx tsc --noEmit`, and `npm run build`.
3. Run the conformance suite live against CoreWeave, from the repository root:

   ```bash
   cargo run -p conformance -- --image python:3.12-slim --allowed-host pypi.org \
     --blocked-host example.com -- providers/coreweave/bin/coreweave-provider
   ```

   It creates and deletes a handful of 1-CPU sandboxes. Its two secret cases need a Forge team
   secret named `CONFORMANCE_SECRET` and `--secret CONFORMANCE_SECRET`; without them, skip them with
   `--skip a_secret_reaches_commands_and_never_the_messages --skip
   an_unknown_secret_is_invalid_and_creates_nothing`.
4. Bump `version` in both `package.json` and `provider.json`, and build the release archive.

## How each method maps onto CoreWeave

| Contract | CoreWeave (`@coreweave/cwsandbox`) |
| --- | --- |
| `initialize` `options.team` | `createSandboxClient({apiKey, entity: team})` from `@coreweave/cwsandbox/wandb` (Forge auth, which secret injection needs) |
| `check` | `client.list({pageSize: 1})` |
| `create` `image` | `containerImage`; each command gets the image's `PATH` back (see Commands) |
| `resources` | `resources: {cpu, memory}` |
| `lifetime_seconds` | `maxLifetimeSeconds` (at most 2592000) |
| `workdir` | `workingDir`, and the scratch volume `fileSystemSnapshot: {mountPath: workdir}` |
| `from_snapshot` | `fileSystemSnapshot.restoreFromSnapshotId`, after `client.getSnapshot` confirms the snapshot exists |
| `labels` | `tags`: label `k` = `v` is the tag `k.v` |
| `idempotency_key` | `displayName`: `ep-` plus the hex SHA-256 of the key (see below) |
| `network` `off` | `{denyEgress: true, denyIngress: true, dnsEgress: "allow"}`: no traffic out but DNS lookups (see Other limits) |
| `network` `allow` | `{egress: [{dnsName: host}, ...]}`, which is HTTPS (port 443) only; an empty host list is `off` |
| `network` `open` | `{egress: [{any: true}]}` |
| `secrets` | `secrets: [{store: "wandb", name}]`; the variable is named after the secret |
| `services` | `unsupported`, and `initialize` reports `services: false` |
| `exec` | `sandbox.commands.start(argv, {cwd, stdin: true})`, its output frames' bytes, then `wait()`; stdin is never closed |
| `cancel`, timeout | kill the command's process group (see below), then `process.cancel()` |
| `put` | `files.write` of the tar under `/tmp`, then `tar -x -p -o` of it in `path` |
| `get` | `tar -c` of `path` under `/tmp` (size checked against 64 MiB), then `files.read` of it |
| `snapshot` | `sandbox.snapshot()` → `snapshotId`; a failed one's record is deleted (see Other limits) |
| `snapshot` `labels` | `unsupported` for any label, and `initialize` reports `snapshot_labels: false` (see below); `{}` is a plain snapshot |
| `list_snapshots` | `unsupported` |
| `delete_snapshot` | `client.deleteSnapshot(id, {missingOk: true})` |
| `delete` | `client.delete(id, {missingOk: true})` |
| `list` | `client.listAll({tags})`; labels come back by splitting each tag at its first `.` |

### Snapshot labels

A CoreWeave snapshot has nothing a label could be stored in: `sandbox.snapshot()` takes only a
retry budget and a request id, and the record `client.getSnapshot` and `client.listSnapshots`
answer (`FileSystemSnapshotResult` in SDK 1.3.0) holds its id, state, size, source sandbox, and
times, with no tags or name; `listSnapshots` filters only by source sandbox and state. A record of
the labels kept on this machine would be found from this machine alone, which defeats the point
of finding snapshots by asking the provider, so the provider reports `snapshot_labels: false`
rather than faking it. When CoreWeave's snapshots gain tags, map labels onto them as environments'
labels map onto sandbox tags.

### Idempotency

A display name makes `create` idempotent: it is unique among
active sandboxes in the organization and becomes free once the sandbox has ended. `create` first
looks up an active sandbox with the key's name and answers it if one exists, before checking the
new definition. If another create takes the name first, CoreWeave refuses this one with
`CWSANDBOX_SANDBOX_DISPLAY_NAME_IN_USE`, and the provider answers the sandbox holding the name. Once
that sandbox is gone, the key creates a new one. Names are unique per organization, so products'
keys must be too.

### Waiting for a sandbox to run

`create` answers once the sandbox is `running`, and gives it 3 minutes from its creation to get
there. Most sandboxes run within about 30 seconds, but now and then CoreWeave leaves one starting
for many minutes while a new one would run at once; the SDK's own wait, 60 seconds, is too short to
restore a large snapshot, such as one holding two checkouts of a big repository, or to pull a large
image the first time. So a sandbox still starting after 90 seconds gets a second one beside it, from
the same options and named with `-2` after the first's name, and `create` answers whichever runs
first and deletes the other; a second CoreWeave refuses to create is skipped, and the first waited
on alone. The provider creates with `waitUntilRunning: false` and waits itself, because the SDK's
`create` stops a sandbox whose wait runs out. When neither runs within the 3 minutes, or a wait
fails otherwise, `create` deletes both and answers `no_response` (or the wait's error), so a retry
with the same key starts over. A retry that finds a sandbox by the key's name, or else by its `-2`
name, still starting, as one a provider process that ended left, waits only for what is left of its
3 minutes, counted from its creation, so a product's retries add no more than its waits between
them; one still starting after them is `no_response` and left starting, for a later retry to answer
once it runs. A sandbox that no retry claims runs until the product deletes it by its labels or its
lifetime ends.

### Commands

`commands.start` has no environment option and no server-side deadline, so `exec` runs:

```
sh -c '<outer>' sh '<inner>' /tmp/.eevee-<random>.pid [env K=V ...] argv...
```

- The SDK runs a command given a `cwd`, as every `exec` is, as `/bin/sh -lc "cd <cwd> && exec
  <argv>"`. That login shell reads `/etc/profile`, which on Debian and Alpine images sets `PATH` to
  the system default, so a command loses the image's `PATH`, such as `rust:1`'s
  `/usr/local/cargo/bin` or `golang:1`'s `/usr/local/go/bin`. Tried live, every other variable of
  the image's `Env` reached the command unchanged. The sandbox's first process, CoreWeave's
  keep-alive, starts with the image's `Env` and the definition's secrets, so the outer script first
  sets `PATH` to the `PATH=` entry of `/proc/1/environ`. It leaves `PATH` alone when that file can't
  be read or has no such entry, and when a secret is named `PATH`, whose value the image's must not
  replace. A `PATH` in the request's `env` comes later, through `env`, so it wins. SDK 1.3.0 has no
  option to give a command the image's environment: `environmentVariables` on `create` sets the
  container's, which the login shell would reset just the same. Reading the image's config from its
  registry would also work, but needs registry logins for private images and the provider's own
  network, where the sandbox already holds the answer.

- The outer script runs the inner one under `setsid -w`, giving the command a session and process
  group of its own, with stdin from `/dev/null` unless the request set `stdin: true`.
- With `stdin: true`, the outer script starts a decoder, a shell loop, writing into a FIFO
  (`<pidfile>.in`) that is the command's stdin. The provider sends each `exec/stdin` chunk as one
  line, `d` and the chunk with every byte but letters, digits, and ` ,./:=@_+` as a `\ooo` octal
  escape, which the loop prints with `printf`; a close sends the line `e`, which ends the loop and
  so the command's input. When the command ends, the outer script kills the decoder and removes
  the FIFO. Shell `read` takes a byte per system call and escapes make a chunk up to four times
  longer, so stdin moves at about a megabyte per second: enough for prompts and protocol messages,
  not for bulk data, which belongs in `put`.
- The inner script writes its process id, which is also the group's id, to the pid file.
  - If a kill's marker file (`<pidfile>.stop`) is already there, it exits 137 without running the
    command.
  - Otherwise it runs the command as a child, so a command killed by a signal exits with 128 plus
    the signal's number, and removes the pid file.
- A timeout or `cancel` runs a second command. It creates the marker, reads the pid file, and runs
  `kill -KILL -<pgid>` (dash's `kill` takes no `--`). That stops the command and everything it
  started, unless something started its own session. The provider then cancels the SDK's stream;
  per the SDK, that sends the remote process no signal.
- Because the kill creates the marker before it reads the pid file, and the inner script writes the
  pid file before it checks for the marker, either the kill finds the pid or the command never
  runs. A stop can't miss a command that is still starting.
- A cancel that arrives before the SDK has been asked to start the command only aborts. The SDK
  checks for the abort in the same tick as the start, so the command never starts.
- Timeouts longer than `setTimeout`'s limit (2^31-1 ms, about 24.8 days) re-arm their timer in
  steps, so they don't fire early.
- An image without `setsid -w` (busybox, for example) runs the command without a group of its
  own. Stopping it then kills only the inner shell, so the command and its children may outlive
  it.
- `exec`'s `env` goes through `env K=V ...`. Keys must be variable names, and a key naming one of
  the environment's secrets is `invalid`. The values appear in the command's arguments, which is
  allowed because they are never secrets.
- A marker left by a kill that raced the command's normal end stays in `/tmp` as an empty file.

`src/scripts.ts` holds these scripts, the stdin decoder, and the tar scripts for `put` and `get`.
`test/scripts.test.ts` runs them with the local `/bin/sh`, and with `dash`, Debian's `sh`, when
`/bin/dash` exists. On macOS, which lacks `setsid -w`,
the session cases use `test/fixtures/session/setsid`, a perl stand-in that forks, starts a new
session in the child, and waits. The fallback cases put a failing `setsid` first on `PATH`.

The SDK's command process decodes each output frame as UTF-8 text, turning every byte that isn't
UTF-8 into U+FFFD, and its public API offers no bytes until the command ends. So the provider takes
the frames first: the SDK's transport looks up `dispatch` on the process for every frame, and the
provider replaces it as `commands.start` returns, before the first frame can arrive over the
network, passing output frames' bytes to `exec/output` and every other frame on. SDK 1.3.0 works
this way. Should a later SDK not have `dispatch`, the provider falls back to the
text, and the conformance suite's `stdin_round_trips` fails, which the SDK update steps above
catch.

### Other limits

- The workdir is a scratch volume mounted over whatever the image has at that path, so files the
  image put in `workdir` are hidden. `workdir` can't be `/`.
- An unknown secret fails `create` with CoreWeave's "one or more W&B secrets not found", which
  doesn't say which one. The `invalid` error names every secret the definition asked for.
- Environment ids are CoreWeave sandbox UUIDs. An id that isn't a UUID was never returned by this
  provider, so it is `not_found`, or `{}` for `delete`.
- `max_cpu` and `max_memory` are `null`, because CoreWeave publishes no per-sandbox maximum.
- CoreWeave can't snapshot a sandbox whose DNS is denied (`dnsEgress: "deny"`): after about two
  minutes the snapshot fails with `CWSANDBOX_FSS_TRANSPORT_FAILED`. Tried live, a sandbox with
  only `denyEgress`, or with an allowlist, snapshots in a second or two. Whether a sandbox will be
  snapshotted isn't known when it is created, so network `off` allows DNS in every sandbox; it
  still denies every other packet out, TCP and HTTPS included. `allow` and `open` leave DNS at
  CoreWeave's default, which allows it.
- So in every network mode, commands can make DNS lookups through CoreWeave's resolver, and a
  lookup can carry data out: a command can encode anything it can read, such as a file or a
  secret's variable, in the names it looks up, and a name server outside reads them. Network
  `off` stops a command from reaching a host, not from sending data out this way. An agent
  running at level `full`, or any command a prompt can steer, can leak the environment's secrets
  so; give an environment only secrets you would accept leaking, such as a login made for it
  alone that you can revoke.
- `snapshot` tries a snapshot that fails with `CWSANDBOX_FSS_TRANSPORT_FAILED` once more, then
  answers `provider` with `retry_after_seconds` 60; any other failure is answered at once. A failed
  snapshot stays listed in state `failed`, so the provider deletes the source sandbox's failed
  snapshots after any snapshot failure.

## Errors

| Kind | SDK error |
| --- | --- |
| `quota` | `resource_exhausted`, reasons such as `CWSANDBOX_OCCUPANCY_QUOTA_EXCEEDED`, or HTTP 429; `retryDelayMs` becomes `retry_after_seconds` |
| `auth` | `authentication_error` |
| `command_timeout` | reason `CWSANDBOX_COMMAND_TIMEOUT` |
| `not_found` | `not_found`, `sandbox_terminated`, `*_NOT_FOUND`, `CWSANDBOX_SANDBOX_NOT_RUNNING` |
| `no_response` | `timeout_error`, `unavailable`, `terminal_state_unavailable`, lost exec streams, and network errors |
| `invalid` | `validation_error`, or field violations, which the message names |
| `unsupported` | `not_implemented` |
| `provider` | `CWSANDBOX_FSS_TRANSPORT_FAILED`, with `retry_after_seconds` 60 (see Other limits), and anything else |

No failure ends the provider. A promise rejected with nothing to handle it, or an exception thrown
from a callback, would end a Node process and fail every call in flight; the provider logs it to
stderr instead, as `a stray failure, ignored (provider)` and its message, and keeps serving. The
SDK rejects a command's `wait()` when its stream fails, as exec into a sandbox whose lifetime has
ended does, so the provider handles that promise as soon as the command starts.

An error's message is only the error's own message; nothing it carries beside that (`cause`,
`metadata`) reaches stdout or the log. The provider never sees a secret's value, because CoreWeave
resolves secrets on its side. `console.log`, `info`, `warn`, `debug`, and `error` all write to
stderr, so nothing the SDK prints reaches stdout.
