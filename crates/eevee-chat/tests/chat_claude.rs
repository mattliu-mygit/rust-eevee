//! The host against a stand-in Claude: a message sent through the actions gets the agent's
//! answer in the store, the chat's next message continues its session, also after the host
//! restarts, and stopping the host interrupts a running turn; messages sent while a turn runs
//! queue, and the user's steer and stop reach the running turn; a host killed mid-turn leaves
//! the turn for the next host to end with a note; a session Claude no longer has goes on in a new
//! one, with a note; the agent's approvals and questions wait for
//! the answer the user confirmed, and are denied when the turn stops or ends first; the agent
//! calls the product's tools without asking, and `propose` adds a proposal. The `claude`
//! here is eevee's own stand-in (`claude-session`, `eevee::fake`) on a temporary `PATH`, which
//! logs the command lines it started with to `agent-log.jsonl` in its working folder.

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use common::{
    Base, Chats, NOT_ASKED, NOT_CONFIRMED, STOPPED, World, item, needs_you, notes, option, queue,
    queued, said,
};
use eevee::events::{ApprovalKind, ApprovalOption};
use eevee::spec::{Agent, ClaudeOptions, Level, RunSpec, Settings};
use eevee_chat::choice::Choice;
use eevee_chat::choices::Ai;
use eevee_chat::deny::{COMMANDS, HOME, Places};
use eevee_chat::format::{Asked, ContextTokens, Item, Status, Tokens};
use eevee_chat::store::{Change, Head, Reply, Steer, Step, Store, Stored};
use eevee_chat::tools::{CHAT_VAR, ToolServer};
use eevee_chat::{ChatId, Closed, HostId, Kind, Plan, actions};
use eevee_os::spawn::Spawn;
use serde_json::{Value, json};

/// Set to a world's folder, it makes `host_process_for_the_crash_test` run a host there.
const HOST_VAR: &str = "EEVEE_CHAT_TEST_HOST";

impl World {
    /// The host's chats: a chat's settings `{"model": M}` run Claude on model M at `ask`, and
    /// `{"refuse": why}` make no spec.
    fn claude(&self, concurrency: usize) -> Chats {
        self.config(concurrency, claude)
    }

    /// The `behavior` of each answer the stand-in read to its permission prompts, in order.
    fn behaviors(&self) -> Vec<String> {
        (self.log().into_iter())
            .filter(|entry| entry["message"]["type"] == "control_response")
            .map(|entry| entry["message"]["response"]["response"]["behavior"].clone())
            .map(|behavior| behavior.as_str().unwrap().to_string())
            .collect()
    }

    /// Sends "trickle", which streams "Working" and then runs until interrupted, and waits until
    /// the store has that text.
    #[track_caller]
    fn trickle(&self, chat: &ChatId) {
        actions::send(&self.store, chat, "trickle").unwrap();
        self.wait(chat, |read| {
            said(read).contains(&item("assistant", "Working", "streaming true"))
        });
    }
}

/// The spec of a chat whose settings are `{"model": M}`: Claude on model M at `ask`; settings
/// `{"refuse": why}` make none.
fn claude(settings: &Value, base: Base) -> Result<RunSpec, String> {
    if let Some(why) = settings["refuse"].as_str() {
        return Err(why.to_string());
    }
    let agent = Agent::Claude {
        model: settings["model"].as_str().map(str::to_string),
        options: ClaudeOptions {
            partial_messages: true,
            ..ClaudeOptions::default()
        },
    };
    Ok(base.spec(agent, Level::Ask, Settings::None))
}

/// Has `chat` run, by a host that has gone, on a session Claude doesn't have.
fn on_a_missing_session(world: &World, chat: &ChatId) {
    let gone = HostId::new().unwrap();
    assert!(world.store.claim(chat, &gone).unwrap());
    let by = |step| Change::Host {
        host: gone.clone(),
        step,
    };
    let session = Step::Session("missing-session".into());
    world.store.update(chat, by(session)).unwrap();
    world.store.update(chat, by(Step::Release)).unwrap();
}

/// The items of a turn the agent answered "Hello.".
fn hello(text: &str) -> [(&'static str, String, String); 3] {
    [
        item("user", text, ""),
        item("assistant", "Hello.", "streaming false"),
        item("ended", "Completed", ""),
    ]
}

/// The items of the "trickle" turn, interrupted.
fn trickled() -> [(&'static str, String, String); 3] {
    [
        item("user", "trickle", ""),
        item("assistant", "Working", "streaming false"),
        item("ended", "Interrupted", ""),
    ]
}

#[test]
fn a_message_gets_the_agents_answer_and_the_next_continues_its_session() {
    let world = World::new("chat-claude-answer");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({"model": "sonnet"}), None).unwrap();
    assert_eq!(
        actions::read(&world.store, &chat).unwrap().status,
        Status::Idle
    );

    let answer = [
        item("user", "Hello?", ""),
        item("assistant", "Hello.", "streaming false"),
        item("ended", "Completed", ""),
    ];
    let session = world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(read.format, 1);
        assert_eq!(read.id, chat);
        assert_eq!(said(&read), answer);

        // The chat's settings chose the model, and the store keeps the session Claude started.
        let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
        let argvs = world.argvs();
        assert!(
            argvs[0].contains(&format!("--session-id={session}")),
            "{argvs:?}"
        );
        assert!(
            argvs[0].contains(&"--model=sonnet".to_string()),
            "{argvs:?}"
        );

        // The next message goes on in the same session.
        actions::send(&world.store, &chat, "Again?").unwrap();
        world.ended(&chat, 2);
        assert!(world.argvs()[1].contains(&format!("--resume={session}")));
        session
    });

    // The stopped host gave up the chat, and a new one resumes its session.
    let stored = world.store.read(&chat).unwrap();
    assert_eq!(stored.head.claim, None);
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Still there?").unwrap();
        world.ended(&chat, 3);
    });
    assert!(world.argvs()[2].contains(&format!("--resume={session}")));
    let stored = world.store.read(&chat).unwrap();
    assert_eq!(stored.head.session_id, Some(session));
    assert_eq!(stored.items.len(), 9);
    // The session's transcript is in the chat's folder, where the spec put it.
    assert!(world.store.folder(&chat).join("transcript").is_dir());
}

#[test]
fn a_chat_keeps_its_last_turns_tokens_and_its_total_across_hosts() {
    let world = World::new("chat-claude-usage");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    // The stand-in's result: 100 input, 20 read from the cache, 10 written to it, 5 output. It
    // says no context size, so the chat's context holds 0 until it does.
    let turn = Tokens {
        input: 100,
        cache_read: 20,
        cache_write: 10,
        output: 5,
    };
    let after = |turns: u64| ContextTokens {
        used: 0,
        window: None,
        compacts_at: None,
        last_turn: Some(turn),
        turns_total: Tokens {
            input: 100 * turns,
            cache_read: 20 * turns,
            cache_write: 10 * turns,
            output: 5 * turns,
        },
    };
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        assert_eq!(world.ended(&chat, 1).context, Some(after(1)));
    });
    // Another process's store reads the total from the chat's head, and its host adds to it.
    let again = World::at(world.root.clone());
    again.with_host(&config, || {
        actions::send(&again.store, &chat, "Again?").unwrap();
        assert_eq!(again.ended(&chat, 2).context, Some(after(2)));
    });

    // A head saved before heads kept the tokens reads as none for the last turn and a total of
    // zeros, and the next turn adds to those.
    let path = world.store.folder(&chat).join("chat.json");
    let mut head: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let saved = head["context_tokens"].as_object_mut().unwrap();
    saved.remove("last_turn");
    saved.remove("turns_total");
    std::fs::write(&path, head.to_string()).unwrap();
    let old = ContextTokens {
        last_turn: None,
        turns_total: Tokens::default(),
        ..after(0)
    };
    assert_eq!(world.store.head(&chat).unwrap().context_tokens, Some(old));
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Still there?").unwrap();
        assert_eq!(world.ended(&chat, 3).context, Some(after(1)));
    });
}

#[test]
fn a_session_the_agent_cant_resume_goes_on_in_a_new_one_with_a_note() {
    let world = World::new("chat-claude-renew");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    // The chat ran on a session Claude no longer has.
    on_a_missing_session(&world, &chat);
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        let [user, note, answer, ended] = said(&read).try_into().unwrap();
        assert_eq!(user, item("user", "Hello?", ""));
        assert!(
            note.1
                .starts_with("The agent couldn't resume this chat's session (")
                && note.1.contains("No conversation found")
                && note
                    .1
                    .ends_with("starts a new one, without the earlier messages."),
            "{note:?}"
        );
        assert_eq!(
            [answer, ended],
            [
                item("assistant", "Hello.", "streaming false"),
                item("ended", "Completed", "")
            ]
        );
    });
    // The chat keeps the new session, which its next message resumes.
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    assert_ne!(session, "missing-session");
    let argvs = world.argvs();
    assert!(argvs[0].contains(&"--resume=missing-session".to_string()));
    assert!(argvs[1].contains(&format!("--session-id={session}")));
}

#[test]
fn stopping_the_host_interrupts_a_running_turn() {
    let world = World::new("chat-claude-stop");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "trickle" streams "Work" and "ing", then holds its turn until interrupted; the text so
        // far reaches the store while it runs.
        world.trickle(&chat);
        assert_eq!(
            actions::read(&world.store, &chat).unwrap().status,
            Status::Running
        );
        actions::send(&world.store, &chat, "More").unwrap();
    });
    // The host returned once the turn had ended, said why, and gave up the chat. The message
    // sent meanwhile waits in the held queue, as after a stop.
    let read = actions::read(&world.store, &chat).unwrap();
    assert_eq!(read.status, Status::Idle);
    assert_eq!(
        said(&read),
        [
            item("user", "trickle", ""),
            item("assistant", "Working", "streaming false"),
            item("note", STOPPED, ""),
            item("ended", "Interrupted", ""),
        ]
    );
    assert_eq!(queue(&read), (vec!["More"], true));
    assert_eq!(world.store.read(&chat).unwrap().head.claim, None);
    assert_eq!(config.closes(), [(chat, Closed::HostStopped)]);
}

#[test]
fn an_approval_waits_for_the_answer_the_user_confirmed() {
    let world = World::new("chat-claude-approve");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "approve" asks before a Write, whose step shows above the approval, running.
        actions::send(&world.store, &chat, "approve").unwrap();
        let (approval, title) = needs_you(&world, &chat);
        assert_eq!(approval.len(), 32, "{approval}");
        let read = actions::read(&world.store, &chat).unwrap();
        assert_eq!(said(&read)[1], item("step", "Write notes.txt", "Running"));

        // The text the user confirms says what the agent asks and the answer.
        let allow = option("allow", None);
        let text = actions::answer_text(&world.store, &chat, &approval, &allow).unwrap();
        let shown: Value = serde_json::from_str(&text).unwrap();
        let detail =
            serde_json::to_string_pretty(&json!({"file_path": "notes.txt", "content": "hello"}));
        assert_eq!(
            shown,
            json!({"chat": chat, "request": approval, "agent_asks": title,
                   "detail": detail.unwrap(), "answer": "Allow", "option_id": "allow",
                   "kind": "allow_once"})
        );
        // Its fingerprint is its SHA-256 in lowercase hex, as Prompting Time's.
        let fingerprint = actions::fingerprint(&text);
        assert_eq!(fingerprint.len(), 64);
        assert!(
            fingerprint
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        // A reply the request doesn't take is refused before anyone confirms it.
        for reply in [
            option("always", None),
            option("allow", Some("Go on")),
            option("deny", Some(" ")),
            Reply::Answers(vec!["Yes".into()]),
        ] {
            let error = actions::answer_text(&world.store, &chat, &approval, &reply).unwrap_err();
            assert_eq!(error.kind, Kind::Refused, "{reply:?}: {error}");
        }
        // So is an answer to a request the turn doesn't wait on.
        let other = ChatId::new().unwrap().to_string();
        let error = actions::answer_text(&world.store, &chat, &other, &allow).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        let error = actions::answer_apply(&world.store, &chat, &other, allow.clone(), &fingerprint)
            .unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
        // And one whose fingerprint isn't 64 lowercase hex digits, which no confirmation makes.
        for bad in ["", "f", &fingerprint.to_uppercase()] {
            let error = actions::answer_apply(&world.store, &chat, &approval, allow.clone(), bad)
                .unwrap_err();
            assert_eq!(error.kind, Kind::Refused, "{bad:?}: {error}");
        }

        // An answer confirmed for other text answers nothing: the request still waits.
        let wrong = actions::fingerprint("Allow anything");
        actions::answer_apply(&world.store, &chat, &approval, allow.clone(), &wrong).unwrap();
        let read = world.wait(&chat, |read| notes(read) == 1);
        assert_eq!(read.status, Status::NeedsYou);
        assert_eq!(said(&read)[3], item("note", NOT_CONFIRMED, ""));
        let waiting = world.store.read(&chat).unwrap().head.waiting;
        assert_eq!((waiting.len(), waiting[0].answer.is_none()), (1, true));

        // So does guidance changed after the user saw it.
        let seen = option("deny", Some("Write it to the log instead."));
        let seen = actions::answer_text(&world.store, &chat, &approval, &seen).unwrap();
        let changed = option("deny", Some("Delete the log instead."));
        let fingerprint_seen = actions::fingerprint(&seen);
        actions::answer_apply(&world.store, &chat, &approval, changed, &fingerprint_seen).unwrap();
        world.wait(&chat, |read| notes(read) == 2);

        // And an answer to a request the agent didn't ask, written into the store with the
        // fingerprint of its text, as an agent that could write the store could.
        let host = world.store.read(&chat).unwrap().head.claim.unwrap();
        let planted = ChatId::new().unwrap().to_string();
        let item_planted = Item::Approval {
            id: planted.clone(),
            title: "Run rm -rf ~".into(),
            detail: None,
            options: vec![ApprovalOption {
                option_id: "allow".into(),
                label: "Allow".into(),
                kind: ApprovalKind::AllowOnce,
            }],
            status: Asked::Waiting,
            answer: None,
        };
        let ask = Change::Host {
            host,
            step: Step::Ask(item_planted),
        };
        world.store.update(&chat, ask).unwrap();
        let shown = actions::answer_text(&world.store, &chat, &planted, &allow).unwrap();
        let planted_fingerprint = actions::fingerprint(&shown);
        actions::answer_apply(
            &world.store,
            &chat,
            &planted,
            allow.clone(),
            &planted_fingerprint,
        )
        .unwrap();
        let read = world.wait(&chat, |read| notes(read) == 3);
        assert_eq!(said(&read)[6], item("note", NOT_ASKED, ""));
        assert!(world.behaviors().is_empty(), "{:?}", world.behaviors());

        // The answer the user confirmed allows the call, and the call's step, in its place,
        // completes.
        actions::answer_apply(&world.store, &chat, &approval, allow, &fingerprint).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "approve", ""),
                item("step", "Write notes.txt", "Completed"),
                item("approval", &title, "Answered allow"),
                item("note", NOT_CONFIRMED, ""),
                item("note", NOT_CONFIRMED, ""),
                // Never asked, so its turn's end cancelled it.
                item("approval", "Run rm -rf ~", "Cancelled "),
                item("note", NOT_ASKED, ""),
                item("assistant", "Wrote it.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
    assert_eq!(world.behaviors(), ["allow"]);
}

#[test]
fn the_text_the_user_confirms_names_the_chats_context() {
    let world = World::new("chat-claude-context");
    let config = world.claude(1);
    let context = "Example request: book a table for two";
    let chat = actions::new_chat(&world.store, json!({}), Some(context)).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "approve").unwrap();
        let (approval, _) = needs_you(&world, &chat);

        // The context comes second, after the chat's id, in the text the user confirms.
        let allow = option("allow", None);
        let text = actions::answer_text(&world.store, &chat, &approval, &allow).unwrap();
        let shown: serde_json::Map<String, Value> = serde_json::from_str(&text).unwrap();
        let keys: Vec<&str> = shown.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "chat",
                "context",
                "request",
                "agent_asks",
                "detail",
                "answer",
                "option_id",
                "kind"
            ]
        );
        assert_eq!(shown["context"], context);
        let pretty = |text: &serde_json::Map<String, Value>| {
            serde_json::to_string_pretty(text).unwrap() + "\n"
        };
        assert_eq!(pretty(&shown), text);

        // An answer confirmed over the text without the context, or with another, answers
        // nothing: the request still waits.
        let mut without = shown.clone();
        without.shift_remove("context");
        let mut another = shown.clone();
        another["context"] = "Example request: book a table for six".into();
        for (n, confirmed) in [without, another].iter().enumerate() {
            let fingerprint = actions::fingerprint(&pretty(confirmed));
            actions::answer_apply(&world.store, &chat, &approval, allow.clone(), &fingerprint)
                .unwrap();
            let read = world.wait(&chat, |read| notes(read) == n + 1);
            assert_eq!(read.status, Status::NeedsYou);
            let waiting = world.store.read(&chat).unwrap().head.waiting;
            assert_eq!((waiting.len(), waiting[0].answer.is_none()), (1, true));
        }
        assert!(world.behaviors().is_empty(), "{:?}", world.behaviors());

        // The answer confirmed over the text with it allows the call.
        let fingerprint = actions::fingerprint(&text);
        actions::answer_apply(&world.store, &chat, &approval, allow, &fingerprint).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read)[3..],
            [
                item("note", NOT_CONFIRMED, ""),
                item("note", NOT_CONFIRMED, ""),
                item("assistant", "Wrote it.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
    assert_eq!(world.behaviors(), ["allow"]);
}

#[test]
fn a_guided_answer_denies_the_call_and_the_guidance_runs_next() {
    let world = World::new("chat-claude-guide");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "approve").unwrap();
        let (approval, title) = needs_you(&world, &chat);
        let guided = option("deny", Some("Write it to the log instead."));
        let text = actions::answer_text(&world.store, &chat, &approval, &guided).unwrap();
        let shown: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(shown["guidance"], "Write it to the log instead.");
        assert_eq!(shown["kind"], "reject_once");
        let fingerprint = actions::fingerprint(&text);
        actions::answer_apply(&world.store, &chat, &approval, guided, &fingerprint).unwrap();

        // The call is denied, so Claude reports its step failed, the turn steered, and the
        // guidance runs next as the user's.
        let read = world.ended(&chat, 2);
        let said = said(&read);
        assert_eq!(said[1], item("step", "Write notes.txt", "Failed"));
        assert_eq!(said[2], item("approval", &title, "Answered deny"));
        let guidance = format!(
            "I rejected the call you asked to make ({title}). My guidance: Write it to the log instead."
        );
        assert_eq!(said[said.len() - 3..], hello(&guidance));
        assert_eq!(queue(&read), (Vec::new(), false));
    });
    assert_eq!(world.behaviors(), ["deny"]);
}

#[test]
fn stopping_while_an_approval_waits_denies_it() {
    let world = World::new("chat-claude-approve-stop");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "approve").unwrap();
        actions::send(&world.store, &chat, "Later").unwrap();
        let (approval, title) = needs_you(&world, &chat);
        let allow = option("allow", None);
        let text = actions::answer_text(&world.store, &chat, &approval, &allow).unwrap();
        actions::stop(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "approve", ""),
                // The call its stop cut off keeps the last status Claude reported.
                item("step", "Write notes.txt", "Running"),
                item("approval", &title, "Cancelled "),
                item("ended", "Interrupted", ""),
            ]
        );
        assert_eq!(queue(&read), (vec!["Later"], true));
        // The confirmed answer comes too late.
        let fingerprint = actions::fingerprint(&text);
        let error =
            actions::answer_apply(&world.store, &chat, &approval, allow, &fingerprint).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{error}");
    });
    assert!(!world.behaviors().contains(&"allow".to_string()));
}

#[test]
fn a_turn_that_ends_while_an_approval_waits_denies_it() {
    let world = World::new("chat-claude-approve-ended");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "withdraw" asks, then withdraws the request, which fails the turn.
        actions::send(&world.store, &chat, "withdraw").unwrap();
        let read = world.ended(&chat, 1);
        let said = said(&read);
        assert_eq!(said.len(), 3, "{said:?}");
        assert_eq!((said[1].0, said[1].2.as_str()), ("approval", "Cancelled "));
        assert_eq!((said[2].0, said[2].1.as_str()), ("ended", "Failed"));
        let Item::Approval { id, .. } = &read.items[1] else {
            panic!("{read:#?}");
        };
        let error = actions::answer_text(&world.store, &chat, id, &option("allow", None));
        assert_eq!(error.unwrap_err().kind, Kind::Refused);
    });
    assert!(world.behaviors().is_empty(), "{:?}", world.behaviors());
}

#[test]
fn a_question_waits_for_the_answers_the_user_confirmed() {
    let world = World::new("chat-claude-question");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // "question" asks one question with the options BLUE and GREEN.
        actions::send(&world.store, &chat, "question").unwrap();
        let (question, asked) = needs_you(&world, &chat);
        assert_eq!(asked, "Which color?");
        for reply in [
            option("BLUE", None),
            Reply::Answers(Vec::new()),
            Reply::Answers(vec!["BLUE".into(), "GREEN".into()]),
            Reply::Answers(vec![" ".into()]),
        ] {
            let error = actions::answer_text(&world.store, &chat, &question, &reply).unwrap_err();
            assert_eq!(error.kind, Kind::Refused, "{reply:?}: {error}");
        }
        let blue = Reply::Answers(vec!["BLUE".into()]);
        let text = actions::answer_text(&world.store, &chat, &question, &blue).unwrap();
        let shown: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            shown,
            json!({"chat": chat, "request": question,
                   "agent_asks": [{"question": "Which color?", "answer": "BLUE"}]})
        );
        let fingerprint = actions::fingerprint(&text);
        actions::answer_apply(&world.store, &chat, &question, blue, &fingerprint).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "question", ""),
                item("question", "Which color?", "Answered BLUE"),
                item("assistant", "Chose BLUE.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
}

#[test]
fn a_chat_whose_settings_make_no_spec_ends_its_turn_failed() {
    let world = World::new("chat-claude-refuse");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({"refuse": "no such agent"}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "Hello?", ""),
                item("ended", "Failed", "no such agent"),
            ]
        );
    });
    assert!(world.argvs().is_empty(), "{:?}", world.argvs());
    // A chat no store holds can't be read.
    let unknown = ChatId::new().unwrap();
    let error = actions::read(&world.store, &unknown).unwrap_err();
    assert_eq!(error.kind, Kind::NotFound, "{error}");
}

#[test]
fn a_host_running_one_chat_at_a_time_answers_each_in_turn() {
    let world = World::new("chat-claude-one-at-a-time");
    let config = world.claude(1);
    let chats: Vec<ChatId> = (0..3)
        .map(|_| actions::new_chat(&world.store, json!({}), None).unwrap())
        .collect();
    world.with_host(&config, || {
        for chat in &chats {
            actions::send(&world.store, chat, "Hello?").unwrap();
        }
        // Each idle chat gives up its session for the next waiting one.
        for chat in &chats {
            world.ended(chat, 1);
        }
        // A chat that gave up its claim is claimed again for its next message.
        actions::send(&world.store, &chats[0], "Again?").unwrap();
        let read = world.ended(&chats[0], 2);
        assert_eq!(
            said(&read)[3..],
            [
                item("user", "Again?", ""),
                item("assistant", "Hello.", "streaming false"),
                item("ended", "Completed", ""),
            ]
        );
    });
    assert_eq!(world.argvs().len(), 4);
    // Each chat's session closed as it gave its place up, in the order the host claimed them,
    // and the last, the first chat's, as the host stopped.
    let mut closes = config.closes();
    assert_eq!(closes.pop(), Some((chats[0].clone(), Closed::HostStopped)));
    assert!(closes.iter().all(|(_, why)| *why == Closed::Displaced));
    let mut displaced: Vec<ChatId> = closes.into_iter().map(|(chat, _)| chat).collect();
    displaced.retain(|chat| *chat != chats[0]);
    displaced.sort();
    let mut others = chats[1..].to_vec();
    others.sort();
    assert_eq!(displaced, others);
}

#[test]
fn queued_messages_run_in_order_and_only_queued_ones_change() {
    let world = World::new("chat-claude-queue");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    // With no host running, the first message waits and the rest queue behind it.
    for text in ["First", "One", "Two", "Three"] {
        actions::send(&world.store, &chat, text).unwrap();
    }
    let read = actions::read(&world.store, &chat).unwrap();
    assert_eq!(read.status, Status::Waiting);
    assert_eq!(queue(&read), (vec!["One", "Two", "Three"], false));
    actions::queue_edit(&world.store, &chat, &queued(&read, "Two"), "Two, edited").unwrap();
    actions::queue_remove(&world.store, &chat, &queued(&read, "Three")).unwrap();
    let one = queued(&read, "One");

    world.with_host(&config, || {
        let read = world.ended(&chat, 3);
        let mut expected = hello("First").to_vec();
        expected.extend(hello("One"));
        expected.extend(hello("Two, edited"));
        assert_eq!(said(&read), expected);
        assert_eq!(queue(&read), (Vec::new(), false));
    });
    // A message once sent can't be edited or removed.
    let error = actions::queue_edit(&world.store, &chat, &one, "Changed").unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    let error = actions::queue_remove(&world.store, &chat, &one).unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // Each turn after the first resumed the session.
    let argvs = world.argvs();
    assert_eq!(argvs.len(), 3, "{argvs:?}");
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    for argv in &argvs[1..] {
        assert!(argv.contains(&format!("--resume={session}")), "{argv:?}");
    }
}

#[test]
fn steering_a_queued_message_interrupts_the_turn_and_runs_it_next() {
    let world = World::new("chat-claude-steer-queued");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        world.trickle(&chat);
        actions::send(&world.store, &chat, "One").unwrap();
        actions::send(&world.store, &chat, "Two").unwrap();
        let read = actions::read(&world.store, &chat).unwrap();
        let two = queued(&read, "Two");
        actions::steer(&world.store, &chat, Steer::Queued(two)).unwrap();
        let read = world.ended(&chat, 3);
        let mut expected = trickled().to_vec();
        expected.extend(hello("Two"));
        expected.extend(hello("One"));
        assert_eq!(said(&read), expected);
    });
}

#[test]
fn steering_new_text_interrupts_the_turn_and_runs_it_before_the_queue() {
    let world = World::new("chat-claude-steer-text");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        world.trickle(&chat);
        actions::send(&world.store, &chat, "Queued").unwrap();
        actions::steer(&world.store, &chat, Steer::Text("Now".into())).unwrap();
        let read = world.ended(&chat, 3);
        let mut expected = trickled().to_vec();
        expected.extend(hello("Now"));
        expected.extend(hello("Queued"));
        assert_eq!(said(&read), expected);
    });
}

#[test]
fn a_stop_holds_the_queue_until_resumed_or_steered() {
    let world = World::new("chat-claude-stop-holds");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        world.trickle(&chat);
        actions::send(&world.store, &chat, "Later").unwrap();
        actions::stop(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 1);
        assert_eq!(said(&read), trickled());
        assert_eq!(queue(&read), (vec!["Later"], true));
        // The held queue stays while the host polls on.
        std::thread::sleep(Duration::from_millis(200));
        let read = actions::read(&world.store, &chat).unwrap();
        assert_eq!((read.status, read.items.len()), (Status::Idle, 3));
        // Resuming runs it.
        actions::queue_resume(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(said(&read)[3..], hello("Later"));
        assert_eq!(queue(&read), (Vec::new(), false));

        // So does steering a held message.
        world.trickle(&chat);
        actions::send(&world.store, &chat, "After").unwrap();
        actions::stop(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 3);
        assert_eq!(queue(&read), (vec!["After"], true));
        actions::steer(&world.store, &chat, Steer::Queued(queued(&read, "After"))).unwrap();
        let read = world.ended(&chat, 4);
        assert_eq!(said(&read)[6..9], trickled());
        assert_eq!(said(&read)[9..], hello("After"));
    });
}

/// The crash test's host: runs only in the process that test starts, until it is killed.
#[test]
fn host_process_for_the_crash_test() {
    let Some(root) = std::env::var_os(HOST_VAR) else {
        return;
    };
    support::use_test_timing();
    let world = World::at(PathBuf::from(root));
    (world.claude(1).run(&world.store, &AtomicBool::new(false))).unwrap();
}

#[test]
fn a_host_killed_mid_turn_leaves_the_turn_for_the_next_to_end() {
    /// Kills the host process when dropped, also when the test panics.
    struct Killed(Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let world = World::new("chat-claude-crash");
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    let mut host = Killed(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host_process_for_the_crash_test",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(HOST_VAR, &world.root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_locked()
            .unwrap(),
    );
    world.trickle(&chat);
    actions::send(&world.store, &chat, "Queued").unwrap();
    // SIGKILL: the host writes nothing more.
    host.0.kill().unwrap();
    host.0.wait().unwrap();
    let stored = world.store.read(&chat).unwrap();
    assert_eq!(stored.head.status, Status::Running);
    assert!(stored.head.claim.is_some());
    let session = stored.head.session_id.unwrap();

    // The next host ends the turn with a note and holds the queue; resumed, the queued
    // message continues the session.
    world.with_host(&world.claude(1), || {
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read),
            [
                item("user", "trickle", ""),
                item("assistant", "Working", "streaming false"),
                item("note", STOPPED, ""),
                item("ended", "Interrupted", ""),
            ]
        );
        assert_eq!(queue(&read), (vec!["Queued"], true));
        actions::queue_resume(&world.store, &chat).unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(said(&read)[4..], hello("Queued"));
    });
    let argvs = world.argvs();
    assert!(
        argvs
            .last()
            .unwrap()
            .contains(&format!("--resume={session}")),
        "{argvs:?}"
    );
}

#[test]
fn the_agent_calls_the_products_tools_without_asking_and_proposes() {
    let world = World::new("chat-claude-tools");
    let state = world.root.join("state");
    let config = world.claude(1).planning({
        let state = state.clone();
        move |_, plan| {
            plan.tools = vec![ToolServer {
                name: "chat".into(),
                command: vec![
                    env!("CARGO_BIN_EXE_chat-tools").into(),
                    state.display().to_string(),
                ],
            }];
            plan.reads = true;
            plan.deny = Some(Places {
                plugin_state: state.clone(),
                writable: Vec::new(),
            });
        }
    });
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        // The stand-in asks before a tool call no --allowedTools rule allows, so a turn that
        // ends without waiting on the user called it without asking.
        actions::send(&world.store, &chat, r#"mcp chat greet {"name": "Ada"}"#).unwrap();
        let read = world.ended(&chat, 1);
        let greeted = "The tool said: Hello, Ada, from the chat's tool, which the chat's agent started.";
        assert_eq!(
            said(&read),
            [
                item("user", r#"mcp chat greet {"name": "Ada"}"#, ""),
                item("step", "mcp__chat__greet", "Completed"),
                item("assistant", greeted, "streaming false"),
                item("ended", "Completed", ""),
            ]
        );

        // propose puts its card in the running turn. The tool server writes the card while the
        // host may still be writing the call's step, so either may come first.
        let propose = r#"mcp chat propose {"title": "Free 2 GB", "body": "Three caches.", "target": "add-to-selection"}"#;
        actions::send(&world.store, &chat, propose).unwrap();
        let read = world.ended(&chat, 2);
        let mut turn = said(&read).split_off(4);
        let step = item("step", "mcp__chat__propose", "Completed");
        assert_eq!(turn.iter().filter(|said| **said == step).count(), 1);
        turn.retain(|said| *said != step);
        assert_eq!(
            turn,
            [
                item("user", propose, ""),
                item("proposal", "Free 2 GB", "Three caches. -> add-to-selection"),
                item(
                    "assistant",
                    "The tool said: The card is in the chat; the user decides whether to press it.",
                    "streaming false"
                ),
                item("ended", "Completed", ""),
            ]
        );
    });

    // The server listed its tool and propose, for the chat its environment named.
    let log = std::fs::read_to_string(world.root.join("work/agent-log.jsonl")).unwrap();
    let calls: Vec<Value> = (log.lines())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["event"] == "mcp")
        .collect();
    assert_eq!(calls.len(), 2, "{log}");
    assert_eq!(calls[0]["tools"], json!(["greet", "propose"]));
    let argv = &world.argvs()[0];
    let after = |flag: &str| argv.iter().position(|a| a == flag).map(|at| &argv[at + 1]);
    let servers: Value = serde_json::from_str(after("--mcp-config").unwrap()).unwrap();
    assert_eq!(
        servers["mcpServers"]["chat"],
        json!({"command": env!("CARGO_BIN_EXE_chat-tools"), "args": [state.display().to_string()],
               "env": {CHAT_VAR: chat.to_string()}})
    );
    // The command line allows the tools and the reads, and denies the deny list.
    let rules = |flag: &str| -> Vec<&str> {
        let at = argv
            .iter()
            .position(|a| a == flag)
            .unwrap_or_else(|| panic!("{argv:?}"));
        (argv[at + 1..].iter())
            .take_while(|a| !a.starts_with("--"))
            .map(String::as_str)
            .collect()
    };
    let allowed = rules("--allowedTools");
    for rule in [
        "mcp__chat",
        "Bash(du *)",
        "Bash(git status *)",
        "Bash(git branch)",
    ] {
        assert!(allowed.contains(&rule), "no {rule} in {allowed:?}");
    }
    let denied = rules("--disallowedTools");
    let chats = format!("Edit(/{}/chats/**)", state.display());
    for rule in ["Bash(sudo *)", "Edit(~/.ssh/**)", chats.as_str()] {
        assert!(denied.contains(&rule), "no {rule} in {denied:?}");
    }
    // The base lists, which a product may take for agents outside a chat, are all there.
    for command in COMMANDS {
        let rule = format!("Bash({command} *)");
        assert!(denied.contains(&rule.as_str()), "no {rule} in {denied:?}");
    }
    for path in HOME {
        let rule = match path.strip_suffix('/') {
            Some(folder) => format!("Edit(~/{folder}/**)"),
            None => format!("Edit(~/{path})"),
        };
        assert!(denied.contains(&rule.as_str()), "no {rule} in {denied:?}");
    }
}

#[test]
fn each_chat_gets_the_tool_servers_its_plan_names() {
    let world = World::new("chat-claude-tools-per-chat");
    let state = world.root.join("state");
    let config = world.claude(1).planning(move |opening, plan| {
        plan.tools = vec![ToolServer {
            name: opening.settings["tools"].as_str().unwrap().into(),
            command: vec![
                env!("CARGO_BIN_EXE_chat-tools").into(),
                state.display().to_string(),
            ],
        }];
    });
    let greeted =
        "The tool said: Hello, Ada, from the chat's tool, which the chat's agent started.";
    let mut servers = Vec::new();
    world.with_host(&config, || {
        for (n, name) in ["alpha", "beta"].into_iter().enumerate() {
            let chat = actions::new_chat(&world.store, json!({"tools": name}), None).unwrap();
            let call = format!(r#"mcp {name} greet {{"name": "Ada"}}"#);
            actions::send(&world.store, &chat, &call).unwrap();
            // Called without asking: the turn didn't wait on the user.
            assert_eq!(
                said(&world.ended(&chat, 1)),
                [
                    item("user", &call, ""),
                    item("step", &format!("mcp__{name}__greet"), "Completed"),
                    item("assistant", greeted, "streaming false"),
                    item("ended", "Completed", ""),
                ]
            );
            let argv = &world.argvs()[n];
            let at = argv.iter().position(|a| a == "--mcp-config").unwrap();
            let config: Value = serde_json::from_str(&argv[at + 1]).unwrap();
            let named: Vec<String> = (config["mcpServers"].as_object().unwrap().keys())
                .cloned()
                .collect();
            servers.push(named);
        }
    });
    assert_eq!(servers, [["alpha"], ["beta"]]);
}

/// What an `open` was told: whether it resumes, and why a resume failed.
type Opened = (bool, Option<String>);

#[test]
fn a_session_that_cant_resume_is_planned_again_and_an_err_keeps_it_for_the_next_message() {
    let world = World::new("chat-claude-replan");
    let opened: Arc<Mutex<Vec<Opened>>> = Arc::default();
    let refuse = Arc::new(AtomicBool::new(true));
    let config = world.chats(1, {
        let (opened, refuse) = (Arc::clone(&opened), Arc::clone(&refuse));
        move |opening, base| {
            let failed = opening.resume_failed.map(|e| e.message.clone());
            opened.lock().unwrap().push((opening.resuming, failed));
            if opening.resume_failed.is_some() && refuse.load(Ordering::SeqCst) {
                return Err("The provider is down; try again.".into());
            }
            Ok(Plan::new(claude(opening.settings, base)?))
        }
    });
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    on_a_missing_session(&world, &chat);
    world.with_host(&config, || {
        // The product's Err fails the message, and the chat keeps the session for the next.
        actions::send(&world.store, &chat, "Hello?").unwrap();
        assert_eq!(
            said(&world.ended(&chat, 1)),
            [
                item("user", "Hello?", ""),
                item("ended", "Failed", "The provider is down; try again."),
            ]
        );
        let kept = world.store.read(&chat).unwrap().head.session_id;
        assert_eq!(kept.as_deref(), Some("missing-session"));
        // Its plan goes on in a new session.
        refuse.store(false, Ordering::SeqCst);
        actions::send(&world.store, &chat, "Again").unwrap();
        let read = world.ended(&chat, 2);
        let [_, note, answer, ended] = said(&read)[2..].to_vec().try_into().unwrap();
        assert!(note.1.contains("couldn't resume"), "{note:?}");
        assert_eq!(
            [answer, ended],
            [
                item("assistant", "Hello.", "streaming false"),
                item("ended", "Completed", "")
            ]
        );
    });
    let opened = opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 4, "{opened:?}");
    for (n, (resuming, failed)) in opened.iter().enumerate() {
        // Each message's open resumes; the open again says why it couldn't.
        assert_eq!(*resuming, n % 2 == 0, "{opened:?}");
        let failed = failed.as_deref().unwrap_or_default();
        assert_eq!(
            failed.contains("No conversation found"),
            n % 2 == 1,
            "{opened:?}"
        );
    }
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    assert_ne!(session, "missing-session");
    assert_eq!(
        config.closes(),
        [(chat.clone(), Closed::Failed), (chat, Closed::HostStopped)]
    );
}

#[test]
fn a_plans_progress_shows_while_the_session_opens() {
    let world = World::new("chat-claude-progress");
    let (go, ready) = mpsc::channel::<()>();
    let ready = Mutex::new(ready);
    let config = world.chats(1, move |opening, base| {
        (opening.progress)("Getting ready");
        let _ = ready.lock().unwrap().recv();
        (opening.progress)("Ready");
        Ok(Plan::new(claude(opening.settings, base)?))
    });
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.wait(&chat, |read| {
            read.status == Status::Running
                && said(read)
                    == [
                        item("user", "Hello?", ""),
                        item("note", "Getting ready", ""),
                    ]
        });
        go.send(()).unwrap();
        // Each step of the progress replaced the last.
        let read = world.ended(&chat, 1);
        assert_eq!(
            said(&read)[..2],
            [item("user", "Hello?", ""), item("note", "Ready", "")]
        );
        assert_eq!(said(&read)[2..], hello("Hello?")[1..]);
    });
}

/// The world's file store, from which `forget` takes a chat, as a product's delete does: reading
/// or changing it is `NotFound`, and the host sees it waiting, so its thread looks.
struct Forgetting {
    store: eevee_chat::store::FileStore,
    gone: Mutex<Option<ChatId>>,
    forgot: AtomicU64,
}

impl Forgetting {
    fn forget(&self, chat: &ChatId) {
        *self.gone.lock().unwrap() = Some(chat.clone());
        self.forgot.fetch_add(1, Ordering::SeqCst);
    }

    fn there(&self, chat: &ChatId) -> eevee_chat::Result<()> {
        if self.gone.lock().unwrap().as_ref() == Some(chat) {
            return Err(eevee_chat::Error::not_found(format!("no chat {chat}")));
        }
        Ok(())
    }
}

impl Store for Forgetting {
    fn create(&self, settings: Value, context: Option<String>) -> eevee_chat::Result<ChatId> {
        self.store.create(settings, context)
    }

    fn read(&self, chat: &ChatId) -> eevee_chat::Result<Stored> {
        self.there(chat)?;
        self.store.read(chat)
    }

    fn head(&self, chat: &ChatId) -> eevee_chat::Result<Head> {
        self.there(chat)?;
        self.store.head(chat)
    }

    fn update(&self, chat: &ChatId, change: Change) -> eevee_chat::Result<()> {
        self.there(chat)?;
        self.store.update(chat, change)
    }

    fn active(&self) -> eevee_chat::Result<Vec<(ChatId, Head)>> {
        let mut active = self.store.active()?;
        for (chat, head) in &mut active {
            if self.there(chat).is_err() {
                head.status = Status::Waiting;
            }
        }
        Ok(active)
    }

    fn list(&self) -> eevee_chat::Result<Vec<(ChatId, Head)>> {
        self.store.list()
    }

    fn claim(&self, chat: &ChatId, host: &HostId) -> eevee_chat::Result<bool> {
        self.store.claim(chat, host)
    }

    fn changes(&self) -> eevee_chat::Result<u64> {
        Ok(self.store.changes()? + self.forgot.load(Ordering::SeqCst))
    }
}

#[test]
fn a_chat_the_store_no_longer_has_closes_its_session_as_gone() {
    let world = World::new("chat-claude-gone");
    let config = world.claude(1);
    let store = Forgetting {
        store: world.store.clone(),
        gone: Mutex::default(),
        forgot: AtomicU64::new(0),
    };
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    world.with_host_on(&store, &config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.ended(&chat, 1);
        store.forget(&chat);
        let since = std::time::Instant::now();
        while config.closes().is_empty() {
            assert!(since.elapsed() < common::WAIT, "never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    assert_eq!(config.closes(), [(chat, Closed::Gone)]);
}

#[test]
fn a_turn_claude_ends_with_an_error_in_words_fails_with_those_words_alone() {
    let world = World::new("chat-claude-spend-limit");
    let config = world.claude(1);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    let read = world.with_host(&config, || {
        actions::send(&world.store, &chat, "spend limit").unwrap();
        world.ended(&chat, 1)
    });
    // Claude says it as a result whose subtype is `success`, with `is_error`.
    let limit = "You've hit your individual spend limit · resets 5pm";
    assert_eq!(said(&read).last(), Some(&item("ended", "Failed", limit)));
}

#[test]
fn a_chosen_model_and_effort_run_from_the_next_message_resuming_the_session() {
    let world = World::new("chat-claude-choose");
    let lists = world.root.join("choices");
    // As a product's `open` does: the chat's choice makes the spec's agent, model, and effort.
    let config = world.config(1, |settings, base| {
        let agent = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        let mut spec = base.spec(agent, Level::Ask, Settings::None);
        eevee_chat::choice::apply(settings, &mut spec)?;
        Ok(spec)
    });
    let settings = json!({"ai": "claude", "model": "sonnet"});
    let chat = actions::new_chat(&world.store, settings, None).unwrap();
    world.with_host(&config, || {
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.ended(&chat, 1);
        let choice = Choice {
            ai: Ai::Claude,
            model: Some("opus".into()),
            effort: Some("high".into()),
            context_budget: None,
        };
        actions::choose(&world.store, &chat, choice, &lists).unwrap();
        actions::send(&world.store, &chat, "Again?").unwrap();
        world.ended(&chat, 2);
    });
    let session = world.store.read(&chat).unwrap().head.session_id.unwrap();
    let starts = world.logged("started");
    let argv =
        |n: usize| -> Vec<String> { serde_json::from_value(starts[n]["argv"].clone()).unwrap() };
    assert!(
        argv(0).contains(&"--model=sonnet".to_string()),
        "{:?}",
        argv(0)
    );
    assert_eq!(starts[0]["env"].get("CLAUDE_CODE_EFFORT_LEVEL"), None);
    // The next message resumed the same session on the chosen model and effort.
    for flag in [format!("--resume={session}"), "--model=opus".to_string()] {
        assert!(argv(1).contains(&flag), "{:?}", argv(1));
    }
    assert_eq!(starts[1]["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "high");
    let closes: Vec<Closed> = config.closes().into_iter().map(|(_, why)| why).collect();
    assert_eq!(closes[0], Closed::Rechosen);
}
