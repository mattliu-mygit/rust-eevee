# eevee

eevee is a shared Rust library that runs coding-agent CLIs (Claude Code, Codex, Devin, Cursor's
`agent`, and any ACP agent) locally or in cloud sandboxes, so the products that run them share one
copy of each CLI's command lines, logins, isolation, protocols, and transcripts. It has two
layers:

- `eevee` (`crates/eevee`): the agent layer. It describes a run (`RunSpec`), refuses what a CLI
  can't enforce, runs an agent once (`run_once`) or for turn after turn (`Session`), reports what
  the agent does as events (`events-v1`), and turns them into ATIF transcripts.
- `eevee-sandbox` (`crates/eevee-sandbox`, lib `eevee_sandbox`): the sandbox layer. It holds the
  provider contract's message types, the client that starts a provider and calls it, the config
  loader that says which provider runs a job, and, behind feature `fake`, a fake provider whose
  environments are folders on the local machine, for tests.

A provider is a program started as `<provider> serve` that speaks JSON-RPC 2.0 over its stdin and
stdout to create environments (containers or sandboxes), run commands in them, and move files in
and out. `docs/contract.md` describes the contract, and `schema/contract-v1.json` validates its
messages. Products choose a provider per job in `~/.config/eevee/config.toml`, or in the file the
variable `EEVEE_CONFIG` names. The agent layer's `run_once` runs on this machine or in a
provider's environment (`Placement::Provider`); sessions run on this machine.

## Contents

- `crates/eevee`: the agent layer.
- `crates/eevee-sandbox`: the sandbox layer.
- `crates/conformance`: the conformance suite every provider must pass
  (`cargo run -p conformance -- <provider command...>`).
- `providers/coreweave`: a provider on CoreWeave Sandboxes, in TypeScript; its README says how to
  install and configure it.
- `schema/`: the provider contract (`contract-v1.json`), the provider manifest, and the events
  (`events-v1.json`).
- `page-types/events.ts`: TypeScript types of the events, for products' pages.
- `scripts/build-release`: builds a provider's release archive.

## Running an agent

Both entry points block; a product that uses an async runtime calls them from a thread of its
own. Each starts the CLI as a process in a group of its own, and every way out of a run (an
answer, an error, a timeout, a cancel, a stop, a drop) stops the whole group.

`run_once(spec, prompt, cancel, events)` runs the CLI's print mode once (`claude -p`,
`codex exec`, `devin -p`, `agent -p`) and returns an `Outcome`: the answer, the structured answer
when the spec gives a JSON Schema (checked against it, `answer_invalid` when it doesn't fit), the
CLI's session id, the transcript files, usage, and how the run ended. Nobody answers approvals in
a one-shot run, so it refuses level `ask`. A spec's `resume` continues a CLI session one run at a
time.

```rust,no_run
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use eevee::once::run_once;
use eevee::spec::{
    Additions, Agent, ClaudeOptions, Level, Login, Placement, Profile, RunSpec, Settings,
};
use serde_json::json;

fn main() -> Result<(), eevee::error::Error> {
    let spec = RunSpec {
        agent: Agent::Claude {
            model: Some("sonnet".into()),
            options: ClaudeOptions::default(),
        },
        profile: Profile {
            level: Level::None,
            settings: Settings::None,
            folders: Vec::new(),
            network: false,
            web: false,
            effort: None,
            keep_session: false,
        },
        workdir: "/tmp/rate/work".into(),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: Some("You rate test runs.".into()),
        answer_schema: Some(json!({
            "type": "object",
            "properties": {"score": {"type": "number"}},
            "required": ["score"],
        })),
        resume: None,
        timeout: Duration::from_secs(300),
        transcript_dir: "/tmp/rate/transcripts".into(),
        allow_full_locally: false,
    };
    let cancel = AtomicBool::new(false);
    let outcome = run_once(&spec, "Rate this run: 12 passed.", &cancel, None)?;
    println!("{:?}", outcome.structured);
    Ok(())
}
```

`Session::start(spec)` (or `Session::resume(spec, id)`) starts the CLI's long-lived protocol:
Claude's stream-json control protocol, `codex app-server`, or ACP (Agent Client Protocol) for
Devin (`devin acp`), Cursor (`agent acp`), and any custom ACP command. `session.turn(input)`
returns a `Turn` whose channel streams the turn's events. While it runs, `respond(id, answer)`
answers an approval or a question, `interrupt()` cancels it, and `steer(text)` redirects it
(Codex adds the text to the running turn; the others cancel it and send the text as the next
turn). `wait()` says how it ended. Dropping a `Turn` before it ends interrupts it and returns at
once; the session's next `turn` waits for the dropped one to end. `stop()`, or dropping the
session, stops the agent and everything it started. A job whose approvals a person should see and
answer runs as a session at level `ask`.

```rust,no_run
use std::time::Duration;

use eevee::events::{ApprovalKind, Event};
use eevee::session::{Answer, Session};
use eevee::spec::{
    Additions, Agent, ClaudeOptions, Level, Login, Placement, Profile, RunSpec, Settings,
};

fn main() -> Result<(), eevee::error::Error> {
    let spec = RunSpec {
        agent: Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        },
        profile: Profile {
            level: Level::Ask,
            settings: Settings::User,
            folders: Vec::new(),
            network: true,
            web: true,
            effort: None,
            keep_session: true,
        },
        workdir: "/tmp/project".into(),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(1800),
        transcript_dir: "/tmp/transcripts".into(),
        allow_full_locally: false,
    };
    let session = Session::start(&spec)?;
    let turn = session.turn("Make the failing test pass.")?;
    for event in turn.events() {
        match event {
            Event::MessageDelta { text, .. } => print!("{text}"),
            // A product shows the request and sends the person's choice; this one allows it once.
            Event::ApprovalRequested {
                request_id,
                options,
                ..
            } => {
                let answer = match options.iter().find(|o| o.kind == ApprovalKind::AllowOnce) {
                    Some(allow) => Answer::Option(allow.option_id.clone()),
                    None => Answer::Cancel,
                };
                turn.respond(&request_id, answer)?;
            }
            // This product shows no questions, so it cancels them rather than leave the turn
            // waiting for an answer.
            Event::QuestionAsked { request_id, .. } => turn.respond(&request_id, Answer::Cancel)?,
            _ => {}
        }
    }
    // The loop ends once the turn, and any turn a steer started after it, has ended.
    println!("ended: {:?}", turn.wait()?);
    session.stop()
}
```

`cargo doc -p eevee --open` documents every type; each adapter's module docs give its exact
command line or protocol per level.

## Profiles

How a run is restricted is described in three layers, from most used to least. A setting means
the same thing on every CLI that accepts it. When a CLI can't enforce what a spec asks for,
`RunSpec::check`, which both entry points call first, refuses the run (`refused`, naming the CLI
and the setting) rather than running it with a weaker restriction.

**Levels**, the presets products choose from:

| Level | Meaning |
| --- | --- |
| `none` | No tools. Claude turns them off by flags; Codex runs a deny-by-default permission profile; Devin and Cursor, which can't turn their tools off, get a config denying every tool (and, for Devin, a hook rejecting any tool call), an empty workdir, and a prompt that opens by saying there are no tools. |
| `read_only` | Reading tools, plus anything the CLI's own options allow by name; everything else is refused without asking (Claude's `dontAsk`, Codex's read-only sandbox, Devin's rules). Devin also writes in its workdir (its accept-edits mode, so it can write an answer file), so Devin's `read_only` needs an empty workdir of the run's own. |
| `ask` | A person approves what the agent's default mode doesn't run on its own: commands and anything outside the workspace always; Claude and Codex also ask before workspace edits, while Devin's and Cursor's default modes edit the workspace without asking. Sessions only. |
| `auto` | The CLI's own safe mode: Claude's auto mode, Codex's workspace-write sandbox, Devin's smart mode. What the mode doesn't allow becomes an approval request in a session, and is refused in `run_once`, where nobody answers. Cursor has no such mode. |
| `full` | Everything allowed: Claude's `--dangerously-skip-permissions`, Codex's `--dangerously-bypass-approvals-and-sandbox`, Devin's dangerous mode. Runs on a provider, whose environment holds only what eevee puts; inputs the placement names in `read_only` arrive there read-only. On this machine only Devin's runs, and only when the spec sets `allow_full_locally`, which a product sets only from an explicit setting of the user's. Cursor has no such mode. |

What runs where today (anything else is refused):

| | `run_once` | `Session` |
| --- | --- | --- |
| Claude | `none`, `read_only`, `auto`, and `full` on a provider | `ask`, `auto`, `full` |
| Codex | `none`, `read_only`, `auto`, and `full` on a provider | `ask`, `auto`, `full` |
| Devin | `none`, `read_only`, `auto`, `full` | `ask`, `auto`, `full` |
| Cursor | `none` | `ask` |
| Custom ACP command | — | `ask`, `auto`, `full`, all in its own default mode |

**Shared settings**, which every CLI supports in some form:

- `settings`: `user` (the user's own settings, rules, MCP servers, and plugins load) or `none`
  (they don't: Codex, Devin, and Cursor run in an isolated home holding only the stored login,
  removed when the run ends; Claude always runs in the user's home and turns its settings off by
  flags). On a provider, where nothing of the user's exists, runs take `settings: none`, which
  there also runs Devin above level `none` and Claude's `auto`.
- `folders`: extra folders the run may use besides its workdir.
- `network`: whether the agent's commands may reach the network.
- `web`: whether its web search and fetch tools are on.
- `effort`: the model's reasoning effort.
- `keep_session`: whether the CLI keeps the session so a later run can resume it.

`web`, `network`, and `folders` are upper bounds: a run never gets more than it asks for, but
with `settings: user` the user's own config may turn web search or the network off.

**Each CLI's own options**, typed, for what the CLIs enforce differently. Claude and Devin allow
or deny a command by name; Codex can't, and limits every command through its sandbox instead, so
a shared "allow" list would be enforced on some CLIs and ignored on others.

| CLI | Options |
| --- | --- |
| Claude (`ClaudeOptions`) | `tools` (the built-in tools, replacing the level's list), `allowed_tools` and `disallowed_tools` (rules such as `Bash(gh pr view *)` or `mcp__chat__*`), `budget_usd`, `disable_auto_memory`, `disable_project_instructions` (`CLAUDE.md`), `partial_messages`, and, for sessions, `context_budget` |
| Codex (`CodexOptions`) | `disabled_mcp_servers` (by name, with `settings: user`), `skip_git_repo_check` (`run_once`), and, for sessions, `context_budget` |
| Devin (`DevinOptions`) | `allow` and `deny` permission rules (such as `Exec(gh pr view)`), `answer_file` (the file the prompt asks Devin to write its answer to), `sessions_dir` (where it keeps its sessions) |
| Cursor (`CursorOptions`) | none yet |

Every CLI's options also hold `extra_args_unchecked`, appended to the command line as given: an
escape hatch for a flag a CLI added before eevee supports it. eevee checks nothing about it, and a
review should question any use; a flag a product needs for good becomes a typed option.

A custom ACP agent's settings and modes are its own, so eevee can enforce none of the shared
settings on it: it runs only with `settings: user`, `network: true`, `web: true`, no `folders`, no
`effort`, and `keep_session: true`.

A structured answer (`answer_schema`) goes to Claude (`--json-schema`) and Codex
(`--output-schema`) natively. Devin and Cursor can't take a schema: the product's prompt says what
to answer, and eevee checks the answer against the schema; an answer that doesn't fit is
`answer_invalid`, never a silent pass. Devin's answer is what it prints, or, when the spec names an
`answer_file` (which the prompt must ask Devin to write), that file's text.

Every run starts from a minimal environment: `PATH`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `TMP`,
`TEMP`, `LANG`, `LC_ALL`, `LC_CTYPE`, and the run's `HOME`; the login's location
(`CLAUDE_CONFIG_DIR`, or `CODEX_HOME`: the user's, or Codex's isolated home); Cursor's credentials
`CURSOR_API_KEY` and `CURSOR_AUTH_TOKEN`, passed on from the parent to Cursor only; the variables a
custom ACP agent's spec names; the variables a CLI's own options set (such as Claude's
`CLAUDE_CODE_DISABLE_AUTO_MEMORY` or Devin's `DEVIN_SESSIONS_DIR`); and the spec's
`additions.env`. Nothing else of the parent's reaches the CLI, tokens and proxies included. In an
isolated home, `additions.env` may not set `HOME`, `CODEX_HOME`, `DEVIN_SESSIONS_DIR`,
`XDG_CONFIG_HOME`, or `XDG_DATA_HOME`, which would point the CLI back at the user's files.

## Events

A running agent reports what it does as `events-v1` events, the same for every CLI and for both
`run_once` and sessions: turn started; messages the agent was given during the run, such as a
sub-agent's task (`user_message`; the run's own prompt isn't repeated); message chunks and final
messages; thinking; model and token information per message; tool steps (kind, title, status,
details, files changed, and the call as the CLI made it); approval requests and questions for the
user; status; usage and cost; compaction; sub-agents and their events; and turn ended (completed,
interrupted, or failed, with the error). Approvals and questions are always top-level events, a
sub-agent's included, so a page that ignores sub-agents can still answer them. Anything an adapter
doesn't recognize is kept as a `raw` event rather than dropped.

On the wire an event is a JSON object whose `type` names it in snake_case. The Rust types are in
`crates/eevee/src/events.rs`, the JSON Schema in `schema/events-v1.json`, and the TypeScript types
for products' pages in `page-types/events.ts`, generated from the Rust types:

```bash
EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events
```

## Transcripts and ATIF

Each run and each session gets a folder of its own, readable only by the user, in the spec's
`transcript_dir` (the workdir's parent when empty). It holds the CLI's stream as it printed it
(`stream.jsonl`; Devin's printed answer in `stdout.log`), the run's events (`events.jsonl`), and
the CLI's stderr (`stderr.log`); a Devin run also keeps the session export Devin writes (ATIF).
`Outcome::transcript` and `Session::transcript` name the files, and so does `Error::transcript`
when a run fails after its files were created (it timed out, was cancelled, gave an answer that
doesn't fit its schema, or ended without one), so a product can keep a failed run's stderr.

`eevee::atif::from_events` builds an ATIF v1.7 trajectory (Harbor's Agent Trajectory Interchange
Format, which trajectory viewers show as a chat) from a run's events, with one rule set for every
CLI; a sub-agent's steps are embedded in its parent. Devin's trajectory is its own export, kept as
Devin wrote it.

## What products keep

eevee owns the adapters, logins, isolation profiles and how each maps onto each CLI, where a run
happens, sessions, and transcripts. Each product keeps:

- its prompts, and what a job means;
- its storage: run folders, databases, queues;
- its interface;
- which profile each job uses;
- its own tools, passed to a run as additions: variables, and MCP servers (which ACP and Claude
  sessions start; `run_once` and Codex sessions refuse them for now). Files are in the spec but
  not built yet, so a run that names any is refused;
- any conversation runtime of its own (queues, context budget, compaction, handoff), which calls
  eevee underneath, and any bridge into an async runtime.

## Build and test

From the repository root:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

The tests run stand-in CLIs, never a real CLI or a real login. `cargo test --doc -p eevee` checks
the examples in the crate docs and in this README.

From `providers/coreweave`:

```bash
npm ci
npx vitest run
npx tsc --noEmit
```
