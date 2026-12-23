# eevee Sessions on a Provider Implementation Plan

> **Superseded history.** This is a record of how eevee was planned, kept as it was written. The
> code, `README.md`, `AGENTS.md`, and `docs/contract.md` describe eevee as it is; where this
> differs, they are right. Don't follow it as instructions.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `eevee::session::Session` runs on a provider with the same API as locally, pausing to a session-carry archive when idle, and Whooper's asks use it.

**Architecture:** Session protocol code talks to an `AgentProcess` (local child, or a long-running provider exec whose output passes an in-environment line redactor); provider setup and teardown move into one environment type shared with `run_once`; pause and resume reuse session carry.

**Tech Stack:** Rust (`crates/eevee`), eevee-sandbox's fake provider, the stand-in ACP agent `tests/fixtures/acp-agent`, the Claude and Codex session fixtures; Whooper for Task 6.

**Spec:** `docs/superpowers/specs/2026-12-18-eevee-sessions-on-a-provider-design.md`.

## Global Constraints

- AGENTS.md "A provider run keeps the login out of eevee" holds, with one rewrite (Task 2): a session's agent output streams back only through `REDACT_STREAM`, never unredacted.
- `run_once`'s command lines, steps, and golden records do not change; Task 1 changes no test's expectations.
- No async runtime; no new dependency.
- Line cap for the redactor: 16 MiB; a longer line ends the session with an error naming only the cap.
- Idle pause default: 15 minutes (`ProviderPlacement::idle`); pause also before the environment's lifetime ends, between turns.
- Whooper asks on a provider run at level `full`.
- Before each push: eevee's gates (`cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features` through `scripts/test-leaves-nothing`, `cargo test --doc -p eevee`) and a Whooper review on CoreWeave (`review-local --swarm 2`, temporary `EEVEE_CONFIG` with `[whooper] review = "coreweave"`).

## Review Focus

1. The secret's value inside a protocol message (an agent echoing its token in a tool result): the line comes back replaced and still parses as the protocol's JSON. Test in Task 2.
2. The tunnel's exec ending mid-turn (provider restart, network drop): the turn fails with a provider error and the next `send` resumes from the last checkpoint, saying so. Test in Task 4.
3. `stop` or a product crash while paused or mid-resume: no environment is left (labels + `whooper clean` find it). Test in Task 4.
4. An approval or interrupt sent while the session is paused: it is refused with a clear message, not queued into a dead pipe. Test in Task 4.
5. Two `send`s racing a pause: the second waits for the resume, never writes to a deleted environment. Test in Task 4.

---

### Task 1: Seams, no behavior change

**Files:**
- Create: `crates/eevee/src/session/process.rs` (`AgentProcess`)
- Modify: `crates/eevee/src/session/mod.rs` (`Conn` holds a `Box<dyn AgentProcess>` instead of `Child`, stdin writer, pid)
- Modify: `crates/eevee/src/provider/run.rs` (setup and teardown of `Job`/`Environment` behind `pub(crate) fn open_environment(spec, placement, cli) -> Result<OpenEnvironment, Error>` with `OpenEnvironment::{exec_streaming, carry_save, delete}`; `run_staged` uses it)

**Interfaces:**
- Produces: `pub(crate) trait AgentProcess: Send { fn write_line(&self, line: &str) -> io::Result<()>; fn take_stdout(&mut self) -> Box<dyn BufRead + Send>; fn take_stderr(&mut self) -> Box<dyn Read + Send>; fn stop(&self, grace: Duration); fn wait(&self) -> Option<ExitStatus>; fn id(&self) -> String; }`, with `LocalProcess` (today's child, process group, kill).
- Produces: `OpenEnvironment` as above; `run_once` on a provider goes through it with identical steps.

- [ ] **Step 1:** No new tests; run the full suite to record the baseline.
- [ ] **Step 2:** Refactor.
- [ ] **Step 3:** Full gates pass with no test changed (`git diff --stat crates/eevee/tests` empty).
- [ ] **Step 4:** Commit `refactor(eevee): sessions talk to an AgentProcess; provider setup is one environment type`.

### Task 2: The line redactor and ACP sessions on a provider

**Files:**
- Modify: `crates/eevee/src/provider/redact.rs` (`REDACT_STREAM`, the per-line filter: same value set as `REDACT_SCRIPT`, flush per line, 16 MiB cap)
- Create: `crates/eevee/src/session/remote.rs` (`ProviderProcess: AgentProcess`: an `exec` with `stdin: true` under `OpenEnvironment`, the agent wrapped as `<agent> 2>&3 | REDACT_STREAM` with stderr through its own `REDACT_STREAM`, output reassembled into lines)
- Modify: `crates/eevee/src/session/mod.rs` (lift "sessions run only on this machine" for ACP agents with a provider placement), AGENTS.md (the streaming rule), README "Running on a provider" (Sessions)
- Test: `crates/eevee/tests/provider_session_live.rs` (name avoids `provider_session.rs`, which holds carry)

**Interfaces:**
- Consumes: Task 1's `AgentProcess`, `OpenEnvironment`.
- Produces: `Session::start(spec)` with `Placement::Provider` for `Agent::Acp` and Devin/Cursor presets.

- [ ] **Step 1:** Tests: `an_acp_session_on_a_provider_matches_the_local_one_turn_for_turn` (stand-in ACP agent in the fake provider; same events as locally); `a_line_holding_the_secret_comes_back_replaced_and_still_parses` (Review Focus 1); `a_line_past_the_cap_ends_the_session_naming_the_cap`; `stop_deletes_the_environment`; `the_agent_never_sees_the_secret_variable` (file-login CLIs under `unset`).
- [ ] **Step 2:** Run; expect FAIL ("sessions run only on this machine").
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates pass. Live check: a three-turn Devin ACP session at `full` on CoreWeave (`ghcr.io/mattliu-mygit/golem-calls:1`), turn times recorded.
- [ ] **Step 5:** Commit `feat(eevee): ACP sessions run on a provider`; review on CoreWeave; push.

### Task 3: Claude and Codex sessions on a provider

**Files:**
- Modify: `crates/eevee/src/session/claude.rs` (per-turn processes start in the session's one environment), `codex.rs` (the app-server in the environment)
- Test: `crates/eevee/tests/provider_session_live.rs`

**Interfaces:**
- Consumes: Task 2's `ProviderProcess`.

- [ ] **Step 1:** Tests: `a_claude_session_on_a_provider_runs_two_turns_in_one_environment`; `a_codex_session_on_a_provider_matches_the_recorded_protocol`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates pass; commit `feat(eevee): Claude and Codex sessions run on a provider`; review on CoreWeave; push.

### Task 4: Pause, resume, checkpoints

**Files:**
- Modify: `crates/eevee/src/spec.rs` (`ProviderPlacement::idle: Option<Duration>`, default 15 minutes when `session` is set)
- Modify: `crates/eevee/src/session/mod.rs` (a paused state; `send` resumes; checkpoint after each turn in the background), `src/provider/run.rs` (carry save without ending the run)
- Test: `crates/eevee/tests/provider_session_live.rs`

**Interfaces:**
- Consumes: session carry (`SessionCarry`), Task 2–3.
- Produces: `Event::Status` texts `"paused: the environment is deleted until the next message"`, `"resuming: starting the environment"`, `"resumed from the checkpoint after turn <n>"`.

- [ ] **Step 1:** Tests: `an_idle_session_pauses_and_the_next_send_resumes_it`; `a_session_pauses_before_its_lifetime_ends`; `a_killed_environment_mid_turn_fails_the_turn_and_resumes_from_the_checkpoint` (Review Focus 2); `stop_while_paused_or_resuming_leaves_nothing` (Review Focus 3); `approve_or_interrupt_while_paused_is_refused` (Review Focus 4); `two_sends_racing_a_pause_resume_once` (Review Focus 5); `resume_after_a_product_restart_uses_the_archive`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Gates pass. Live check: a Devin session paused (idle set to 1 minute for the check) and resumed on CoreWeave, remembering a word.
- [ ] **Step 5:** Commit `feat(eevee): provider sessions pause to their carry and resume`; review on CoreWeave; push.

### Task 5: Whooper asks on provider sessions

**Files (Whooper):**
- Modify: `src/ask.rs`, `src/agent/session.rs` (an ask conversation on a provider is a `Session` with `Placement::Provider`, level `full`, from the review's snapshot, `start_in` `/workspace/head`, session carry at `<run>/asks/<thread>.state.tar.gz`; the workspace patch packed on pause by an after-pause command and reapplied by a before command on resume), the per-message provider path removed, README, AGENTS.md
- Test: `tests/blackbox/ask_provider.rs` (rewritten for sessions)

**Interfaces:**
- Consumes: Tasks 2–4; Whooper's existing placement rules (follow the review; fix and capture on the Mac; fallback to the Mac when the snapshot is gone).

- [ ] **Step 1:** Tests: the existing `ask_provider` behaviors, plus `a_follow_up_reuses_the_live_environment`, `an_idle_conversation_pauses_and_resumes_with_its_edits`, `stop_on_an_ask_deletes_its_environment`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement; bump eevee.
- [ ] **Step 4:** Gates pass. Live check: three messages on CoreWeave (follow-ups fast), then idle pause and a fourth message.
- [ ] **Step 5:** Commit; review on CoreWeave with `--swarm 2`; merge `origin/master`; push; update `~/whooper-public-contract`.
