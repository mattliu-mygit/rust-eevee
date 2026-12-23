# eevee plan 2: one-shot runs on a provider

> **Superseded history.** This is a record of how eevee was planned, kept as it was written. The
> code, `README.md`, `AGENTS.md`, and `docs/contract.md` describe eevee as it is; where this
> differs, they are right. Don't follow it as instructions.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `run_once` runs any CLI in a provider's environment (CoreWeave, the fake, any provider passing conformance) as well as on the Mac, with logins as provider secrets, redaction inside the environment, and every environment deleted on every path.

**Architecture:** `Placement::Provider` carries a started `eevee_sandbox` provider, an image, and labels. A provider run creates an environment from the image with the CLI's hosts and login secret, writes the login into place, puts the run's files, runs the same print-mode command line plan 1 builds, redacts inside the environment, and reads results only from the redaction step's output. This is the design Golem's provider work settled (`~/golem-ep/crates/golem/src/experiments/remote_calls.rs`, `remote_machine.rs`, `vm.rs`, after Task 3's fix round 3 and its re-review); this plan moves it into eevee and generalizes it from Golem's experiment calls to any `run_once`.

**Tech Stack:** Rust 2024, `eevee-sandbox` (client, `fake` feature for tests).

**Spec:** `docs/superpowers/specs/2026-12-17-eevee-agent-layer-design.md` ("Logins and sandboxes"). Depends on plan 1.

## Global Constraints

- Everything in plan 1's Global Constraints.
- Secret values never reach eevee: not in an exec's argv or environment, not in a file eevee puts, not in any provider message eevee sends or receives. Logins are provider secrets: `CLAUDE_CODE_OAUTH_TOKEN` (Claude), `CODEX_AUTH_JSON` (the text of Codex's `auth.json`), `DEVIN_CREDS` (the text of Devin's `credentials.toml`), `CURSOR_API_KEY` (Cursor).
- Results come back only as the redaction step's printed output; eevee never `get`s a file the agent could have touched.
- Each environment allows only its CLI's hosts: Claude `api.anthropic.com`; Codex `api.openai.com`, `chatgpt.com`; Devin `api.devin.ai`, `app.devin.ai`, plus the servers its local login names in `api_server_url`, `devin_webapp_host`, `devin_api_url`; Cursor `api2.cursor.sh`, `api2direct.cursor.sh`; plus the spec's `additions.hosts`.
- Every environment is deleted when its run ends: success, error, timeout, cancel, and panic (a drop guard).
- A provider's `no_response` and `quota` errors are retried with backoff (honouring `retry_after_seconds`), up to 3 retries; other kinds fail the run. `command_timeout` is `Timeout`.
- `Level::Full` runs only on a provider; the agent's stdout and stderr go to files in the environment and are redacted like every other output.
- Labels come from the caller (`RunSpec.placement`); eevee adds `job` when absent. All labels obey the contract's label rule.

---

### Task 1: Provider placements and secret logins

**Files:**
- Modify: `crates/eevee/src/spec.rs` (`Placement::Provider(ProviderPlacement)`, `Login::Secret`), `src/registry.rs` (per-CLI secret name, hosts, and login script)
- Create: `crates/eevee/src/provider/mod.rs`, `src/provider/login.rs`, `crates/eevee/tests/provider_login.rs`

**Interfaces:**
- Produces: `struct ProviderPlacement { provider: Arc<eevee_sandbox::client::Provider>, image: String, labels: BTreeMap<String, String>, cpu: String, memory: String }`; `Additions.hosts: Vec<String>` (add the field); `registry::Cli::secret(self) -> &'static str`, `fn hosts(self, home: &Path) -> Vec<String>` (Devin reads its local login's server fields, as `vm::allowed_hosts` in `~/golem-ep/crates/golem/src/experiments/vm.rs:358` does), `fn login_script(self) -> Option<&'static str>` (Codex writes `$CODEX_HOME/auth.json` from `CODEX_AUTH_JSON`, umask 077; Devin writes its credentials file from `DEVIN_CREDS` as `SECRET_LOGIN_SCRIPT` does in `vm.rs:80`; Claude and Cursor read their variables directly → `None`).
- `Login::Secret` with `Placement::Local` is `Refused`; `Login::Stored` with a provider placement is `Refused`.

- [ ] **Step 1: Write the failing tests:** `each_cli_names_its_secret_and_hosts`, `devin_hosts_include_its_logins_servers` (a fake local Devin login with custom server fields), `mismatched_login_and_placement_are_refused`, `login_scripts_read_only_the_environment_variable` (each script mentions the variable by name and contains no literal secret; run it under `sh` with a fake value and check the written file's mode is 0600).
- [ ] **Step 2:** Run `cargo test -p eevee --test provider_login`; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates; commit `feat(eevee): provider placements and secret logins`.

### Task 2: `run_once` on a provider

**Files:**
- Create: `crates/eevee/src/provider/run.rs` (the environment guard, put, exec with cancel polling, redaction, retries), `src/provider/redact.rs` (`REDACT_SCRIPT`, `redact_command`, `redacted_files` from `remote_calls.rs:332-430`), `crates/eevee/tests/provider_run.rs`, `crates/eevee/src/bin/eevee-fake-provider.rs` (calls `eevee_sandbox::fake::serve` with `$FAKE_PROVIDER_STATE`)
- Modify: `src/once/mod.rs` (dispatch on placement)

**Interfaces:**
- Consumes: plan 1's per-CLI print-mode builders (each returns argv, env, the files the CLI reads, and the output files it writes — refactor them in this task to that shape if Task 4/5 left them process-bound) and stream parsers.
- Produces: provider runs through the same `run_once` signature. Inside: create (`image`, `lifetime = timeout + 5 min`, network allow = CLI hosts + additions, secret = the CLI's, labels), run the login script, put the run's folder (a tar of the run's prompt/workspace/home files at the same paths the local run uses, under `/tmp/eevee-run-<random>`), exec the command with the run env, then exec the redaction script over every output file and the CLI's stdout/stderr files, parse its printed records, and build the `Outcome` exactly as a local run does.
- The fake runs commands with real Mac paths; only `cwd`, `put`, and `get` map into its root, and commands get `FAKE_PROVIDER_ROOT`. Tests' stand-in CLIs write under `$FAKE_PROVIDER_ROOT`; eevee's code never reads that variable.

- [ ] **Step 1: Write the failing tests** with `eevee-fake-provider` and stand-in CLIs on the fake's `PATH`:
  - `a_claude_run_on_the_fake_returns_the_same_outcome_as_locally` (same fixture both ways; equal `Outcome` apart from paths).
  - `no_message_holds_the_secret` (record every message both ways, decode every base64 field; the secret and its token values appear nowhere; the stand-in echoes `env` and the login file into its output and transcript).
  - `a_background_child_cant_change_the_results` (the stand-in leaves a child that rewrites its output with the login after a delay; the outcome is the redacted pre-race content).
  - `a_link_or_folder_at_an_output_path_fails_the_run` and nothing is fetched.
  - `every_path_deletes_the_environment` (success, CLI failure, timeout, cancel, a provider that dies mid-run: the fake's state has no environments afterwards).
  - `passing_provider_errors_are_retried` (a provider double failing once with `no_response`, then succeeding: 2 creates, success) and `others_fail_at_once` (`auth`: one create).
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement, moving the code from Golem's `remote_calls.rs` and generalizing it from `AttemptSpec` to plan 1's builders.
- [ ] **Step 4:** Gates; commit `feat(eevee): run_once on a provider`.

### Task 3: The `full` level on a provider

**Files:**
- Create: `crates/eevee/src/provider/full.rs`, `crates/eevee/tests/provider_full.rs`
- Modify: the Devin and Claude builders (their `full` command lines: Devin's dangerous mode as `vm.rs` runs it for tool-using calls; Claude `--dangerously-skip-permissions`), `src/provider/run.rs`

**Interfaces:**
- Produces: `Level::Full` on a provider: the agent's stdout and stderr redirected to files in the environment (`AGENT_SCRIPT` in `vm.rs:91`), included in redaction, and used as `Outcome`'s output; read-only inputs put as tar entries with read-only modes (files without write bits, directories 0555), never by a `chmod` exec on an absolute path.

- [ ] **Step 1: Write the failing tests:** `a_full_run_returns_its_redacted_output`, `a_failing_full_runs_output_reaches_eevee_only_redacted` (stand-in prints the secret on both streams and exits non-zero), `read_only_inputs_arrive_read_only`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement from `vm.rs` and `remote_machine.rs`.
- [ ] **Step 4:** Gates; commit `feat(eevee): full runs on a provider`.

### Task 4: Documentation

**Files:** `README.md` (provider runs: config, images, secrets to add, what is redacted and how), `AGENTS.md` (the secret and redaction rules as constraints).

- [ ] **Step 1:** Write; `cargo test --doc -p eevee`.
- [ ] **Step 2:** Gates; commit `docs: eevee's provider runs`.
