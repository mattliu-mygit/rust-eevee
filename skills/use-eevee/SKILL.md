---
name: use-eevee
description: Use when writing or changing a Rust product that runs Claude Code, Codex, Devin, or Cursor's agent through eevee (the eevee, eevee-chat, or eevee-os crates), when a run is refused or a test needs stand-in CLIs, or when moving a product to a new eevee rev.
---

# Use eevee from a product

eevee runs coding-agent CLIs for a product, so the product never builds a CLI command line,
login, or sandbox itself. Everything is blocking Rust; a product on an async runtime calls it
from a thread of its own. The repository's `README.md` is the reference; `cargo doc -p eevee
--open` documents every type.

| Crate | Use it for |
| --- | --- |
| `eevee` | One run (`eevee::once::run_once`) or a session of turns (`eevee::session::Session`) |
| `eevee-chat` | A chat the user talks to on a page: store, host, actions, the product's tools |
| `eevee-os` | Spawn lock, time-limited runner, signals, run lock, whole-file writes, settings file, state folders |
| `eevee-sandbox` | Choosing and starting a provider (`config::Config`, `client::Provider`) |
| `eevee-env` | Environment files and dependency stores: see the `eevee-env` skill |

Depend on every crate by the **same git rev**:

```toml
eevee = { git = "https://github.com/mattliu-mygit/rust-eevee", rev = "<rev>" }
eevee-chat = { git = "https://github.com/mattliu-mygit/rust-eevee", rev = "<rev>" }
eevee-os = { git = "https://github.com/mattliu-mygit/rust-eevee", rev = "<rev>" }

[dev-dependencies]
eevee = { git = "https://github.com/mattliu-mygit/rust-eevee", rev = "<rev>", features = ["fake"] }
```

## One run or a session

- `run_once(&spec, prompt, &cancel, events)` runs print mode once (`claude -p`, `codex exec`,
  `devin -p`, `agent -p`) and returns an `Outcome` (`answer`, `structured` when the spec has an
  `answer_schema`, session id, usage, exit code). Nobody answers approvals, so it refuses `ask`.
- `Session::start(&spec)` / `Session::resume(&spec, id)` keep the CLI's protocol open.
  `session.turn(input)` returns a `Turn`: iterate `turn.events()`, answer
  `Event::ApprovalRequested` / `Event::QuestionAsked` with `turn.respond(&request_id, Answer::…)`,
  then `turn.wait()`. `interrupt()` and `steer(text)` change a running turn; `session.stop()`
  (or dropping it) stops the agent and everything it started.
- Codex chats can share one app-server: `CodexServer::start(&spec)`, then
  `Session::start_on(&server, &spec)`.

A `RunSpec` has no `Default`; every field is spelled out. The README's "Running an agent" has a
complete `run_once` and a complete session example; copy one and change:

- `agent`: `Agent::Claude { model, options: ClaudeOptions::default() }`, or `Agent::Codex`,
  `Agent::Devin`, `Agent::Cursor`, or `Agent::Acp` (a custom ACP command), each with its options.
- `profile`: `Profile { level, settings, folders, network, web, effort, keep_session }`.
- `placement: Placement::Local` with `login: Login::Stored`, or `Placement::Provider(..)` with
  `login: Login::Secret`.
- `workdir`, `timeout`, `transcript_dir`; `additions` (env, MCP servers, hosts); `parent_env`.

## Levels and settings

| Level | What the agent may do |
| --- | --- |
| `None` | No tools |
| `ReadOnly` | Reading tools; everything else refused without asking |
| `Ask` | A person approves commands and anything outside the workspace. Sessions only |
| `Auto` | The CLI's own safe mode; what it doesn't allow is an approval in a session, refused in `run_once` |
| `Full` | Everything. On a provider; on this machine only Devin's, and only with `allow_full_locally`, set from an explicit user setting |

The README's "Profiles" table says which level runs where for each CLI. `settings: User` loads
the user's own config, MCP servers, and plugins; `Settings::None` runs in an isolated home with
only the stored login. `network`, `web`, and `folders` are upper bounds.

## Refusals are the safety net

`RunSpec::check`, which both entry points call first, refuses (`Kind::Refused`, naming the CLI
and setting) anything a CLI can't enforce, rather than run with a weaker restriction. Don't work
around a refusal by loosening the spec or adding `extra_args_unchecked`; fix what was asked for.
Other kinds a product handles: `CliMissing`, `CliVersion` (older than eevee's minimum),
`Timeout` (`stage` says setup or CLI), `Cancelled`, `AnswerInvalid` (answer didn't fit the schema).

Before offering a CLI, check it with no model call: `eevee::version::check(cli, binary, env)`
for its version, and for its login `let (home, env) = once::status_env(cli, &parent_env)?;` then
`once::signed_in(cli, &env)` (keep `home` alive until it returns), which gives `SignedIn::Yes`,
`No { why }`, or `Unknown { why }`.

## On a provider

`~/.config/eevee/config.toml` (or `$EEVEE_CONFIG`) says which provider runs each job:

```toml
default = "local"

[providers.coreweave]
command = ["/path/to/coreweave-provider/bin/coreweave-provider"]

[example-product]
fix = "coreweave"
```

`Config::load()?.provider_for("example-product", "fix")?` gives `None` for local, else the
command; start it with `Provider::spawn(&chosen.command, &chosen.options, &[])` and wrap it in
`Arc`. eevee never starts or stops a provider. The placement (`ProviderPlacement`) names the
image, labels (give every run one a sweep can find, such as the product's name), resources,
read-only inputs, mounts, outputs, and `setup_timeout` (`DEFAULT_SETUP_TIMEOUT`). Secrets are
named, never passed: the login comes from the provider secret (`Login::Secret`), others from
`ProviderPlacement::secrets`. Settings screens edit the config with `config::Document`
(`load`, `set_job`, `save`), which keeps the user's comments; never rewrite it by hand from code.

## A chat: eevee-chat

```rust
let store = FileStore::new(&state)?;                       // the product's state folder
let chat = actions::new_chat(&store, serde_json::json!({}), Some("What this chat is for"))?;
actions::send(&store, &chat, "Summarize the README.")?;
// The product's long-lived process serves until stop is set:
host::run(&store, &product, &Host::default(), Until::Stopped, &stop)?;
// A command that just sent a message, with no long-lived process running:
host::run(&store, &product, &Host::default(), Until::Idle, &stop)?;   // Hosted::Elsewhere if one is
```

`product` implements `eevee_chat::Product`: `open(&Opening) -> Result<Plan, String>` returns
the session's `Plan` (`Plan::new(spec)`, then `tools`, `reads`, `deny`, `keep`), and `closed`
hears why it closed. The page reads `actions::read` (format in `bindings/chat-format.ts`).

A long chat's page reads a window of it instead: `actions::read_window(&store, &chat, window)`
gives a `ChatWindow`, the `Chat` JSON (status, queue, context, so the page draws the chat's
state) with `items` holding only the window's, oldest first, plus `first_seq`, `has_older`,
`has_newer`, and `total`. An item's seq is its place in the chat, from 0, and never changes, as
an item that changes keeps its place; `items[i]` is seq `first_seq + i`. Expose it as
`chat-read <chat> [--limit N] [--before <seq>] [--after <seq>]`, filling
`store::Window { before, after, limit }` (`store::WINDOW_DEFAULT`, 80, when `--limit` is absent;
more than `WINDOW_MAX`, 500, reads as 500; `--before` with `--after` is refused), and keep
`chat-read <chat>` without them for the whole chat. The page reads the newest window first,
then older ones as the user asks with `--before <first_seq>` while `has_older`; on each change it
reads the newest window again, and each older one it holds by its `--before`, and replaces the
items it holds with the same seqs, since a streaming message, a step, or an answered approval
changes in place. `--after <seq>` gives only the items added after `seq`, the oldest `limit`
of them (`has_newer` when more follow). `FileStore` reads the whole `items.jsonl` for a window
but decodes only the window's items.

Answers to approvals are confirmed: `actions::answer_text` gives the text the user confirms,
`actions::fingerprint(text)` its SHA-256, and `actions::answer_apply(.., fingerprint)` records
it. A job that isn't a chat waits for answers the same way through `eevee_chat::approvals`.
`crates/eevee-chat/examples/real-chat.rs` is a complete host.

## eevee-os

- **Every child process** starts under the spawn lock: `use eevee_os::spawn::Spawn;` then
  `command.spawn_locked()`, `output_locked()`, `status_locked()`. Copy eevee's `clippy.toml`
  `disallowed-methods`, which refuses std's own `spawn`, `output`, and `status`; without the lock,
  on macOS a child can inherit an agent's pipes and hang its reader.
- `process::run(&mut command, stdin, most, Limits { limit, stop })` runs with a time limit and
  stops the whole tree; `run_with(.., Capture::Pipes)` keeps output off disk (secrets).
- A child the product starts itself: `process::spawn_in_session` (no terminal, default stop
  signals) or `spawn_in_group`, then `process::wait(&mut child, limits, grace, tick)`, or
  `wait_pid` for a child known by pid after an in-place `exec`; `stop_tree(pid, grace)` stops a
  tree, process by process for a child in the caller's group.
- `signals::catch()` on the main thread first; poll `signals::stopping()` and clean up;
  `signals::ignore()` for cleanup that must finish, `signals::clear()` to forget a stop.
- `run_lock::take(state, "run.lock", program, fill)` for one running copy; `holder` reads it;
  `reading(state)` and `pid_in(lock)` read several locks at one moment.
- `fs::write_atomic(path, bytes, 0o600)`; `fs::write_new` fails if the file exists.
- `settings::Settings::read(path)`, `set(&["key"], &json)`, `save(path, check)` keep comments.
- `dirs::state_dir("name", Some("NAME_STATE"))`, `dirs::cache_dir("name")`.
- `agent::started_by_agent()` is true when `EEVEE_CHAT_AGENT` is set; a confirmed action
  refuses `--expect` then. A product running an agent outside a chat sets `agent::AGENT_VAR`.

## Tests never run a real CLI

Write eevee's stand-ins with `eevee::fake::stand_ins(dir)?` and put them on a `bin/` folder with
`.install(&bin, &python3)`; each answers `--version` at eevee's last tested version. Give the
spec a `parent_env` whose `PATH` is that `bin/` then `/usr/bin:/bin`, and a temporary `HOME`, so
no real CLI or login can be reached. Never run a real login command or a paid model call in a
test. A fake provider binary's `main` is `eevee_sandbox::fake::serve_main("<its name>")`.

## Taking a new eevee

1. `git log --oneline <old>..<new>` in rust-eevee. A subject with `!` changes something you call;
   its message says what to do instead.
2. Set the one new rev on every eevee crate (dev-dependency included), then
   `cargo update -p eevee -p eevee-chat -p eevee-os` (and any other eevee crate you use).
3. A product that also uses `prompting-time-plugin` takes the plugin crate's commit that pins the
   same eevee rev: `cargo tree -i eevee-os` must show one `eevee-os`.
4. A page that reads events takes `page-types/events.ts` from the same commit.
5. Run the product's own checks.

## Common mistakes

- Spawning with `Command::spawn`/`output` directly: use the `Spawn` trait.
- Two eevee revs in one build, or two `eevee-os` (step 3 above).
- Expecting `run_once` to ask the user: it refuses `ask`; use a session.
- Putting a secret value in `additions.env` for a provider run: name it in `secrets`.
- Writing eevee's config or a chat's files by hand: use `config::Document` and the chat `actions`.
