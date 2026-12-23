# eevee sessions on a provider: design

> **Superseded history.** This is a record of how eevee was planned, kept as it was written. The
> code, `README.md`, `AGENTS.md`, and `docs/contract.md` describe eevee as it is; where this
> differs, they are right. Don't follow it as instructions.

Status: draft for the owner's approval, 2026-12-18.

## Why

A product's live agent sessions (an ask conversation, a planning chat) should run in a provider's
environment as easily as on the user's machine. Running each message as its own provider run works
(session carry), but a live check showed about 90% of a message's time was the environment's setup
and teardown (about 60 s before the CLI, 35 s after it, against 3 to 10 s of agent time). A live
session pays that once per conversation, keeps the session protocol's streaming, interrupts, and
approvals, and gives the product one code path for both places.

## Decisions (owner, 2026-12-18)

- **`Session` itself runs on a provider.** `Session::start`, `resume`, `send`, `approve`,
  `interrupt`, and `stop` are unchanged; a spec's `Placement::Provider` is what moves it. No second
  session type, no product-side protocol code.
- **Products pick the level; Whooper's asks use `full` there**, the environment being the boundary,
  as reviews do. Smart and auto modes work too, their approval requests reaching the product as
  they do locally.
- **`run_once` and `Session` stay two APIs**, sharing everything provider-side (below). Experiment
  calls keep their exact one-shot command lines (golden records), and one-shot-only features
  (Codex's output schema, Devin's answer file, level `none` with every tool off, Cursor) stay
  where they are. `run_once` can later become a one-turn session behind the same API if that pays.

## Architecture

```
Session (ACP / Claude / Codex protocol code, unchanged)
   │  writes lines, reads lines, stops
   ▼
AgentProcess  ── Local: a child process (today's Conn::spawn)
              └─ Provider: a long-running exec in an environment, stdin streamed in, its
                 stdout and stderr streamed back through the in-environment line redactor
   ▲
Environment (shared with run_once): create from image or snapshot, login, put files and mounts,
before commands, services, socket bridges, start checks, session carry, delete
```

- **`AgentProcess`** is the seam: `write_line(&str)`, `lines() -> Receiver<String>` (stdout),
  `stderr()`, `stop(grace)`, `wait()`. The local implementation is today's child process; the
  provider one is an `exec` with `stdin: true` held open for the session's life (as the bridges'
  relay is), its output reassembled into lines.
- **`Environment`** is `src/provider/run.rs`'s setup and teardown pulled into one type both
  `run_once` and sessions use, so login, redaction, bridges, services, and cleanup are written
  once. `run_once` keeps its exact steps.
- **The line redactor** (`REDACT_STREAM`) runs in the environment between the agent and the exec's
  stdout and stderr: it reads the agent's output a line at a time and prints each line with every
  value the redaction replaces replaced, flushing per line. The protocols are one JSON message per
  line, and the replacement text is plain ASCII with no quotes or backslashes, so a message stays
  valid JSON. A line past a cap (16 MiB) ends the session with an error that names only the cap.
  This is the one new security piece: the rule "a CLI that can run a command never streams its
  output back" becomes "never streams it back unredacted", and the AGENTS.md rule is rewritten to
  say so, with the redactor's known limits (a value split across lines; a transformed value)
  listed beside `REDACT_SCRIPT`'s.
- **Input** (the product's messages and approval answers) goes in on stdin as today; it never
  holds the login.

## Pause and resume

- A session on a provider with session carry (`ProviderPlacement::session`) **pauses** when idle
  past `ProviderPlacement::idle` (default 15 minutes) or before the environment's lifetime ends:
  between turns, eevee stops the agent, saves the session (the carry archive), and deletes the
  environment. The next `send` **resumes**: a new environment, the archive restored, the agent
  restarted resuming its session. The product sees `Event::Status` lines ("paused, the
  environment is deleted"; "starting the environment"; "resumed"), never a different API.
- **A checkpoint after each turn:** eevee saves the session in the background once a turn ends, so
  a lost environment or tunnel costs at most the turn in progress; the session then resumes from
  the checkpoint on the next `send`, saying so.
- `Session::resume(spec, id)` across a product's restart works from the archive the same way.
- Without session carry, a provider session never pauses: it lives until `stop` or its lifetime,
  and ends there.

## Reuse by products

- **Whooper asks:** a conversation is a `Session` placed where its review ran, at `full`, from
  the review's snapshot, with session carry; follow-ups `send` to it. The per-message path
  (archives per message, patches) is replaced by the session's own pause and resume; the
  workspace patch moves into the pause (an after-pause command packs the checkout's changes; a
  before command reapplies them on resume).
- **Golem's chat:** the same, plus **product commands over bridges**: a product names commands
  (such as `golem experiment-new`) that run on the user's machine when the agent calls them in the
  environment, through a socket bridge and a small shim in the environment, as Whooper's GitHub
  read broker already does. That is a general eevee feature (`ProviderPlacement::host_commands`),
  designed with Golem's chat.
- **Prompting Time's chats** would also need the user's project folder in the environment; out of
  scope here.

## Phases

1. `AgentProcess` and `Environment` refactor, no behavior change (all tests pass unchanged).
2. Provider sessions for ACP (Devin first, Whooper's agent), with the line redactor, at `full`.
3. Claude and Codex session protocols on a provider (the same seam; their per-turn processes and
   app-server reuse one environment).
4. Pause, resume, and per-turn checkpoints with session carry.
5. Whooper's asks move onto provider sessions; the per-message path is removed.
6. Later, with Golem's chat: product commands over bridges.

## Tests

The fake provider and stand-in agents, as today: a session's protocol over the provider transport
matches the local one turn for turn; a line holding the secret comes back replaced and the session
continues; a line past the cap ends it naming the cap; idle pause and resume keep the session; a
killed environment mid-turn fails that turn and resumes from the checkpoint; stop deletes the
environment. Live checks on CoreWeave per phase: a Devin ACP session of three turns, then a pause
and resume.
