# eevee

eevee is a shared Rust library that runs coding-agent CLIs locally or in cloud sandboxes. It has
two layers:

- `eevee-sandbox` (`crates/eevee-sandbox`, lib `eevee_sandbox`): the sandbox layer. It holds the
  provider contract's message types, the client that starts a provider and calls it, the config
  loader that says which provider runs a job, and, behind feature `fake`, a fake provider whose
  environments are folders on the local machine, for tests.
- `eevee` (`crates/eevee`): the agent layer, which runs a coding-agent CLI on top of
  `eevee-sandbox`. So far it holds the run spec, its errors, the CLIs it knows (`registry`), a
  run's home (the user's, or an isolated one linking only the CLI's stored login) and minimal
  environment, and the events a running agent reports (`events-v1`), which
  `schema/events-v1.json` documents and `page-types/events.ts` types for products' pages;
  `EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events` regenerates that file. Its
  `run_once` runs Claude Code once in print mode (the other CLIs follow), from a profile in three
  layers: a level, settings every CLI honors, and each CLI's own options.

A provider is a program started as `<provider> serve` that speaks JSON-RPC 2.0 over its stdin and
stdout to create environments (containers or sandboxes), run commands in them, and move files in
and out. `docs/contract.md` describes the contract, and `schema/contract-v1.json` validates its
messages.

## Contents

- `crates/eevee-sandbox`: the sandbox layer above.
- `crates/eevee`: the agent layer above.
- `crates/conformance`: the conformance suite every provider must pass
  (`cargo run -p conformance -- <provider command...>`).
- `providers/coreweave`: a provider on CoreWeave Sandboxes, in TypeScript; its README says how to
  install and configure it.
- `scripts/build-release`: builds a provider's release archive.

Products choose a provider per job in `~/.config/eevee/config.toml`, or in the file the variable
`EEVEE_CONFIG` names.

## Build and test

From the repository root:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

From `providers/coreweave`:

```bash
npm ci
npx vitest run
npx tsc --noEmit
```
