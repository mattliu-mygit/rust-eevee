# Example config

Scrubbed examples of the files a person writes for eevee, each read by eevee's own loaders in the
tests (`crates/eevee-sandbox/tests/examples.rs`, `crates/eevee-env/tests/examples.rs`), so they
change when the formats do. Copy one and replace the `example` names with your own.

| File | What it configures | Where it goes |
| --- | --- | --- |
| [`config.example.toml`](config.example.toml) | Which provider runs each product's jobs, the providers' commands and options, and where dependency stores are built | `~/.config/eevee/config.toml`, or the file `$EEVEE_CONFIG` names |
| [`environments/example-org/app.json`](environments/example-org/app.json) | A monorepo's environments made with built-in setup steps (bun, Go, uv), secrets made on your machine, databases started before work, and a dependency store | `environments/<owner>/<name>.json` beside `config.toml` |
| [`environments/example-org/rust-app.json`](environments/example-org/rust-app.json) | A smaller repository's environments made with a shell command, a secret read from a file, and a dependency store | the same |
| [`../providers/coreweave/provider.json`](../providers/coreweave/provider.json) | A provider's manifest, for provider authors (`schema/provider-manifest-v1.json`) | the provider's installed folder |

The TOML file explains each key in its comments. JSON holds no comments, so the environment files'
keys are explained here; README's [Environments](../README.md#environments-eevee-env) says more.

## Environment files

Each repository has one file, `environments/<owner>/<name>.json`, which every product on the
machine reads. Only `image` is required.

| Key | In the examples | Default when left out |
| --- | --- | --- |
| `image` | The registry image every environment starts from. | required |
| `setup` | `app.json`: `{"steps": [...]}`, each a `uses` step that installs one ecosystem's dependencies (`npm`, `pnpm`, `yarn`, `bun`, `go`, `uv`, `pip`, `cargo`) or a `run` step of bash. `rust-app.json`: one shell command, run in `/workspace` with the checkout at `head/`. Runs once in the setup environment, which is then snapshotted. | no setup |
| `uses` step's `where` | `"changed"`: projects holding a changed file; `"all"`: every project in the checkout; `["dir", ...]`: these folders. | `"changed"` |
| `uses` step's `token` | The setup secret the install sees; it must be listed in `setup_secrets`. | none |
| step's `timeout` | Seconds a step may take, per project for `uses`. | 900 for `uses`, none for `run` |
| `setup_secrets` | A bare name (`BUILD_CACHE_TOKEN`) is a secret the provider holds. An object is made on your machine before each setup: `from` is `command` (its argv, optionally the string at `json_field` of its JSON output), `keychain` (`service`, `account`), `env` (`variable`), or `file` (`path`, absolute or under `~/`, mode 0600 or 0400). `fix` says how to mend a source that fails. The file holds names and sources, never values. | none |
| `setup_network` | The hosts the setup reaches: `{"mode": "allow", "hosts": [...]}`, `{"mode": "open"}`, or `{"mode": "off"}`. | `off` |
| `start` | A command run in each work environment before the work, such as starting databases the setup made. | none |
| `teardown` | A command run in each environment just before it is deleted. | none |
| `work_network` | The hosts work environments reach besides what the product adds: `allow` or `off`, never `open`. | `off` |
| `resources` | Each environment's CPUs and memory, as Kubernetes quantities. | `{"cpu": "8", "memory": "16Gi"}` |
| `work_resources` | The environment a product's work steps share. | `{"cpu": "16", "memory": "32Gi"}`, or `resources` where that is more |
| `store` | How dependency stores are built from the default branch: `setup` (the file's `setup` when left out), `lockfiles` (globs whose change builds a new store; at least one), `keep` (stores kept), `invalidate` (globs whose change rules a store out), `archive` (folders under `/workspace` kept as one compressed archive), `prune` (drop source maps, packages' tests, and other platforms' binaries from them). | no store; in a store, `keep` 2, `prune` false, no `invalidate` or `archive` |

A file `eevee-env env init` wrote also holds `generated`, a note saying nobody has checked it yet;
delete the key once you have.

## Variables

| Variable | What it changes | Default |
| --- | --- | --- |
| `EEVEE_CONFIG` | The config file eevee reads; the environment files are beside it. | `~/.config/eevee/config.toml` |
| `EEVEE_STATE` | eevee's state folder: the stores' index, clones, and build logs. | `$XDG_STATE_HOME/eevee`, else `~/.local/state/eevee` |
| `EEVEE_PROVIDERS_HOME` | The folder providers are installed in. | `~/.local/share/eevee` |
