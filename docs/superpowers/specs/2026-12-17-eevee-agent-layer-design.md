# eevee: one library for running coding agents

Status: approved in conversation, 2026-12-17. Builds on the execution providers design (the provider
contract in `docs/contract.md`).

## Why

Golem, Whooper, and Prompting Time each run coding-agent CLIs (Claude Code, Codex CLI, Devin, and
Cursor's `agent`), and each has its own code for it: Prompting Time's chat adapters, Whooper's job
adapters, Golem's chat (ACP) and Golem's experiment calls. A new CLI, a login fix, an isolation fix,
or a CLI upgrade is made up to four times. Running agents in cloud sandboxes would add a fifth copy.
The chat interface is already shared (`solid-ditto/chat`); running the agents should be too.

eevee is that one place. Its name follows `solid-ditto`: a language and a Pokémon. Eevee evolves into
many forms, as one library adapts to many agent CLIs and many places to run them.

## Scope

Version 1 covers both one-shot jobs (Whooper reviews and polls, Golem's experiment calls) and
interactive chats (Prompting Time chats, Golem's chat, Whooper's Ask). One-shot jobs run locally or
on a provider; chats run locally only.

Not in version 1: chats on a provider (a CLI's session would have to survive across environments), a
TypeScript client, and building images from Dockerfiles.

## Repository

`rust-eevee` holds:

- `crates/eevee-sandbox`: today's `execution-provider` crate, renamed. The provider contract client,
  the config file, and placements (local or a provider). The fake provider stays behind its `fake`
  feature.
- `crates/eevee`: the agent layer, built on `eevee-sandbox`.
- `crates/conformance`: the provider conformance suite, unchanged.
- `providers/coreweave`: the CoreWeave provider, unchanged.
- `schema/contract-v1.json` (the provider contract) and `schema/events-v1.json` (the event model
  below), with TypeScript types generated from the event schema for products' pages.

Renames, made once, before any product depends on the old names: the config file becomes
`~/.config/eevee/config.toml` (`EEVEE_CONFIG` overrides it), and the CoreWeave key's Keychain item
becomes service `eevee.coreweave`, account `forge-api-key`. Only Golem's work-in-progress branch uses
the old names.

The repository holds no internal or work details, in files or in history. Nothing is pushed or
published without the owner's say-so.

## Boundaries

eevee owns:

- Adapters: native Claude (stream-json), native Codex (its own protocol), and generic ACP (Agent
  Client Protocol over stdio) with presets for Devin (`devin acp`) and Cursor (`agent acp`), and any
  custom ACP command.
- Each CLI's pinned version and the check that it is installed.
- Logins: the CLI's stored login on the Mac, or a provider secret in a sandbox.
- Isolation profiles (below) and how each maps to each CLI's own settings.
- Where a run happens: a local process or a provider environment.
- Sessions: start, resume, turns, steer, answers to approvals and questions, interrupt, stop.
- Transcripts (raw and ATIF) and redaction.

Each product keeps:

- Its prompts and what a job means.
- Its storage: run folders, databases, queues.
- Its interface.
- Which profile each job uses.
- Its own tools, passed to a run as additions: Whooper's read-only GitHub broker, for example.
- Prompting Time's conversation runtime (queues, context budget, compaction, handoff), which calls
  eevee underneath.

## Interface

Blocking calls with event channels, like `eevee-sandbox`'s client: Whooper and Golem use threads, and
Prompting Time bridges into tokio with one small module of its own.

A run is described by:

- **agent**: Claude, Codex, or ACP (the Devin or Cursor preset, or a command), and a model.
- **profile**: `none`, `ask`, `auto`, or `full` (below), plus `user_setup` (load the user's own
  settings, MCP servers, and plugins, or use an isolated home holding only the stored login) and
  `deny` (extra denials, such as every Slack write).
- **workdir**: where the run starts.
- **placement**: local, or a provider placement from the config file.
- **login**: stored, or a provider secret.
- **additions**: environment variables, files, and MCP servers.
- **answer_schema** (optional): a JSON Schema the answer must fit. Claude enforces it natively; for
  other CLIs the agent writes the answer to a file, which eevee checks against the schema.

Sessions:

- `Session::start(spec)` and `Session::resume(id)`.
- `session.turn(input) -> Turn`: a stream of events. While a turn runs: `steer(text)`,
  `respond(id, answer)` for an approval or a question, and `interrupt()`. `wait()` returns how the
  turn ended.
- `session.stop()` always removes the process or the environment.
- `run_once(spec, prompt) -> Outcome`: one print-mode run (below), optionally resuming a CLI session.
  The outcome holds the answer, the structured answer when a schema was given, the CLI's session id,
  the transcript, usage, and how the run ended.

## Two modes per CLI

`run_once` uses each CLI's print mode, as every product does today, so moving a product over keeps
its exact command lines: `claude -p` (stream-json, with `--json-schema` for a structured answer),
`codex exec --json`, `devin -p --export`, and Cursor's `agent -p`. A spec may name a CLI session to
resume (`--resume`, `codex exec resume`), which is how Whooper's Ask continues a conversation one
message at a time.

Sessions use each CLI's long-lived protocol: Claude's `--print --input-format stream-json`, Codex's
`app-server`, and ACP for Devin, Cursor, and custom agents. Both modes emit the same events.

## Events (`events-v1`)

Turn started; message chunk and final message; thinking; tool step (id, kind, title, status,
details, files changed); approval request; question for the user; progress and status; usage and
cost; compaction; sub-agent activity; turn ended (completed, interrupted, or failed, with the error).
An adapter that meets something it doesn't recognize keeps it in the transcript as raw data; nothing
is dropped silently.

Products' pages render these with `solid-ditto/chat`. Prompting Time's bridge turns them into its own
provider events, so its runtime keeps working as it does.

## Profiles

| Profile | Meaning | Used by today |
| --- | --- | --- |
| `none` | No tools: an isolated home, deny-all configs, Devin's tool-blocking hook, an empty workspace, a prompt that opens by saying there are no tools | Golem's draft and judge calls |
| `ask` | Every action waits for an approval | Prompting Time chats |
| `auto` | The CLI's own safe mode: Claude's auto mode, Devin's smart mode, Codex's workspace-write sandbox; anything the mode doesn't allow becomes an approval request | Whooper's Ask, Golem's chat |
| `full` | Everything allowed; refused unless the run is on a provider | Golem's tool-using calls |

Each profile's mapping onto each CLI is ported from the product that does it today and pinned by
that product's tests: `none` from Golem's experiment calls (with its golden fixtures), `ask` from
Prompting Time, `auto` from Whooper's Ask and Golem's chat.

Every run starts from a minimal environment (platform essentials and the login's location); products
add variables explicitly. Nothing else reaches the CLI, GitHub tokens included.

## Logins and sandboxes

On the Mac, a run uses the CLI's stored login, linked into an isolated home or used in place (with
`user_setup`).

On a provider, the login is a provider secret (`CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_AUTH_JSON`,
`DEVIN_CREDS`, `CURSOR_API_KEY`), written into place by a short setup step inside the environment.
Secret values never reach eevee: redaction runs inside the environment, and results come back as the
redaction step's own output, never as files fetched afterwards, so nothing the agent leaves running
can change them. Every environment is deleted when its run ends, on every path. A provider's passing
errors (`no_response`, `quota`) are retried with backoff; others fail the run. This is the design
Golem's provider work settled; it moves into eevee.

## Transcripts

Every run keeps the CLI's raw stream and eevee's events. ATIF is produced once, from the events,
replacing Golem's per-CLI converters; Golem's golden tests move into eevee to pin the conversion.

## Errors

eevee's errors carry the provider contract's kinds when a provider caused them, plus: `cli_missing`
(the CLI isn't installed), `cli_version` (not the pinned version), `login_missing`, `protocol` (the CLI
said something its adapter can't read), `refused` (a profile the placement doesn't allow, such as
`full` locally), and `answer_invalid` (the structured answer doesn't fit its schema).

## Order of work

1. Rename to eevee: crates, config file, Keychain item, docs.
2. The eevee core: events schema, sessions, local runs, profiles, `run_once`. The ACP adapter starts
   from Golem's chat client; Claude and Codex from Prompting Time's adapters, plus Whooper's
   structured answers; `none` from Golem's experiment calls.
3. Provider runs in eevee: Golem's provider code moves in.
4. Golem moves over: experiment calls, then its chat; then the execution providers plan's last Golem
   tasks (the leftover sweep and the live CoreWeave run).
5. Whooper moves over: reviews, polls, asks; then reviews on a provider.
6. Prompting Time moves over through its tokio bridge; then its providers settings screen.

The execution providers plans for Whooper and Prompting Time are rewritten on top of eevee before
their work starts.

## Testing

- In eevee: stand-in CLIs for each protocol (stream-json, Codex's protocol, ACP), so every adapter
  is tested with no real login; the fake provider for provider runs.
- Moving a product over must not change its behavior: its existing tests pass unchanged, and Golem's
  golden fixtures still match.
- Each product moves over on its own branch and worktree. Products use eevee from its local folder
  until it is pushed, then by a pinned git commit.

## Risks

- Claude's and Codex's ACP servers are community packages; they stay behind the native adapters until
  they prove reliable, and switching is internal to eevee.
- Prompting Time's runtime is large and tied to its own provider events; the bridge must reproduce
  them exactly, which its existing tests check.
- Structured answers outside Claude depend on the agent writing a file; a failed check is an error,
  never a silent pass.
