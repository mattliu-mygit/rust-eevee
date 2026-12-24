---
name: eevee-env
description: Use when writing or fixing a repository's eevee environment file (image, setup, setup_secrets, networks, store), when a setup secret fails to mint or leaks into output, when running or reading `eevee-env store` and `eevee-env env init`, or when a product finds, opens, or reports dependency stores through eevee_env.
---

# eevee-env: environment files and dependency stores

An **environment file** says how a repository's sandboxes on a provider are made: the image,
a setup that installs dependencies, the secrets that setup needs, and which hosts it may reach.
A **dependency store** is a provider snapshot of the repository's default branch after that
setup, which work starts from instead of installing again. One file per repository serves every
product on the machine. The reference is `README.md`'s "Environments (eevee-env)" section;
`examples/environments/example-org/*.json` are checked examples.

## Where things live

| What | Where |
| --- | --- |
| eevee's config | `~/.config/eevee/config.toml`, or the file `$EEVEE_CONFIG` names |
| A repository's environment file | `environments/<owner>/<name>.json` beside that config |
| The store index, build records and logs, usage | `<state>/stores/` (`index.json`, `repos/<owner>/<name>/`, `usage/<product>.json`, `requests/<product>.json`) |
| `<state>` | `$EEVEE_STATE`, else `$XDG_STATE_HOME/eevee`, else `~/.local/state/eevee` |

Only the user who owns `<state>/stores` writes the index, builds, and evicts. Never edit
`index.json`, build records, or `usage/` files by hand: run the command or the library call.
Tests and experiments set `EEVEE_STATE` and `EEVEE_CONFIG` to temporary paths so they never touch
the real ones.

## The file

```json
{
  "image": "registry.example.com/example-org/tools:1",
  "setup": {"steps": [
    {"uses": "pnpm", "token": "NPM_TOKEN"},
    {"uses": "go", "where": ["services/api"]},
    {"run": "make generate"}
  ]},
  "setup_secrets": [
    {"name": "NPM_TOKEN", "from": "keychain", "service": "example-registry", "account": "read",
     "fix": "add it with: security add-generic-password -s example-registry -a read -w"}
  ],
  "setup_network": {"mode": "allow", "hosts": ["registry.npmjs.org", "proxy.golang.org"]},
  "work_network": {"mode": "off"},
  "store": {"lockfiles": ["pnpm-lock.yaml", "services/*/go.sum"], "keep": 2,
            "archive": [".cache", "node_modules"], "prune": true}
}
```

- `image` is the only required key. An unknown key is refused, not ignored.
- `setup` is a shell string or `{"steps": [...]}`. `uses` is one of `npm`, `pnpm`, `yarn`, `bun`,
  `go`, `uv`, `pip`, `cargo`; `where` is `"changed"` (default), `"all"`, or a list of folders;
  `timeout` is seconds (900). A failed install doesn't stop the setup; a failed `run` step does.
- `setup_network` / `work_network`: `{"mode": "off"}` (default), `"open"`, or
  `{"mode": "allow", "hosts": [...]}`. `work_network` can't be `open`. List every registry host,
  including the hosts a private registry redirects downloads to.
- `store.archive` keeps folders as one compressed archive. Never archive a build cache such as
  Cargo's `target`.

## Setup secrets: values never reach arguments or logs

A string entry names a secret the provider holds. An object says where the product's machine
finds the value before each setup:

| `from` | Keys |
| --- | --- |
| `command` | `command` (argv, no shell), optional `json_field` (dotted path) |
| `keychain` | `service`, `account` (macOS Keychain generic password) |
| `env` | `variable` |
| `file` | `path`, absolute or `~/`; must be the user's own, mode 0600 or 0400 |

Add `fix` to say how to mend a failing source. A value must be one line of at least 8
characters, so it can be found and replaced in output. Prefer a command that mints a short-lived
token (`gh auth token`, `jf atc`, `aws codeartifact get-authorization-token`); the README's
"Setup secrets" has recipes per registry.

In code, `Minter::default().mint(&file.setup_secrets)` makes the values in memory; each entry of
`minting.failures` says why without the value. The setup gets them on standard input
(`prepare::setup_input(&minting.minted, &script)`, run with `prepare::setup_argv`), never in
its arguments or a file, and every line
shown to anyone goes through `minting.minted.hide(text)`, which replaces each value with
`[setup secret NAME]`. `SecretValue`'s `Debug` prints `[hidden]`. Don't add a `println!` or log of
`expose()`; don't put a value in the file itself.

## The `eevee-env` command

From a rust-eevee checkout: `cargo run -p eevee-env --bin eevee-env -- <args>`.

```sh
eevee-env store status [--json]            # each repository's stores and last build
eevee-env store sync [--quiet]             # start due builds, then evict; for a timer (~15 min)
eevee-env store build [--force] <owner/name>    # build now, in this process
eevee-env store rebuild [--force] <owner/name>  # start that build in a session of its own
eevee-env store evict
eevee-env env init <owner/name> [--image <reference>]   # write a starter file, never over one
```

Exit codes: 0 done; 1 failed; 3 held off (the same file's last build failed under 6 hours ago,
stderr starts `eevee-env: held off: `; `--force` builds anyway after fixing what the file doesn't
hold, such as a secret); 4 stopped by a signal (`eevee-env: stopped: `, not a failure).
`[stores]` in the config sets `build` (the provider), `budget_gb`, `remote`
(`"https://github.com/{repo}.git"`), and optionally `clones`.

A starter file from `env init` holds a `generated` key with notes on what to check; delete the
key once you have checked the file.

## Using stores from a product (`eevee_env`)

Products find and use stores; they don't build or evict.

- `Stores::open()?` (config and `<state>` as above); `stores.environment(repo, &Format::default())`
  reads the file (`None` when the repository has none).
- `stores.find(product, target, &git, head, base, pack_most)` gives
  `Some(Lookup::Hit | Near | Miss(why))`, or `None` when the file names no store, and records a
  store it returns as used. A product name is lowercase letters, digits, and `-`.
- Open work from a hit with `from_store::open_from(..)`, or place a session on it with
  `from_store::session_from(..)`; top up a near miss with `stores.prepare(..)`.
- `stores.hold` / `release` while using a snapshot; `stores.report(product, &Report { in_use,
  kept })` at least hourly while in use (a report counts for an hour); read
  `stores.requests(product)` and delete the kept snapshots you no longer need.
- A process holding secrets git mustn't see: `Stores::open()?.git_without(&["SERVER_TOKEN"])`.
- A product shipping the command runs `eevee_env::cli::run(&args, &stores, &me)`.

## Common mistakes

- Building a store from a change's code: stores come only from the default branch.
- A secret shorter than 8 characters or spanning lines: refused, since it can't be redacted.
- Passing the steps script as one `sh -c` argument: Linux caps one argument at 128 KiB; run it
  from a file or stdin (`prepare::SETUP_RUN` does).
- Expecting a failed build to retry at once: it holds off 6 hours unless `--force` or the file
  changes.
