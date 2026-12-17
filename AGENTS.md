# eevee

eevee is a shared Rust library that runs coding-agent CLIs locally or in cloud sandboxes. This
repository holds its provider contract (`docs/contract.md`, validated by
`schema/contract-v1.json`), the Rust crate `eevee-sandbox` (lib `eevee_sandbox`) that Golem,
Whooper, and Prompting Time use to call providers, the conformance suite every provider must pass
(`crates/conformance`), and the providers themselves. A provider is a program the products start as `<provider> serve` and
speak JSON-RPC 2.0 to over its stdin and stdout, so a job can run in a container or a cloud sandbox
instead of on the Mac.

## Verification

Run these from the repository root before committing:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

For the CoreWeave provider, run these from `providers/coreweave` (its README says how it maps the
contract onto CoreWeave's SDK):

```bash
npm ci
npx vitest run
npx tsc --noEmit
```

`crates/eevee-sandbox/tests/schema.rs` checks that every `contract-example` in
`docs/contract.md` decodes into its Rust type, encodes back unchanged, and fits the schema. Change
the document, the schema, and the types together.

## Constraints

- The contract version is `1`. A provider lists the versions it speaks in `initialize`; the client
  refuses a provider that speaks no version it speaks, naming both.
- Transport: JSON-RPC 2.0, one message per line on stdin and stdout; the provider never writes
  anything else to stdout.
- Error kinds, exactly: `command_timeout`, `no_response`, `quota`, `auth`, `not_found`,
  `unsupported`, `invalid`, `provider`. Each error carries `kind`, a message for people, and an
  optional `retry_after_seconds`.
- Secret values never appear in a command's arguments, in a provider message, in a log, or in a file
  the environment's commands can read. A job names secrets; the provider resolves them at `create`.
- `@coreweave/cwsandbox` is pinned to an exact version at least 7 days old when installed: `1.3.0`
  from 2026-12-18 on, else `1.2.0`. The lockfile is committed. The CoreWeave provider has no other
  runtime dependency.
- The CoreWeave provider reads the Forge API key from `WANDB_API_KEY` when set, else from the macOS
  Keychain item with service `eevee.coreweave` and account `forge-api-key`. Never from the config
  file.
- Every environment carries the labels the caller passes. A label's key and value use only letters,
  digits, `_`, and `-`, the value ends in a letter or digit, and the two together are at most 58
  characters (`types::label_problem`); anything else is `invalid`. The CoreWeave provider stores
  label `k` = `v` as the tag `k.v`, because CoreWeave tags allow only letters, digits, `.`, `_`,
  and `-`, at most 59 characters.
- Config file: `~/.config/eevee/config.toml`, or the file `$EEVEE_CONFIG` names; `default` and any
  job set to `local` mean the product's own code path, not a provider.
- Nothing is pushed or published without the owner's say-so.
- An environment definition takes a registry `image` only. Building from a Dockerfile waits until a
  product needs it; until then images are built and pushed to a registry by hand.
- Every dependency, Rust or npm, is at a version published at least 7 days before it is added or
  updated, and `Cargo.lock` and `package-lock.json` are committed.
