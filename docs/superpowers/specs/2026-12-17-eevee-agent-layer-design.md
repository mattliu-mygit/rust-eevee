# eevee: one library for running coding agents

> **Superseded history.** This is a record of how eevee was planned, kept as it was written. The
> code, `README.md`, `AGENTS.md`, and `docs/contract.md` describe eevee as it is; where this
> differs, they are right. Don't follow it as instructions.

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
- Each CLI's version policy (a minimum it refuses below and a last tested version it warns
  above) and the check that it is installed.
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

- **agent**: Claude, Codex, Devin, Cursor, or a custom ACP command, with a model and that CLI's own
  options (below).
- **profile**: a level (`none`, `read_only`, `ask`, `auto`, `full`) and the settings every CLI can
  honor (below).
- **workdir**: where the run starts.
- **placement**: local, or a provider placement from the config file.
- **login**: stored, or a provider secret.
- **additions**: environment variables, files, and MCP servers. Files aren't built yet: a run that
  names any is refused. MCP servers start in ACP and Claude sessions; `run_once` and Codex sessions
  refuse them for now.
- **answer_schema** (optional): a JSON Schema the answer must fit. Claude enforces it natively
  (`--json-schema`); Codex takes it as `--output-schema`. Devin and Cursor can't take one: the
  product's prompt says what to answer (Devin's optionally in an answer file the prompt names), and
  eevee checks the answer against the schema, so an answer that doesn't fit is `answer_invalid`.

Sessions:

- `Session::start(spec)` and `Session::resume(id)`.
- `session.turn(input) -> Turn`: a stream of events. While a turn runs: `steer(text)`,
  `respond(id, answer)` for an approval or a question, and `interrupt()`. `wait()` returns how the
  turn ended.
- `session.stop()` always removes the process or the environment.
- A job whose approvals a person should see and answer (in a product's page) runs as a session at
  level `ask`, not with `run_once`, which has nobody to answer and refuses `ask`.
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

How a run is restricted is described in three layers, from most used to least. A setting means the
same thing on every CLI that accepts it; when a CLI can't enforce what a run asks for, eevee refuses
the run (`refused`, naming the CLI and the setting) rather than running it with a weaker
restriction.

**Levels**, presets every product chooses from:

| Level | Meaning | Used by today |
| --- | --- | --- |
| `none` | No tools: deny-all configs, Devin's tool-blocking hook, an empty workspace, a prompt that opens by saying there are no tools | Golem's draft and judge calls, Whooper's polls on Claude |
| `read_only` | Reading tools, plus anything the CLI's own options allow by name; everything else is refused without asking (Claude's `dontAsk`, Codex's read-only sandbox, Devin's deny rules). Devin also writes in its workdir (its accept-edits mode, so it can write its answer file), so Devin's `read_only` requires an empty workdir of the run's own | Whooper's Read runs and resolutions; its polls on Codex and Devin |
| `ask` | A person approves what the agent's default mode doesn't run on its own: commands and anything outside the workspace always; Claude and Codex also ask before workspace edits, while Devin's (`accept-edits`) and Cursor's (`agent`) default modes edit the workspace without asking, as no mode of theirs asks for edits. Sessions only (`run_once` has nobody to answer) | Prompting Time chats, Golem's chat |
| `auto` | The CLI's own safe mode: Claude's auto mode, Devin's smart mode, Codex's workspace-write sandbox; anything the mode doesn't allow becomes an approval request, or is refused when nobody can answer (`run_once`) | Whooper's reviews and asks |
| `full` | Everything allowed; refused on the Mac unless the spec sets `allow_full_locally`, which a product sets only from an explicit user setting | Golem's tool-using calls on a provider |

**Shared settings**, which every CLI supports in some form:

- `settings`: `user` (the user's own settings, rules, MCP servers, and plugins load) or `none` (they
  don't; on Codex, Devin, and Cursor an isolated home holds only the stored login; Claude always runs
  in the user's home and turns its settings off by flags).
- `folders`: extra folders the run may use besides its workdir.
- `network`: whether the agent's commands may reach the network.
- `web`: whether its web search and fetch tools are on.
- `effort`: the model's reasoning effort.
- `keep_session`: whether the CLI keeps the session so a later run can resume it.

`web`, `network`, and `folders` are upper bounds: a run never gets more than it asks for, but with
`settings: user` the user's own config may turn web search or the network off.

**Each CLI's own options**, typed, for what the CLIs enforce differently. Claude and Devin allow or
deny a command by name; Codex can't, and limits every command through its sandbox instead, so a
shared "allow" list would be enforced on some CLIs and ignored on others. eevee still owns the flag
spelling and tests it:

- Claude: allowed and denied tool rules (such as `Bash(gh pr view *)`, `mcp__slack__*`), a spending
  limit, turning off auto memory or project instructions (`CLAUDE.md`), and partial messages in the
  stream.
- Codex: MCP servers to turn off by name, and running outside a Git repository.
- Devin: allow and deny permission rules, the answer file its prompt names, and where it keeps
  its sessions.
- Cursor: none yet.

Every CLI's options also hold `extra_args_unchecked`, appended to the command line as given: an
escape hatch for a flag a CLI added before eevee supports it. Nothing uses it in version 1, and a
review should question any use.

Each level's mapping onto each CLI is ported from the product that does it today and pinned by that
product's tests: `none` from Golem's experiment calls (with its golden fixtures) and Whooper's Claude polls,
`read_only` from Whooper's Read runs and resolutions, `ask` from Prompting Time and Golem's chat, `auto` from
Whooper's reviews and asks. When a source's command line has a flag the three
layers don't express, it becomes a typed option of that CLI, not an `extra_args_unchecked` entry.

Every run starts from a minimal environment (platform essentials and the login's location); products
add variables explicitly. Nothing else reaches the CLI, GitHub tokens included.

## Logins and sandboxes

On the Mac, a run uses the CLI's stored login, linked into an isolated home or used in place (with
`settings: user`).

On a provider, the login is a provider secret (`CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_AUTH_JSON`,
`DEVIN_CREDS`, `CURSOR_API_KEY`) the provider gives every command in the environment. Claude and
Cursor read the variable; only Codex's and Devin's logins are files, written into place by a short
setup step inside the environment, and their CLI then runs with the variable unset. Secret values
never reach eevee: redaction runs inside the environment, and results come back only as the
redaction step's own output, never as files fetched afterwards, so nothing the agent leaves running
can change them. The exception is Claude, Cursor, and Devin at level `none`, whose stream comes
back directly as the CLI prints it; that is safe because none of them can run a command there:
Claude has no tools, Cursor's permissions deny every tool, and Devin's config denies every tool and
its hook rejects the rest. Codex's sandboxed shell tool still runs commands at `none`, and a command
could read the login from a process that started it, which unsetting the variable doesn't reach, so
Codex's output goes through the redaction at every level, and its events come back once it ends.
Redaction protects against an agent printing the login by accident, not against an agent with tools
that sets out to disguise it. Every environment is deleted when its run ends, on every path. A
provider's passing errors (`no_response`, `quota`) are retried with backoff; others fail the run.
This is the design Golem's provider work settled; it moves into eevee.

## Transcripts

Every run keeps the CLI's raw stream and eevee's events. ATIF is produced once, from the events,
replacing Golem's per-CLI converters; Golem's golden tests move into eevee to pin the conversion.

## Errors

eevee's errors carry the provider contract's kinds when a provider caused them, plus: `cli_missing`
(the CLI isn't installed), `protocol` (the CLI said something its adapter can't read), `refused` (a
profile the placement or the CLI can't enforce, such as `full` locally), `answer_invalid` (the
structured answer doesn't fit its schema), `timeout`, `cancelled`, `failed`, and `cli_version`
(the installed CLI is older than the minimum eevee runs, or its `--version` can't be read). The
CLIs update themselves, so eevee pins none: each has a minimum version, the oldest known to work,
below which it is refused since it may ignore a flag eevee relies on (pre-releases sort before
their release), and a last tested version, above which it runs with a `status` warning naming
both, sent before the first `turn_started`. eevee reads the version once per CLI and binary (its
path, the file it resolves to, and its modification time; a version manager's shim is read every
time) and records it in `turn_started`'s agent when the CLI doesn't say its own. Custom ACP
commands and runs on a provider aren't checked; products pin what they install, such as the
`npx` ACP adapters, and their images. `login_missing` is reserved and never returned yet: a
missing login shows as `failed` with the CLI's stderr until provider logins rework it. A failed
run's error names its transcript once the transcript's files exist.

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
