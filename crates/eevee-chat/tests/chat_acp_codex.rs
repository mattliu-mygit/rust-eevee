//! The host against stand-in Devin and Cursor (eevee's `acp-agent`, as `devin` and as `agent`)
//! and Codex (`codex-app-server`), as `chat_claude.rs` runs it against Claude: a message gets
//! the agent's answer and the next continues the agent's session, on the same Devin unless
//! the chat's plan closes its session once its turn ends, once idle, or on a stop
//! (`Plan::keep`, `Plan::close_on_stop`); messages sent while a turn runs queue, a stop holds them, and a steer runs next, or on Codex goes into the running
//! turn; the agent's approvals and questions wait for the answer the user confirmed; and the
//! agent calls the product's tools.

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{
    Chats, NOT_CONFIRMED, WAIT, World, item, needs_you, notes, option, queue, queued, said,
};
use eevee::spec::{Agent, CodexOptions, CursorOptions, DevinOptions, Level, Settings};
use eevee_chat::choice::Choice;
use eevee_chat::choices::Ai;
use eevee_chat::deny::Places;
use eevee_chat::format::{Chat, ContextTokens, Item, Status, Tokens};
use eevee_chat::store::{Reply, Steer, Store};
use eevee_chat::tools::{CHAT_VAR, ToolServer};
use eevee_chat::{ChatId, Closed, Keep, Kind, actions};
use eevee_os::agent::AGENT_VAR;
use eevee_os::spawn::Spawn;
use serde_json::{Value, json};

/// The tool call every test's agent makes, and what it says the tool answered.
const GREET: &str = r#"mcp chat greet {"name": "Ada"}"#;
const GREETED: &str =
    "The tool said: Hello, Ada, from the chat's tool, which the chat's agent started.";

impl World {
    /// The host's chats of `agent` at `ask`, with the tool server `chat`, the reads, and, when
    /// `deny`, the deny list.
    fn of(&self, agent: Agent, deny: bool) -> Chats {
        let state = self.root.join("state");
        let chats = self.config(1, move |_, base| {
            Ok(base.spec(agent.clone(), Level::Ask, Settings::User))
        });
        chats.planning(move |_, plan| {
            plan.tools = vec![ToolServer {
                name: "chat".into(),
                command: vec![
                    env!("CARGO_BIN_EXE_chat-tools").into(),
                    state.display().to_string(),
                ],
            }];
            plan.reads = true;
            plan.deny = deny.then(|| Places {
                plugin_state: state.clone(),
                writable: Vec::new(),
            });
        })
    }

    fn devin(&self) -> Chats {
        let agent = Agent::Devin {
            model: Some("devin-model".into()),
            options: DevinOptions::default(),
        };
        self.of(agent, true)
    }

    /// Cursor takes no deny rules from eevee, so its chats run without the deny list.
    fn cursor(&self) -> Chats {
        let agent = Agent::Cursor {
            model: Some("cursor-model".into()),
            options: CursorOptions::default(),
        };
        self.of(agent, false)
    }

    fn codex(&self) -> Chats {
        let agent = Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        };
        self.of(agent, true)
    }

    /// Sends `text` and waits until the chat's turn for it runs, as it waits for the user,
    /// streams, or holds.
    #[track_caller]
    fn running(&self, chat: &ChatId, text: &str, until: impl Fn(&Chat) -> bool) {
        actions::send(&self.store, chat, text).unwrap();
        self.wait(chat, |read| read.status == Status::Running && until(read));
    }

    /// The MCP calls the stand-ins logged: each call's tools listed, and the tool's text.
    fn mcp_calls(&self) -> Vec<(Value, Value)> {
        (self.logged("mcp").into_iter())
            .map(|e| {
                (
                    e["tools"].clone(),
                    e["called"]["result"]["content"][0]["text"].clone(),
                )
            })
            .collect()
    }
}

/// The `n`th turn's items of `chat`, from its user's item on.
fn turn(chat: &Chat, n: usize) -> Vec<(&'static str, String, String)> {
    let said = said(chat);
    let starts: Vec<usize> = (said.iter().enumerate())
        .filter(|(at, (kind, ..))| *kind == "user" && (*at == 0 || said[at - 1].0 == "ended"))
        .map(|(at, _)| at)
        .collect();
    let end = starts.get(n).copied().unwrap_or(said.len());
    said[starts[n - 1]..end].to_vec()
}

#[test]
fn devin_answers_continues_its_session_and_calls_the_products_tools() {
    let world = World::new("chat-devin");
    let config = world.devin();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "Hello?", ""),
                // Two messages, a tool call apart.
                item("assistant", "Hello world.", "streaming false"),
                item("step", "Read notes.txt", "Completed"),
                item("assistant", "Done.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
        actions::send(&world.store, &chat, GREET).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(
            turn(&read, 2),
            [
                item("user", GREET, ""),
                item("step", "mcp__chat__greet", "Completed"),
                item("assistant", GREETED, "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
    // One Devin kept the session, at `ask`'s mode, and started the server with the chat's id.
    assert_eq!(world.argvs().len(), 1, "{:?}", world.argvs());
    // Its environment, which its commands get, as the tool server did, marks the chat's agent.
    assert_eq!(
        world.logged("started")[0]["env"][AGENT_VAR],
        chat.to_string()
    );
    let new = &world.logged("new")[0]["params"];
    assert_eq!(
        new["mcpServers"],
        json!([{"name": "chat", "command": env!("CARGO_BIN_EXE_chat-tools"),
                "args": [world.root.join("state").display().to_string()],
                "env": [{"name": CHAT_VAR, "value": chat.to_string()}]}])
    );
    assert_eq!(world.logged("prompt")[0]["mode"], "accept-edits");
    assert_eq!(world.mcp_calls()[0].0, json!(["greet", "propose"]));

    // Its config allows the tools and the reads, and rejects the deny list through a hook whose
    // command, which Devin shows when it rejects a call, names a file beside the config.
    let argv = &world.argvs()[0];
    let file = &argv[argv.iter().position(|a| a == "--config").unwrap() + 1];
    let config: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let allowed = config["permissions"]["allow"].as_array().unwrap();
    for rule in ["mcp__chat__*", "Exec(du)"] {
        assert!(allowed.contains(&json!(rule)), "no {rule} in {allowed:?}");
    }
    let hook = Path::new(file).with_file_name("devin-reject.pl");
    let command = config["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert_eq!(command, format!("exec perl '{}'", hook.display()));
    // Run as Devin runs a hook, it rejects `sudo`, naming the rule.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(world.root.join("work"))
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn_locked()
        .unwrap();
    let call = json!({"tool_name": "exec", "tool_input": {"command": "sudo ls"}});
    use std::io::Write;
    (child.stdin.take().unwrap())
        .write_all(call.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        (out.status.code(), String::from_utf8(out.stderr).unwrap()),
        (
            Some(2),
            "The command `sudo ls` is not allowed in this run: Exec(sudo). Skip it and \
             continue.\n"
                .into()
        )
    );
}

/// The pid of the `n`th Devin the stand-ins started, and whether it still runs.
fn devin_runs(world: &World, n: usize) -> bool {
    let pid = world.logged("started")[n]["pid"].as_i64().unwrap() as libc::pid_t;
    // SAFETY: signal 0 only asks whether the process is there.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits until `chat` has no claim.
#[track_caller]
fn unclaimed(world: &World, chat: &ChatId) {
    let since = Instant::now();
    while world.store.read(chat).unwrap().head.claim.is_some() {
        assert!(since.elapsed() < WAIT, "still claimed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn devin_keeps_its_session_as_its_plan_says_and_the_next_message_resumes_it() {
    let idle = Duration::from_millis(500);
    for keep in [
        Keep::WhileHostRuns,
        Keep::UntilTurnEnds,
        Keep::UntilIdle(idle),
    ] {
        let world = World::new("chat-devin-keep");
        let config = world.devin().planning(move |_, plan| plan.keep = keep);
        let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
        let claimed = || world.store.read(&chat).unwrap().head.claim.is_some();
        world.with_host(&config, || {
            actions::send(&world.store, &chat, "Hello?").unwrap();
            world.ended(&chat, 1);
            let ended = Instant::now();
            match keep {
                Keep::WhileHostRuns => {
                    // Some polls on, the idle chat still holds its session.
                    std::thread::sleep(Duration::from_millis(100));
                    assert!(claimed() && devin_runs(&world, 0), "Devin stopped");
                }
                Keep::UntilTurnEnds => {
                    // The session stops before the claim goes.
                    unclaimed(&world, &chat);
                    assert!(!devin_runs(&world, 0), "Devin still runs");
                }
                Keep::UntilIdle(idle) => {
                    unclaimed(&world, &chat);
                    assert!(
                        ended.elapsed() >= idle,
                        "closed after {:?}",
                        ended.elapsed()
                    );
                    assert!(!devin_runs(&world, 0), "Devin still runs");
                }
            }
            actions::send(&world.store, &chat, "Again").unwrap();
            let read = world.ended(&chat, 2);
            assert_eq!(turn(&read, 2).last(), Some(&item("ended", "Completed", "")));
            if keep == Keep::UntilTurnEnds {
                // A turn the user stopped closes it as stopped.
                unclaimed(&world, &chat);
                world.running(&chat, "slow", |_| world.logged("prompt").len() == 3);
                actions::stop(&world.store, &chat).unwrap();
                world.ended(&chat, 3);
                unclaimed(&world, &chat);
            }
        });
        let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
        let closes: Vec<Closed> = config.closes().into_iter().map(|(_, why)| why).collect();
        match keep {
            Keep::WhileHostRuns => {
                assert_eq!(world.argvs().len(), 1, "{:?}", world.argvs());
                assert!(world.logged("load").is_empty());
                assert_eq!(closes, [Closed::HostStopped]);
            }
            Keep::UntilTurnEnds => {
                // Each message's Devin loaded the first one's session.
                assert_eq!(world.argvs().len(), 3, "{:?}", world.argvs());
                assert_eq!(world.logged("load")[0]["params"]["sessionId"], session);
                assert_eq!(
                    closes,
                    [Closed::TurnEnded, Closed::TurnEnded, Closed::Stopped]
                );
            }
            Keep::UntilIdle(_) => {
                assert_eq!(world.argvs().len(), 2, "{:?}", world.argvs());
                assert_eq!(world.logged("load")[0]["params"]["sessionId"], session);
                assert_eq!(closes, [Closed::Idle, Closed::HostStopped]);
            }
        }
    }
}

#[test]
fn a_plan_that_closes_on_stop_ends_its_session_at_a_stop_but_not_a_steer() {
    let world = World::new("chat-devin-close-on-stop");
    let config = world.devin().planning(|_, plan| plan.close_on_stop = true);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "slow" holds its turn until cancelled.
        world.running(&chat, "slow", |_| world.logged("prompt").len() == 1);
        actions::steer(&world.store, &chat, Steer::Text("Now".into())).unwrap();
        world.ended(&chat, 2);
        assert!(config.closes().is_empty(), "{:?}", config.closes());
        world.running(&chat, "slow", |_| world.logged("prompt").len() == 3);
        actions::stop(&world.store, &chat).unwrap();
        world.ended(&chat, 3);
        // The session closed with the stopped turn; the chat keeps its claim until idle.
        let since = Instant::now();
        while config.closes().is_empty() {
            assert!(since.elapsed() < WAIT, "never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!devin_runs(&world, 0), "Devin still runs");
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.ended(&chat, 4);
    });
    // A second Devin resumed the session for the message after the stop.
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    assert_eq!(world.argvs().len(), 2, "{:?}", world.argvs());
    assert_eq!(world.logged("load")[0]["params"]["sessionId"], session);
    let closes: Vec<Closed> = config.closes().into_iter().map(|(_, why)| why).collect();
    assert_eq!(closes, [Closed::Stopped, Closed::HostStopped]);
}

#[test]
fn an_opening_says_its_notes_and_a_session_resumed_elsewhere_tells_the_agent() {
    let world = World::new("chat-devin-opening");
    let moved = world.root.join("moved");
    std::fs::create_dir_all(&moved).unwrap();
    let opens = std::sync::atomic::AtomicUsize::new(0);
    let config = world.devin().planning({
        let moved = moved.clone();
        move |opening, plan| {
            // Each message opens the session again: the first starts it, the rest resume it.
            plan.keep = Keep::UntilTurnEnds;
            let n = opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            assert_eq!(opening.resuming, n > 1);
            // The third and fourth open in another folder.
            if n >= 3 {
                plan.spec.workdir = moved.clone();
            }
            plan.agent_note = Some(format!("Opening {n}."));
            plan.notes = vec![format!("Opened {n}.")];
        }
    });
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        for (n, text) in ["Hello?", "Again", "Elsewhere", "Still"].iter().enumerate() {
            actions::send(&world.store, &chat, text).unwrap();
            let read = world.ended(&chat, n + 1);
            // The chat keeps the message as sent, the product's note after it.
            assert_eq!(
                turn(&read, n + 1)[..3],
                [
                    item("user", text, ""),
                    item("note", &format!("Opened {}.", n + 1), ""),
                    item("assistant", "Hello world.", "streaming false"),
                ]
            );
        }
    });
    // The agent reads the opening's note before each message, and, only once its session
    // resumed in another folder than its last turn's, a line saying so before that.
    let prompts = |log: &Path| -> Vec<String> {
        (std::fs::read_to_string(log.join("agent-log.jsonl"))
            .unwrap()
            .lines())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["event"] == "prompt")
        .map(|entry| entry["prompt"][0]["text"].as_str().unwrap().to_string())
        .collect()
    };
    assert_eq!(
        prompts(&world.root.join("work")),
        ["Opening 1.\n\nHello?", "Opening 2.\n\nAgain"]
    );
    assert_eq!(
        prompts(&moved),
        [
            format!(
                "Your working folder is now {}; paths from earlier in this conversation may no \
                 longer exist.\nOpening 3.\n\nElsewhere",
                moved.display()
            ),
            "Opening 4.\n\nStill".to_string(),
        ]
    );
    let head = world.store.read(&chat).unwrap().head;
    assert_eq!(head.workdir, Some(moved));
}

#[test]
fn a_turn_past_its_timeout_ends_failed_saying_so_and_the_next_message_runs() {
    let world = World::new("chat-devin-timeout");
    let config = world
        .devin()
        .planning(|_, plan| plan.spec.timeout = Duration::from_secs(1));
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "slow" holds its turn until eevee cancels it at the timeout.
        actions::send(&world.store, &chat, "slow").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "slow", ""),
                item("ended", "Failed", "timed out after 1 s"),
            ]
        );
        assert_eq!(world.logged("cancel").len(), 1);
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(turn(&read, 2).last(), Some(&item("ended", "Completed", "")));
    });
    // The failed turn closed its session; the next opened another.
    let closes: Vec<Closed> = config.closes().into_iter().map(|(_, why)| why).collect();
    assert_eq!(closes, [Closed::Failed, Closed::HostStopped]);
}

#[test]
fn devins_connection_retry_leaves_its_message_once() {
    let world = World::new("chat-devin-retry");
    let config = world.devin();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // The stand-in streams "Whole ", loses its connection, and streams "Whole text." again.
        actions::send(&world.store, &chat, "retry").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "retry", ""),
                item("assistant", "Whole text.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
}

#[test]
fn devin_stop_holds_the_queue_and_a_steer_stops_the_turn_and_runs_next() {
    let world = World::new("chat-devin-queue");
    let config = world.devin();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "slow" holds its turn until cancelled.
        world.running(&chat, "slow", |_| world.logged("prompt").len() == 1);
        actions::send(&world.store, &chat, "Later").unwrap();
        actions::stop(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [item("user", "slow", ""), item("ended", "Interrupted", "")]
        );
        assert_eq!(queue(&read), (vec!["Later"], true));
        actions::queue_resume(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(turn(&read, 2)[0], item("user", "Later", ""));

        world.running(&chat, "slow", |_| world.logged("prompt").len() == 3);
        actions::send(&world.store, &chat, "Queued").unwrap();
        actions::steer(&world.store, &chat, Steer::Text("Now".into())).unwrap();
        let read = world.ended(&chat, 5);
        let users: Vec<_> = (said(&read).into_iter())
            .filter(|said| said.0 == "user" || said.0 == "ended")
            .skip(4)
            .collect();
        assert_eq!(
            users,
            [
                item("user", "slow", ""),
                item("ended", "Interrupted", ""),
                item("user", "Now", ""),
                item("ended", "Completed", ""),
                item("user", "Queued", ""),
                item("ended", "Completed", ""),
            ]
        );
    });
    assert_eq!(world.logged("cancel").len(), 2);
}

#[test]
fn devin_approval_waits_for_the_answer_the_user_confirmed() {
    let world = World::new("chat-devin-approve");
    let config = world.devin();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "approve").unwrap();
        let (approval, title) = needs_you(&world, &chat);
        assert_eq!(title, "Run make build");
        let allow = option("allow", None);
        let wrong = actions::fingerprint("Allow anything");
        actions::answer_apply(&world.store, &chat, &approval, allow.clone(), &wrong).unwrap();
        let read = world.wait(&chat, |read| notes(read) == 1);
        assert_eq!(read.status, Status::NeedsYou);
        assert!(world.logged("answer").is_empty());
        world.answer(&chat, &approval, allow);
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "approve", ""),
                // The stand-in never says the call finished, so its step keeps the last status
                // it reported.
                item("step", "Run make build", "Pending"),
                item("approval", "Run make build", "Answered allow"),
                item("note", NOT_CONFIRMED, ""),
                item("assistant", "Chose allow.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
    let answers = world.logged("answer");
    assert_eq!(
        answers[0]["result"]["outcome"],
        json!({"outcome": "selected", "optionId": "allow"})
    );
}

#[test]
fn devin_approval_offers_no_option_that_allows_more_than_the_call() {
    let world = World::new("chat-devin-always");
    let config = world.devin();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // Devin offers to allow the call this session, always in the project, or to switch to
        // bypass mode, too; the chat offers only to allow it once or reject it.
        actions::send(&world.store, &chat, "approve always").unwrap();
        let (approval, _) = needs_you(&world, &chat);
        let read = actions::read(&world.store, &chat).unwrap();
        let offered: Vec<&str> = (read.items.iter())
            .find_map(|item| match item {
                Item::Approval { options, .. } => {
                    Some(options.iter().map(|o| o.option_id.as_str()).collect())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(offered, ["allow", "reject"]);
        // An answer naming a hidden option can't be confirmed, and one written to the store
        // anyway answers nothing.
        let always = option("allow_always", None);
        let error = actions::answer_text(&world.store, &chat, &approval, &always).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error:?}");
        assert!(
            error
                .message
                .contains("allow_always isn't one of allow, reject"),
            "{error:?}"
        );
        let fingerprint = actions::fingerprint("Always allow");
        actions::answer_apply(&world.store, &chat, &approval, always, &fingerprint).unwrap();
        let read = world.wait(&chat, |read| notes(read) == 1);
        assert_eq!(read.status, Status::NeedsYou);
        assert!(world.logged("answer").is_empty());
        world.answer(&chat, &approval, option("reject", None));
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "approve always", ""),
                item("step", "Run make build", "Pending"),
                item("approval", "Run make build", "Answered reject"),
                item("note", NOT_CONFIRMED, ""),
                item("assistant", "Chose reject.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
}

#[test]
fn cursor_asks_a_question_then_its_plan_and_calls_the_products_tools() {
    let world = World::new("chat-cursor");
    let config = world.cursor();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // Each of Cursor's prompts asks a question, then for its plan's approval.
        actions::send(&world.store, &chat, "Which one?").unwrap();
        let (question, asked) = needs_you(&world, &chat);
        assert_eq!(asked, "Which target?");
        world.answer(&chat, &question, Reply::Answers(vec!["Prod".into()]));
        let read = world.wait(&chat, |read| {
            said(read).iter().any(|said| said.0 == "approval")
        });
        let (plan, title) = needs_you(&world, &chat);
        assert_eq!(title, "Release");
        assert_eq!(read.status, Status::NeedsYou);
        world.answer(&chat, &plan, option("approve", None));
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "Which one?", ""),
                item("question", "Which target?", "Answered Prod"),
                item("approval", "Release", "Answered approve"),
                item("assistant", "Plan accepted.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );

        actions::send(&world.store, &chat, GREET).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(
            turn(&read, 2),
            [
                item("user", GREET, ""),
                item("step", "mcp__chat__greet", "Completed"),
                item("assistant", GREETED, "streaming false"),
                item("ended", "Completed", ""),
            ]
        );

        // A stop holds what was sent meanwhile.
        world.running(&chat, "slow", |_| world.logged("prompt").len() == 3);
        actions::send(&world.store, &chat, "Later").unwrap();
        actions::stop(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 3);
        assert_eq!(
            turn(&read, 3),
            [item("user", "slow", ""), item("ended", "Interrupted", "")]
        );
        assert_eq!(queue(&read), (vec!["Later"], true));
    });
    assert_eq!(world.argvs().len(), 1, "{:?}", world.argvs());
    assert_eq!(
        world.mcp_calls()[0].1,
        json!("Hello, Ada, from the chat's tool, which the chat's agent started.")
    );
}

#[test]
fn codex_answers_continues_its_thread_and_calls_the_products_tools() {
    let world = World::new("chat-codex");
    let config = world.codex();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "Hello?", ""),
                item("assistant", "Hello.", "streaming false"),
                item("step", "List files", "Completed"),
                item("step", "Add notes.txt", "Completed"),
                item("ended", "Completed", ""),
            ]
        );
        actions::send(&world.store, &chat, GREET).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(
            turn(&read, 2),
            [
                item("user", GREET, ""),
                item("step", "Tool greet", "Completed"),
                item("assistant", GREETED, "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
    // One app-server, one thread, at `ask`'s policy, its config naming the chat's tool server,
    // approved, so Codex calls its tools without asking (the stand-in asks otherwise, as Codex
    // does, which would fail the turn).
    assert_eq!(world.argvs().len(), 1, "{:?}", world.argvs());
    let read: Vec<Value> = (world.logged("read").into_iter())
        .map(|e| e["message"].clone())
        .collect();
    let starts: Vec<&Value> = (read.iter())
        .filter(|m| m["method"] == "thread/start")
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["params"]["approvalPolicy"], "untrusted");
    assert_eq!(
        starts[0]["params"]["config"],
        json!({"mcp_servers.chat": {
            "command": env!("CARGO_BIN_EXE_chat-tools"),
            "args": [world.root.join("state").display().to_string()],
            "env": {CHAT_VAR: chat.to_string()},
            "default_tools_approval_mode": "approve",
        }})
    );
    assert_eq!(world.mcp_calls()[0].0, json!(["greet", "propose"]));
}

#[test]
fn codex_takes_a_steer_into_its_running_turn() {
    let world = World::new("chat-codex-steer");
    let config = world.codex();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "slow" streams "Work", then holds its turn until steered or interrupted.
        let working = |read: &Chat| said(read).iter().any(|said| said.1 == "Work");
        world.running(&chat, "slow", working);
        actions::send(&world.store, &chat, "Queued").unwrap();
        actions::steer(&world.store, &chat, Steer::Text("Now".into())).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(
            turn(&read, 1),
            [
                item("user", "slow", ""),
                item("assistant", "Work", "streaming false"),
                item("user", "Now", ""),
                item("assistant", "steered: Now", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
        assert_eq!(turn(&read, 2)[0], item("user", "Queued", ""));
        assert_eq!(queue(&read), (Vec::new(), false));

        // A steer Codex doesn't take runs once the turn has stopped, saying why.
        world.running(&chat, "slow unsteerable", |read| {
            said(read).iter().filter(|said| said.1 == "Work").count() == 2
        });
        actions::steer(&world.store, &chat, Steer::Text("Then".into())).unwrap();
        let read = world.ended(&chat, 4);
        let third = turn(&read, 3);
        assert_eq!(third[2], item("user", "Then", ""));
        assert!(
            third[3].0 == "note"
                && third[3]
                    .1
                    .starts_with("The agent didn't take this message into its turn (")
                && third[3]
                    .1
                    .ends_with("), so it runs once the turn has stopped."),
            "{third:?}"
        );
        assert_eq!(third[4], item("ended", "Interrupted", ""));
        assert_eq!(
            turn(&read, 4)[..2],
            [
                item("user", "Then", ""),
                item("assistant", "Hello.", "streaming false")
            ]
        );
    });
    let methods: Vec<Value> = (world.logged("read").into_iter())
        .map(|e| e["message"]["method"].clone())
        .filter(|m| m == "turn/steer" || m == "turn/interrupt")
        .collect();
    assert_eq!(
        methods,
        [
            json!("turn/steer"),
            json!("turn/steer"),
            json!("turn/interrupt")
        ]
    );
}

#[test]
fn codex_stop_holds_the_queue_and_requests_wait_for_confirmed_answers() {
    let world = World::new("chat-codex-requests");
    let config = world.codex();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        let working = |read: &Chat| said(read).iter().any(|said| said.1 == "Work");
        world.running(&chat, "slow", working);
        actions::send(&world.store, &chat, "Later").unwrap();
        actions::stop(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(said(&read)[2], item("ended", "Interrupted", ""));
        assert_eq!(queue(&read), (vec!["Later"], true));
        let later = queued(&read, "Later");
        actions::queue_remove(&world.store, &chat, &later).unwrap();

        // An approval: an answer the user didn't confirm answers nothing.
        actions::send(&world.store, &chat, "approve").unwrap();
        let (approval, title) = needs_you(&world, &chat);
        let accept = option("accept", None);
        let wrong = actions::fingerprint("Accept anything");
        actions::answer_apply(&world.store, &chat, &approval, accept.clone(), &wrong).unwrap();
        world.wait(&chat, |read| notes(read) == 1);
        world.answer(&chat, &approval, accept);
        let read = world.ended(&chat, 2);
        assert_eq!(
            turn(&read, 2),
            [
                item("user", "approve", ""),
                item("step", "Run touch notes.txt", "Completed"),
                item("approval", &title, "Answered accept"),
                item("note", NOT_CONFIRMED, ""),
                item("assistant", "accept", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );

        // A question, answered in order.
        actions::send(&world.store, &chat, "question").unwrap();
        let (question, asked) = needs_you(&world, &chat);
        assert_eq!(asked, "Which colour?");
        world.answer(
            &chat,
            &question,
            Reply::Answers(vec!["Blue".into(), "Ada".into()]),
        );
        let read = world.ended(&chat, 3);
        let third = turn(&read, 3);
        assert_eq!(
            third[1],
            item(
                "question",
                "Which colour?, What name?",
                "Answered Blue, Ada"
            )
        );
        let answered: Value = serde_json::from_str(&third[2].1).unwrap();
        assert_eq!(
            answered,
            json!({"answers": {"colour": {"answers": ["Blue"]}, "name": {"answers": ["Ada"]}}})
        );
    });
}

#[test]
fn a_chosen_devin_model_runs_from_the_next_message_on_the_loaded_session() {
    let world = World::new("chat-devin-choose");
    let lists = world.root.join("choices");
    // As a product's `open` does: the chat's choice makes the spec's agent and model.
    let config = world.config(1, |settings, base| {
        let agent = Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        };
        let mut spec = base.spec(agent, Level::Ask, Settings::User);
        eevee_chat::choice::apply(settings, &mut spec)?;
        Ok(spec)
    });
    let settings = json!({"ai": "devin", "model": "devin-model"});
    let chat = actions::new_chat(&world.store, settings, None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.ended(&chat, 1);
        let choice = Choice {
            ai: Ai::Devin,
            model: Some("devin-model-high-fast".into()),
            effort: None,
            context_budget: None,
        };
        actions::choose(&world.store, &chat, choice, &lists).unwrap();
        actions::send(&world.store, &chat, "Again?").unwrap();
        world.ended(&chat, 2);
    });
    // The first Devin closed, and the second loaded its session and switched it to the
    // variant's model, thought level, and speed.
    let argvs = world.argvs();
    assert_eq!(argvs.len(), 2, "{argvs:?}");
    assert!(
        argvs[1].contains(&"--model=devin-model-high-fast".to_string()),
        "{argvs:?}"
    );
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    assert_eq!(world.logged("load")[0]["params"]["sessionId"], session);
    let prompts: Vec<[Value; 3]> = (world.logged("prompt").iter())
        .map(|p| {
            [
                p["model"].clone(),
                p["thought_level"].clone(),
                p["speed"].clone(),
            ]
        })
        .collect();
    assert_eq!(
        prompts,
        [
            [json!("devin-model"), json!("medium"), json!("standard")],
            [json!("devin-model"), json!("high"), json!("fast")],
        ]
    );
    assert_eq!(config.closes()[0].1, Closed::Rechosen);
}

#[test]
fn a_products_setting_runs_from_the_next_message_on_the_loaded_session() {
    let world = World::new("chat-devin-set");
    // As a product's `open` does: its own setting `level` makes the spec's level.
    let config = world.config(1, |settings, base| {
        let agent = Agent::Devin {
            model: None,
            options: DevinOptions::default(),
        };
        let level = match settings["level"].as_str() {
            Some("auto") => Level::Auto,
            _ => Level::Ask,
        };
        Ok(base.spec(agent, level, Settings::User))
    });
    let chat = actions::new_chat(&world.store, json!({"level": "ask"}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.ended(&chat, 1);
        actions::set_setting(&world.store, &chat, "level", json!("auto")).unwrap();
        actions::send(&world.store, &chat, "Again?").unwrap();
        world.ended(&chat, 2);
    });
    // The first Devin closed, and the second loaded its session at the new level's mode.
    let argvs = world.argvs();
    assert_eq!(argvs.len(), 2, "{argvs:?}");
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    assert_eq!(world.logged("load")[0]["params"]["sessionId"], session);
    let modes: Vec<Value> = (world.logged("prompt").iter())
        .map(|p| p["mode"].clone())
        .collect();
    assert_eq!(modes, [json!("accept-edits"), json!("smart")]);
    assert_eq!(config.closes()[0].1, Closed::Rechosen);
}

#[test]
fn a_chat_shows_how_full_its_context_is_and_a_compaction_empties_it() {
    let world = World::new("chat-codex-context");
    let config = world.codex();
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    // The stand-in's two model calls of 100 input (40 of them cached) and 20 output, added up.
    let turn = Tokens {
        input: 120,
        cache_read: 80,
        cache_write: 0,
        output: 40,
    };
    let context = |used, window, turns: u64| ContextTokens {
        used,
        window,
        compacts_at: None,
        last_turn: Some(turn),
        turns_total: Tokens {
            input: 120 * turns,
            cache_read: 80 * turns,
            cache_write: 0,
            output: 40 * turns,
        },
    };
    world.with_host(&config, || {
        // Codex says its last call's tokens, in the model's window, and the turn's usage.
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(read.context, Some(context(120, Some(400_000), 1)));
        // A compaction leaves it empty, in the window known before, until Codex says more;
        // its turn says no usage, which leaves the last turn's and the total.
        actions::send(&world.store, &chat, "compact").unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(read.context, Some(context(0, Some(400_000), 1)));
        actions::send(&world.store, &chat, "Again?").unwrap();
        let read = world.ended(&chat, 3);
        assert_eq!(read.context, Some(context(120, Some(400_000), 2)));
    });
    let json = serde_json::to_value(actions::read(&world.store, &chat).unwrap()).unwrap();
    let tokens = |input, cache_read, output| json!({"input": input, "cache_read": cache_read, "cache_write": 0, "output": output});
    assert_eq!(
        json["context"],
        json!({"used": 120, "window": 400_000, "compacts_at": null,
               "last_turn": tokens(120, 80, 40), "turns_total": tokens(240, 160, 80)})
    );
}

#[test]
fn a_devin_chat_on_a_million_token_model_compacts_at_500k() {
    let world = World::new("chat-devin-budget");
    let lists = world.root.join("choices");
    std::fs::create_dir_all(&lists).unwrap();
    let option = |model: &str, window: u64| json!({"model": model, "effort": null, "fast": false, "label": model, "window": window});
    let kept = json!({"version": "1", "fetchedMs": 0, "families": [{"id": "f", "label": "F",
        "options": [option("devin-model", 1_000_000), option("devin-small", 262_000)]}]});
    std::fs::write(lists.join("devin.json"), kept.to_string()).unwrap();
    let config = world
        .config(1, |settings, base| {
            let agent = Agent::Devin {
                model: None,
                options: DevinOptions::default(),
            };
            let mut spec = base.spec(agent, Level::Ask, Settings::User);
            eevee_chat::choice::apply(settings, &mut spec)?;
            Ok(spec)
        })
        .planning({
            let lists = lists.clone();
            move |_, plan| plan.choices = Some(lists.clone())
        });
    let thresholds = |world: &World| -> Vec<Value> {
        (world.argvs().iter())
            .map(|argv| match argv.iter().position(|a| a == "--config") {
                Some(at) => {
                    let text = std::fs::read_to_string(&argv[at + 1]).unwrap();
                    serde_json::from_str::<Value>(&text).unwrap()["agent"]
                        ["compaction_threshold_tokens"]
                        .clone()
                }
                None => Value::Null,
            })
            .collect()
    };
    let big = json!({"ai": "devin", "model": "devin-model"});
    let chat = actions::new_chat(&world.store, big, None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        // The agent's usage_update, the budget the session opened with, and the prompt's usage:
        // 120 input of which 20 cached, as eevee's input leaves out cache reads.
        let turn = Tokens {
            input: 100,
            cache_read: 20,
            cache_write: 10,
            output: 60,
        };
        assert_eq!(
            read.context,
            Some(ContextTokens {
                used: 53_000,
                window: Some(200_000),
                compacts_at: Some(500_000),
                last_turn: Some(turn),
                turns_total: turn,
            })
        );
        // A budget the user chose replaces the default; a smaller model has none.
        let choice = |model: &str, budget| Choice {
            ai: Ai::Devin,
            model: Some(model.into()),
            effort: None,
            context_budget: budget,
        };
        let chosen = choice("devin-model", Some(300_000));
        actions::choose(&world.store, &chat, chosen, &lists).unwrap();
        actions::send(&world.store, &chat, "Again?").unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(read.context.unwrap().compacts_at, Some(300_000));
        actions::choose(&world.store, &chat, choice("devin-small", None), &lists).unwrap();
        actions::send(&world.store, &chat, "Small?").unwrap();
        let read = world.ended(&chat, 3);
        let context = read.context.unwrap();
        assert_eq!(context.compacts_at, None);
        // Each turn's usage adds to the total.
        assert_eq!(context.last_turn, Some(turn));
        assert_eq!(context.turns_total, turn.plus(turn).plus(turn));
        let refused = choice("devin-model", Some(2_000_000));
        let error = actions::choose(&world.store, &chat, refused, &lists).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    });
    assert_eq!(
        thresholds(&world),
        [json!(500_000), json!(300_000), Value::Null]
    );
}
