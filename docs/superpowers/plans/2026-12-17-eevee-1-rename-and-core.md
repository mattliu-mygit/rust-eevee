# eevee plan 1: rename and the agent core

> **Superseded history.** This is a record of how eevee was planned, kept as it was written. The
> code, `README.md`, `AGENTS.md`, and `docs/contract.md` describe eevee as it is; where this
> differs, they are right. Don't follow it as instructions.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The repository is eevee: its sandbox crate is `eevee-sandbox`, and a new `eevee` crate runs Claude Code, Codex CLI, Devin, and Cursor's `agent` on the Mac, one-shot (print mode) or as sessions, behind one interface and one event model.

**Architecture:** `crates/eevee` holds a run spec, isolation profiles, a minimal-environment builder, the CLI registry (pinned versions), print-mode adapters that parse each CLI's stream into `events-v1`, an ATIF converter from events, and session adapters (Claude stream-json, Codex `app-server`, ACP). Each adapter is ported from the product that does it best today and keeps that product's exact command lines. Provider placements are plan 2.

**Tech Stack:** Rust 2024 (blocking, threads and `std::sync::mpsc`), serde, `ts-rs` for the page types, `jsonschema` (dev) for schema tests.

**Spec:** `docs/superpowers/specs/2026-12-17-eevee-agent-layer-design.md`.

## Global Constraints

- The repository holds no internal or work details, in files or in history. Example names are neutral (`my-forge-team`, `example-org/example-repo`). Nothing is pushed or published without the owner's say-so.
- Every dependency, Rust or npm, is at a version published at least 7 days before it is added or updated (check full timestamps with the crates.io API or `npm view <pkg> time --json`); `Cargo.lock` and `package-lock.json` are committed.
- Blocking interface: no async runtime in `eevee` or `eevee-sandbox`.
- `run_once` keeps each CLI's print-mode command line exactly as the product it is ported from runs it today; sources are named in each task, with file paths in the product checkouts `~/golem-ep` (branch `execution-providers`), `~/whooper-public`, and `~/repos/prompting-time`. Port behavior, not product concepts: no product names in `eevee`'s code or tests.
- A run's environment starts empty except: `PATH`, `HOME` (the run's home), `TMPDIR`, `LANG`/`LC_*`, `TERM` when a TTY is used, the login's location variables, and the spec's `additions.env`. Nothing else from the parent reaches a CLI.
- Never run a real CLI login or a paid model call in tests: stand-in CLIs (shell or small Rust bins) on a temporary `PATH`.
- Gates from the repo root: `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`; and in `providers/coreweave`: `npx vitest run`, `npx tsc --noEmit`.

---

### Task 1: Rename to eevee

**Files:**
- Move: `crates/execution-provider` → `crates/eevee-sandbox` (package `eevee-sandbox`, lib `eevee_sandbox`)
- Modify: `Cargo.toml` (members), `crates/conformance` (its dependency and imports), `crates/eevee-sandbox/src/config.rs` (path `~/.config/eevee/config.toml`, variable `EEVEE_CONFIG`), `providers/coreweave/src/key.ts` (Keychain service `eevee.coreweave`), `providers/coreweave/README.md`, `docs/contract.md`, `AGENTS.md` (title "eevee", the new names), new `README.md` (what eevee is, its crates, how to build and test)
- Modify outside this repo: `~/golem-ep/crates/golem/Cargo.toml` (dependency `eevee-sandbox` at `../../../repos/rust-eevee/crates/eevee-sandbox`) and every `execution_provider::` path in `~/golem-ep`; commit there on branch `execution-providers`.

**Interfaces:**
- Produces: crate `eevee_sandbox` with the same modules and items as `execution_provider` today (`client`, `config`, `error`, `types`, `fake`); `config::CONFIG_VARIABLE == "EEVEE_CONFIG"`; default path `$HOME/.config/eevee/config.toml`.

- [ ] **Step 1:** Update the config tests to expect `EEVEE_CONFIG` and `~/.config/eevee/config.toml`, and the key test to expect service `eevee.coreweave`; run them and see them fail.
- [ ] **Step 2:** Move and rename; update every reference (`grep -rn "execution.provider" --include=*.rs --include=*.toml --include=*.md --include=*.ts --include=*.json . | grep -v -e target/ -e node_modules -e package-lock`) until it prints nothing but deliberate historical mentions (there should be none).
- [ ] **Step 3:** Run all gates here; run Golem's gates in `~/golem-ep` (`cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked`).
- [ ] **Step 4:** Commit here `chore: the repository is eevee; execution-provider is eevee-sandbox`, and in `~/golem-ep` `chore: depend on eevee-sandbox`.

### Task 2: The event model and the run spec

**Files:**
- Create: `crates/eevee/Cargo.toml`, `crates/eevee/src/lib.rs`, `src/events.rs`, `src/spec.rs`, `src/error.rs`, `schema/events-v1.json`, `crates/eevee/tests/events.rs`, `page-types/events.ts` (generated)
- Modify: `Cargo.toml` (member `crates/eevee`)

**Interfaces:**
- Produces, in `eevee::events`: `enum Event` (serde tag `type`, snake_case), with variants and fields:
  - `TurnStarted { turn_id: String }`
  - `MessageDelta { message_id: String, text: String }`, `Message { message_id: String, text: String }`
  - `Thinking { text: String }`
  - `ToolStep { step_id: String, kind: ToolKind, title: String, status: StepStatus, detail: Option<String>, files_changed: Vec<FileChange> }` with `ToolKind { Read, Edit, Search, Execute, Fetch, Think, Other }`, `StepStatus { Pending, Running, Completed, Failed }`, `FileChange { path: String, kind: FileChangeKind }`, `FileChangeKind { Added, Modified, Deleted, Renamed }`
  - `ApprovalRequested { request_id: String, title: String, detail: Option<String>, options: Vec<ApprovalOption> }`, `ApprovalOption { option_id: String, label: String, kind: ApprovalKind }`, `ApprovalKind { AllowOnce, AllowAlways, RejectOnce, RejectAlways }`
  - `QuestionAsked { request_id: String, questions: Vec<Question> }`, `Question { question: String, options: Vec<String>, multiple: bool }`
  - `Status { text: String }`
  - `Usage { input_tokens: u64, output_tokens: u64, cache_read_tokens: u64, cache_write_tokens: u64, cost_usd: Option<f64> }`
  - `Compacted { summary: Option<String> }`
  - `SubAgent { agent_id: String, title: String, status: StepStatus }`
  - `TurnEnded { reason: EndReason, error: Option<String> }`, `EndReason { Completed, Interrupted, Failed }`
  - `Raw { source: String, value: serde_json::Value }` (anything an adapter doesn't recognize)
- Produces, in `eevee::spec`: `struct RunSpec { agent: Agent, profile: Profile, workdir: PathBuf, placement: Placement, login: Login, additions: Additions, answer_schema: Option<serde_json::Value>, resume: Option<String>, timeout: Duration }`; `enum Agent { Claude { model: Option<String> }, Codex { model: Option<String> }, Devin { model: Option<String> }, Cursor { model: Option<String> }, Acp { command: Vec<String>, env: BTreeMap<String, String> } }`; `struct Profile { level: Level, user_setup: bool, deny: Vec<String> }`, `enum Level { None, Ask, Auto, Full }` (Task 4 reshapes `Agent` and `Profile` to the spec's three layers); `enum Placement { Local }` (plan 2 adds `Provider`); `enum Login { Stored }` (plan 2 adds `Secret`); `struct Additions { env: BTreeMap<String, String>, files: Vec<(PathBuf, Vec<u8>, u32)>, mcp_servers: Vec<McpServer> }`, `struct McpServer { name: String, command: Vec<String>, env: BTreeMap<String, String> }`.
- Produces, in `eevee::error`: `struct Error { kind: Kind, message: String }`, `enum Kind { CliMissing, CliVersion, LoginMissing, Protocol, Refused, AnswerInvalid, Timeout, Cancelled, Failed, Sandbox(eevee_sandbox::error::ErrorKind) }`.

- [ ] **Step 1: Write the failing tests** in `tests/events.rs`: `every_event_round_trips_and_fits_the_schema` (one example of each variant: serialize, check against `schema/events-v1.json` with `jsonschema`, deserialize back equal); `the_page_types_are_current` (the file `page-types/events.ts` equals what `ts-rs` renders now, as Golem's `page_types_are_current` does in `~/golem-ep/crates/golem/src/page_types.rs`).
- [ ] **Step 2:** Run `cargo test -p eevee --test events`; expect FAIL (crate missing).
- [ ] **Step 3:** Implement the types, the schema, and the `ts-rs` export (a test-only writer behind `EEVEE_WRITE_PAGE_TYPES=1`, same pattern as Golem).
- [ ] **Step 4:** Gates; commit `feat(eevee): events-v1 and the run spec`.

### Task 3: Profiles, the run's environment, and the CLI registry

**Files:**
- Create: `crates/eevee/src/env.rs`, `src/registry.rs`, `src/home.rs`, `crates/eevee/tests/env.rs`, `crates/eevee/tests/support/mod.rs` (stand-in CLI helpers: write an executable script into a temp `bin/`, read what it recorded)

**Interfaces:**
- Produces: `registry::Cli { Claude, Codex, Devin, Cursor }` with `fn binary(self) -> &'static str` and `fn check(self, path: &OsStr) -> Result<PathBuf, Error>` (`CliMissing` naming the binary); `home::RunHome::isolated(cli: Cli, workdir: &Path) -> Result<RunHome, Error>` (a fresh temp home linking only that CLI's stored login, as `prepare_env` does in `~/golem-ep/crates/eval/src/judges/cli.rs:253`), `RunHome::user()` (the user's real home); `env::run_env(home: &RunHome, cli: Cli, additions: &Additions) -> BTreeMap<String, String>` (the Global Constraints allowlist).
- `Level::Full` with `Placement::Local` is refused (`Refused`, "full needs a provider placement").

- [ ] **Step 1: Write the failing tests:** `the_environment_holds_only_the_allowlist_and_additions` (parent has `GH_TOKEN`, `GITHUB_TOKEN`, `OPENAI_API_KEY`, `AWS_SECRET_ACCESS_KEY`; none reach the env); `an_isolated_home_links_only_the_clis_stored_login` (for each CLI, a fake real home holding the login files `prepare_env` links today plus decoy config; the isolated home has the links and no decoys); `a_missing_cli_is_cli_missing_naming_it`; `full_locally_is_refused`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement, porting the login-file list and linking from `prepare_env` and `Paths` in `~/golem-ep/crates/eval/src/judges/cli.rs:164-440`.
- [ ] **Step 4:** Gates; commit `feat(eevee): profiles' homes, the run environment, and the CLI registry`.

### Task 4: `run_once` for Claude

**Files:**
- Create: `crates/eevee/src/once/mod.rs` (`run_once`, the process runner with timeout, cancel, process-group kill, and the transcript files), `src/once/claude.rs`, `src/streams/claude.rs` (stream-json → `Event`s), `crates/eevee/tests/once_claude.rs`, `tests/fixtures/claude/*.jsonl` (recorded stream-json samples copied from the sources' fixtures)

**Interfaces:**
- Produces: `pub fn run_once(spec: &RunSpec, prompt: &str, cancel: &AtomicBool, events: Option<&mpsc::Sender<Event>>) -> Result<Outcome, Error>`; `struct Outcome { answer: String, structured: Option<serde_json::Value>, session_id: Option<String>, transcript: Transcript, usage: Option<Usage>, end: EndReason }`; `struct Transcript { raw: PathBuf, events: PathBuf }` (files in a run folder `eevee` creates under the spec's workdir's parent unless `RunSpec` names one — add `transcript_dir: PathBuf` to `RunSpec` in this task and update Task 2's test).
- Reshape the run spec to the spec's three layers (Profiles section), updating Task 2's and Task 3's code and tests:
  - `enum Agent { Claude { model: Option<String>, options: ClaudeOptions }, Codex { model: Option<String>, options: CodexOptions }, Devin { model: Option<String>, options: DevinOptions }, Cursor { model: Option<String>, options: CursorOptions }, Acp { command: Vec<String>, env: BTreeMap<String, String> } }`.
  - `struct Profile { level: Level, settings: Settings, folders: Vec<PathBuf>, network: bool, web: bool, effort: Option<Effort>, keep_session: bool }`; `enum Level { None, ReadOnly, Ask, Auto, Full }`; `enum Settings { User, None }`; `enum Effort { Low, Medium, High, XHigh, Max }`. `user_setup` and `deny` are gone.
  - `struct ClaudeOptions { allowed_tools: Vec<String>, disallowed_tools: Vec<String>, budget_usd: Option<f64>, disable_auto_memory: bool, disable_project_instructions: bool, partial_messages: bool, extra_args_unchecked: Vec<String> }`; `struct CodexOptions { disabled_mcp_servers: Vec<String>, extra_args_unchecked: Vec<String> }`; `struct DevinOptions { allow: Vec<String>, deny: Vec<String>, extra_args_unchecked: Vec<String> }`; `struct CursorOptions { extra_args_unchecked: Vec<String> }`. Each derives `Default`, and its default adds nothing to the command line or the environment.
  - `RunSpec::check` refuses (`Refused`, naming the CLI and the setting) any combination the chosen CLI can't enforce, such as `network: false` on Claude at a level that lets commands run, or an effort value the CLI doesn't accept (read each CLI's `--help` for its effort values; never run a model call).
  - A source flag the layers don't express becomes a typed option of that CLI, never an `extra_args_unchecked` entry.
- Claude command lines, exactly as today, as (level, settings, options) mappings:
  - Golem's tool-disabled `claude -p`: `none`, `settings: none`, `keep_session: false`.
  - Whooper's poll (`Job::Judge`): `none`, `settings: user`, `disable_auto_memory`, `disable_project_instructions`.
  - Whooper's review: `auto`, `settings: user`, `folders`, `network: true`, `allowed_tools`, `disallowed_tools`, `budget_usd`, `effort`, `answer_schema`, `disable_auto_memory`.
  - Whooper's ask: `auto`, `settings: user`, `folders`, `network: true`, `keep_session: true`, `resume`, `partial_messages`, `disable_auto_memory`.
  - Whooper's Read run: `read_only`, `settings: none`, `folders`, `network: true`, `web: true`, `allowed_tools` (its `gh` reads), `disallowed_tools` (`Bash(git *)`, Slack), `partial_messages`, `disable_auto_memory`.
  - Whooper's resolution: `read_only`, `settings: none`, `network: true`, `allowed_tools` (its `gh` reads), `disallowed_tools` (Slack), `disable_auto_memory`.
  - Sources: `none` from `~/golem-ep/crates/eval/src/judges/cli.rs:557-600` (tool-disabled `claude -p`); every Whooper form from `command` in `~/whooper-public/src/agent/claude.rs`.

- [ ] **Step 1: Write the failing tests** with a stand-in `claude` that records its argv, env, and stdin and replays a fixture stream: `none_profile_runs_the_tool_disabled_command_line` (argv equals Golem's, entry for entry); `each_source_form_keeps_its_command_line` (one case per Whooper form above: argv and the env variables it sets equal Whooper's, with neutral paths); `a_setting_claude_cant_enforce_is_refused`; `a_schema_answer_is_returned_and_checked` (fixture with a structured result → `structured`; a non-fitting one → `AnswerInvalid`); `resume_passes_the_session_and_returns_its_id`; `the_stream_becomes_events` (fixture → expected `Event` list, including `Usage` and `TurnEnded`); `a_timeout_kills_the_process_group` (stand-in sleeps with a child; both gone; `Timeout`); `cancel_stops_it` (`Cancelled`).
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates; commit `feat(eevee): run_once for Claude Code`.

### Task 5: `run_once` for Codex, Devin, and Cursor

**Files:**
- Create: `crates/eevee/src/once/{codex,devin,cursor}.rs`, `src/streams/{codex,cursor}.rs`, `crates/eevee/tests/once_{codex,devin,cursor}.rs`, fixtures
- Copy: `~/golem-ep/crates/eval/tests/fixtures/cli-providers-golden.json` and `fake-judge-cli` → `crates/eevee/tests/fixtures/` (renamed neutrally), with a test that the `none` command lines and environments match the golden file entry for entry

**Interfaces:**
- Codex: `codex exec --json` (and `codex exec resume`) as in `~/golem-ep/crates/eval/src/judges/cli.rs:590-640` for `none` (deny-by-default filesystem profile, isolated `CODEX_HOME`) and `~/whooper-public/src/agent/codex.rs:40-120` for every Whooper form.
- Devin: `devin -p --prompt-file … --export …` as in `~/golem-ep/crates/eval/src/judges/cli.rs:650-700` for `none` (isolated home, `--config` denying every tool, the `PreToolUse` hook, subagents and personal plugins off, the "no tools" prompt opening, session deleted at the end — including after a timeout or cancel) and `~/whooper-public/src/agent/devin.rs:130-230` for every Whooper form. Events come from the export (`streams/devin.rs` reads the export file).
- Each CLI's levels follow the spec's Profiles section and the Whooper sources' choices (`~/whooper-public/src/agent/codex.rs`'s module docs say which sandbox each job gets): Codex `read_only` is its read-only sandbox, `auto` its workspace-write sandbox (`network` sets `sandbox_workspace_write.network_access`), `settings: none` is `--ignore-user-config --ignore-rules`, `keep_session: false` is `--ephemeral`, `web` sets `web_search`; Devin's levels and rules come from `~/whooper-public/src/agent/devin.rs` and `devin_clean.rs`. Each CLI gets `each_source_form_keeps_its_command_line` and `a_setting_<cli>_cant_enforce_is_refused` tests as Claude does in Task 4.
- Cursor: `agent -p` read-only ask mode, auto-update off, isolated home with denying `cli-config.json`, as in `~/golem-ep/crates/eval/src/judges/cli.rs:700-760`.

- [ ] **Step 1: Write the failing tests** (stand-ins as in Task 4): for each CLI `none_profile_matches_the_golden_command_line`, `the_stream_becomes_events`, `a_schema_answer_is_written_to_a_file_and_checked` (non-Claude answers: the prompt names the file; eevee reads and validates it), `timeout_and_cancel_end_it_and_clean_its_session` (Devin: its session deleted).
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates; commit `feat(eevee): run_once for Codex, Devin, and Cursor`.

### Task 6: ATIF from events

**Files:**
- Create: `crates/eevee/src/atif.rs`, `crates/eevee/tests/atif.rs`; copy ATIF golden fixtures from `~/golem-ep/crates/eval/tests/` (the ones `crates/eval/src/judges/atif.rs`'s tests use)

**Interfaces:**
- Produces: `atif::Trajectory` (the same types as `~/golem-ep/crates/eval/src/judges/atif.rs:13-100`) and `pub fn from_events(prompt: &atif::Prompt, model: &str, events: &[Event]) -> Trajectory`.

- [ ] **Step 1: Write the failing test** `each_clis_fixture_gives_the_same_trajectory_as_before`: for each fixture stream, parse it with Task 4/5's stream parser, convert with `from_events`, and compare with the trajectory Golem's per-CLI converter (`from_claude_stream`, `from_codex_jsonl`, `from_cursor_stream`, Devin's export) produces, stored as golden JSON.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement; where events lose a detail a trajectory needs, add it to the event (and the schema) rather than special-casing a CLI.
- [ ] **Step 4:** Gates; commit `feat(eevee): ATIF from events`.

### Task 7: Sessions over ACP

**Files:**
- Create: `crates/eevee/src/session/mod.rs` (`Session`, `Turn`), `src/session/acp.rs` (ported from `~/golem-ep/crates/golem/src/chat/acp.rs` and the turn loop in `chat/host.rs`), `crates/eevee/tests/session_acp.rs`, a stand-in ACP agent (port `~/golem-ep/crates/golem/tests/fixtures/fake-acp-harness`)

**Interfaces:**
- Produces: `Session::start(spec: &RunSpec) -> Result<Session, Error>`, `Session::resume(spec: &RunSpec, session_id: &str) -> Result<Session, Error>`, `session.id() -> &str`, `session.turn(input: &str) -> Result<Turn, Error>`, `turn.events() -> &mpsc::Receiver<Event>`, `turn.steer(text: &str)`, `turn.respond(request_id: &str, answer: Answer)` with `enum Answer { Option(String), Text(Vec<String>), Cancel }`, `turn.interrupt()`, `turn.wait() -> Result<EndReason, Error>`, `session.stop() -> Result<(), Error>`.
- Presets: Devin `devin [--model M] acp`; Cursor `agent [--model M] acp` with its `cursor_login` authenticate step; `Agent::Acp` runs its command. `Level::Auto` asks the agent for its safe mode; anything the mode doesn't allow arrives as `ApprovalRequested`.

- [ ] **Step 1: Write the failing tests** against the stand-in: `a_turn_streams_messages_and_tool_steps`, `an_approval_waits_for_respond`, `a_question_waits_for_respond_text`, `steer_cancels_and_sends_next`, `interrupt_ends_the_turn_interrupted`, `resume_loads_the_session`, `stop_kills_the_agent_and_its_children`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates; commit `feat(eevee): sessions over ACP`.

### Task 8: Claude and Codex sessions

**Files:**
- Create: `crates/eevee/src/session/claude.rs` (from `~/repos/prompting-time/crates/prompting-time-core/src/providers/claude.rs`: `--print --input-format stream-json --output-format stream-json --verbose --include-partial-messages --permission-prompt-tool stdio …`), `src/session/codex.rs` (from `providers/codex.rs`, `codex_children.rs`, `codex_operations.rs`: `codex app-server`), `crates/eevee/tests/session_{claude,codex}.rs`, stand-ins that replay recorded protocol fixtures copied from Prompting Time's tests
- Port async code to blocking threads; keep message shapes and arguments exactly.

**Interfaces:**
- Same `Session`/`Turn` interface as Task 7. `Level::Ask` maps to Claude's `--permission-mode default` with the stdio permission tool, and to Codex's approval policy that asks for every action; `Level::Auto` to Claude's auto mode and Codex's workspace-write sandbox.

- [ ] **Step 1: Write the failing tests** (the Task 7 list, per CLI) plus `codex_child_agents_become_sub_agent_events` and `claude_compaction_becomes_compacted`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates; commit `feat(eevee): Claude and Codex sessions`.

### Task 9: Documentation

**Files:** `README.md` (how to use `run_once` and `Session`, the profiles table, the events, what products keep), `AGENTS.md` (eevee's conventions: where each adapter came from and its tests, how to bump a pinned CLI), `crates/eevee/src/lib.rs` crate docs.

- [ ] **Step 1:** Write; check every example compiles (`cargo test --doc -p eevee`).
- [ ] **Step 2:** Gates; commit `docs: eevee's agent layer`.
