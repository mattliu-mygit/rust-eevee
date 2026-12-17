# coreweave-provider

Serves the execution provider contract (`docs/contract.md`) on CoreWeave Sandboxes. It is a
TypeScript program for Node 22 or later, and CoreWeave's official SDK `@coreweave/cwsandbox` is its
only runtime dependency, pinned to an exact version. When CoreWeave's API changes, bump the pinned
SDK; no product needs to change.

## Develop

```bash
npm ci
npx vitest run      # unit tests over an in-memory double of CoreWeave; none call CoreWeave
npx tsc --noEmit
```

`src/sdk.ts` is the only file that imports the SDK. It exports the `Sandboxes` interface, which has
what `src/methods.ts` needs from CoreWeave. `src/methods.ts` maps each contract method onto that
interface, `src/errors.ts` maps SDK errors onto the contract's error kinds, `src/serve.ts` runs the
JSON-RPC loop, and `src/main.ts` is `coreweave-provider serve`. For now `main.ts` reads the Forge
API key from `WANDB_API_KEY`; Task 7 adds the Keychain.

## SDK version

The SDK is pinned to `1.2.0`. `1.3.0` can be pinned from 2026-12-18T19:25Z, once it is 7 days old.
Move to it then, because 1.2.0 has a known server bug: when `commands.start()` has no stdin, 1.2.0
sends `stdin: false`, which the 1.3.0 changelog says "loses later output and can stall large file
reads". 1.3.0 also keeps multi-byte characters intact when they are split across output frames.

Until then, the provider works around the stdin bug by starting every command with `stdin: true`
and closing stdin at once when the contract's `stdin` is false. The command itself reads
`/dev/null`, so it sees end of input under both versions. The code uses only API that 1.3.0 keeps:
`src/sdk.ts` typechecks against both versions.

To update the SDK: set the exact version in `package.json` and run `npm install`. Check that every
package the lockfile adds is at least 7 days old. Then run the unit tests and the live conformance
suite.

## How each method maps onto CoreWeave

| Contract | CoreWeave (`@coreweave/cwsandbox`) |
| --- | --- |
| `initialize` `options.team` | `createSandboxClient({apiKey, entity: team})` from `@coreweave/cwsandbox/wandb` (Forge auth, which secret injection needs) |
| `check` | `client.list({pageSize: 1})` |
| `create` `image` | `containerImage` |
| `resources` | `resources: {cpu, memory}` |
| `lifetime_seconds` | `maxLifetimeSeconds` (at most 2592000) |
| `workdir` | `workingDir`, and the scratch volume `fileSystemSnapshot: {mountPath: workdir}` |
| `from_snapshot` | `fileSystemSnapshot.restoreFromSnapshotId`, after `client.getSnapshot` confirms the snapshot exists |
| `labels` | `tags`: label `k` = `v` is the tag `k.v` |
| `idempotency_key` | `displayName`: `ep-` plus the hex SHA-256 of the key (see below) |
| `network` `off` | `{denyEgress: true, denyIngress: true, dnsEgress: "deny"}` |
| `network` `allow` | `{egress: [{dnsName: host}, ...]}`, which is HTTPS (port 443) only; an empty host list is `off` |
| `network` `open` | `{egress: [{any: true}]}` |
| `secrets` | `secrets: [{store: "wandb", name}]`; the variable is named after the secret |
| `services` | `unsupported`, and `initialize` reports `services: false` |
| `exec` | `sandbox.commands.start(argv, {cwd, stdin: true})`, streaming `stdout` and `stderr`, then `wait()` |
| `cancel`, timeout | kill the command's process group (see below), then `process.cancel()` |
| `put` | `files.writeStream` of the tar to a file under `/tmp`, then `tar -x -p -o` into `path` |
| `get` | `tar -c` of `path` to a file under `/tmp` (size checked against 64 MiB), then `files.readStream` |
| `snapshot` | `sandbox.snapshot()` → `snapshotId` |
| `delete_snapshot` | `client.deleteSnapshot(id, {missingOk: true})` |
| `delete` | `client.delete(id, {missingOk: true})` |
| `list` | `client.listAll({tags})`; labels come back by splitting each tag at its first `.` |

### Idempotency

SDK 1.2.0's `create` takes no `requestId`. A display name does the same job: it is unique among
active sandboxes in the organization and becomes free once the sandbox has ended. `create` first
looks up an active sandbox with the key's name and answers it if one exists, before checking the
new definition. If another create takes the name first, CoreWeave refuses this one with
`CWSANDBOX_SANDBOX_DISPLAY_NAME_IN_USE`, and the provider answers the sandbox holding the name. Once
that sandbox is gone, the key creates a new one. Names are unique per organization, so products'
keys must be too.

### Commands

`commands.start` has no environment option and no server-side deadline, so `exec` runs:

```
sh -c '<outer>' sh '<inner>' /tmp/.execution-provider-<random>.pid [env K=V ...] argv...
```

- The outer script runs the inner one under `setsid -w`, giving the command a session and process
  group of its own, with stdin from `/dev/null` unless the request set `stdin: true`.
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

`src/scripts.ts` holds these scripts and the tar scripts for `put` and `get`.
`test/scripts.test.ts` runs them with the local `/bin/sh`. On macOS, which lacks `setsid -w`,
the session cases use `test/fixtures/session/setsid`, a perl stand-in that forks, starts a new
session in the child, and waits. The fallback cases put a failing `setsid` first on `PATH`.

The SDK delivers output as UTF-8 text, and the provider sends that text, re-encoded as base64, in
`exec/output`. Output that isn't UTF-8 may change on the way. Move binary data with `put` and `get`.

### Other limits

- The workdir is a scratch volume mounted over whatever the image has at that path, so files the
  image put in `workdir` are hidden. `workdir` can't be `/`.
- An unknown secret fails `create` with CoreWeave's "one or more W&B secrets not found", which
  doesn't say which one. The `invalid` error names every secret the definition asked for.
- Environment ids are CoreWeave sandbox UUIDs. An id that isn't a UUID was never returned by this
  provider, so it is `not_found`, or `{}` for `delete`.
- `max_cpu` and `max_memory` are `null`, because CoreWeave publishes no per-sandbox maximum.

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
| `provider` | anything else |

An error's message is only the error's own message; nothing it carries beside that (`cause`,
`metadata`) reaches stdout or the log. The provider never sees a secret's value, because CoreWeave
resolves secrets on its side. `console.log`, `info`, `warn`, `debug`, and `error` all write to
stderr, so nothing the SDK prints reaches stdout.
