# eevee

eevee is a shared Rust library that runs coding-agent CLIs locally or in cloud sandboxes. This
repository holds the agent layer (`crates/eevee`), which runs Claude Code, Codex, Devin, Cursor's
`agent`, and ACP agents; `crates/eevee-os` (lib `eevee_os`), the operating-system plumbing below
every other crate, which the products use too: the spawn lock every child process starts under,
a time-limited runner that stops a child with everything it started, the stop flag signals set, the run lock, whole-file writes, settings files edited keeping their comments, and state folders; the sandbox layer (`crates/eevee-sandbox`, lib `eevee_sandbox`), which
products use to call providers; `crates/eevee-env` (lib `eevee_env`), which reads the
environment files that say how a repository's environments are made, makes their setup secrets,
turns their built-in setup steps into a script, keeps the index of dependency stores and decides
whether work starts from one, holds the scripts that prepare an environment, runs a
repository's setup environments and sandboxes on a provider for any product (`runner`), and owns
the machine's dependency stores, which every product shares: their index and environment files in
eevee's folders, their builds and eviction, run by the `eevee-env` command (`shared`, `cli`), and the calls products make to use them (`from_store`); the provider contract (`docs/contract.md`,
validated by `schema/contract-v1.json`); the conformance suite every provider must pass
(`crates/conformance`); and the providers themselves. A provider is a program the products start
as `<provider> serve` and speak JSON-RPC 2.0 to over its stdin and stdout, so a job can run in a
container or a cloud sandbox instead of on the user's machine. `README.md` says how to use both
layers.

## Verification

Run these from the repository root before committing:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

`cargo test --doc -p eevee` checks `README.md`'s Rust examples, the one copy of eevee's examples
(included as doc tests in `crates/eevee/src/lib.rs`), and any in the crate docs; the full run
above includes it.

For the CoreWeave provider, run these from `providers/coreweave` (its README says how it maps the
contract onto CoreWeave's SDK):

```bash
npm ci
npx vitest run
npx tsc --noEmit
```

`crates/eevee-sandbox/tests/schema.rs` checks that every `contract-example` in
`docs/contract.md` decodes into its Rust type, encodes back unchanged, and fits the schema. Change
the document, the schema, and the types together.

The shell and Perl scripts eevee and eevee-env run in an environment are files, read with
`include_str!`: `crates/eevee/src/provider/scripts/` and `crates/eevee-env/src/scripts/`. Each
crate's `every_script_parses` test checks them with `bash -n`, `shellcheck`, and `perl -c`,
skipping a tool that isn't installed; install `shellcheck` before changing a script.

## Constraints

- The contract version is `1`. A provider lists the versions it speaks in `initialize`; the client
  refuses a provider that speaks no version it speaks, naming both.
- Transport: JSON-RPC 2.0, one message per line on stdin and stdout; the provider never writes
  anything else to stdout.
- Error kinds, exactly: `command_timeout`, `no_response`, `quota`, `auth`, `not_found`,
  `unsupported`, `invalid`, `provider`. Each error carries `kind`, a message for people, and an
  optional `retry_after_seconds`.
- Secret values never appear in a command's arguments, in a provider message, in a log, or in a file
  the environment's commands can read. A job names secrets; the provider resolves them at `create`.
- `@coreweave/cwsandbox` is pinned to an exact version at least 7 days old when installed, now
  `1.3.0`. The lockfile is committed. The CoreWeave provider has no other runtime dependency.
- The CoreWeave provider reads the Forge API key from `WANDB_API_KEY` when set, else from the macOS
  Keychain item with service `eevee.coreweave` and account `forge-api-key`. Never from the config
  file.
- Every environment carries the labels the caller passes. A label's key and value use only letters,
  digits, `_`, and `-`, the value ends in a letter or digit, and the two together are at most 58
  characters (`types::label_problem`); anything else is `invalid`. The CoreWeave provider stores
  label `k` = `v` as the tag `k.v`, because CoreWeave tags allow only letters, digits, `.`, `_`,
  and `-`, at most 59 characters.
- Stores' state: `<state>/stores/`, where `<state>` is `$EEVEE_STATE`, else
  `$XDG_STATE_HOME/eevee`, else `~/.local/state/eevee`; environment files at
  `environments/<owner>/<name>.json` beside the config file. Only the user who owns
  `<state>/stores` writes the index, builds, and evicts; products report what they use in
  `usage/` (README's "Stores on a machine"). Tests never use the real state or config: they set
  `EEVEE_STATE` and `EEVEE_CONFIG`.
- Config file: `~/.config/eevee/config.toml`, or the file `$EEVEE_CONFIG` names; a leftover
  `~/.config/execution-providers/config.toml` with none at the new path, or
  `$EXECUTION_PROVIDERS_CONFIG` without `$EEVEE_CONFIG`, is an error; `default` and any job set
  to `local` mean the product's own code path, not a provider.
- Nothing is pushed or published without the owner's say-so.
- The repository holds no internal or work details, in files or in history: no employer or work
  internals, organizations, hostnames, or people; no personal paths such as `/Users/<name>`; no
  secrets or tokens; no real IDs; and no private repository names. Golem, Whooper, and Prompting
  Time are the owner's public open-source products, so their names may appear anywhere, history
  included, and the design records in `docs/superpowers/` may name home-relative checkout paths
  such as `~/golem-ep`. Fixtures and examples still use neutral names
  (`example-org/example-repo`, `/home/user`).
- An environment definition takes a registry `image` only. Building from a Dockerfile waits until a
  product needs it; until then images are built and pushed to a registry by hand.
- Every dependency, Rust or npm, is at a version published at least 7 days before it is added or
  updated, and `Cargo.lock` and `package-lock.json` are committed.
- Blocking interface: no async runtime in `eevee`, `eevee-os`, `eevee-sandbox`, or `eevee-env`.
  Products bridge into theirs.

## The agent layer's conventions

### Port behavior, keep command lines

Every adapter is ported from a product that already runs that CLI that way, and keeps its exact
command line, environment, and protocol, so moving a product onto eevee changes nothing the CLI
sees. Port the behavior, not the product's concepts: eevee's names are levels, settings, and
options, never a product's jobs. When a source's command line has a flag the profile's three
layers don't express, it becomes a typed option of that CLI (and its test), not an
`extra_args_unchecked` entry. Each difference eevee makes on purpose is written down where it is
tested: the golden record's mappings in `tests/golden.rs`'s docs, and each adapter's in its module
docs (`src/once/*.rs`, `src/session/*.rs`), pinned by the `tests/once_*.rs` and
`tests/session_*.rs` beside it. Two apply to every CLI: every `run_once` streams (`claude -p
--output-format stream-json --verbose`, `codex exec --json`, Cursor's `--output-format
stream-json`), and every prompt goes on stdin (Devin's in a file), never on the command line, where
it could pass the argument limit and show in `ps`.

Where each mapping came from, and what pins it:

| Behavior | Ported from | Pinned by |
| --- | --- | --- |
| Level `none` on Claude, Codex, Devin, and Cursor (`run_once`) | tool-disabled experiment calls that draft and judge answers | `tests/fixtures/cli-golden.json` through `tests/golden.rs`; `tests/once_*.rs` |
| Claude `none` with `settings: user` | a PR review tool's polls | `tests/once_claude.rs` |
| `read_only` (`run_once`) | the review tool's code-reading runs and finding resolutions, and its polls, on Codex and Devin | `tests/once_codex.rs`, `once_devin.rs`; Claude's, `tests/once_claude.rs` |
| `auto` (`run_once`), Devin's `full`, structured answers outside the golden record (Codex's `-o` and `--output-schema`, Devin's answer file), and `resume` | the review tool's PR review jobs and its ask conversations, which continue one message at a time | the same `tests/once_*.rs` |
| `full` on a provider (`run_once`), with read-only inputs | Devin: the experiment calls' tool-using steps on a provider (dangerous mode, output to files read back redacted, read-only folders by tar modes); Claude's and Codex's everything-allowed flags are the CLIs' own | `tests/provider_full.rs` |
| `run_once` on a provider: secret logins, hosts, redaction, retries, and cleanup | the experiment calls' secret mode, login preambles, and in-environment redaction | `tests/provider_login.rs`, `tests/provider_run.rs`, and `src/provider/redact.rs`'s unit tests |
| A placement's other secrets (`ProviderPlacement::secrets`), for runs and sessions | new in eevee, for a chat app's repository tasks, whose agent pushes its branch | `tests/provider_secrets.rs`, `tests/provider_session_live.rs`, and `src/provider/redact.rs`'s unit tests |
| Runs from a snapshot, before commands, services, after commands, session carry, and socket bridges on a provider | new in eevee, for a review tool's agent steps and ask conversations on a provider | `tests/provider_snapshot.rs`, `tests/provider_services.rs`, `tests/provider_after.rs`, `tests/provider_session.rs`, `tests/provider_bridge.rs` |
| Runs in the product's own environment (`ProviderPlacement::environment`), and sessions there without carry, which never pause and bring their after commands' outputs back once at `Session::finish` | new in eevee, for a review tool that restores its snapshot once per review, and streams its agent step's tool calls live | `tests/provider_shared.rs` |
| ACP sessions (Devin, Cursor, custom agents) | an experiment-planning chat's ACP client | `tests/session_acp.rs` with the stand-in `acp-agent` |
| Sessions on a provider (Devin, Claude, Codex): the line redactor, the agent's own user, pausing to session carry (`src/session/pause.rs`), a carried session's after commands and outputs at each save, and `Session::finish`'s `bridges_failed` | new in eevee, for a review tool's ask conversations on a provider | `tests/provider_session_live.rs`, `src/provider/redact.rs`'s and `src/provider/user.rs`'s unit tests (the latter in a Linux container when `docker` has `debian:bookworm-slim`) |
| Claude sessions | a desktop chat app's Claude adapter (stream-json control protocol) | `tests/session_claude.rs` with the stand-in `claude-session` |
| Codex sessions, and one app-server shared by many (`CodexServer`) with its model list, which each session reads too (`Session::codex_models`, also on a provider) and checks a turn's effort against, as `once::run_once_on` checks a one-shot run's on this machine | the desktop chat app's `codex app-server` adapter | `tests/session_codex.rs` with the stand-in `codex-app-server` and the recorded protocol in `src/fake/codex-app/`; on a provider, `tests/provider_session_live.rs`; `run_once_on`, `tests/once_codex.rs` |
| Streams read into events | each CLI's recorded streams in `tests/fixtures/{claude,codex,cursor,devin}/` | `tests/once_*.rs`, `tests/session_claude.rs` |
| ATIF from events | the experiment calls' per-CLI ATIF converters | the ATIF goldens (below), in `src/atif.rs`'s unit tests |
| A sign-in check (`once::status_env`, `once::signed_in`) | an experiment tool's check of each CLI's login, with a desktop chat app's output cap | `tests/sign_in.rs` |
| The minimal environment and isolated homes | the experiment calls' environment allowlist and per-CLI login homes | `src/env.rs`'s and `src/home.rs`'s unit tests, `tests/env.rs`, and the golden record's environment and home trees |

Each module's docs (`src/once/*.rs`, `src/session/*.rs`, `src/streams/*.rs`) give the exact
command line or protocol per level; keep them current with the code.

### Fail closed

When a CLI can't enforce what a spec asks for, eevee refuses the run (`Kind::Refused`, naming the
CLI and the setting) rather than running it with a weaker restriction. Every rule for an option
is written once, in `src/spec/check.rs`: `RunSpec::check` holds those that hold whatever runs
the spec, and `RunSpec::check_for` adds those of `run_once`, of a session, and of a shared Codex
app-server; only what depends on a CLI's version, a provider's capabilities, or a running agent
is refused where that is known. A new form a product needs is added with its test, not allowed by default. The
same goes elsewhere: a structured answer that doesn't fit its schema is `answer_invalid`; a
user's config eevee must edit and can't read is refused, not dropped; an approval request left
unanswered, cancelled, or cut off by a turn's end is denied, never approved; an event an adapter
doesn't recognize is kept as `Event::Raw`.

Some rules look odd until you see what they close:

- **Empty workdirs.** Devin and Cursor can't turn their reading tools off, so level `none` on
  them runs in an empty workdir; Devin's `read_only` edits its workdir (accept-edits, so it can
  write its answer file), so it too needs an empty one. A project's own config would load
  regardless of the run's settings, so a workdir holding one is refused where it would loosen the
  run: Claude's `.claude/settings*.json` for `run_once` forms that load project settings, Codex's
  `.codex/config.toml` with `settings: none`, Devin's `.devin/` below `full`, and Cursor's and
  Claude's project config between the workdir and its repository's root. Devin at `full` on a
  provider runs with the repository's `.devin/`: dangerous mode already runs every call but those
  the run's deny rules name, which a project's allow rules don't override, so there is nothing to
  loosen. Its hooks and MCP servers start there like the repository's own scripts, and a network
  MCP server fails where the environment reaches only the CLI's hosts (a review's); README's
  "Levels on a provider" says what loads. A folder on the way to such
  config that isn't a plain folder, such as a link, is refused too, since the check can't follow
  it where the CLI would (`spec::check::project_config`). Devin's prompt file and Cursor's
  run folder must not sit inside the workdir, and an answer file that already exists is refused,
  since an earlier run's answer could become this one's. A provider run that starts in its snapshot
  (`ProviderPlacement::start_in`), which this machine can't see, has the same checks made in the
  environment just before its CLI starts (`START_CHECK` in `src/provider/scripts.rs`), read by the
  step's exit code only; so does a run's own workdir after before commands, which could leave
  config there (a clone's `.codex/`), its emptiness included. A check is only as good as the
  moment it runs, so each before command runs in a session of its own whose every process is
  killed when it ends (`BEFORE_SCRIPT`): nothing it left in the background can write config
  after the check. Services (`RunSpec::services`, such as a review's database) are what a
  product needs kept running, so they aren't killed, and the check runs after they start and
  again just before the CLI: still, a service runs product-chosen code (for a review, the
  repository's own scripts) that could write config after it. That is the product's risk to
  take, written on the field and in README; don't move what a before command leaves running
  back into the run. Keep its file list in step with the local checks: only the files each CLI
  loads at the run's level.
- **Isolated homes.** Codex's login lives in a home of Codex's own (`CODEX_HOME`) with the run's
  `HOME` an empty folder inside it, so a command that reads `$HOME` can't reach the login. Claude
  never gets an isolated home: it always runs in the user's home with its settings turned off by
  flags. A home removed when the run ends can't keep a session, so `settings: none` with
  `keep_session` or `resume` is refused on Codex, Devin, and Cursor, but on a provider with
  session carry (`ProviderPlacement::session`), whose archive keeps it.
- **One Claude process per turn.** A Claude session starts Claude for each turn (`--session-id`
  until a message is sent, then `--resume`) and stops it once the turn and its background
  sub-agents have ended, so nothing Claude does on its own between turns reaches any turn, and
  each turn can change model and effort. A Claude session therefore needs `keep_session: true`.
- **Codex confirms eevee's interrupts within 1 s.** When eevee interrupts a turn on its own (a
  failed turn, or a sub-agent still running once its turn has ended), Codex must confirm within
  1 s or the app-server is stopped and the session closed, since Codex would otherwise go on
  acting with no turn to bound it. A user's interrupt, a timeout, and a stop keep the 30 s grace.

### A provider run keeps the login out of eevee

A run on a provider signs in from a provider secret the agent can read, so these hold for every
change to `src/provider/` (`README.md`'s "Running on a provider" says why for users):

- **The login's value never reaches eevee.** Not in an exec's argv or `env`, not in a file eevee
  puts, not in any provider message eevee sends or reads. The create request names the CLI's
  secret (`Cli::secret`); a step that needs the value reads the variable by name inside the
  environment, as the login scripts do (`printf`, an `sh` builtin, so it is in no process's
  argv), and prints nothing. `additions.env` may not set the secret. The placement's other
  secrets (`ProviderPlacement::secrets`, such as `GH_TOKEN`) are named in the same create
  request and kept the same way, and every redaction reads them with the login
  (`redacted_secrets`), so nothing that comes back holds them either.
- **Never `get` a file the agent could have touched.** Everything a run reads back comes only as
  the redaction step's printed output (`REDACT_SCRIPT`), which opens each file once, without
  following a link, and reads it once. A new output file goes in the command line's `outputs`,
  or a product's in `ProviderPlacement::outputs`, both of which the redaction reads; never add
  a `get`.
- **A CLI that can run a command never streams its output back unredacted.** A session's agent
  on a provider (`src/session/remote.rs`) streams back only through the line redactor
  (`REDACT_STREAM`), stdout and stderr each, in the environment; a line it refuses or a
  redactor that fails ends the session, saying why and never what. Never read the agent's
  command's output any other way. The agent runs as a user of its own (uid 10001,
  `src/provider/user.rs`), and the redactors, like every step of eevee's, as root: an agent
  running as the redactor's user could open `/proc/<pid>/fd/1` of a process holding the
  command's output and write past it. A session is refused unless a check in the environment,
  run as that user just before the agent starts, finds it can't (`AGENT_SETUP`, read by its
  exit code only); never start the agent another way, or as root. A carried session's after
  commands, which read what the agent left (a repository's config, its hooks), run as that user
  too (`AFTER_AS_AGENT`): never run anything of the agent's as root. That keeps out a login the
  agent prints by accident; one an agent with tools disguises still passes, and `README.md`'s
  limits say so. `run_once` keeps its CLI as the image's user: its output is read only after
  the CLI exits, and what a process the CLI left running could write past the redaction
  reveals no more than a disguised login. For `run_once`: at the levels with tools, and
  for Codex at every level (`through_files`), the CLI's stdout and stderr go to files there, read
  back through the redaction; what the provider sends back on the CLI's command is dropped
  unread, and only its size is noted. Don't read it, log it, or parse it. Only Claude, Cursor,
  and Devin at level `none` stream their output back, unredacted, which is safe only while they
  can run no command there: Claude has no tools (`--tools ""`), Cursor's permissions deny every
  tool, and Devin's config denies every tool and its hook rejects the rest. That assumes eevee's
  own flags are the only ones given, so a run with `extra_args_unchecked`, which could turn
  tools back on, goes through the redaction at every level too. Codex's sandboxed
  shell tool stays on at `none`, and a command could read the login from a process that started
  it (`/proc/<pid>/environ`), which unsetting the variable doesn't reach, so its output always
  goes through the redaction. A CLI whose `none` can still run a command does the same.
- **A CLI whose login is a file runs without the secret's variable.** Codex and Devin read the
  file the login step wrote, so their CLI runs, at every level, under `unset "<secret>"`
  (`UNSET`, `WRAPPER_UNSET`); only eevee's own steps (the login and the redaction) keep it. A new
  CLI that reads its login from a file does the same.
- **Before commands, services, after commands, and the bridges' relay run without the login's
  variable.** A before command (`RunSpec::before`), a service (`RunSpec::services`), or an after
  command (`RunSpec::after`) runs under `unset "<secret>"` (`BEFORE`, `SERVICE`), its output to
  a file read back only through the redaction, and only to quote a failure. The socket
  bridges' relay (`src/provider/bridge.rs`) runs under `UNSET`, and its stdout is the only
  output eevee reads unredacted: a live frame stream to sockets, never kept. Keep it so: no
  frame's contents in an event, a transcript, a log, or an error (a broken frame ends the
  bridges, saying only that), and this machine connects only to the `local_path` the spec names,
  never to a path the environment sends.
- **Redaction is all or nothing.** A file that isn't a plain file or missing makes the step print
  nothing and the run fail, saying why and never what. Never fall back to partial output or to
  reading a file another way, and never put a file's contents in an error message. A redaction
  change keeps its known limits in `README.md` current: it misses a login written in another form
  (base64, URL-encoded, or split) and values under 8 characters, and replaces every token-like
  value in the login wherever it appears. It reads at most `REDACT_LIMIT` (64 MiB) of each file;
  a larger one fails the run, naming the file and its size, never reading on.
- **A carried session never holds the login.** Session carry (`ProviderPlacement::session`)
  packs only the CLI's session paths (`Cli::session_paths`), never its login file
  (`Cli::login_file`), and reads them as the redaction's trees: whole, since replacing a value
  would break a session, so any value the redaction would replace fails the run with no
  archive. A restore puts only folders and plain files under those paths in the run's home,
  checked on this machine before anything is created (`src/provider/session.rs`). A CLI whose
  session store isn't known, as Cursor's, is refused, not packed by guess.
- **Every environment is deleted on every path.** Each attempt holds its environment in a drop
  guard; a new step runs inside it, so a timeout, a cancel, an error, or a panic still deletes it.
  A delete the provider can't answer is sent as an `Event::Status`, never dropped silently: the
  environment then lives to its lifetime, or until a product's sweep by its labels. The one
  exception is the product's own environment (`ProviderPlacement::environment`), which the product
  made and deletes: the guard removes only the run's folder and outputs there (a session's end
  first stops every process of its agent's user there), and what a run's CLI left running stays, so a later run there can't rely on its start check's view of the
  snapshot's folder; the README says to share one only between runs the product trusts alike.
  Its hosts, login secret, and other secrets are those of the create request it was made with, not
  each run's, so the product makes one per CLI and set of hosts, and names the request's secrets
  in each run there, since a run's redaction replaces only the secrets it names.
- **Each environment reaches only its CLI's hosts and `additions.hosts`.** A host is added to a
  CLI's list in `src/provider/login.rs` with the reason; Devin's login adds hosts only from the
  keys `LOGIN_SERVER_KEYS` names, since the allowlist is where a run could send what it read.
- **Tests never use a real provider, secret, or login.** Provider tests run
  `eevee-fake-provider` behind `tests/fixtures/provider-proxy` (`tests/support/provider.rs`),
  which records every message each way, and give the fake made-up secrets as
  `FAKE_PROVIDER_SECRET_<NAME>`; they check that no secret value appears in any message. A
  fault or an assertion finds one of eevee's own steps by the name it runs with (`EEVEE_STEP`,
  `step_of` in `tests/support/provider.rs`), never by its interpreter or its arguments'
  positions, so rewriting a step's script can't make a fault miss it.
- **Tests stop what they start.** Every process a test starts ends with it, even when it
  panics: a guard that stops it on drop, such as `World`'s, which stops each provider double it
  started and the fake behind it and fails the test when one is still running; never
  `std::mem::forget` one. The provider double also shuts down once the test process is gone.
  `scripts/test-leaves-nothing` runs the tests and fails if a fake provider, a fixture, or
  anything in a test's folder is left running.

### Tests never run a real CLI or login

Every adapter test runs a stand-in on a temporary `PATH`: shell scripts written by
`tests/support/mod.rs` that record their argv, environment, working folder, and stdin and replay
a recorded stream; `tests/fixtures/fake-cli` for the golden record; and the Python stand-ins
`acp-agent`, `claude-session`, and `codex-app-server`, which speak each session protocol and log
what they read. Those ship in `src/fake/` behind the `fake` feature (`eevee::fake::stand_ins`
writes them to a folder, `StandIns::install` puts them on a `PATH` under each CLI's name), and
eevee's tests take them from there (`support::stand_ins`), as the products' tests do, so the
two can't drift. A stand-in never reads a login: an isolated home only links the login's path.
Cursor's tests, whose isolated home copies the user's own Cursor settings, run in a child test
process whose `HOME` is a temporary folder (`hermetic` in `tests/once_cursor.rs`); do the same
for any new test that would read the user's files. Never run a real login command, which can
replace the user's stored login, or a paid model call. A test whose run may fall back to this
process's `PATH`, such as one checking that `parent_env` replaces it (`tests/parent_env.rs`),
gives its child process and its runs only the stand-ins' `bin/` and `/usr/bin:/bin`, which hold
no agent CLI, so a regression finds no real CLI to start.

### Tests shorten eevee's waits

eevee waits fixed times for a CLI or a provider that stops answering: a minute for a provider run's
login step or redaction, 30 s for a cancelled command or turn, 5 s for a delete, 5 minutes of an
environment's lifetime before a carried session pauses, 10 s for `--version`. A test of such a case
would wait them out, so a test process may set other waits once, before anything reads them, with
the hidden `eevee::timing::set`. `Folder::new` in `tests/support/mod.rs` sets `test_timing` for
every test (shorter waits, a longer lifetime margin; `--version` keeps its 10 s), and a test that
waits for one of these reads it from `support::test_timing()` rather than repeating the number.
`tests/version_timeout.rs` sets its own, a 1 s `--version`, in a process of its own; a test
that has to wait one out runs its body in a child test process with a shorter wait of its own
(`support::with_timing`), as `tests/session_codex.rs`'s tests past a stop's grace do. Only code in
the process can set them, never a variable or a file, so a product's runs keep `Timing::PRODUCTION`
unless the product's own code says otherwise, as its tests may.

### The golden record

`tests/fixtures/cli-golden.json` records what each CLI received at level `none` when the command
lines eevee's are ported from ran against the stand-in `tests/fixtures/fake-cli`, with a parent
environment holding secrets and proxies: argv, environment, working folder, stdin, the files its
flags name, and the home's tree and links. `tests/golden.rs` runs eevee on the same scenarios, each
in a child test process whose whole environment is the record's, and compares entry for entry
after mapping the differences eevee makes on purpose, which its module docs list. Cursor's
scenarios were recorded from the Rust command line eevee's is ported from.

The record is not regenerated from eevee: it is the source's behavior. Change an entry only when
the behavior is meant to change, and say so in the commit. To add a scenario, run the source's
command line against `fake-cli` installed under the CLI's name, scrub the output (below), add it
to the file, and list any new deliberate difference in `golden.rs`'s docs with its mapping.

### The ATIF goldens

`tests/fixtures/atif/{claude,codex,cursor}/*.json` are the trajectories the per-CLI converters
`atif::from_events` replaces gave for the recorded streams `claude/tool-and-subagent.jsonl`,
`codex/echo.jsonl`, and `cursor/read.jsonl`, generated once by running those converters (the
generator isn't kept). `src/atif.rs`'s unit tests read each stream into events with the crate's
own reader and require `to_string_pretty` of the trajectory plus a newline to equal the golden
byte for byte. Devin's trajectory is its export, kept as written (`tests/once_devin.rs`). Change a
golden only when the trajectory is meant to change: the failing assertion prints the new
trajectory, which, once reviewed, replaces the file.

### Fixtures are scrubbed

Anything copied in from a product or a real run (records, streams, exports, protocol logs) is
scrubbed before it is committed: no `/Users/<name>` or other personal paths, organization or
repository names, hostnames, people's names, session tokens, or keys. Use neutral replacements
(`/home/user`, `example-org/example-repo`) and scan the diff before committing.

### Changing events-v1

`events-v1` is the wire format products' pages read, and its schema is strict
(`additionalProperties: false`). A change lands in one commit with all three of: the Rust types in
`crates/eevee/src/events.rs`, `schema/events-v1.json`, and `page-types/events.ts` regenerated with

```bash
EEVEE_WRITE_PAGE_TYPES=1 cargo test -p eevee --test events
```

`tests/events.rs` fails when any event doesn't fit the schema or round-trip, when the schema
accepts what isn't an event, or when `page-types/events.ts` is stale.

### Bumping a CLI

eevee reads each CLI's version before running it (`src/version.rs`) and checks it against the
CLI's `minimum_version` and `last_tested_version` in `src/registry.rs` (`README.md`'s "CLI
versions"); its adapters match the CLI versions their stand-ins and recordings came from. When
adopting a new version of a CLI, check on a real install, by hand and outside the tests:

1. Its `--help` (and `codex app-server`'s, `devin acp`'s, `agent acp`'s protocol) still takes
   every flag, config key, mode id, and method eevee sends: each module's docs list them.
2. Its print-mode stream and session protocol still parse: record a short run of each form a
   product uses, scrub it, and replay it through the stream reader or stand-in; add it as a
   fixture when its shape changed, and keep the old one while products may run the old version.
3. Where it keeps its login, settings, project config, and sessions: the isolated homes
   (`src/home.rs`), the login variables (`src/env.rs`), and the refusals that look for project
   config (`src/spec/check.rs`) depend on them.
4. Version-specific rules, such as Codex's `context_budget`, which `src/session/codex.rs` sets
   from 0.153.4 through Codex's last tested version: check that the new version's config still
   has `model_auto_compact_token_limit` and that `thread/start` and `thread/resume` still take a
   `config` (`codex app-server generate-json-schema --out <folder>`, no model call), since
   raising `last_tested_version` extends the range.
5. The behaviors the stand-ins assume and only a live run confirms: Claude sessions'
   `--permission-mode default` at `ask` and `bypassPermissions` with
   `--allow-dangerously-skip-permissions` at `full`; Codex's app-server asking before workspace
   edits under `untrusted` with the workspace-write sandbox, and before an MCP server's tool
   calls (`mcpServer/elicitation/request`, a `form` with no fields and
   `_meta.codex_approval_kind = "mcp_tool_call"`, answered `{action, _meta: {persist}}`) unless a
   thread-config server's `default_tools_approval_mode` is `approve`, honoring `-c` sandbox and web search settings, and ephemeral threads; Devin's `accept-edits`, `smart`, and `bypass` mode ids and
   whether accept-edits writes only in its workdir; Cursor's ACP mode ids (`agent`, `plan`, `ask`),
   its `cursor/ask_question` and `cursor/create_plan` shapes, and whether its `-p --mode ask`
   denies web and MCP tools with the deny-all settings.
6. On a provider, what only a live run there confirms: Claude's first run in a fresh home signed
   in only by `CLAUDE_CODE_OAUTH_TOKEN`, and its `--dangerously-skip-permissions` refusing root
   (the image's user); the keys Devin imports other tools' config by, which its config turns off
   (`read_config_from`); that the redaction still catches each CLI's login as the CLI writes
   and refreshes it (Codex's `auth.json`, Devin's `credentials.toml`); that Codex still keeps
   its refresh token as `tokens.refresh_token` in `auth.json`, refreshes only when its access
   token is refused or near its end, and runs with that token empty, since a refresh there would
   spend the secret's login (`CODEX_LOGIN_SCRIPT`, `README.md`'s Logins);
   and that Cursor's `agent` at level `none` signs in from `CURSOR_API_KEY` alone, in a fresh
   home holding only the deny-all `cli-config.json` eevee writes, whose permissions still deny
   its tools there.

Then update the stand-ins, fixtures, module docs, and tests in the same commit as any adapter
change, and raise the CLI's `last_tested_version` to the version checked, then rewrite README's
versions table with `EEVEE_WRITE_README=1 cargo test -p eevee --test readme`, which fails while it
is stale. `minimum_version` is the oldest version known to work: lower it only after the same
checks pass on that older version, and raise it when eevee starts relying on a flag, config key,
or protocol message an older version lacks, in the commit that starts relying on it. A stand-in
named after a CLI answers `--version` at the last tested version (`eevee::fake::version_line`,
which follows `last_tested_version`, and `tests/fixtures/fake-cli`, which records nothing for it;
update the latter when `last_tested_version` changes).

## Taking a new eevee

The products (Prompting Time, Golem, Rotom, Whooper, and Trubbish) depend on eevee's crates by
git rev, and all of them move to the same commit in one pass, as soon as a change one of them
uses lands. For each product:

1. Read what changed since its rev: `git log --oneline <old>..<new>`. A subject with `!` changes
   something a product calls; its message says what to do instead.
2. Set the new rev for every eevee crate it depends on, and update its lockfile
   (`cargo update -p eevee`, and the others it names).
3. Take the shared test parts from eevee rather than copying them: the stand-in CLIs from
   `eevee::fake` (a dev-dependency on `eevee` with `features = ["fake"]`; `stand_ins` and
   `StandIns::install`), and a fake-provider binary whose `main` is
   `eevee_sandbox::fake::serve_main("<its name>")`.
4. A product whose page reads events takes `page-types/events.ts` from the same commit.
5. Run the product's own checks; nothing else needs copying.
