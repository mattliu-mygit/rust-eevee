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
  loader that says which provider runs a job and the writer a settings screen changes it with, the
  list of installed providers, and, behind feature `fake`, a fake provider whose environments are
  folders on the local machine, for tests.

A provider is a program started as `<provider> serve` that speaks JSON-RPC 2.0 over its stdin and
stdout to create environments (containers or sandboxes), run commands in them, and move files in
and out. `docs/contract.md` describes the contract, and `schema/contract-v1.json` validates its
messages. Products choose a provider per job in `~/.config/eevee/config.toml`, or in the file the
variable `EEVEE_CONFIG` names. The agent layer's `run_once` and its sessions run on this machine
or in a provider's environment (`Placement::Provider`, see
[Running on a provider](#running-on-a-provider) and [Sessions on a provider](#sessions-on-a-provider)).

## Contents

- `crates/eevee`: the agent layer.
- `crates/eevee-os`: the operating-system plumbing every other crate and the products share: the
  spawn lock every child process starts under (`eevee_os::spawn`), a time-limited runner that
  stops a child with everything it started (`eevee_os::process`), the stop flag `SIGINT`,
  `SIGTERM`, and `SIGHUP` set (`eevee_os::signals`), the lock one running copy of a program holds,
  which Prompting Time reads (`eevee_os::run_lock`), whole-file writes (`eevee_os::fs`), settings
  files changed from JSON values while keeping their comments (`eevee_os::settings`, which
  eevee's own config is edited through), state and cache folders (`eevee_os::dirs`), and the variable
  every agent's environment holds, by which a product's confirmed action refuses a run an agent
  started (`eevee_os::agent`).
- `crates/eevee-sandbox`: the sandbox layer.
- `crates/eevee-env`: environment files, setup secrets, and setup steps (see
  [Environments](#environments-eevee-env)).
- `crates/conformance`: the conformance suite every provider must pass
  (`cargo run -p conformance -- <provider command...>`).
- `providers/coreweave`: a provider on CoreWeave Sandboxes, in TypeScript; its README says how to
  install and configure it.
- `schema/`: the provider contract (`contract-v1.json`), the provider manifest, and the events
  (`events-v1.json`).
- `page-types/events.ts`: TypeScript types of the events, for products' pages.
- `scripts/build-release`: builds a provider's release archive.
- `skills/`: skills for agents that use eevee, each a `SKILL.md` that can be linked into
  `~/.agents/skills` or `~/.claude/skills`: `use-eevee` (running agent CLIs from a product:
  runs, sessions, levels, providers, eevee-chat, eevee-os, stand-in CLIs, taking a new eevee)
  and `eevee-env` (environment files, setup secrets, the `eevee-env` command, and stores).
- `examples/`: scrubbed examples of the files a person writes, each read by the tests
  ([`examples/README.md`](examples/README.md) explains the JSON files' keys):
  - [`config.example.toml`](examples/config.example.toml): eevee's config, which provider runs
    each product's job, and where dependency stores are built.
  - [`environments/example-org/app.json`](examples/environments/example-org/app.json): an
    environment file with setup steps, setup secrets, databases, and a store.
  - [`environments/example-org/rust-app.json`](examples/environments/example-org/rust-app.json):
    an environment file with a shell setup and a store.

## Running an agent

Both entry points block; a product that uses an async runtime calls them from a thread of its
own. Each starts the CLI as a process in a group of its own, and every way out of a run (an
answer, an error, a timeout, a cancel, a stop, a drop) stops the whole group.

eevee starts every child process under one process-wide lock (`eevee_os::spawn`), because on
macOS a child started by another thread while the standard library makes a child's pipes inherits
them and holds that child's output open. A product that starts children of its own in the same
process starts them through the same lock (`Spawn::spawn_locked`, `output_locked`,
`status_locked`), or a run's output may wait on one of the product's children, and theirs on
eevee's.

`run_once(spec, prompt, cancel, events)` runs the CLI's print mode once (`claude -p`,
`codex exec`, `devin -p`, `agent -p`) and returns an `Outcome`: the answer, the structured answer
when the spec gives a JSON Schema (checked against it, `answer_invalid` when it doesn't fit), the
CLI's session id, the transcript files, usage, how the run ended, and how the CLI exited: its exit
status (`exit_code`), or the signal that ended it (`signal`, with `exit_code` then `None`). A
failed run's `Error` carries them too when the CLI had exited, and `None` for a timeout, a cancel,
a refusal, or a provider's error before the CLI exited. On a provider they come from the status
the provider reported for the CLI's command, where a status of `128 + N` (`N` from 1 to 64) is
signal `N`, as a shell reports it. A failed run's `Error` also says which part of the run it came
from (`stage`): `Stage::Setup` before the CLI's command started (on a provider: the environment,
the login, the puts, the bridges, the before commands, the services, and the start checks),
`Stage::Cli` from its start (its timeout, its exit, its answer), and, on a provider,
`Stage::Readback` while its output is read back; `None` for a refusal of the spec, or a cancel
before the run started. A setup that ran out of `setup_timeout` and a CLI that ran out of
`timeout` are both `Kind::Timeout`, told apart by their stage. Nobody answers approvals in a one-shot run, so it refuses level
`ask`. A spec's `resume` continues a CLI session one run at a time.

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
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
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
answer runs as a session at level `ask`. Opening a session waits up to 180 s for each answer of
the agent's (`initialize`, `authenticate`, `session/new` or `session/load`, setting the mode, and
Codex's thread requests and `turn/start`), since an agent may connect the user's MCP servers or
sign in first; one that doesn't answer in time fails the session with `timeout`.

`session.turn_with(input, &TurnOptions { effort, context_budget })` runs one turn with an effort
or a context budget in place of the spec's. Claude's turn starts its Claude with them; Codex's
`turn/start` carries the effort, and takes only the thread's own context budget (another needs
Codex to reload the thread); ACP agents take neither, since their model's name carries the
effort and they compact on their own. What a CLI can't take is refused before anything is sent.
Codex may keep an effort for the turns after it, so once a turn has sent one, a later turn of a
spec without an effort must name its own. Claude's turn reads Claude's settings before its message (`get_settings`) when the turn has its
own options, and a turn whose options ask for an effort or a context budget Claude doesn't apply,
such as an effort its model or organization caps, is refused before its message. With the spec's
`ClaudeOptions::report_settings`, every turn reads them, and `session.claude_settings()` then says
the model and effort Claude applied and the efforts that model supports, so a product can show the
applied effort or ask again with it. `ClaudeOptions::session_id` opens a new Claude session
under an id the product chose (`--session-id`), so a session stopped before its first message
can be opened again under the id the product already keeps.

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
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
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

Codex sessions can share one app-server, as a desktop chat app runs one for all of its chats:
`CodexServer::start(spec)` starts and initializes `codex app-server` on this machine, and
`Session::start_on(&server, spec)` (or `Session::resume_on`) opens each session as a thread on
it, with its own workdir as the thread's `cwd`, its own level's policy, `keep_session`, context
budget, effort, timeout, and transcript. A session whose spec would start a different
app-server (another model, network, writable folders, web search, settings, login, additions,
or parent environment) is refused, and so is a second session on a thread another holds.
Interrupting, steering, or answering one session's turn touches no other's. Stopping or dropping
a session interrupts its running turn and leaves the app-server running for the others; it
stops on `server.stop()`, or once the product's last `Arc` of it and the last session on it are
gone. What would stop a session's own app-server (it exits, it breaks the protocol, it doesn't
end a turn eevee interrupted within the grace) stops the shared one, and every session on it
fails. `server.models()` lists the models it offers (`model/list`, hidden ones included), each
with its reasoning efforts and default effort, and `server.configured_effort(folder)` says the
effort Codex's config names for a thread there (`config/read`'s `model_reasoning_effort`), or
none, when the model's default applies. `session.codex_models()` reads the same list from any
Codex session's app-server: its own, a shared one, or its own in its environment on a provider
(below). `eevee::once::run_once_on(&server, ..)` checks a one-shot Codex run's effort against
the server's list before it runs (`effort`, under Profiles).

```rust,no_run
use eevee::session::{CodexServer, Session};

fn chats(spec: &eevee::spec::RunSpec) -> Result<(), eevee::error::Error> {
    let server = CodexServer::start(spec)?;
    for model in server.models()? {
        println!("{}: {:?}", model.id, model.supported_efforts);
    }
    let first = Session::start_on(&server, spec)?;
    let second = Session::start_on(&server, spec)?;
    let one = first.turn("Summarize the README.")?;
    let two = second.turn("List the failing tests.")?;
    // Only the first chat's turn stops.
    one.interrupt()?;
    two.wait()?;
    Ok(())
}
```

`cargo doc -p eevee --open` documents every type; each adapter's module docs give its exact
command line or protocol per level.

## CLI versions

The CLIs eevee runs are installed by the user and update themselves, so eevee doesn't pin them.
Before a run or a session starts a CLI on this machine, eevee runs `<cli> --version` (with the
run's environment, from `/`, for at most 10 s or the run's timeout, whichever is shorter, and
stopped by `run_once`'s cancel; a run's timeout covers the check, so the CLI gets what is left of
it, while a session's start, not a turn, gives the check its 10 s) and checks the version against
two in `eevee::registry`:

- `Cli::minimum_version`: the oldest version known to work with eevee's command lines and
  protocols. An older CLI is refused with `Kind::CliVersion`, naming the version found and the
  minimum, since it may ignore a flag eevee relies on to keep a run safe. A version eevee can't
  read from `--version`'s output, or a `--version` that fails or runs past 10 s, is refused the
  same way, saying what it read; one that runs past a shorter run timeout is `Kind::Timeout`, and
  a cancel `Kind::Cancelled`.
- `Cli::last_tested_version`: the newest version eevee's command lines and protocols were checked
  against. A newer CLI runs, with one `Event::Status` warning naming both versions, sent before
  the run's `TurnStarted` (in a session, before its first turn's); it is never refused.

| CLI | `--version` prints | Minimum | Last tested |
| --- | --- | --- | --- |
| Claude Code (`claude`) | `2.1.314 (Claude Code)` | 2.1.314 | 2.1.314 |
| Codex (`codex`) | `codex-cli 0.162.1` | 0.153.4 | 0.162.1 |
| Devin (`devin`) | `devin 3000.11.234 (<hash>)` | 3000.11.234 | 3000.11.234 |
| Cursor (`agent`) | `2026.12.04-<hash>` | 2026.12.04 | 2026.12.04 |

A product checks a CLI on its own, such as before it shows the CLI as ready to use, with
`eevee::version::check(cli, binary, env)`: the same `--version`, cache, and policy a run uses,
for at most 10 s, returning the version and any newer-than-tested warning, or the run's
`Kind::CliVersion` refusal.

Codex's minimum is the version the session protocol eevee's is ported from ran on; the others'
equal their last tested until a live check on an older version lowers them.

The version is the first word of the output's first lines made of 2 to 4 numbers joined by dots,
with any suffix kept in what eevee records. A `+` suffix is build metadata, ignored when
comparing, as is Cursor's `-<hash>`; any other `-` suffix is a pre-release, which sorts before
its release (`0.162.1-alpha.1` is older than `0.162.1`), as in semantic versioning. Versions
compare number by number, so Cursor's date compares as a date.

eevee reads a binary's version once per process, keyed by the CLI, the binary's path as found on
`PATH`, the file it resolves to, and that file's modification time, so an update is read again
and no CLI's version is taken for another's. A binary that resolves to a file that isn't the
CLI's own, such as a version manager's shim (Volta's `volta-shim`, mise) that several CLIs link
to and whose modification time doesn't change when a package behind it updates, is asked every
time. A CLI's own file is one named after its binary (`codex.js` included), Cursor's
`cursor-agent`, or Claude's `claude/versions/<version>`. `TurnStarted.agent.version` carries the
version read when the CLI's own stream or protocol doesn't say it.

Not checked: a custom ACP command (eevee doesn't know its versions), and a run on a provider,
where the CLI is the image's and the image is the product's to pin; there
`TurnStarted.agent.version` is only what the CLI says itself. eevee installs nothing, so it pins
nothing exactly: the ACP adapters a product starts through `npx` are product commands, and
products pin their versions.

To adopt a new CLI version, run the checks in `AGENTS.md`'s "Bumping a CLI" on it, then raise
`last_tested_version` to it. Lower `minimum_version` only after those checks pass on the older
version, and raise it when eevee starts relying on a flag or protocol an older version lacks.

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
  there also runs Devin above level `none` and Claude's `auto`. A project's own config would
  still load, so on this machine `settings: none` is refused under one: Codex's
  `.codex/config.toml` and Cursor's files in any folder from the workdir up to the repository's
  root, and Devin's config, hooks, and MCP files, and the files it imports from Claude, Cursor,
  OpenCode, and Zed, from the workdir up to the repository's root (`.git` or `.jj`), or, outside a
  repository, up to `/`, stopping below the user's home, whose `.claude` and `.devin` are the
  user's own config, not a project's. Claude reads project settings only from its workdir.
- `folders`: extra folders the run may use besides its workdir: Claude's `--add-dir`, and
  Codex's writable roots at `auto` (`--add-dir`); Devin and Cursor have no flag for them and
  refuse any. On a provider each must be in the snapshot or on a mount (see
  [Runs from a snapshot](#runs-from-a-snapshot)).
- `network`: whether the agent's commands may reach the network. `network: false` covers the
  user's MCP servers too, whose tools can reach the network: Claude at `ask`, `auto`, and `full`
  and Codex at every level load them with `settings: user`, so that pair is refused there.
- `web`: whether its web search and fetch tools are on.
- `effort`: the model's reasoning effort: `minimal` (Codex only), `low`, `medium`, `high`,
  `xhigh`, `max`, or `ultra` (Codex only). Codex 0.162.1 takes any of them for any model
  without an error, so a Codex session checks the effort a turn sends (the turn's, else the
  spec's) against `model/list` first, on this machine and on a provider alike: an effort the
  thread's model doesn't list is refused (`Refused`) before the turn, as is any effort when the
  list doesn't hold the thread's model; a list that can't be had fails the turn with its own
  error (`Failed` when Codex refuses it, `Protocol` when it doesn't read), saying the effort
  couldn't be checked, and a turn naming no effort still runs. `session.codex_models()` and
  `server.models()` give a product the same list to offer from. `codex exec` has no model list
  to ask, so a one-shot Codex run checks its effort only on a shared app-server:
  `eevee::once::run_once_on(&server, spec, prompt, cancel, events)` reads `server.models()` and
  refuses, before anything runs, an effort the list doesn't give the spec's model, any effort
  when the list doesn't hold that model or the spec names none, and fails, as a session's turn
  does, when the list can't be had; then it runs as `run_once`. The server should sign in with
  the run's login, whose account the list is for. It runs only on this machine. `run_once` sends
  its effort unchecked, and so does every run on a provider: a check there would start an
  app-server in the run's environment, sign it in, and read its list back through the
  redaction before every run naming an effort.
- `keep_session`: whether the CLI keeps the session so a later run can resume it.

`web`, `network`, and `folders` are upper bounds: a run never gets more than it asks for, but
with `settings: user` the user's own config may turn web search or the network off.

**Each CLI's own options**, typed, for what the CLIs enforce differently. Claude and Devin allow
or deny a command by name; Codex can't, and limits every command through its sandbox instead, so
a shared "allow" list would be enforced on some CLIs and ignored on others.

| CLI | Options |
| --- | --- |
| Claude (`ClaudeOptions`) | `allowed_tools` and `disallowed_tools` (rules such as `Bash(gh pr view *)` or `mcp__chat__*`), `budget_usd`, `disable_auto_memory`, `disable_project_instructions` (`CLAUDE.md`), `partial_messages`, and, for sessions, `context_budget` |
| Codex (`CodexOptions`) | `disabled_mcp_servers` (by name, with `settings: user`), `skip_git_repo_check` (`run_once`), and, for sessions, `approved_mcp_servers` (of `additions.mcp_servers`) and `context_budget` |
| Devin (`DevinOptions`) | `allow` and `deny` permission rules (such as `Exec(gh pr view)`), `reject` rules (`Exec`, `Write`, and `Read`, below), `answer_file` (the file the prompt asks Devin to write its answer to), `sessions_dir` (where it keeps its sessions), `context_budget` (its `agent.compaction_threshold_tokens`, 50 000 to 1 000 000; not at level `none`) |
| Cursor (`CursorOptions`) | none yet |

A call a Devin deny rule names ends the agent's whole turn with no answer, and a session's turn
with no message. `DevinOptions::reject` takes the rules Devin's deny rules match by command or
path, `Exec(prefix)`, `Write(glob)`, and `Read(glob)`, and eevee writes them as a
`PreToolUse` hook in the run's config: the agent is told the call isn't allowed, naming the rule,
and goes on. Devin runs hooks before its deny rules, and eevee adds the rules to `deny` too, so a
call the hook lets through, such as every call where `perl` can't run it, still ends the turn
rather than running. The hook checks each command of a compound command (`a && pkill x`, `a; b`,
`a | b`, `$(...)`, `sh -c '...'`, and after `sudo -u root`, `env`, `timeout 5`, or `NAME=value`),
and the path a file tool is given or a patch names, with `~` expanded and links resolved, never a
shell command's paths. It is a
`perl` script using only Perl's base modules, written with the rules as `devin-reject.pl` beside
the config, and the hook's command is `exec perl '<that file>'`: Devin shows the command in its
notice when the hook rejects a call, which a chat shows the user. A product that starts Devin with
a config it writes itself adds the same with `eevee::once::add_devin_reject(&mut config, &rules,
&script)`, which writes the file at the path `script` the product gives and names it in the hook
the same way. Claude Code needs none, since a call its deny rules
refuse comes back to Claude as an error and the turn goes on.

Every CLI's options also hold `extra_args_unchecked`, appended to the command line as given: an
escape hatch for a flag a CLI added before eevee supports it. eevee checks nothing about it, and a
review should question any use; a flag a product needs for good becomes a typed option. Since it
could turn a CLI's tools back on, a provider run with any never streams its output back, even at
level `none` (see "What comes back" below).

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

A product checks whether a CLI is signed in, before it offers it, where its runs sign in:
`once::status_env(cli, parent_env)` returns the home and environment a level `none` run gets. For
Codex, Devin, and Cursor that is an isolated home, removed when dropped, holding the files a level
`none` run puts there (Devin's config, which keeps its first-run banner off stdout, and Cursor's
settings, the user's own with every tool denied), from the same code `run_once` uses; Claude's is
the user's home. `once::signed_in(cli, &env)` then runs the CLI's own status command with that
environment, plus anything the product adds to its runs, while the product keeps the home:
`claude auth status --json`, `codex login status`, `devin models`, or `agent status`, from an
empty folder, for at most 15 s and 16 KiB of output (1 MiB for `devin models`, Devin's whole
model list), with no model call. It returns
`SignedIn::Yes`, `SignedIn::No { why }` with the CLI's own words, or `SignedIn::Unknown { why }`
when the command didn't say (it timed out, printed too much, or Claude's JSON had no `loggedIn`),
and fails with `Kind::CliMissing` or `Kind::CliVersion` for a CLI no run would start. Codex's
command only reads its saved file, so an expired Codex login still reads as signed in.
`env::process_env()` is this process's environment. `once::NO_TOOLS` is the line Devin's and
Cursor's level `none` prompts open with.

The parent is this process's environment unless the spec gives one of its own in `parent_env`,
such as the environment of the user's login shell. eevee then filters that map instead, by the
same rules, and its `HOME` is the user's home for everything eevee reads there: the stored logins
an isolated home links (Codex's in its `CODEX_HOME` when the parent sets one), the home Claude and
a run with `settings: user` get, Devin's and Cursor's user settings, and on a provider the servers
Devin's stored login names. Nothing of this process's environment or home reaches the run then,
in `run_once`, sessions, and provider runs alike. eevee's own temporary folders, such as isolated
homes, still go in this process's temporary folder.

## Running on a provider

`run_once` can run in an environment a provider creates for the run (`Placement::Provider`)
instead of on this machine: the same command line, in a container or cloud sandbox made from an
image, with a home of its own, signed in from a provider secret, and deleted when the run ends.
Devin's, Claude's, and Codex's sessions run there too
([Sessions on a provider](#sessions-on-a-provider)); Cursor's and custom ACP agents' run only on
this machine for now.

### Choosing and starting a provider

The config file, `~/.config/eevee/config.toml` or the file `$EEVEE_CONFIG` names, says which
provider runs each of a product's jobs.

```toml
default = "local"

[providers.coreweave]
command = ["/path/to/coreweave-provider/bin/coreweave-provider"]
team = "my-team"

[example-product]
fix = "coreweave"
```

A job's own setting wins, then its product's `default`, then the top-level `default`; `local`, or
no setting, means the job runs on this machine. `Config::load()?.provider_for(product, job)` gives
the provider's command and the rest of its table, and `Provider::spawn` starts `<command> serve`
with them. The product starts a provider and may share it (`Arc<Provider>`) between runs; eevee
never starts or stops one. `Config::setting(product, key)` reads other strings in a product's
table, such as the image a job uses. `Config::provider_command(name)` gives the command a job on
provider `name` runs it with, read the same way, or `None` when the config has no
`[providers.<name>]` table, so a product that runs a provider's other commands, such as `check`,
runs the program its jobs will.

```rust,no_run
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use eevee::once::run_once;
use eevee::spec::{
    Additions, Agent, CodexOptions, DEFAULT_SETUP_TIMEOUT, Level, Login, Placement, Profile,
    ProviderPlacement, RunSpec, Settings,
};
use eevee_sandbox::client::Provider;
use eevee_sandbox::config::Config;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `None`: the job runs on this machine.
    let Some(chosen) = Config::load()?.provider_for("example-product", "fix")? else {
        return Ok(());
    };
    let provider = Arc::new(Provider::spawn(&chosen.command, &chosen.options, &[])?);
    let spec = RunSpec {
        agent: Agent::Codex {
            model: None,
            options: CodexOptions {
                skip_git_repo_check: true,
                ..CodexOptions::default()
            },
        },
        profile: Profile {
            level: Level::Full,
            settings: Settings::None,
            folders: Vec::new(),
            network: true,
            web: false,
            effort: None,
            keep_session: false,
        },
        // Its contents are put in the environment; the CLI starts there.
        workdir: "/tmp/fix/work".into(),
        placement: Placement::Provider(ProviderPlacement {
            provider,
            image: "registry.example.com/agents:1".into(),
            labels: BTreeMap::from([
                ("product".into(), "example-product".into()),
                ("job".into(), "fix".into()),
            ]),
            cpu: "2".into(),
            memory: "4Gi".into(),
            // The tests the agent must make pass arrive read-only.
            read_only: vec![PathBuf::from("tests")],
            mounts: Vec::new(),
            outputs: Vec::new(),
            from_snapshot: None,
            environment: None,
            // Creating the environment (its image pull included), the login, the puts, and
            // any before commands get 10 minutes; `timeout` is the CLI's alone.
            setup_timeout: DEFAULT_SETUP_TIMEOUT,
            start_in: None,
            session: None,
            idle: None,
            secrets: Vec::new(),
        }),
        login: Login::Secret,
        additions: Additions {
            hosts: vec!["pypi.org".into()],
            ..Additions::default()
        },
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(1800),
        transcript_dir: "/tmp/fix/transcripts".into(),
        allow_full_locally: false,
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    };
    let cancel = AtomicBool::new(false);
    let outcome = run_once(&spec, "Make the tests in tests/ pass.", &cancel, None)?;
    println!("{}", outcome.answer);
    Ok(())
}
```

### Settings screens and installed providers

A product's settings screen changes the config with `config::Document`: `Document::load(path)`
(a missing file is empty), then `set_default`, `set_job`, and `set_setting` (`None` removes a
key) and `set_provider_command(name, &command)`, then `save(path)` (it takes `&mut self`). The
document makes the changes made since it was loaded or last saved to the file as it is then,
under a lock on its folder, so a change another product saved since this one loaded the file
stays. That goes for any file at `path`, not only the one it was loaded from: a document, even a
`Document::default()`, never replaces what a file holds. Only where no file is, such as when
moving a config, does it write its whole text. Two spellings of a path, such as one through a
linked folder, are the same file, even before its folder exists. Either way it writes a
temporary file of a new name in the same folder, touching nothing else there, and renames it
over the old one; the document then holds what was written. A
provider's command is a slice of words: one word is written as a string, several as an array,
the program and its leading arguments. Each setter returns an `Invalid` error, changing nothing,
for a value holding a control character (such as a line break or a tab), an empty command, an
empty or blank program or provider name, a provider named `local`, and a setting in `[providers]` or
`[default]`, which aren't a product's tables. Comments, blank lines, the order of keys,
and keys the screen doesn't know are written back as they were, and a value that changes keeps
the comment beside it. Clearing a key keeps the comment lines above it, on the key after it or,
after a table's last key, before what the file holds next; a product's table that clearing
empties is removed, unless it or the cleared key had a comment. `save` follows a link at `path`
and refuses one that leads to no file, rather than replace the link. It also refuses, writing
nothing, a file there it can't read or parse, which the user fixes or removes first, and anything
there that isn't a regular file, such as a FIFO, which it never opens.
`Document::provider_command(name)` reads a provider's command from the document, unsaved changes
included, exactly as `Config::provider_command` reads the file; `provider_options(name)`, the
options `initialize` gives it (its table without `command`, as JSON), and `provider_names()`,
the `[providers.<name>]` tables in the file's order, read likewise, on both.

Providers are installed each in a folder of its own, named after the provider, in
`~/.local/share/eevee` or the folder `$EEVEE_PROVIDERS_HOME` names
(`installed::providers_dir()`). `installed::list(dir)` reads each folder's `provider.json` and
leaves out folders whose names start with `.` (a staging folder), links to folders (an install
is a real folder), and any whose manifest doesn't fit `schema/provider-manifest-v1.json`, is named
`local`, or names a provider other than its folder; each `InstalledProvider` carries its command with the program as an absolute path.
`installed::read` reads one folder of any name, such as a staging folder before it is moved into
place, and says what is wrong with it. Downloading, checking, and unpacking an archive, and
refusing a provider that doesn't speak contract version 1, are the product's.

### The placement

`ProviderPlacement` says where and how the environment is made:

- `provider`: the started provider.
- `image`: a registry reference holding the CLI (see [Images](#images)).
- `labels`: labels the environment carries, so the product can find its environments again. eevee
  adds `job`, set to the CLI's name (`claude`, `codex`, `devin`, `cursor`), when the labels have
  none. Every label must fit the contract's rule: key and value use only letters, digits, `_`,
  and `-`, the value ends in a letter or digit, and the two together are at most 58 characters;
  `RunSpec::check` refuses one that doesn't. Give every run a label a sweep can find, such as the
  product's name (see [Cleanup](#cleanup)).
- `cpu` and `memory`: Kubernetes quantities, such as `"2"` and `"4Gi"`.
- `read_only`: paths in the workdir, relative to it, that arrive read-only (see
  [Levels on a provider](#levels-on-a-provider)).
- `mounts`: files and folders of this machine put at absolute paths in the environment, outside
  the workdir, such as inputs a prompt names by absolute path: `Mount { local, at, read_only }`.
  They go as one tar of at most 256 MiB, after the run's own files, in parts of at most 64 MiB
  (one put each) that one of eevee's steps joins and unpacks at `/` with the image's `cat` and
  `tar`, keeping each entry's mode, as a provider's put does: a folder's contents as the
  workdir's (links kept as links), and with `read_only` by the same modes as `read_only` inputs.
  256 MiB bounds what eevee holds in memory while the run sets up, and what a session puts again
  in each environment it resumes in; anything larger belongs in a snapshot.
  Folders above `at` that don't exist are made with the provider's default mode. `RunSpec::check`
  refuses an `at` that isn't a plain absolute path (no `..`), that is `/`, `/tmp`, or in a run's
  folder (`/tmp/eevee-run-…`); two mounts where one is at or under the other; and a `local` that
  is missing or isn't a file or a folder (a link to one is put as what it points to).
- `outputs`: absolute paths of files the CLI may write in the environment, whose contents come
  back redacted in `Outcome::outputs`, by path; one the CLI didn't write is absent. They are read
  like every output (see [What comes back](#what-comes-back)), so a link or a folder there fails
  the run. `RunSpec::check` refuses a path that isn't plain and absolute, that is in a run's
  folder, that a mount puts, or that is a folder above a mount. Devin's `answer_file` may be absolute on a provider too, with the
  same rules, and comes back the same way, as the run's answer.
- `from_snapshot`: a snapshot to create the environment from (see
  [Runs from a snapshot](#runs-from-a-snapshot)), or `None`.
- `environment`: an environment the product already made from `from_snapshot` and keeps, which
  the run uses instead of creating one, or `None` (see
  [Sharing one environment](#sharing-one-environment)).
- `start_in`: a folder in the snapshot the CLI starts in, or `None` for the run's own `work/`
  (see [Runs from a snapshot](#runs-from-a-snapshot)).
- `setup_timeout`: how long the run's setup may take before its CLI starts, usually
  `DEFAULT_SETUP_TIMEOUT` (10 minutes); see [Timeouts](#timeouts).
- `session`: `Some(SessionCarry { restore, save, outputs })` carries the CLI's session from run to run
  as an archive on this machine, or `None` (see [Session carry](#session-carry)).
- `secrets`: names of more provider secrets the environment gets besides the CLI's login, such
  as `GH_TOKEN` for an agent that pushes its branch, or none (see
  [Other secrets](#other-secrets)).

The spec takes `login: Login::Secret` and `settings: none`. The environment lives the
placement's `setup_timeout` plus the run's `timeout` plus 5 minutes, so one whose run lost track
of it still ends soon after the run would have. Before anything is created, eevee refuses a run:

- whose `setup_timeout` plus `timeout` plus 5 minutes is over the provider's longest lifetime
  (`max_lifetime_seconds`), or whose `setup_timeout` is zero;
- on a provider without a network allowlist, or, for every CLI but Devin (which reads its prompt
  from a file), one that can't give a command stdin;
- whose files are over the contract's 64 MiB for one `put` as a tar, which in practice means the
  workdir is too large, or whose mounts are over 256 MiB as a tar;
- that asks for `settings: user`: the user's settings exist only on this machine;
- that asks for `keep_session` or `resume` without `session`: the environment and any session in
  it are deleted when the run ends (see [Session carry](#session-carry));
- with `folders` outside the snapshot's folder (with `from_snapshot`) and every mount's `at`, or
  a `start_in` `RunSpec::check` refuses (see [Runs from a snapshot](#runs-from-a-snapshot));
- whose `additions.env` sets the CLI's login secret, or whose `additions.hosts` holds anything but
  plain host names;
- whose `secrets` name something that isn't a variable name, the CLI's login secret, a name
  twice, or a variable the run sets (`additions.env`, or eevee's own, such as `HOME` and the
  proxy's);
- of a custom ACP agent, which has no provider secret to sign in with;
- from a snapshot on a provider without snapshots, or with a socket bridge on one that can't give
  a command stdin, or whose `additions.sockets` `RunSpec::check` refuses (see
  [Socket bridges](#socket-bridges)).

Each attempt then creates the environment from the image, reaching only the CLI's hosts and the
spec's, with the CLI's login secret, the placement's other `secrets`, and the labels; writes Codex's or Devin's login from the
secret; puts the run's files at `/tmp/eevee-run-<random>`: the local workdir's contents as
`work/` (links kept as links, never followed), the run's folder (`run/`, holding the files the
command line names, such as Devin's prompt and Codex's schema), and a fresh home (`home/`);
starts the socket bridges, if any; runs the before commands, if any; starts the services, if
any; with a `start_in`, before commands, or services, checks the start folder; fails if the
socket bridges ended meanwhile; with services, checks the start folder again; runs the CLI in
`work/`, or in `start_in`; once it exited, runs the after commands, if any; reads its output
back through the redaction step, with its session when it carries one; cancels the services'
commands; and deletes the environment. A run that carries its session puts the restored
session's files in `home/` too, and its folder is `/tmp/eevee-run-session` in every run. The
CLI's environment there is its home (and Codex's `CODEX_HOME`), the proxy variables that make a
blocked host fail at once ([Hosts](#hosts)), the spec's `additions.env`, and what its command
line sets; the image's `PATH` and locale apply, and nothing
of this machine's environment is passed on.

### Runs from a snapshot

A product whose runs need more than the workdir, such as a repository's checkouts with their
dependencies installed, prepares it once in an environment of its own, made with `eevee-sandbox`
with `/workspace` (`eevee::spec::SNAPSHOT_FOLDER`) as its workdir, takes its `snapshot`, and
deletes it. Each run with `from_snapshot: Some(<snapshot id>)` is then created from it: the
provider restores the snapshot into `/workspace`, the new environment's workdir, so its files,
and every absolute path in them, are where the setup left them. A snapshot keeps only that
folder, so caches the setup fills (`GOMODCACHE`, `npm_config_cache`) must be in it too. The
product deletes the snapshot (`delete_snapshot`) when its runs are done.

By default the CLI still starts in the run's own `work/`, holding the local workdir's contents,
which is what eevee checks for project config that would loosen the run (see
[Levels on a provider](#levels-on-a-provider)); its prompt names the snapshot's files by their
paths under `/workspace`. `start_in: Some("/workspace/<folder>")` starts it, and the before
commands, in a folder of the snapshot instead, such as a checkout, so a level that writes, such
as `auto`, writes there, and `profile.folders` may name other folders of the snapshot, or a
mount's folder, such as one the run writes its findings to: Claude gets them as `--add-dir`,
Codex at `auto` as writable roots (`--add-dir`). So a run gets exactly the folders it needs.
`RunSpec::check` refuses a `start_in` that isn't a plain absolute path at or under `/workspace`
(no `..`), one without `from_snapshot`, and one for Devin at `none` or `read_only` or for
Cursor, which need an empty folder to start in; and folders outside the snapshot's folder and
every mount.

The snapshot's files aren't on this machine, so eevee's checks of the workdir can't see them.
Instead, just before the CLI's command and after the before commands, eevee checks the start
folder in the environment, reading only the check's exit code, and refuses the run
(`Kind::Refused`) when:

- the start folder is missing or isn't a folder, or it or a folder above it in `/workspace` is a
  link;
- the start folder or a folder above it, up to `/workspace`, holds project config the CLI loads
  at the run's level that would loosen the run, or a link on the way to it: Claude's
  `.claude/settings.json` and `.claude/settings.local.json` for a `run_once` at the levels with
  tools (its safe mode at `none` loads neither, and a session, `--setting-sources=`, loads no
  settings files, so a checkout that commits them can host one; a session with
  `extra_args_unchecked`, which could load them after all, is checked as a run), Codex's
  `.codex/config.toml`, a session's too, and Devin's `.devin/` below
  `full` (at the levels with tools its config imports no other tool's files, so a checkout's
  `.mcp.json` or `.claude/` doesn't stop it; at `full` its own `.devin/` loads, as "Levels on a
  provider" says);
- Devin's answer file, relative to the start folder or absolute under `/workspace`, is there
  already.

The product stays responsible for the rest of what the snapshot holds: the instructions the CLI
reads from it (`CLAUDE.md`, `AGENTS.md`), which steer the agent but don't loosen its
permissions, and what the `folders` hold.


### Sharing one environment

Each run from a snapshot restores it, which for a large snapshot takes most of a run's setup. A
product that runs several things in the same checkouts, such as an agent and its own test
commands, can restore it once: it makes the environment itself (from the snapshot, with the
placement's image and resources, `SNAPSHOT_FOLDER` as its workdir, an allowlist of the CLI's
hosts, `Cli::hosts`, and the spec's, and the CLI's login secret, `Cli::secret`, and the
placement's other `secrets`), names it in the placement's `environment`, keeping `from_snapshot`, and deletes it once its runs
end. The environment's network, secrets, image, and resources are those of the request it was
made with, not each run's, so make one per CLI and set of hosts. Every command there has all of
its secrets, but a run's redaction replaces only those the run names, so give each run there the
`secrets` the request was made with: a secret a run leaves out comes back in the clear wherever
its CLI prints it.

The run then uses that environment. eevee creates nothing and never retries in another
environment; a provider error before the CLI's command is retried in the same one, where what a
before command already did stays, so give such a run only before commands that can run twice.
Runs there take turns: two at once that name the same output or mount would take each other's
for their own.

When the run ends, where it would have deleted the environment, eevee removes:

- the run's folder, the login's file with it;
- the outputs and mounts the run made, the CLI's own outputs (Devin's answer file) too.

The run is refused when:

- an output or an answer file is already there outside the snapshot's folder, an earlier run's
  whose removal failed (inside it, such a leftover can't be told from the snapshot's own file,
  and comes back as the run's output);
- a mount would go over a file or folder already there;
- `RunSpec::check`: there is no `from_snapshot`, a session is carried (`session`), whose run
  folder is the same in every run and which pauses by deleting its environment, a mount is in
  the snapshot's folder, or there are `services`, which only an environment's delete stops
  (start them there before its runs).

A session without carry may use one too ([In the product's own
environment](#in-the-products-own-environment)).

What stays: everything else, the snapshot's folder included, which the runs share, so give each
its own copy of what it changes; and what a run's CLI left running, which can change the
snapshot's folder after a later run's start check, such as writing project config the check
would refuse. Share an environment only between runs the product trusts alike, such as the agent
and the test commands of one review of one pull request, never between runs on different users'
or repositories' behalf. The environment holds the CLI's login secret, which the provider gives
every command there as a variable: eevee's own commands run without it, and the product's own,
which may run a repository's code, should too (`env -u <the CLI's secret>`).

### Before commands

`RunSpec::before` holds shell commands a run on a provider runs before its CLI, such as one
installing what a repository's tests need (a service the CLI needs while it runs goes in
[services](#services)). Each runs as `sh -c <command>` in the run's
`work/`, in order, after the run's files are put and its socket bridges listen, with the CLI's
environment (its home, `additions.env`, and what its command line sets) minus the login's
variable. Nothing a command starts outlives it: it runs in a session of its own, and when it
ends eevee kills every process still in that session, such as one it left in the background,
before the next command or the check below runs, so nothing it started can change the workdir
after that check. A service the agent needs, such as a database, goes in `RunSpec::services`
instead; a process that leaves the session itself, as a daemon does with `setsid`, isn't
stopped, and the check can't vouch for what it does later. When a command left processes
running, the run goes on and sends an `Event::Status` saying that `before command 2 of 3`
left processes running, which were stopped. Their stdout and stderr go to a file in the run's folder, never streamed back. One
that exits non-zero fails the run with `Kind::Failed`, naming it, such as `before command 2 of 3
exited 3`, and quoting the last 4 KiB of their output, read back through the redaction like
every output; neither the commands after it nor the CLI run. When that output can't be read
back, as when the redaction refuses the file or the provider loses its answer, the error still
names the command and says why instead, and the run isn't retried. They count against the run's
`setup_timeout` and honour its cancel, and a provider's `no_response` or `quota` on one is
retried in a new environment, as on the other steps before the CLI starts (see [Retries](#retries)).

The before commands run after eevee checked the local workdir, and could leave there what it
refuses, such as a clone's `.codex/config.toml`. So after them, without a `start_in`, eevee
checks `work/` in the environment as it checks a start folder in the snapshot, up to the run's
folder: the CLI's project config, links, an answer file already there, and, for Devin at `none`
or `read_only` and for Cursor, that `work/` is still empty; it refuses the run
(`Kind::Refused`) otherwise. Devin at `none` imports the Claude, Cursor, OpenCode, and Zed files
too, so those count there.

On this machine, `RunSpec::check` refuses before commands: run them before `run_once` instead.

### Services

`RunSpec::services` holds shell commands that start what the agent needs for the whole run, such
as the database a repository's tests use:

```rust,no_run
# fn example(spec: &mut eevee::spec::RunSpec) {
spec.services = vec![
    r#"(postgres -D "$PGDATA" >/tmp/postgres.log 2>&1 &) && until pg_isready -q; do sleep 0.2; done"#
        .into(),
];
# }
```

Each runs after the before commands, in order, as `sh -c <command>` in the run's `work/` (or
`start_in`), with a before command's environment, minus the login's variable. A command starts
its service in the background and returns; eevee waits for it to return before the next, so a
command that waits until its service is ready, as above, makes the run wait too. Unlike a before
command's, what it leaves running is kept for the whole run: eevee keeps each service's command
running on the provider until the run ends, and the environment's delete stops it. Their output
goes to a file in the run's folder, never streamed back; one whose command exits non-zero fails
the run with `Kind::Failed`, naming it, such as `service 1 of 2 exited 3 before its command
returned`, and quoting the last 4 KiB of the services' output through the redaction. They count
against `setup_timeout`: one whose command hasn't returned by then ends the run as the setup's
timeout. On this machine, `RunSpec::check` refuses them.

The start check runs once every service's command has returned, and again just before the CLI's
command starts. That narrows, but can't close, what a service can do: it runs code the product
chose (for a review, the repository's own scripts) while the CLI runs, and could write project
config the CLI loads after either check. Put in `services` only what you accept that risk for.

On the fake provider, which runs on macOS, stopping a service kills only its command's process
group: a process that leaves the group, as a daemon does, runs on until it exits. A real
provider's delete ends everything in the environment.

### After commands

`RunSpec::after` holds shell commands a run on a provider runs once its CLI has exited, such as
one packing what the agent changed into a file the product reads back:

```rust,no_run
# use eevee::spec::{ProviderPlacement, RunSpec};
# fn example(spec: &mut RunSpec, placement: &mut ProviderPlacement) {
spec.after = vec!["git diff --binary >/tmp/changes.patch".into()];
placement.outputs = vec!["/tmp/changes.patch".into()];
# }
```

Each runs as a before command does: `sh -c <command>` in the folder the CLI started in (`work/`
or `start_in`), in order, with the CLI's environment minus the login's variable, in a session of
its own whose processes are all stopped when it ends, its stdout and stderr in a file in the
run's folder, never streamed back. They run before the CLI's output and the placement's
`outputs` are read back, so the files they write come back through the redaction like the CLI's
own. They share the run's `timeout` with the CLI's command and honour its cancel; a CLI that
timed out or was cancelled runs none, and after commands that run out of that time fail the
run with `Kind::Timeout` at `Stage::Readback`, saying so. One that exits non-zero fails the run
with `Kind::Failed` at `Stage::Readback`, naming it, such as `after command 2 of 3 exited 4`, and
quoting the last 4 KiB of their output through the redaction; the commands after it don't run,
and the run isn't retried, since the CLI has acted. On this machine, `RunSpec::check` refuses them: run them after
`run_once`.

### Session carry

`ProviderPlacement::session` lets a conversation go on one message per environment, with nothing
left on the provider between messages: each run saves the CLI's session to an archive on this
machine, and the next restores it and resumes.

```rust,no_run
# use std::path::PathBuf;
# use eevee::spec::{ProviderPlacement, RunSpec, SessionCarry};
# fn example(
#     spec: &mut RunSpec,
#     placement: &mut ProviderPlacement,
#     state: PathBuf,
#     session_id: String,
# ) {
placement.session = Some(SessionCarry {
    restore: Some(state.clone()), // None for the first message
    save: state.clone(),
    outputs: None, // a session's, below
});
spec.profile.keep_session = true;
spec.resume = Some(session_id); // the id the first run's Outcome::session_id gave
# }
```

Before the CLI starts, eevee reads `restore` here and puts its files in the run's home with the
run's other files; after the CLI and the after commands, the redaction step reads the CLI's
session files back whole, and eevee writes them to `save` as a new archive, a gzip tar replaced
whole (written beside it, then renamed), and names it in `Outcome::session_archive`. It does so
whenever the CLI exited and its session was read back whole, even when the run then fails (an
answer that doesn't fit its schema), as the CLI's own store would keep the turn. A run that timed
out, was cancelled, or whose after commands failed writes nothing, and the previous archive
stays. An archive that can't be written doesn't fail the run: it sends an `Event::Status` saying
why and that the session wasn't saved, and `Outcome::session_archive` is `None`.

The session files are the CLI's own, relative to the run's home (Codex's `CODEX_HOME`):

| CLI | Session paths | What resume finds there |
| --- | --- | --- |
| Claude | `.claude/projects` | `--resume <id>` finds `<id>.jsonl` in any project folder |
| Codex | `sessions` | `exec resume <id>` finds `<yyyy>/<mm>/<dd>/rollout-…-<id>.jsonl` |
| Devin | `.local/share/devin/cli/sessions.db`, its `-wal`, and `summaries` | `--resume=<id>` reads its session store, a SQLite database |
| Cursor | none: refused | `run_once` runs it only at `none`, which keeps no chat |

A session records the absolute paths of its home and working folder (Claude names its project
folder after the working folder; Codex's rollouts and Devin's store record it), so a run that
carries its session puts its files at `/tmp/eevee-run-session` rather than a random folder, in
every run: the next run's home and `work/` are where the last run's were. Give each run of a
conversation the same `start_in` too.

The login never goes in an archive. None of the session paths holds the login's file (Codex's
`auth.json`, Devin's `credentials.toml`), and a restore refuses (`Kind::Refused`, before anything
is created) an archive holding anything but folders and plain files under the CLI's session
paths: the login's path, a link, or a path with `..`. A session can't be redacted without
breaking it (a database, a JSON line), so the redaction reads it whole or not at all: a value it
would replace anywhere in it, in a file or a name, fails the run with `Kind::Unreadable` at
`Stage::Readback`, saying the session holds the login, and no archive is written. That also
fails a session that merely mentions a token-like value of the login, such as a host Devin's
login names. A link or anything but a plain file or folder in the session fails it the same
way, and so does a session the next run couldn't restore: one over 256 MiB as a tar, which the
redaction reads back whole and eevee holds in memory at each save and restore.

A save doesn't bring the session back as one command's output, which a provider may lose part of
when it is large (CoreWeave lost some of it in 3 of 8 saves of 64 to 128 MiB). The redaction
writes what it read, unchanged, into a file in a folder of eevee's under `/tmp` that only root
can open, through `gzip -1`, and prints the file's size and SHA-256. A file of at most 16 MiB
comes back in that same command, in base64, and the folder is removed there; a larger one comes
back in chunks of 16 MiB, each the output of a short command that prints those bytes of the file
in base64 with their own SHA-256, and then one more command removes the folder. A chunk whose
bytes don't match their hash, or whose command the provider answered `no_response` or `quota`, is
read again, up to 3 more times, after 1, 2, then 4 seconds; once all are in, they must match the
whole file's hash, else the run fails with `Kind::Unreadable` at `Stage::Readback`, saying the
session couldn't be read back whole, and no archive is written. Each command has its own minute.
Only that file is read this way, never a file the agent could write, and the redaction's refusals
are the same: a session holding the login stages nothing. The archive eevee writes is the same as
before, so a restore doesn't change. On CoreWeave this brings back about a third of the bytes a
single command did, as session files compress about 3 to 1 (measured on synthetic Claude
sessions of 64 to 250 MiB).

The next run puts
a restored session in parts of its own, after the run's files and mounts, each within the
contract's 64 MiB for one `put`, and one of eevee's steps joins and unpacks them in the run's
home with the image's `cat` and `tar`. A restored archive past that is refused, as is one
holding anything but the CLI's session paths (a file where the table names a file, a folder
where it names a folder) and what their folders hold.

`RunSpec::check` refuses session carry for Cursor, without `keep_session: true`, and with
`resume` but no `restore`.

To move a conversation between this machine and a provider, `eevee::archive::pack_session(cli,
home, session_id, save, runs_in)` packs one local session into such an archive, and
`eevee::archive::unpack_session(cli, archive, home, session_id, runs_in)` writes one session from
one back into a local home, `home` being `HOME` for Claude and Devin and `CODEX_HOME` for Codex.
`runs_in` (`eevee::archive::RunsIn`) says where the session runs next, since Claude keeps a
session in a project folder named after the folder it runs in (`.claude/projects/<name>`, every
character of the folder's path but ASCII letters and digits made `-`), and both put Claude's
files in that folder's project folder:

- `RunsIn::Provider { start_in }` for a provider run that carries it: the placement's
  `start_in`, or with `None` the carried run's own workdir, which eevee keeps the same in every
  run, so a product never needs to know that path. Pack with it to move a conversation there.
- `RunsIn::Local(workdir)` for a folder on this machine, such as the workdir of the session
  that resumes it here; Claude names its project folder after the folder's real path, which
  eevee resolves, so it must exist. Unpack with it to move a conversation back.
- `RunsIn::Same` keeps every path as it was.

A Claude session whose files are in more than one project folder moves only those of the
destination's project folder when that is one of them, and is refused otherwise, since eevee
can't tell which is the conversation. A move is refused too to a folder that isn't a plain
absolute path, or whose project folder name would pass 200 characters, which Claude cuts and
ends with a hash eevee doesn't make. Codex and Devin keep their sessions by id, so `runs_in`
moves none of their files.

Both take only that session's files: Claude's `<id>.jsonl` and `<id>/` in each project folder, and Codex's
rollout of that id; an unpack leaves the archive's other files out, as a provider run's agent
could have written anything in its home, such as a project's memory. Devin keeps every session
in one database, so packing one Devin session is refused, and so is unpacking into a home that
already has that database; Cursor's are refused too. An unpack makes the restore's checks,
follows no link below `home`, checks every path before it writes any, and replaces a session
file already there whole.

### Socket bridges

`Additions::sockets` lets the CLI reach Unix sockets of this machine from a provider's
environment, such as a local service a product runs for its agent: each `SocketBridge { env_path,
local_path }` makes `env_path` there a socket whose every connection becomes a new connection to
`local_path` here, carrying bytes both ways as they come. eevee runs a relay there, a `perl`
script using only core modules, as one long-running command whose stdin and stdout carry every
connection, in frames of at most 64 KiB (the protocol is in `src/provider/bridge.rs`'s docs). The
relay listens before the before commands and the CLI run; one that can't listen at an
`env_path` fails the run, naming it and the relay's exit code (127, `perl` not found, when the
image has no `perl`), and so does one that ends before the CLI starts, which then doesn't run.
`RunSpec::check` refuses an `env_path` where the relay's socket would stand in the way: at,
above, or under one of the placement's `outputs` or Devin's answer file, or at or above a
mount's `at`, or at something a folder mount puts.

- Each connection may have at most 256 KiB in flight each way that the other end hasn't written
  out yet, so one whose reader is slow holds up no other, and memory stays bounded. At most 32
  connections are open at once; one more is closed as it comes.
- A connection `local_path` refuses, as when nothing listens there, is closed at once in the
  environment. A `local_path` of any length works: one too long for a socket's address (about
  104 bytes on macOS) is reached through a short link in a folder of eevee's own in `/tmp`.
- When the CLI ends, the run is cancelled, or it times out, every connection here closes and the
  relay's command is cancelled; the environment's delete ends anything left.
- This machine connects only to the `local_path` the spec names: the environment names a bridge
  only by its place in `additions.sockets`.

The relay runs without the login's variable, and nothing of its own carries the login. Its output
isn't redacted, as every other output is, since it is a live byte stream to sockets rather than
output eevee keeps, and none of it reaches an event, a transcript, or an error: a frame that
breaks the protocol, such as an open of a connection id not above every earlier one's, ends
every bridge with an `Event::Status` saying only that. A run whose bridges ended before its CLI
did, for that or because the relay ended, lists every bridge's `env_path` in
`Outcome::bridges_failed`, so a product that needs its bridge can fail the run. What an agent
sends through a bridge arrives at `local_path` as it sent it, the login included if it sends
it, as Claude and Cursor keep their login's variable: treat it as untrusted input, as anything
else the agent may send to a host it can reach.

On this machine a bridge does nothing: the product points the variable its tools read at
`local_path` there, and at `env_path` on a provider. `RunSpec::check` refuses, on a provider, an
`env_path` that isn't a plain absolute path spelled plainly (no `//`, `/./`, or `/` at its
end), is over 108 bytes (Linux's limit for a socket's path), is or holds a run's folder
(`/tmp/eevee-run-…`), or appears twice or above or under another bridge's, and a `local_path`
that isn't absolute.

### Images

Environments come only from registry images; build and push them by hand. An image for a CLI
holds:

- the CLI on the image's `PATH` under its binary name: `claude`, `codex`, `devin`, or `agent`
  (Cursor);
- a POSIX `sh` whose `printf` is a builtin, and `mkdir`: the login step writes Codex's and Devin's
  login with them, so the secret never appears in a process's arguments;
- `perl` with its core modules `Fcntl` and `Errno`: the redaction step is a Perl script, and a run
  whose redaction can't run fails; Devin's `reject` hook runs the same `perl`, with `Cwd`;
- a writable `/tmp`, and whatever the provider itself needs (the CoreWeave provider unpacks puts
  with `tar` and stops commands through `setsid -w`; its README says more);
- for a run that restores a carried session, `cat` and `tar`, which unpack it;
- for a run that saves a carried session, `gzip`, `tee`, `sha256sum`, `base64`, `wc`, `cut`,
  `tail`, `head`, and `rm`, which bring it back in chunks: without them the save fails, saying
  so.

For runs (`run_once`), run the image's commands as a user other than root: root ignores the
modes that make read-only inputs read-only, and Claude Code refuses
`--dangerously-skip-permissions` (level `full`) as root.

For sessions, the image's user must be root instead, as eevee's steps switch the agent to a user
of its own (uid 10001; [Sessions on a provider](#sessions-on-a-provider)), and it needs `id` and
`chown`, and `setpriv` (util-linux, in Debian's base images) on its `PATH` or `perl`'s `POSIX` on
x86-64 or arm64. The CLI must be runnable by that user: installed where any user can read and
run it, not under a `/root` only root can enter. One image serves both when its runs don't need
read-only inputs to hold.

### Logins

On a provider each CLI signs in from a secret the provider holds. Add these to the provider's
secret store (for the CoreWeave provider, W&B user secrets of that name, belonging to the API key's user):

| CLI | Secret | Its value | How the CLI gets it |
| --- | --- | --- | --- |
| Claude | `CLAUDE_CODE_OAUTH_TOKEN` | a long-lived token, such as `claude setup-token` prints | Claude reads the variable |
| Codex | `CODEX_AUTH_JSON` | the text of an `auth.json` (see below) | written to `$CODEX_HOME/auth.json`, its refresh token emptied |
| Devin | `DEVIN_CREDS` | the text of Devin's `credentials.toml` | written to `$HOME/.local/share/devin/credentials.toml` |
| Cursor | `CURSOR_API_KEY` | a Cursor API key | Cursor reads the variable |

The secret's value never reaches eevee: the create request names the secret, the provider resolves
it and gives it to every command in the environment as the variable of the same name, and eevee's
own commands only name it. The login step is a short `sh` script that reads the variable by name,
writes the file readable only by its owner, prints nothing, and fails when the secret is unset or
empty; the run then fails naming the secret. A login the CLI refreshes during the run is refreshed
only in the environment and deleted with it; the provider's secret keeps the login it was given.

Codex's ChatGPT login is never refreshed there. OpenAI rotates its refresh token on each use and
refuses one already used (Codex's `refresh_token_reused`), so a Codex that refreshed in an
environment would spend the secret's refresh token and sign out the secret, and the machine its
`auth.json` was copied from, for every later run. Codex refreshes only when its access token is
refused or within 5 minutes of its end (a ChatGPT access token lasts 10 days from the login's last
refresh), at `auth.openai.com`, which Codex's hosts leave out; and the login step empties the
refresh token, so a run that adds that host can't refresh either. The environment's Codex runs on
the access token the secret holds, and once that has ended the run fails saying to sign in again.
Nothing comes back from the environment, and eevee never holds the login, so whoever sets the
secret keeps it current:

- Copy the machine's `~/.codex/auth.json` into the secret again after the machine's Codex
  refreshes it (its `last_refresh` moves, about every 10 days), before the access token's `exp`.
  Since the environment never uses the refresh token, the machine's own login is safe to copy.
- Empty its refresh token in the copy first, for example with
  `jq '.tokens.refresh_token = ""' ~/.codex/auth.json`: the environment then holds none at all,
  not even in the secret's variable, which a command an agent runs at level `full` could read
  from another process.
- Or give it an API-key login (`codex login --with-api-key` in a `CODEX_HOME` of its own), which
  neither expires nor rotates.

A secret whose `refresh_token` the step can't empty, such as one that isn't a string, fails the
run, naming the secret.

### Other secrets

A run or a session may need a secret besides its CLI's login, such as `GH_TOKEN` for an agent
that pushes its branch with `gh` or `git`. `ProviderPlacement::secrets` names them, and they
follow the login's rules:

- Their values never reach eevee. The create request names them with the login's, the provider
  resolves each from its secret store (for the CoreWeave provider, W&B user secrets of that name),
  and every command in the environment gets each as the variable of the same name. eevee's
  commands only name them; they are never in a command's arguments or variables, a file eevee
  puts, or a message.
- A name the provider can't resolve fails the create (`invalid`, naming it), so the run or the
  session fails with nothing left behind, rather than running without it.
- Before anything is created, eevee refuses a name that isn't a variable name, the CLI's own
  login secret, a name given twice, and one a variable of the run would set: one in
  `additions.env`, or one eevee sets for the CLI there (its home, Codex's `CODEX_HOME`, the dead
  proxy's, and its command line's).
- The redaction ([What comes back](#what-comes-back)) and a session's line redactor replace
  their values as they do the login's, in everything they read back: the CLI's output, a
  session's stream, the outputs, and the before, service, and after commands' logs, with the same
  limits (a value under 8 characters, or written in another form, passes). A carried session
  holding one fails its save, as one holding the login does. What streams back unredacted at
  level `none` can't hold one, as the CLI there runs no command to read it.

Unlike the login, the CLI keeps them at every level, as does every command there: the before
commands, the services, and the after commands run without only the login's variable. So the
agent can use one, and at a level with tools it can also read and send it anywhere its hosts
reach: name only secrets the agent may hold, and give them the least scope that does the job (a
token for one repository, say). In the product's own environment
([Sharing one environment](#sharing-one-environment)) the secrets are those of the request it
was made with, as its login is, and every command there has them whatever a run names; a run's
redaction replaces only those it names, so each run there names them all.

### Hosts

Each environment may reach only its CLI's hosts and the spec's `additions.hosts`, each a plain
host name such as `pypi.org` (no scheme, port, path, or wildcard; `RunSpec::check` refuses
another on a provider). A run on this machine has no allowlist and ignores them.

| CLI | Hosts |
| --- | --- |
| Claude | `api.anthropic.com` |
| Codex | `api.openai.com`, `chatgpt.com` |
| Devin | `api.devin.ai`, `app.devin.ai`, and the servers this machine's Devin login names |
| Cursor | `api2.cursor.sh`, `api2direct.cursor.sh` |

An enterprise account's Devin fails without the servers its login names, so eevee reads the Devin
login stored on this machine (`~/.local/share/devin/credentials.toml`) and adds each plain host
name its `api_server_url`, `devin_webapp_host`, or `devin_api_url` gives; no other key adds a
host. Without that file it adds none, and one that exists but can't be read fails the run. Keep
`DEVIN_CREDS` the same account's login as this machine's. The allowlist bounds every level, on top
of what the level and `network` allow; the CoreWeave provider allows HTTPS only.

The allowlist bounds connections, not DNS. On the CoreWeave provider, commands can make DNS
lookups in every network mode, `off` included, because CoreWeave can't snapshot an environment
whose DNS is denied (its README, "Other limits"). A lookup can carry data out: a command can encode
what it reads, such as its login secret's variable or the login file, in the names it looks up,
and a name server outside sees them. So an agent at `full`, or one a prompt in its inputs steers,
could leak the environment's secrets. Give a provider only logins you would accept losing and can
revoke, such as a token made for it alone.

A provider may drop a connection to a host the allowlist doesn't name rather than refuse it, as
CoreWeave's does, so a program that tries one waits for its own timeout. Devin, for one, tries to
download plugins as it starts and again as it exits, which took about 20 s before its first step and
36 s after its answer. So the CLI, its before and after commands, and its services run with
`HTTPS_PROXY`, `HTTP_PROXY`, `https_proxy`, and `http_proxy` set to `http://127.0.0.1:9`, where
nothing listens, and with `NO_PROXY` and `no_proxy` naming every host the environment allows, plus
`localhost`, `127.0.0.1`, `::1`, and `0.0.0.0`, which go direct: a blocked request then fails at
once, and a service on the environment's own addresses, such as a database's HTTP port or a dev
server that prints `0.0.0.0` as its address, still answers. A request to the environment's own host
name, which eevee doesn't know, goes to the dead proxy; use `localhost`. eevee's environments always
use an allowlist; an environment of the product's own (`ProviderPlacement::environment`) is taken to
allow the CLI's hosts and the spec's. A network of `off` would get only those addresses
direct, and an `open` one none of these, as nothing there is blocked. A product that sets any of
`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`, or `ALL_PROXY` (either case) in `additions.env` chose its
own proxy, and eevee sets none of them. Programs that ignore these variables, such as Node's own
`fetch`, still wait.

### What comes back

Codex and Devin read their login from the file the login step wrote, so at every level eevee runs
their CLI with the secret's variable unset (`sh -c 'unset "$1" && shift && exec "$@"' sh <secret>
<cli> …`, or the same `unset` in the wrapper below); Claude and Cursor read the variable itself,
so they keep it.

At level `none`, Claude's, Cursor's, and Devin's stdout and stderr stream back as the CLI prints
them, unredacted, and their events go out as they come. That is safe only because none of them
can run a command there: Claude has no tools (`--tools ""`), Cursor's permissions deny every tool,
and Devin's config denies every tool and its hook rejects any other call. It assumes eevee's own
flags are the only ones given: `extra_args_unchecked` could turn a CLI's tools back on, so a run
with any goes through the files and the redaction below, at every level.

Codex's sandboxed shell tool still runs commands at `none`, and a command could find the login
where unsetting the variable doesn't reach, such as `/proc/<pid>/environ` of the process that
started it, which holds the environment's secrets. So Codex at every level, and every CLI at the
levels with tools, runs with its stdout and stderr in files in the run's folder there, which come
back only once it has ended: a Codex run on a provider sends its events then, all at once, not as
they come. Anything the provider sends back on the CLI's command itself is dropped unread (an
agent with tools could write into the pipes of the program that runs commands there), and the
stderr transcript notes only how many bytes.

Every file the run reads back (that output, Codex's answer, Devin's answer file and session
export, and the placement's `outputs`) comes back only as the printed output of the redaction step, which eevee runs in the
environment after the CLI ends. eevee never `get`s a file: a file the agent could have touched
could be a link to the login, or be rewritten by something the agent left running. The redaction
opens each file once without following a link, requires a plain file, reads it once, and replaces
in memory, longest first, as written and as a JSON string escapes it, each of these that is at
least 8 characters long with `[redacted]`:

- the secret's whole value, and the whole text of the login file as it is when the CLI ends (in
  case the CLI refreshed it);
- the value of each `key = value` line in them whose key names a key, token, secret, or password;
- each quoted string value in them (not a JSON key) made only of letters, digits, and `._~+/=-`,
  which is how tokens look in Codex's JSON and Devin's TOML.

It is all or nothing: a missing file is reported missing, but a link, a folder, or a file it can't
read makes it print nothing, and the run fails saying why, never what, with `Kind::Unreadable` and
the CLI's exit status, so a product can tell it from a CLI that exited without a result. A
cancelled run reads nothing back; a run that timed out keeps its timeout when the redaction fails
too.

Each of those is also replaced with every `/` escaped as `\/`, as some JSON writers do. The
redaction reads at most 64 MiB of a file, the login file included, and at most 256 MiB of a
carried session, so what eevee holds stays bounded: a larger file fails the run, naming the file
and its size.

Its limits: a login written in another form (base64, URL-encoded, or split across lines) and
values under 8 characters pass through. Redaction keeps the login
out of what eevee keeps when an agent prints it by accident; it can't stop an agent at a level
with tools that sets out to disguise it. It also over-redacts: any token-like value in the login,
such as an account id, is replaced wherever it appears in the output. The redaction runs `perl`
from the image's `PATH`, so an agent at level `full` that puts its own `perl` ahead there can
print anything as the output; that reveals no more than the agent could already print disguised.
A login the CLI refreshed escapes it when the agent removes or replaces the login file before the
redaction reads it: only the secret's own value, which no longer holds the refreshed tokens, is
replaced then. Codex can't refresh its ChatGPT login there, since its refresh token is emptied.

### Sessions on a provider

`Session::start` with a provider placement runs a Devin, Claude, or Codex session in an
environment of its own, with the same API as on this machine: the environment is set up as a
run's is (create, login, files and mounts, socket bridges, before commands, services, start
checks, retried the same way), then the agent starts in the folder a run's CLI starts in, as one
command whose stdin stays open for the session's messages and answers:

- Devin: `devin --config <home>/.config/devin/config.json acp [--model=M]`, whose config is a
  run's at a level with tools, for the session's life.
- Codex: `codex app-server` with the settings it gets on this machine, for the session's life,
  in its own home (`CODEX_HOME`, holding the login file), its thread's `cwd` the folder it
  started in there. A shared app-server (`CodexServer`) runs only on this machine, so a product
  reads a session's models from the session there: `session.codex_models()` asks its own
  app-server, signed in with the session's login, and a turn's effort is checked against that
  list as on this machine. A paused carried session resumes for it, as for a turn, and its next
  turn's events start with the resume's statuses.
- Claude: a `claude` per turn, as on this machine (`--session-id`, then `--resume`), each in the
  session's one environment; once a turn has ended, every process of the agent's user there is
  stopped (below), so nothing Claude left running reaches the next turn. When that stop fails,
  or the provider doesn't answer it within a minute, the session starts no more turns, saying
  why. Claude's session needs
  `keep_session: true`, as each turn resumes the last; without session carry the session lives
  until the environment is deleted, and `Session::resume` is refused.

`Session::stop`, or dropping the session, closes the agent's stdin, cancels its command, and
deletes the environment, waiting for the delete; a delete the provider can't answer is noted in
the session's `events.jsonl` as an `Event::Status`. The environment lives the provider's longest
lifetime, as a session has no end eevee knows; sweep leftovers by their labels.

The agent can run commands, so its output can't come back as it prints it. Its stdout and its
stderr each pass, in the environment, through a line redactor (`REDACT_STREAM`) before they leave
it: each line goes out as soon as it ends, with the same values replaced as the redaction above,
read from the secret and from the login file again before each line, so a login the CLI refreshes
is replaced too. A line that was one JSON message still is: a value in a string becomes
`[redacted]` there, and when replacing as text would break the JSON (a value that was a number,
say), the redactor decodes the line and replaces each string, key, or number holding a value,
with Perl's core `JSON::PP`. A line over 16 MiB is never sent: the session ends, its error naming
only the cap, as it does when the redactor can't read the login file (a link, say). Devin runs
without the secret's variable, as in a run, and so does Codex; Claude reads it, as in a run; the
redactors keep it.

The agent runs as a user of its own, uid and gid 10001 with no other groups, and can't gain
privileges (`no_new_privs`, so `sudo` and other setuid programs don't work for it). Everything
of eevee's there (the login, the redactors, the socket bridges' relay, the before commands, and
the services) stays the image's user, which must be root. An agent running as the redactor's
user could write past it, into a pipe that leads to the command's output, such as
`/proc/<pid>/fd/1` of a process holding it; Linux doesn't let another user's process open
those, nor read another user's `/proc/<pid>/environ`. Just before the agent starts, eevee checks
that in the environment: as the agent's user, it must have only that user's ids and must fail
to open the check's own `/proc/<pid>/fd/1` for writing. Then it gives that user the run's folders
(its home and login file, the workdir), the snapshot's folder (`/workspace`), and the bridges'
sockets (`chown -R`, never following a link; about 5 s per 100,000 files on CoreWeave, which
`setup_timeout` must allow for). The mounts keep the owners and modes they were put with, so
the agent reads them as their modes let any user, and writes none of them: a mount at a folder
root's steps run programs from, such as `/usr/local/bin`, must not become the agent's. The switch
uses `setpriv` (util-linux) from the absolute folders of the agent's `PATH`, else Perl's `POSIX`
on x86-64 or arm64, through the `perl` that `PATH` names, found from `/`; the check runs with
that same `PATH`. A session is refused, before the agent starts and with its environment
deleted, when eevee's steps there aren't root, the switch fails, or the check finds the agent's
user could still write to eevee's processes. What this costs the agent: it can't install system
packages or write outside the folders it was given, `/tmp`, and what it creates; a service it
uses, such as a repository's database, runs as root, out of its reach.

A product that runs its own commands in an environment holding a login, such as a review tool
running the repository's tests beside its agent, can run them as a user of its own with
`eevee::user::as_user(id, unset, argv)` (the same switch, for any uid but root's and the agent's, which it refuses,
without the variables `unset` names, such as the login's, which the provider gives every
command), and
check first, from root, with `eevee::user::apart_check(id)`: as that user it must have only that
user's ids, and must fail to read the check's own `/proc/<pid>/environ` (which holds the
provider's secrets, as every command's does), any other user's process's, a file of root's and
one of the agent user's kept as eevee keeps a login file, and every file under eevee's runs'
homes (`/tmp/eevee-run-*/home`). `eevee::user::apart_refusal` says why from its exit code.
A product with several such users side by side, such as one per step of a review, checks each
with `eevee::user::apart_check_among(id, others)`, the rest as `others`: the user must also fail to
read a process's variables or a file of any of them. `eevee::user::stop_user(id)`, from root,
stops every process of one of them, such as what a step's commands left running once it ended.

The redactor's limits are the redaction's, plus one: a value split across two lines passes
through. And it keeps out a login the agent prints by accident, not one an agent at level `full`
sets out to send disguised.

A run (`run_once`) on a provider keeps its CLI as the image's user. Its output comes back only
through the redaction once the CLI has exited, so nothing it streams needs keeping apart; a
process it left running could still write into the redaction's output, as the CLI can put its
own `perl` first on `PATH`, which reveals no more than a disguised login does.

A provider that ends the agent's command itself, such as one that refuses it with `quota` or one
whose process dies, fails the session with its own error (`Kind::Sandbox`), not as the agent's
exit; it isn't retried, as the agent may have started.

`Session::finish` stops the session as `Session::stop` does and returns a `session::Finished`:
`bridges_failed` lists, as `Outcome::bridges_failed` does, the `env_path` of every socket bridge
once their relay had ended before the finish, and `outputs` is empty but in the product's own
environment (below).

#### In the product's own environment

A session without session carry may run in the product's own environment
(`ProviderPlacement::environment`, [Sharing one environment](#sharing-one-environment)), so a
step that needs its agent's tool calls live, such as a review's agent step, runs in the same
restore of the snapshot as the product's other steps. It is set up there as a run there is: no
environment is created, the run's folder is one of its own (`/tmp/eevee-run-<random>`), the login
is written, the files and mounts are put, the bridges start, the before commands run, the start
folder is checked, the agent's user is readied (giving it the snapshot's folder, which it owns
from then on), and its output streams back through the line redactor, as above. Services are
refused, as for a run there. It never pauses, since a pause deletes its environment: with
session carry it is refused.

`Session::finish` is how it ends: it stops the agent, stops every process of the agent's user
there (so sessions there take turns, as runs do), runs the spec's after commands as the agent's
user, within the spec's `timeout`, then reads the placement's `outputs` once, through the
redaction, as a run's (`REDACT_SCRIPT`, only the listed files, each a plain file or missing), into
`Finished::outputs` by path, a missing one absent. An after command that fails or runs out of
time, or a redaction that fails, makes `finish` return that error; the session has stopped all
the same. Then eevee removes the run's folder, the login's file with it, and the outputs the
session made, and leaves the environment to the product, never deleting it. `Session::stop`, or
dropping the session, ends it the same way but runs no after commands and reads nothing back, and
a `finish` after it is refused. An output already there outside the snapshot's folder refuses the
session, as it does a run.

```rust,no_run
# fn example(
#     spec: &mut eevee::spec::RunSpec,
#     placement: &mut eevee::spec::ProviderPlacement,
#     environment: String,
# ) -> Result<(), eevee::error::Error> {
placement.environment = Some(environment); // the product's own, made from the snapshot
placement.outputs = vec!["/out/findings.json".into()];
spec.after = vec!["./scripts/collect-findings > /out/findings.json".into()];
spec.placement = eevee::spec::Placement::Provider(placement.clone());
let session = eevee::session::Session::start(spec)?;
let turn = session.turn("Review the change.")?;
for event in turn.events() {
    // tool calls, live
#   let _ = event;
}
let finished = session.finish()?;
let findings = finished.outputs.get(std::path::Path::new("/out/findings.json"));
# let _ = findings;
# Ok(())
# }
```

#### Pausing and resuming

A session with session carry (`ProviderPlacement::session`, with `keep_session: true`) doesn't
hold its environment while nobody talks to it. Between turns, once it has sat
`ProviderPlacement::idle` (15 minutes by default), or once less than its turn `timeout` plus 5
minutes of its environment's lifetime is left, it pauses: eevee writes `paused: the environment
is deleted until the next message` to its `events.jsonl`, stops the agent, saves its session to
the carry's archive, as a run does, and deletes the environment. The next `Session::turn`
resumes it before the turn starts, which takes as long as a session's start: a new environment
with the archive restored, the agent opening the same session again (Devin's `session/load`,
Codex's `thread/resume`, Claude's `--resume`), the transcript going on in the same files. That
turn's events start with `resuming: starting the environment` and `resumed from the checkpoint
after turn <n>`.

After each turn eevee also saves the session while the agent runs (a checkpoint), so an
environment lost mid-turn, such as one whose provider died, fails only that turn, with the
provider's error; the next turn resumes from the last checkpoint, saying which, as does a turn
that finds its environment gone between turns or its agent exited. After an exit, the first turn
saves the session when the archive lacks a turn that ended in that environment with the agent
running on (a timed-out or interrupted one included), and when that save fails the environment stays and each
turn fails at once, saying to stop the session, so `Session::stop` can still save it. Until a save reaches the
carry's `save`, a resume restores the archive the session started from (`restore`). A session
lost before its first checkpoint, and not resumed from an archive, can't resume, and says so. An idle pause first saves the session
while the agent runs, unless the checkpoint after its last turn holds it already: when that fails, the session stays unpaused, saying why, and tries again
when next idle; a session with nothing to resume yet (no turn, no archive it started from) stays
too. Only an environment near its end pauses regardless. The carry's `save` must be in a folder
that exists when the session starts. `Session::stop` saves the session one last time, returning
the error (and writing it to the events) when that fails, and deletes the environment, so
`Session::resume` with the archive as the carry's `restore` goes on after a product restarts. A
turn's approvals and interrupts reach only a running agent: while the session is paused,
`Turn::respond` is refused, saying so. Two turns started at once resume the session once; the
second is refused as any turn is while another runs.

A carried session's after commands (`RunSpec::after`) run before each of its saves (each
checkpoint, pause, and stop), not once: in the folder the agent started in, as before commands
do (`sh -c`, the login's variable unset, in a session of their own whose processes are stopped
when it ends, their output in a file never streamed back), but as the agent's user, which also
opens that file, so nothing the agent left, such as a repository's config or hooks, or a link in
place of the file, runs or is followed as root, where it could reach the redactors. They share the session's turn `timeout`. Then the redaction reads the placement's
`outputs` with the session, and each goes into the folder `SessionCarry::outputs` names, under
its file name, replacing what was there; one the environment lacked is removed there. That lets
a product carry what the agent left outside its session across a pause, such as its edits to a
checkout: an after command packs them into an output, and a before command of the next
environment applies them from a mount of that folder, as each environment a session starts or
resumes in is given its mounts from this machine as they are then.

```rust,no_run
# use std::path::PathBuf;
# use eevee::spec::{Mount, ProviderPlacement, RunSpec, SessionCarry};
# fn example(
#     spec: &mut RunSpec,
#     placement: &mut ProviderPlacement,
#     state: PathBuf,
#     carried: PathBuf,
# ) {
spec.after = vec!["mkdir -p /tmp/changes && git diff --binary >/tmp/changes/edits.patch".into()];
placement.outputs = vec!["/tmp/changes/edits.patch".into()];
placement.session = Some(SessionCarry {
    restore: None,
    save: state.clone(),
    outputs: Some(carried.clone()), // a folder that exists; edits.patch goes there
});
placement.mounts.push(Mount { local: carried.clone(), at: "/carried".into(), read_only: true });
spec.before = vec!["[ ! -s /carried/edits.patch ] || git apply /carried/edits.patch".into()];
# }
```

An after command that exits non-zero, or runs out of time, fails that save, which then writes
nothing: a checkpoint says why in the session's events, an idle session stays unpaused, and a
stop returns the error. The outputs' file names must differ, in case too, since a folder that
ignores case (as macOS's do) holds `Notes.md` and `notes.md` as one file; and the folder must
exist.

Refused there for now: Cursor (whose session needs `settings: user`) and custom ACP agents;
`outputs` and after commands without session carry outside the product's own environment, and
outputs without `SessionCarry::outputs`; a carried session that doesn't keep its session; and, as for a run,
`settings: user`, `resume` without session carry, and `keep_session` without it but Claude's.

### Retries

A provider's `no_response` and `quota` errors on the steps before the CLI's command starts
(creating the environment, the login step, the puts, the socket bridges' relay, the before
commands, and a start of the CLI's command the provider took none of) are passing: the run tries again, up to
3 times, each time in a new environment, after 1, 2, then 4 seconds or the provider's
`retry_after_seconds`, whichever is longer; a wait over 10 minutes fails the run instead. Before
each retry the run sends `Event::Status` with text `retrying: <kind>: <cli> couldn't <step> on the
provider, before it started; attempt <n> of 4 in <s>s`. The failed attempt's events stay, in the
events file and on the channel, and the new attempt's follow; the raw stream and stderr
transcripts start again. Once the CLI's command has been started, a provider error, on it or on
the redaction after it, fails the run with `Kind::Sandbox(kind)` and no retry (but for the
commands that bring a saved session back, each read again on its own: see
[Session carry](#session-carry)): the CLI may
already have acted (pushed a branch, paid for its model), and after a `no_response` it may still
be running. Its environment is still deleted, and nothing comes back but through the redaction.
Nor is a run retried once its `Provider`'s connection has closed, as when the provider's process
exited: every later call would fail before reaching it, so the run fails at once with the error of
the step it failed at. Any other kind fails the run with `Kind::Sandbox(kind)`, except `command_timeout`, which is a
timeout. A login step or a redaction that fails on its own, rather than through a provider error,
fails the run at once.

### Timeouts

A run on a provider has two budgets. The placement's `setup_timeout` (`DEFAULT_SETUP_TIMEOUT`, 10
minutes) covers everything before the CLI's command, in every attempt but not the waits between
them: creating the environment (pulling its image included), the login step, the puts, starting
the socket bridges, the before commands, starting the services, and the start checks. The run's
`timeout` covers only the CLI's command, from when it starts, so a slow image pull or a slow
before command never eats into the agent's time. A run therefore ends by `setup_timeout` plus `timeout`, plus the waits between attempts,
and then only the redaction and the delete follow. A setup that runs out of its budget ends the
run as `Kind::Timeout` with `stage` `Stage::Setup`, saying the setup timed out and after how
long, before the CLI started (a CLI that runs past `timeout` is `Stage::Cli`); a retry with no
setup time left does the same instead of retrying. With a 10-minute
`setup_timeout`, a create that took 2 minutes before failing leaves its retry 8.

Creating the environment and each put stop at the setup's bound and at the run's cancel, rather
than at the provider's 10-minute deadlines for them. The login step stops at its own minute or the
setup's bound, whichever comes first, the second ending the run as a timeout; the redaction,
which brings the CLI's output back, has its own minute whatever is left of the CLI's timeout. At either bound, or a cancel,
eevee stops waiting at once, without the minute's grace a provider gets to stop the CLI's own
command. The CLI's prompt goes to its
stdin as the command runs, so a provider that stops reading its stdin holds off neither. A message
the provider had read part of when the run stopped waiting goes on out after it, and later calls on
that `Provider` wait for it, so other runs sharing a provider that only paused go on; a provider
that reads none of a message for 60 seconds loses its connection, and every call on it then fails
with `no_response` (`eevee_sandbox`'s client docs say more). Each request waiting behind such a
message, the CLI's and eevee's own steps' included, stops waiting at the run's cancel and at its
step's bound. A prompt the provider stopped reading that is still going out once the CLI has ended
leaves the output unread, since the redaction would wait behind it: the run ends as a timeout when
the CLI timed out, and as `Kind::Unreadable` otherwise.

### Cleanup

The environment is deleted when its run ends, on every path: an answer, an error, a timeout, a
cancel, and a panic (a drop guard deletes it). A provider that can't answer the delete, such as
one whose process died mid-run, leaves the environment until its lifetime ends, the placement's
`setup_timeout` plus the run's timeout plus 5 minutes, when the provider ends it; the run sends `Event::Status` with text `couldn't
delete environment <id>: <kind>` before its end. A delete the provider answers with `no_response`
or `quota` is retried as the steps before the CLI are: up to 3 times, after 1, 2, then 4 seconds
or the provider's `retry_after_seconds`, whichever is longer, but not after a wait over 10
minutes or once the provider's connection has closed; a retry's `not_found` counts as deleted. A
run its cancel or its timeout ended, or whose prompt the provider stopped reading, waits at most 5
seconds for the delete, as does one whose cancel or timeout comes while it waits for the delete,
or whose delete the provider asks to retry (5 seconds from then); the delete, with its retries, then goes on after the run, which says
`still deleting environment <id> after 5s; the delete goes on after the run`; whether that delete
succeeds isn't reported. A product sweeps such leftovers when it starts:
`Provider::list` with the labels it gives its runs, then `delete` for each. The CoreWeave
provider's `list` and `delete` commands do the same by hand.

A `create` the provider answers with `no_response` may still have made an environment that eevee
never learns the id of. A retry sends the same idempotency key, so a provider that made one hands
it back and it is deleted with the run; but when no retry follows (the retries ran out, the run
was cancelled, or its time was up), only the environment's lifetime and the product's sweep by
its labels end it. A `create` the run stopped waiting for, at its cancel or its timeout, goes on
in the background: once the provider answers with an id, eevee deletes that environment; one the
provider never answers, within `create`'s 10 minutes, is left to its lifetime and the sweep.

### Levels on a provider

A provider's environment holds only what eevee puts, so it is where the levels with tools belong:

- `none`, `read_only`, `auto`, and `full` all run there, with `settings: none`, and a session's
  `ask` too (Devin's accept-edits mode, whose permission requests come back as approval events
  for the user to answer, as on this machine); `settings: user` is refused, since the user's settings, rules, MCP servers, and plugins exist only on this
  machine. `full` needs no `allow_full_locally` there: Claude's
  `--dangerously-skip-permissions`, Codex's `--dangerously-bypass-approvals-and-sandbox` (with
  `network: true`), and Devin's dangerous mode. Cursor runs only level `none` there, as here.
- Two refusals that hold on this machine don't hold there, since the environment has none of the
  user's files: Devin's `settings: none` above level `none` (`read_only`, `ask`, `auto`, `full`), and Claude's `auto` with
  `settings: none`, which loads no MCP server (`--strict-mcp-config`).
- The workdir checks read the local workdir, whose contents are what eevee puts: Devin's own
  `.devin/` config below `full` and Claude's `.claude/settings.json` and
  `.claude/settings.local.json` are still refused where they would load (a Claude `run_once` at
  a level with tools; never a Claude session, which loads no settings files), and Devin's `none` and
  `read_only` still need an empty workdir.
- Devin at `full`, a `run_once` or a session, runs in a workdir or start folder holding the
  repository's own `.devin/`, which
  then loads: the refusal is there because a project's config could loosen a run, and at `full`
  Devin already runs every call but those the run's deny rules name, which a project's allow
  rules don't override. What loads is `.devin/config.json` and `config.local.json` (allow, ask,
  and deny rules, and hooks), `hooks.v1.json`, the MCP servers of `mcp_config.json` and
  `mcp_config.local.json`, and its rules and skills. Its hooks and stdio MCP servers start as
  commands in the environment, which the deny rules don't bind, as the repository's own scripts
  run at `full`. Other tools' files stay off even when the project's config turns their import on,
  since the run's `--config` turns it off. An MCP server that needs a host the allowlist
  ("Hosts") doesn't name can't connect: in an environment that reaches only the CLI's hosts,
  such as a review's, the repository's network MCP servers fail. Checked by hand on Devin
  3000.11.234 in dangerous mode with eevee's `--config` in an isolated home: a project hook ran,
  a project stdio MCP server that failed its start didn't stop the run, a project allow left a
  command the `--config` file denies denied, and `.mcp.json` didn't load even with the
  project's `read_config_from` turning Claude's import on; a network server that can't connect
  wasn't tried. A hook that never returns holds the run to its `timeout`. `config.local.json`
  and `mcp_config.local.json` are usually a person's own, untracked, and may hold an MCP
  server's token: a product that puts a person's checkout, rather than a clean clone, leaves
  them out.
- Devin imports other tools' config from its workdir by default (`.mcp.json`,
  `.claude/settings.json`, `.cursor/mcp.json`, `opencode.json`, `.zed/settings.json`), which could
  start MCP servers or hooks. On a provider its config turns those imports off
  (`read_config_from`), with those tools' rules and skills; `AGENTS.md` and plain skill folders
  still load.
- Read-only inputs (`read_only`) arrive with their files' write bits off and their folders 0555,
  by the modes in the put's tar. Each must be a plain relative path, through no link, to a file, a
  folder, or a link in the workdir. Modes are a guard, not a wall: a command running as root
  ignores them, and the files' owner, usually the agent's user, can `chmod` them back. A listed
  file's folder stays writable, so the file can be removed or replaced; list the folder to keep
  it. A listed link is locked only as a link: what it points to keeps its own mode.

## Events

A running agent reports what it does as `events-v1` events, the same for every CLI and for both
`run_once` and sessions: turn started; messages the agent was given during the run, such as a
sub-agent's task (`user_message`; the run's own prompt isn't repeated); message chunks and final
messages; thinking; model and token information per message; tool steps (kind, title, status,
details, files changed, and the call as the CLI made it); approval requests (with the
operation, scope, and structured particulars the CLI gives) and questions for the user, each
question with the id an answer by question names; status; usage and cost; how many tokens the context holds and the model's window, when the CLI says (`context_size`: Claude at each turn's end, Codex after each model call, ACP agents at each `usage_update`, else from the prompt's usage); compaction (with the CLI's ids for it); sub-agents (with the item that
reported each and its status as the CLI names it) and their events; and turn ended (completed,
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

## Environments (eevee-env)

`eevee-env` (`crates/eevee-env`, lib `eevee_env`) reads the **environment file** that says how a
repository's environments on a provider are made, makes its setup secrets on the product's
machine, and turns its built-in setup steps into the script the setup environment runs. It
blocks, like the rest of eevee, and holds nothing about any registry, company, or repository:
everything specific lives in the user's own environment files.

### The file

```json
{
  "image": "registry.example.com/example-org/tools:1",
  "setup": {"steps": [
    {"uses": "bun", "token": "NPM_TOKEN"},
    {"uses": "go", "where": ["services/api", "tools"]},
    {"run": "make generate"}
  ]},
  "setup_secrets": [
    "READ_TOKEN",
    {"name": "NPM_TOKEN", "from": "keychain", "service": "example-registry", "account": "read",
     "fix": "add it with: security add-generic-password -s example-registry -a read -w"}
  ],
  "setup_network": {"mode": "allow", "hosts": ["registry.npmjs.org", "proxy.golang.org"]},
  "start": "[ -x /workspace/.db/start ] && /workspace/.db/start",
  "teardown": "/workspace/.db/stop",
  "work_network": {"mode": "off"},
  "resources": {"cpu": "8", "memory": "16Gi"},
  "work_resources": {"cpu": "16", "memory": "32Gi"},
  "store": {"lockfiles": ["bun.lock", "services/*/go.sum"], "keep": 2,
            "invalidate": ["db/migrations/**"], "archive": [".cache", "web/node_modules"],
            "prune": true}
}
```

| Key | Meaning |
| --- | --- |
| `image` | The registry reference every environment starts from. The only key required. |
| `setup` | A shell command, or `{"steps": [...]}` (below). It runs once in the **setup environment**, which alone holds `setup_secrets` and reaches `setup_network`; the product then snapshots it. |
| `setup_secrets` | The setup's secrets, each a variable of its name: the name of one the provider holds, or an object saying where the product finds the value (below). |
| `setup_network`, `work_network` | `{"mode": "off"}` (the default), `{"mode": "open"}`, or `{"mode": "allow", "hosts": [...]}`. **Work environments**, made from the setup's snapshot, reach only the hosts `work_network` lists besides what the product adds, so it can't be `open`. |
| `start`, `teardown` | Commands run in each work environment before the work, and in each environment just before the product deletes it. |
| `resources`, `work_resources` | CPUs and memory as Kubernetes quantities: each environment's (8 CPUs and 16 GiB by default), and the environment a product's work steps share (16 CPUs and 32 GiB, or `resources`' where that is more). |
| `store` | How the repository's dependency stores are made: a snapshot of the default branch after `store.setup` (the file's `setup` when left out) ran there, rebuilt when a file `lockfiles` matches changes, `keep` (2) of them kept; a change to a file `invalidate` matches rules a store out as a hit; `archive` names folders under the workdir kept together as one compressed archive, unpacked into memory when there is room (not a build cache such as Cargo's `target`: see [Preparing an environment](#preparing-an-environment)); `prune` drops what no work runs from them. |

`EnvironmentFile::read` refuses a key it doesn't know and says what each key must be. A product
that shipped files before this crate, under its own names for the work environments' keys, reads
them with a `Format` naming those keys, so its users' files parse unchanged; the same `Format`
says which folders its own layout keeps out of a store's archives. The keys are the product's
names, not the crate's: an extension type would have had to let unknown keys through, and a
misspelled key would then be dropped instead of refused.

```rust
use eevee_env::{Changes, Context, EnvironmentFile, Format, Minter};

# fn example(path: &std::path::Path, changed: Vec<String>) -> Result<(), eevee_env::Error> {
let format = Format {
    work_network: "job_network",
    work_resources: "job_resources",
    archive_allowed: |folder| folder != "repo/.git",
};
let file = EnvironmentFile::read(path, &format)?;
// The values live in memory; a failure says why and how to mend it, never the value.
let minting = Minter::default().mint(&file.setup_secrets);
for failure in &minting.failures {
    eprintln!("{failure}");
}
let context = Context::new("repo", "/workspace")?
    .changes(Changes::Files(changed))
    .secrets(file.secret_names())
    .settings_file("/workspace/.setup-env")?;
if let Some(setup) = &file.setup {
    let script = setup.script(&context);
    // Run `script` in the setup environment with `minting.minted.lines()` as the secrets,
    // and pass its output through `minting.minted.hide` before showing it to anyone.
    # let _ = script;
}
# Ok(())
# }
```

### Setup secrets

Each object entry names the variable (`name`), where its value comes from (`from`), and optionally
how to mend a source that fails (`fix`). The product makes each value before each setup, in
memory, within a minute; a source that fails is left out and reported, so the setup runs without
it. A value is one line of at least 8 characters, so the product can replace it wherever it shows
up in the setup's output.

| `from` | Keys | The value |
| --- | --- | --- |
| `command` | `command`: an argv, run without a shell; `json_field`: optional, a dotted path | The command's output, trimmed, or the string at `json_field` of its JSON output. `{"name", "command", "fix"}` with no `from` is this source. |
| `keychain` | `service`, `account` | The macOS Keychain's generic password with that service and account. |
| `env` | `variable` | A variable of the product's own environment. |
| `file` | `path`: absolute or under `~/` | The file's content, trimmed. Refused unless its owner is the user running the product and no one else may read or write it (mode 0600 or 0400). |

A command's or Keychain item's own login is the user's: sign in with the registry's tool once on
the product's machine, and each setup mints a fresh, short-lived token from it. Recipes, with
`example` names to replace with your own:

- **JFrog Artifactory**, with the JFrog CLI signed in (`jf c add`): `jf atc` prints a new access
  token as JSON.

  ```json
  {"name": "NPM_TOKEN", "from": "command", "command": ["jf", "atc", "--expiry", "3600"],
   "json_field": "access_token", "fix": "sign in with jf c add, then check jf atc"}
  ```

  The project's `.npmrc` names the registry (`@example:registry=https://example.jfrog.io/artifactory/api/npm/npm/`),
  and `setup_network` lists `example.jfrog.io` and any host Artifactory redirects downloads to.
- **GitHub Packages**: `gh auth token` prints the GitHub CLI's token, which can do whatever your
  login can; a fine-grained token with only `read:packages`, kept in the Keychain, is narrower.

  ```json
  {"name": "NODE_AUTH_TOKEN", "from": "command", "command": ["gh", "auth", "token"],
   "fix": "sign in with gh auth login"}
  {"name": "NODE_AUTH_TOKEN", "from": "keychain", "service": "github-packages", "account": "read"}
  ```

  With `@example-org:registry=https://npm.pkg.github.com` in the project's `.npmrc` and
  `npm.pkg.github.com` in `setup_network`.
- **AWS CodeArtifact**, with the AWS CLI signed in:

  ```json
  {"name": "NPM_TOKEN", "from": "command",
   "command": ["aws", "codeartifact", "get-authorization-token", "--domain", "example-domain",
               "--domain-owner", "111122223333", "--duration-seconds", "3600"],
   "json_field": "authorizationToken", "fix": "sign in with aws sso login"}
  ```
- **Google Artifact Registry**, with gcloud signed in: `["gcloud", "auth", "print-access-token"]`.
  npm takes it as the registry's token; uv and pip take it as the password of user
  `oauth2accesstoken`, so name the secret `UV_INDEX_EXAMPLE_PASSWORD` and put the user in the
  index URL (`https://oauth2accesstoken@us-west1-python.pkg.dev/example-project/example-repo/simple/`).
- **Azure Artifacts**, with the Azure CLI signed in: an Entra token for Azure DevOps,

  ```json
  {"name": "UV_INDEX_EXAMPLE_PASSWORD", "from": "command",
   "command": ["az", "account", "get-access-token", "--resource", "499b84ac-1321-427f-aa17-267ca6975798"],
   "json_field": "accessToken", "fix": "sign in with az login"}
  ```

  as the password of the feed's index, `https://example@pkgs.dev.azure.com/example-org/_packaging/example-feed/pypi/simple/`.
- **npm**, a read-only token from npmjs.com kept in the Keychain or a 0600 file:

  ```json
  {"name": "NPM_TOKEN", "from": "keychain", "service": "npmjs", "account": "read-only"}
  {"name": "NPM_TOKEN", "from": "file", "path": "~/.config/example/npm-token"}
  ```

### Setup steps

`setup` may be `{"steps": [...]}`, each step `{"uses": ...}` or `{"run": "<bash>"}`:

```json
{"steps": [
  {"uses": "bun", "token": "NPM_TOKEN"},
  {"uses": "pnpm", "where": "all", "timeout": 600},
  {"uses": "go", "where": ["services/api", "tools"]},
  {"uses": "uv"},
  {"uses": "cargo", "where": ["."]},
  {"run": "make generate && echo 'Generated code is in place.'"}
]}
```

| `uses` | A project is a folder holding | Install |
| --- | --- | --- |
| `npm` | `package-lock.json` or `npm-shrinkwrap.json` | `npm ci --no-audit --no-fund --prefer-offline` |
| `pnpm` | `pnpm-lock.yaml` | `pnpm install --frozen-lockfile --prefer-offline` |
| `yarn` | `yarn.lock` | Yarn 1: `yarn install --frozen-lockfile --prefer-offline --non-interactive`; later: `yarn install --immutable` |
| `bun` | `bun.lock` or `bun.lockb` | `bun install --frozen-lockfile` |
| `go` | `go.mod` | `go mod download` |
| `uv` | `uv.lock` | `uv sync --frozen` |
| `pip` | `requirements.txt` | `pip install -r requirements.txt` into the project's `.venv` |
| `cargo` | `Cargo.lock` | `cargo fetch --locked` |

- `where` picks the projects. `"changed"`, the default, takes the nearest project at or above each
  changed file, once each; a store build, which has no changes, takes every one. `"all"` takes
  every project in the checkout outside the folders that hold none of the repository's own
  (`eevee_env::skipped_folder`): `.git`, `node_modules`, `.venv`, `target`, and `vendor`, and test
  fixtures, test data, and examples (a name with `fixture` in it, `testdata`, `test-data`,
  `test_data`, `example`, `examples`, `sample`, or `samples`, in any case), whose lockfiles are
  samples; `"changed"` takes no project under one either, a changed file there counting as one in
  the folder above it. A list names folders relative to the checkout (`"."` is its root).
- Each install has a time limit, `timeout` seconds (900 by default), and prints one line, such as
  `setup: bun in web: installed in 12 s`, or that it failed, ran out of time, or was skipped (no
  lockfile, the image lacks the tool, its token is missing). Its own output goes to standard error.
  A failed install doesn't stop the setup, so the work still runs, without that project's
  dependencies.
- Every install is idempotent on top of installed dependencies, so a setup run on an older store
  fetches only what changed.
- Caches go under the root's `.cache` (`BUN_INSTALL_CACHE_DIR`, `GOMODCACHE`, `UV_CACHE_DIR` and
  `UV_PYTHON_INSTALL_DIR`, `CARGO_HOME`, `npm_config_cache`, and so on), so the snapshot keeps
  them; archive `.cache` in a store.
- The script writes the caches' locations to the product's settings file as it starts, and what
  later steps need to run offline only once every step ran, so a tool that reads the file during
  the setup, as an image's wrapper may, doesn't install offline from caches still empty; both as
  `NAME=value` lines a shell can source and Go reads as a `GOENV` file: the cache locations,
  `GOPROXY=file://<root>/.cache/go-mod/cache/download` with `GOSUMDB=off`, `UV_OFFLINE=1`,
  `CARGO_NET_OFFLINE=true`, and the package managers' prefer-offline settings.
- `token` names a setup secret. The install sees that secret alone of the setup's secrets, and is
  skipped when it is missing. npm, pnpm, Yarn 1, and bun get it as the `_authToken` of each
  registry the project's `.npmrc` names, or of the default registry when it names none, through a
  temporary user config that refers to the variable (`${NPM_TOKEN}`) and holds no value; Yarn 2
  and later as `YARN_NPM_AUTH_TOKEN`. go, uv, pip, and cargo read it under its own name, so name
  the secret after the variable the tool reads: `UV_INDEX_<NAME>_PASSWORD`,
  `CARGO_REGISTRIES_<NAME>_TOKEN`, or `GOPROXY` holding the proxy's URL with its credentials.
- A `run` step runs its bash where the setup runs, with every setup secret, and its standard
  output passes through; one that fails stops the setup with its exit code.
- `Tool::for_lockfile` names the tool a lockfile's project takes, and `Tool::hosts` the public
  registry hosts its install reaches, for `setup_network`: a starter file for a repository lists
  these from its lockfiles (`eevee_env::starter`, below). A private registry, and any host it
  redirects downloads to, goes in the list too.

A string `setup` runs unchanged. A steps script writes its bash to a temporary file and runs
it, and it lists each changed folder once, so for a large change it is long: a product runs it
from a file or on standard input, as `prepare::SETUP_RUN` does, never as one argument (`sh -c`),
which Linux caps at 128 KiB. `crates/eevee-env/tests/steps.rs` runs the scripts with stand-in
tools; `tests/live_tools.rs`, ignored by default since it reaches package registries, runs them in
a container with the real tools and then builds each project with no network.

### Dependency stores

A **store** is a provider snapshot of a repository's default branch with its dependencies
installed, which work on the repository starts from instead of running its own setup.
`shared::build(runner, index, repo, git, branch, build)` builds one through the product's
[runner](#running-environments): a setup environment of the file's image gets the default branch's
newest commit checked out from a shallow repository (`Git::shallow`, `Layout::first_checkout`),
runs `store.setup` (the file's `setup` when left out, with `Changes::Everything`, so `changed`
steps install every project, and the build's variable set to 1), prunes and archives
`store.archive`, and is measured, snapshotted, and recorded in the index. Never build one from a
change's code: everything started from the store would run what the change installed.

`eevee_env::stores` keeps the rest:

- `Index::new(path)` is the index, a JSON file at a path the product picks, so products on one
  machine can share it; every change holds an exclusive `flock` on its folder, waiting at most
  `INDEX_WAIT` (30 s) for another change to let go of it. It is a local file
  because not every provider can list snapshots by label. An index file it can't read, as one cut
  short or of another format, is an error to every call, never read as an index with no stores,
  which would make every repository's build due: a lookup misses saying so, and a sync builds
  nothing. An entry it can't read as a store is left out of every read and kept as written by
  every change; `eevee-env store status` and `store sync` print a line naming each
  (`Index::unread`), since eviction never deletes its snapshot.
- `Git::new(clone)` runs git in the product's clone, each command within `limit` (`GIT_LIMIT` unless
  set) and stopped once `stop_when` says to, without `GIT_DIR`, `GIT_WORK_TREE`, or a prompt, and
  without the variables `without(names)` names, such as secrets the product's process holds, which
  neither git nor a credential helper or hook it runs then sees; it keeps every variable not
  named, such as `GH_TOKEN` for a credential helper. It reads a clone, blob-less or not: `branch`
  gives the default branch's head with its lockfiles' blob IDs, none under a skipped folder (above) that the
  lockfile glob doesn't name, so a glob such as `**/uv.lock` takes no fixture's or example's lockfile
  and a change to one neither makes a store due nor rules one out; `Index::sync` says whether a store
  of it is due and why, and `recipe_key` names the recipe (the image, the store's setup, the lockfile globs, and
  the archives), so a changed recipe builds again.
- `Index::lookup(target, git, head, base, pack_most)` says where work on a change starts: a
  **hit** when, for each file the change touches and each lockfile name, the lockfile of that name
  nearest above the file is the same at the head as in the store, and no file `invalidate` matches
  differs in the projects the change touches; then the pack of the objects the head and base hold
  that the store's commit lacks, at most `pack_most` bytes. A **near miss** when a store of the
  recipe exists but none fits: the work's setup runs on top of the newest, so installs fetch only
  the difference, in an environment of its own (`Stores::prepare`); the store itself is never
  written. With no store of the recipe yet, as after the recipe changed or while its build fails,
  a near miss starts from the newest store of an earlier recipe of the same image, which eviction keeps until one of the
  recipe is recorded. A **miss** otherwise, saying why. The caller records a store it takes as
  used (`shared::Stores::find` does).
- `Index::sync(target, branch, last, now, retry_after)` says whether to build: a store fits, the
  same state's last build failed less than `retry_after` ago, or a build is due and why. The
  product records each build (`LastBuild`) and decides when and in which process to build.
- `choose(stores, policies, spared, budget, now)` picks what eviction deletes: past each
  repository's `keep`, least recently used first, then past a size budget across repositories,
  never a store in use or used within `spared.recent` seconds, nor a repository's last good store
  (`last_good`): its newest of the recipe now, or, while none of it is recorded, its newest of an
  older recipe, so a changed recipe whose build fails leaves the repository the store it had.
  `evict` runs it and then deletes the product's other snapshots (`Kept`, such as ones its work
  keeps for later) while the total is over budget; `make_room` frees about a snapshot's size when
  a provider answers `quota`, sparing what eviction spares (`Spared::spares` and `last_good`). Both ask the product to delete each (`Doomed`), since it owns the
  provider and the records.

### Stores on a machine

`eevee_env::shared::Stores` owns a machine's stores for every product on it, and the
`eevee-env` command runs them. Products don't build or evict: they find stores, use them, and say
what they keep.

| What | Where |
| --- | --- |
| The index | `<state>/stores/index.json`; `<state>` is `$EEVEE_STATE`, else `$XDG_STATE_HOME/eevee`, else `~/.local/state/eevee` |
| A repository's environment file | `environments/<owner>/<name>.json` beside eevee's `config.toml` (or the file `$EEVEE_CONFIG` names), one per repository, shared by every product |
| A repository's last build's record, lock, and logs | `<state>/stores/repos/<owner>/<name>/` |
| eevee's clone of a repository | `<state>/stores/repos/<owner>/<name>/clone`, or `<owner>/<name>` in the folder `[stores] clones` names |
| What each product uses and keeps | `<state>/stores/usage/<product>.json` |
| What eviction asks each product to delete | `<state>/stores/requests/<product>.json` |

eevee's config says where stores are built, how much they and the products' kept snapshots may
take together, where eevee clones each repository from, and, optionally, where it keeps the
clones:

```toml
[stores]
build = "coreweave"
budget_gb = 50
remote = "https://github.com/{repo}.git"
clones = "/var/cache/eevee-clones"   # an absolute path; leave it out to keep clones in <state>
```

A clone only holds what eevee can fetch again, so a machine that backs up or snapshots `<state>`
can keep the clones elsewhere with `clones`, such as a cache folder, while build records, locks,
and logs stay in `<state>`. eevee clones a repository again whenever its clone is missing, so
the folder may be emptied at any time no build or sync is running.

The commands:

- `eevee-env store sync [--quiet]`, which a product or a timer runs, such as every 15 minutes:
  for each repository whose file names a `store`, reads the default branch on the remote through
  eevee's clone and starts a build in a session of its own when one is due, one per repository at
  a time; a failed build waits 6 hours before the same state builds again. Then it evicts.
- `eevee-env env init <owner/name> [--image <reference>]` writes the repository's starter
  environment file (below) from the lockfiles on its default branch's newest commit, through
  eevee's clone of it, naming the image, or a placeholder to replace without `--image`. It never
  writes over a file there, and writes none for a branch with no lockfile a step installs from.
- `eevee-env store build [--force] <owner/name>` builds now in this process; `rebuild [--force]`
  starts that in a session of its own; `evict` evicts only; `status [--json]` lists each
  repository's stores and last build. A build that finds another build of the repository
  running, such as a sync's, builds nothing: it waits for that build to end, up to 70 minutes,
  and says the store it built, which the index then holds, or why it failed, without building
  again; when a signal stopped that build, it builds one itself.
- A build holds off after a failure on its own, as a sync does: when the repository's last build,
  from the same environment file, failed less than 6 hours ago, `store build` and `store rebuild`
  build nothing. They say that failure, when it was, and when the file builds again, on standard
  error starting with `eevee-env: held off: `, and exit 3, where any other failure exits 1. A
  product that runs `store build` for a store its work needs can call it on every turn: a build
  that keeps failing runs once per 6 hours, across restarts, since the hold reads the build's
  record in `<state>`. A changed environment file builds at once. A build that failed before it read the default branch, such as when git couldn't reach
  the remote, holds nothing off. `--force` builds anyway, for a fix the file doesn't hold, such as
  a secret's value. In Rust, `Stores::build(repo, AfterFailure::HoldOff)` returns
  `Err(NotBuilt::HeldOff(held))`, whose fields say the failed run, its error, when it ended, and
  `retry_at`; `AfterFailure::Build` is `--force`, and `Stores::held(repo)` says whether the next
  build would be held off. A sync's builds are forced, since the sync applied its own rule.
- A stop is no failure. `SIGINT`, `SIGTERM`, or `SIGHUP` stops a build, as a product does when the
  work waiting on it is stopped: it deletes what it made, says so on standard error starting with
  `eevee-env: stopped: `, and exits 4. Its record says `"stopped": true` with no `ok`, so neither
  a build nor a sync holds off after it, `status` shows it as stopped, and a build that waited for
  it builds a store itself. In Rust, `Stores::build` returns `Err(NotBuilt::Stopped(what))`.

A build checks the default branch out at `/workspace/head`, runs the store's setup there with
`EEVEE_STORE=1`, its steps' settings in `/workspace/.eevee-setup-env`, and keeps `store.archive`
in `/workspace/.eevee-store`; the index records those two names with the store. Its environments
carry the labels `product=eevee-env`, `job=store`, the repository, and the run, and a build first
deletes what an earlier build of the repository left. A product that ships eevee-env as a library
runs the same commands with `eevee_env::cli::run(args, stores, me)`, where `me` is its own
command line for them, which a sync starts builds with. A product whose process holds secrets
that git mustn't see, such as a server's tokens, names them with `Stores::git_without(names)`:
every git command the stores run, their clones, syncs, `env init`, and builds, runs without them,
as with `Git::without` (above). A sync starts each build as `me`, a process of its own whose
`Stores` must name them again.

Eviction keeps `store.keep` stores per repository and the budget across them, never one in use or
used in the last 10 minutes, a repository's last good store, or the stores of a repository whose
file can't be read now; a repository with no file or no `store` loses its stores. While still over
budget, it asks the products to delete the snapshots they keep, least recently used first.

**A product** uses these calls (`eevee_env::from_store`), with a product name of lowercase letters, digits, and `-`:

- `Stores::environment(repo, format)` reads the repository's file. Every key is common to all
  products; what a product needs besides, such as another work network or where it puts a second
  checkout, stays in the product.
- `Stores::find(product, target, git, head, base, pack_most)` gives a hit, a near miss, or a miss
  for its work, from its own clone, and records the store as used by it.
- `from_store::open_from(runner, FromStore { store, pack, head, second }, work, deadline, what)` opens
  a work sandbox from a hit with the runner: the head checked out at `/workspace/head`, where the
  store's dependencies are, and, with `second`, a commit checked out as a worktree in a folder the
  product names. `checkout_from` gives the same puts and checkout for a product's own `Open`.
- `from_store::session_from(FromStore { .. }, folder, part)` places an eevee session on a store, for a
  product whose work is a session, which pauses, so it can't run in an environment the runner
  opened. It gives a `SessionPlacement { snapshot, mounts, before }` for the session's
  `ProviderPlacement::from_snapshot`, `mounts`, and `RunSpec::before`: it writes the pack in
  `folder`, a folder of the product's own, as files `part-0000`, … of at most `part` bytes
  (`runner::PUT_PART`), replacing any earlier ones; the session mounts the folder at
  `/workspace/.eevee-store-pack`; and its before command, which runs as root from any folder, joins
  the parts and checks the head, and the second commit, out over the store's checkout, as
  `checkout_from`'s does. Keep the folder until the session ends: each environment a session
  resumes in starts again from the store's snapshot, gets its mounts again from this machine, and
  runs the before command again, which checks the same commits out over the same files. The
  agent's work since is the product's to carry ("Pausing and resuming"). eevee puts a session's
  mounts in parts, up to 256 MiB together, so a hit's pack, which the lookup's `pack_most` bounds,
  reaches a session this way when `pack_most` is up to that; a near miss is topped up first
  (below).
- `Stores::prepare(product, runner, TopUp { from, base, git, key, lifetime, deadline, mint,
  noted, logged })` tops up a near miss for the product's work, as Wooper's reviews do, with the
  product's runner (its provider, the repository's file, the root `/workspace`, and its hooks,
  which label and record the setup environment). A setup environment of its own, from the
  store's snapshot, gets the pack in parts, checks the change out over the store's checkout,
  unpacks the store's archives, and runs the file's `setup`, its `changed` steps installing the
  projects of the files that differ from `base` to the head, with the setup's secrets minted just
  before (as a build's are), its settings in the store's settings file, and `EEVEE_STORE_COMMIT`
  set to the store's commit; then it archives the store's folders again, fails when a file holds
  a setup secret's value, and measures and snapshots it. The store is held meanwhile and never
  written: the setup environment is a copy, and its snapshot is never recorded as a store. The
  snapshot (`Topped`) is the product's: work opens from it with `Topped::checkout`, which only
  unpacks the archives, a session with `Topped::session`; the product reports it as kept
  (`Topped::kept`) and deletes it when done, or when eviction asks. `from_store::top_up` does the same
  without the hold.
- `Stores::hold(product, snapshot)` and `release` keep a store from eviction while this process
  uses it; a hold ends with the process.
- `Stores::report(product, Report { in_use, kept })` says what its work uses now, which counts for
  an hour, and the snapshots of its own it keeps on providers, which count against the budget.
  `Stores::requests(product)` lists those eviction asked it to delete; the product deletes those
  it no longer needs, since only it knows.
- `Stores::make_room(provider, needed, report, delete_kept)` frees room at once when the
  provider has none for a snapshot: stores eviction wouldn't spare (as their owner) and then the
  product's own kept snapshots, which `delete_kept` deletes.

**Permissions.** Only the user who owns `<state>/stores` writes the index, builds, and evicts:
its first sync or build makes the folder, and `Index::change` refuses any other user, naming the
owner. A product's report or use before then is refused rather than make the folder, so a product
that runs first, as another user, can't become its owner; once the folder is there, the owner's
own product may make the rest. Every user reads the index (mode 0644, folders 0755), so a product running as another
user finds stores and opens work from them. It writes only its own `usage/<product>.json`:
`usage/` is mode 1777, like `/tmp`, so any user's product can add its file and none can replace
another's, and the owner reads each only when it is a plain file, without following a link or
waiting on a FIFO. A report can only keep stores from
eviction or count snapshots against the budget, so a false one makes eviction keep more or delete
sooner, nothing else. To allow fewer writers, make `usage/` before the first sync with the mode
and group you pick, such as 1770 and a group of the products' users. `requests/` is the owner's;
every user reads it.

### Starter environment files

`eevee_env::starter` writes a repository's first environment file for the user to check, from
the files on its default branch: `starter(files, image, repo, writer)` gives a `Starter` (the
file's JSON as written, the `EnvironmentFile` products read, and the ecosystems found), and
`Starter::write_new(path)` writes it, never over a file there. `files_at(git, commit)` lists a
commit's files from a clone, a blob-less one too, and `default_branch_files(git)` those of the
default branch as the clone last fetched it.

- Each ecosystem whose lockfiles it finds (`Tool::for_lockfile`), outside the skipped folders,
  gets a step (`{"uses": "<tool>"}`, installing the projects a change touches), and its public
  registry hosts in `setup_network`.
- The store takes a lockfile glob of each name found (`**/go.sum` for Go), keeps `.cache` and each
  JavaScript project's `node_modules` and Python project's `.venv` as archives, pruned, and keeps 2.
- `work_network` is off. A branch with no such lockfile gets a file with only the image.
- The image is the caller's: a product passes its default image, or `IMAGE_PLACEHOLDER` for the
  user to replace.
- The `generated` key holds a note naming who wrote the file and what to check, and one saying a
  private registry's host and token are for the user to add, which no lockfile shows. Products
  read the file without it (`read_environment`'s `generated` says it was there) and, while it is
  there, say the file is unchecked, such as when its setup fails; deleting it says the user
  checked the file.

`eevee-env env init <owner/name>` runs these on eevee's clone (above).

### Preparing an environment

`eevee_env::prepare` holds what a product runs in its environments, in the root folder its
snapshots keep:

- `SETUP_RUN` runs a setup (`Setup::script`) with its secrets and prints its output with each
  secret's value replaced by `[setup secret NAME]`, saying its newest line as it runs
  (`SETUP_LINE`). Run it as `setup_argv(seconds, root, provider_secrets)` with `setup_input(minted,
  script)` on standard input: the secrets the product made, an empty line, then the script. The
  script never goes on a command line, where a steps script for a large change could pass Linux's
  128 KiB limit on one argument.
- `SECRETS_LEFT` lists the files under the root holding a secret's value, which a snapshot would
  give everything started from it; refuse to snapshot then.
- `Layout::new(archives, checkout, worktree, tag)` names where a store's archives and checkouts
  are. `PRUNE` and `Layout::archive` drop what no work runs from the `store.archive` folders and
  keep them as one tar, since a provider restores a snapshot file by file; `Layout::checkout`
  checks a change out over the store's checkout from the pack and unpacks the archives into
  memory when there is room; `Layout::rearchive` archives them again after a near miss's setup
  (`Stores::prepare`).

**The archives' format.** A provider such as CoreWeave stores a snapshot at full size, so the
archive is compressed: zstd at level 3 with a 128 MiB window (`zstd -3 --long=27`) when the image
has `zstd`, else gzip, as `<archives>/deps.tar.zst` or `.tar.gz`, beside `deps.path`, the folders
it holds, and `deps.kib`, their size, the room a checkout needs in memory. A checkout streams the
archive through its decompressor into `tar`, with no copy, and fails, naming the archives, when
the archive is damaged (the decompressor checks its checksum after `tar` has every file) or the
image lacks `zstd`. The folders share one tar so a file hardlinked into two of them, as pnpm links
its store's files into `node_modules`, is stored and unpacked once.

Measured on CoreWeave in an environment from a Rust repository's store (4 CPUs), with the
`wooper-review-oss:2` image, which has gzip but no `zstd` CLI (libzstd measured through a small
program):

| Archived | Plain | zstd -3 --long | gzip -6 | Unpack into memory (plain, zstd, gzip) |
| --- | --- | --- | --- | --- |
| `.cargo`, `.npm`, `node_modules` (3,651 files) | 248 MB | 86 MB | 94 MB | 0.07 s, 0.19 s, 0.97 s |

zstd compresses about 8% smaller than gzip and decompresses 5 to 7 times faster (1.2 s against
8 s for 2.2 GB), so add `zstd` to an image whose stores are large.

Don't archive a build cache such as Cargo's `target`. In that store, `head/target` held 2.2 GB in
7,126 files after the test executables were deleted; zstd took it to 442 MB, but unpacking it on
the environment's disk took 22 to 28 s, plain, zstd, or gzip alike, the disk being the limit,
while the snapshot restored all of its 7.9 GB, environment start included, in 38 s. Unpacked into
memory, where it took 1.7 s, it takes the memory a build then fills, and a session's agent, which
runs as a user of its own, can't write to it (`/dev/shm` isn't the snapshot's folder, which the
agent is given). Delete what work rebuilds instead, such as test executables.

Run these commands with the network's dead proxy (`Network::dead_proxy` in `eevee-sandbox`), so a
request to a host the network doesn't allow, such as a registry's redirect to a host the list
lacks, fails at once instead of hanging until the tool's own timeout.

### Running environments

`eevee_env::runner::Runner` runs a repository's environments on a provider, for any product:
`Runner::new(provider, name, file, root, hooks)`.

- `prepare(Prepare)` makes a snapshot: it creates the setup environment from the image or from a
  snapshot (a store's, to top up a near miss), puts the product's bytes in parts of at most 64 MiB
  (`Put`), runs its checkout (`Checkout`), reads the image's `PATH`, runs the setup with the
  secrets the product mints just before it, runs its after commands (archives), checks no secret is
  left, measures, and snapshots; then the teardown and the delete, however it ended. A create the
  provider answers `no_response` is tried again with the same idempotency key.
- `ask(request, what, deadline)` starts creating a sandbox early, before the product knows it will
  use it; `open(Open, asked)` takes it or creates one (`work_request` builds the request from the
  file's `work_network` and `work_resources`), then runs the product's checkout and the file's
  `start` command side by side, the start held running (`Sandbox::held`) so what it starts, such
  as a database, lasts as long as the sandbox. One that doesn't ready is deleted, and a checkout
  that fails ends the start command at once rather than waiting for its end.
- `env(id, what)` gives the commands of an environment already open: `run`, `printed`,
  `put_parts`, `start_held`. `teardown`, `delete`, and `sweep(labels)` end them.

The product says what is its own through `Hooks`: `labels(role)` for each environment (`Setup` or
`Work`); `created` and `deleted`, to record each environment for a cleanup after a crash;
`snapshotted`, before the setup environment goes; `stopped`, which cancels what runs at once;
`make_room`, when the provider has no room for a snapshot; `tore_down`; and `say`, `began`, and
`took` for its log and timings. Failures come back as `Failure` (stopped, out of time, the
provider's, a command's exit, secrets left), which the product words.

Design: the runner holds no product concept. A review tool's setup and shared review sandbox,
and a chat product's task sandbox, use the same calls: the task's sandbox opens from a store hit
(`open` with the checkout of the task's branch), a near miss (`Stores::prepare`, the runner's
`prepare` from the store's snapshot, then `open` with `Topped::checkout`), or a full setup (`prepare` from the image); several runs share it through its id
(`env`, or eevee's `ProviderPlacement::environment`); a task paused and resumed reopens one from
its saved snapshot with `open`, or keeps using the id it recorded; its labels and cleanup are its
hooks'. Where the product keeps its records, and when it stops, stay its own.

## What products keep

eevee owns the adapters, logins and the check that a CLI is signed in, isolation profiles and
how each maps onto each CLI, where a run happens, sessions, transcripts, and the stand-in CLIs
tests run. Each product keeps:

- its prompts, and what a job means;
- its storage: run folders, databases, queues;
- its interface;
- which profile each job uses;
- its own tools, passed to a run as additions: variables, and MCP servers (which ACP, Claude,
  and Codex sessions start, Codex's in each thread's config; `run_once` refuses them for now).
  Real codex-cli 0.162.1 lists a thread-config server's tools and, at `ask` (`untrusted`), asks
  before each call to it or to a server of the user's config through
  `mcpServer/elicitation/request`, which comes as an approval (operation `MCP tool call`); with
  the server's `default_tools_approval_mode = "approve"`
  (`CodexOptions::approved_mcp_servers`) it calls them without asking. An MCP server's own
  elicitation, a form asking for input or a link to open, is declined with a status event;
- any conversation runtime of its own (queues, context budget, compaction, handoff), which calls
  eevee underneath, and any bridge into an async runtime.

## Build and test

From the repository root:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

The tests run stand-in CLIs, never a real CLI or a real login, and provider runs on the fake
provider, never a real provider or secret. A product's tests get the same stand-ins from the
`eevee` crate's feature `fake`: `eevee::fake::stand_ins(folder)` writes them, and
`StandIns::install(bin, python)` puts `claude`, `codex`, `devin`, and `agent` on a `bin/` folder,
each answering `--version` at eevee's last tested version. `cargo test --doc -p eevee` checks
this README's examples and any in the crate docs.

From `providers/coreweave`:

```bash
npm ci
npx vitest run
npx tsc --noEmit
```
