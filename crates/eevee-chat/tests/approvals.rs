//! A job that isn't a chat, such as a review's agent, waiting on the user through
//! `eevee_chat::approvals`: its approvals and questions wait as files in the product's state
//! for the answer the user confirmed, which the job checks against the request it holds; an
//! answer planted there, or confirmed for other text, answers nothing; and what nobody answered
//! goes with its turn. The agent is eevee's stand-in Claude (`claude-session`) in a session the
//! test runs itself, as a product's job does.

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{World, option};
use eevee::events::{EndReason, Event};
use eevee::session::{Session, Turn};
use eevee::spec::{Agent, ClaudeOptions, Level, Settings};
use eevee_chat::approvals::{Answered, Folder, Job, Pending};
use eevee_chat::format::{Asked, Item};
use eevee_chat::store::{CONTEXT_MAX, Reply};
use eevee_chat::{Kind, actions};
use serde_json::{Value, json};

const JOB: &str = "20261223T101500Z-4242";
const CONTEXT: &str = "Review of example-org/app#12";

impl World {
    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    /// A session of the stand-in Claude at `ask`, which asks before each call.
    fn session(&self) -> Session {
        let agent = Agent::Claude {
            model: None,
            options: ClaudeOptions::default(),
        };
        Session::start(&self.base().spec(agent, Level::Ask, Settings::None)).unwrap()
    }

    /// The `behavior` of each answer the stand-in read to its permission prompts, in order.
    fn behaviors(&self) -> Vec<String> {
        (self.log().into_iter())
            .filter(|entry| entry["message"]["type"] == "control_response")
            .map(|entry| entry["message"]["response"]["response"]["behavior"].clone())
            .map(|behavior| behavior.as_str().unwrap().to_string())
            .collect()
    }
}

/// Hands `turn`'s events to `job` until one is a request, and returns its item.
fn asked(job: &mut Job, turn: &Turn) -> Item {
    let deadline = Instant::now() + common::WAIT;
    while Instant::now() < deadline {
        let Ok(event) = turn.events().recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        assert!(!matches!(event, Event::TurnEnded { .. }), "{event:?}");
        if let Some(item) = job.ask(turn, &event).unwrap() {
            return item;
        }
    }
    panic!("the agent asked nothing");
}

/// Has `job` send what the user answered until it has something to say.
fn answered(job: &mut Job, turn: &Turn) -> Vec<Answered> {
    let deadline = Instant::now() + common::WAIT;
    while Instant::now() < deadline {
        let answered = job.answer(turn).unwrap();
        if !answered.is_empty() {
            return answered;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("no answer came");
}

/// The turn's last message and how it ended.
fn finish(turn: &Turn) -> (String, EndReason) {
    let mut said = String::new();
    loop {
        match turn.events().recv_timeout(common::WAIT).unwrap() {
            Event::Message { text, .. } => said = text,
            Event::TurnEnded { reason, .. } => return (said, reason),
            _ => {}
        }
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The id and title of the approval `item`.
fn approval(item: &Item) -> (String, String) {
    let Item::Approval { id, title, .. } = item else {
        panic!("{item:?}");
    };
    (id.clone(), title.clone())
}

#[test]
fn an_approval_waits_in_the_jobs_folder_for_the_answer_the_user_confirmed() {
    let world = World::new("approvals-job");
    let state = world.state();
    let session = world.session();
    let mut job = Job::new(&state, JOB, Some(CONTEXT)).unwrap();
    // "approve" asks before a Write of notes.txt.
    let turn = session.turn("approve").unwrap();
    let item = asked(&mut job, &turn);
    let (id, title) = approval(&item);
    assert_eq!(id.len(), 32, "{id}");
    // Only the call at hand is allowed or rejected.
    let Item::Approval { options, .. } = &item else {
        unreachable!()
    };
    let offered: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
    assert_eq!(offered, ["allow", "deny"]);

    // The request waits in the product's state, which only the user may open.
    let folder = Folder::new(&state, JOB).unwrap();
    assert_eq!(folder.path(), state.join("approvals").join(JOB));
    assert_eq!(mode(&state.join("approvals")), 0o700);
    assert_eq!(mode(folder.path()), 0o700);
    assert_eq!(mode(&folder.path().join(format!("{id}.json"))), 0o600);
    let waiting = folder.waiting().unwrap();
    assert_eq!(
        waiting,
        [Pending {
            item: item.clone(),
            context: Some(CONTEXT.into()),
            asked_at: waiting[0].asked_at,
        }]
    );

    // The text the user confirms names the job, its context, what the agent asks, and the
    // answer; a reply the request doesn't take is refused before anyone confirms it.
    let allow = option("allow", None);
    let text = folder.answer_text(&id, &allow).unwrap();
    let shown: Value = serde_json::from_str(&text).unwrap();
    let detail =
        serde_json::to_string_pretty(&json!({"file_path": "notes.txt", "content": "hello"}));
    assert_eq!(
        shown,
        json!({"job": JOB, "context": CONTEXT, "request": id, "agent_asks": title,
               "detail": detail.unwrap(), "answer": "Allow", "option_id": "allow",
               "kind": "allow_once"})
    );
    for reply in [
        option("always", None),
        option("allow", Some("Go on")),
        option("deny", Some(" ")),
        Reply::Answers(vec!["Yes".into()]),
    ] {
        let error = folder.answer_text(&id, &reply).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{reply:?}: {error}");
    }
    // So is an answer to a request the job doesn't wait on, or with what isn't a fingerprint.
    let fingerprint = actions::fingerprint(&text);
    let other = "0123456789abcdef".repeat(2);
    for request in [other.as_str(), "../../chats/x", "nope"] {
        let error = folder.answer_text(request, &allow).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{request}: {error}");
        let error = (folder.answer_apply(request, allow.clone(), &fingerprint)).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{request}: {error}");
    }
    for bad in ["", "f", &fingerprint.to_uppercase()] {
        let error = folder.answer_apply(&id, allow.clone(), bad).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{bad:?}: {error}");
    }

    // An answer confirmed for other text answers nothing: the request still waits.
    let wrong = actions::fingerprint("Allow anything");
    folder.answer_apply(&id, allow.clone(), &wrong).unwrap();
    assert_eq!(
        answered(&mut job, &turn),
        [Answered::NotConfirmed {
            request: id.clone()
        }]
    );
    assert_eq!(folder.waiting().unwrap(), waiting);

    // So does one confirmed for a request rewritten where it waits, as an agent that could
    // write there could: the job checks it against the request it holds, and writes that back.
    let request = folder.path().join(format!("{id}.json"));
    let mut planted: Value = serde_json::from_slice(&std::fs::read(&request).unwrap()).unwrap();
    planted["item"]["title"] = json!("Read notes.txt");
    std::fs::write(&request, planted.to_string()).unwrap();
    let seen = folder.answer_text(&id, &allow).unwrap();
    assert!(seen.contains("Read notes.txt"), "{seen}");
    folder
        .answer_apply(&id, allow.clone(), &actions::fingerprint(&seen))
        .unwrap();
    assert_eq!(
        answered(&mut job, &turn),
        [Answered::NotConfirmed {
            request: id.clone()
        }]
    );
    assert_eq!(folder.waiting().unwrap(), waiting);

    // The answer the user confirmed goes to the agent, and the request goes, its folder with it.
    folder
        .answer_apply(&id, allow.clone(), &fingerprint)
        .unwrap();
    let Answered::Sent { item, guidance } = answered(&mut job, &turn).remove(0) else {
        panic!("not sent");
    };
    assert!(matches!(
        item,
        Item::Approval {
            status: Asked::Answered,
            answer: Some(ref answer),
            ..
        } if answer == "allow"
    ));
    assert_eq!(guidance, None);
    assert_eq!(finish(&turn), ("Wrote it.".into(), EndReason::Completed));
    assert!(folder.waiting().unwrap().is_empty());
    assert!(!folder.path().exists());
    assert_eq!(world.behaviors(), ["allow"]);
    job.end_turn();
    session.stop().unwrap();
}

#[test]
fn a_guided_answer_rejects_the_call_and_gives_the_guidance_to_send_next() {
    let world = World::new("approvals-guide");
    let state = world.state();
    let session = world.session();
    let mut job = Job::new(&state, JOB, None).unwrap();
    let turn = session.turn("approve").unwrap();
    let (id, title) = approval(&asked(&mut job, &turn));
    let folder = Folder::new(&state, JOB).unwrap();
    let guided = option("deny", Some("Write it to the log instead."));
    let text = folder.answer_text(&id, &guided).unwrap();
    let shown: Value = serde_json::from_str(&text).unwrap();
    // No context: the job alone names it.
    assert_eq!(shown["job"], JOB);
    assert_eq!(shown.get("context"), None);
    assert_eq!(shown["guidance"], "Write it to the log instead.");

    // Guidance the user didn't see answers nothing.
    let other = option("deny", Some("Delete it."));
    (folder.answer_apply(&id, other, &actions::fingerprint(&text))).unwrap();
    assert!(matches!(
        answered(&mut job, &turn)[..],
        [Answered::NotConfirmed { .. }]
    ));

    folder
        .answer_apply(&id, guided, &actions::fingerprint(&text))
        .unwrap();
    let Answered::Sent { guidance, .. } = answered(&mut job, &turn).remove(0) else {
        panic!("not sent");
    };
    assert_eq!(
        guidance.as_deref(),
        Some(
            format!(
                "I rejected the call you asked to make ({title}). My guidance: Write it to the \
                 log instead."
            )
            .as_str()
        )
    );
    assert_eq!(finish(&turn).0, "Didn't write it.");
    assert_eq!(world.behaviors(), ["deny"]);
    session.stop().unwrap();
}

#[test]
fn a_question_waits_for_the_answers_the_user_confirmed() {
    let world = World::new("approvals-question");
    let state = world.state();
    let session = world.session();
    let mut job = Job::new(&state, JOB, Some(CONTEXT)).unwrap();
    // "question" asks one question with the options BLUE and GREEN.
    let turn = session.turn("question").unwrap();
    let item = asked(&mut job, &turn);
    let folder = Folder::new(&state, JOB).unwrap();
    let blue = Reply::Answers(vec!["BLUE".into()]);
    let text = folder.answer_text(item.id(), &blue).unwrap();
    let shown: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        shown,
        json!({"job": JOB, "context": CONTEXT, "request": item.id(),
               "agent_asks": [{"question": "Which color?", "answer": "BLUE"}]})
    );
    folder
        .answer_apply(item.id(), blue, &actions::fingerprint(&text))
        .unwrap();
    assert!(matches!(
        answered(&mut job, &turn)[..],
        [Answered::Sent {
            item: Item::Question {
                status: Asked::Answered,
                ..
            },
            guidance: None
        }]
    ));
    assert_eq!(finish(&turn).0, "Chose BLUE.");
    session.stop().unwrap();
}

#[test]
fn what_nobody_answered_goes_with_its_turn_or_its_job() {
    let world = World::new("approvals-unanswered");
    let state = world.state();
    let session = world.session();
    let folder = Folder::new(&state, JOB).unwrap();

    // An interrupt denies what still waits; the turn's end lets it go.
    let mut job = Job::new(&state, JOB, Some(CONTEXT)).unwrap();
    let turn = session.turn("approve").unwrap();
    let (id, _) = approval(&asked(&mut job, &turn));
    turn.interrupt().unwrap();
    assert_eq!(finish(&turn).1, EndReason::Interrupted);
    // An answer that comes after the turn ended is one the job no longer holds.
    let text = folder.answer_text(&id, &option("allow", None)).unwrap();
    job.end_turn();
    assert!(folder.waiting().unwrap().is_empty());
    assert!(!folder.path().exists());
    let error = (folder.answer_apply(&id, option("allow", None), &actions::fingerprint(&text)))
        .unwrap_err();
    assert_eq!(error.kind, Kind::Refused, "{error}");
    // eevee answered it denied as it interrupted the turn.
    assert_eq!(world.behaviors(), ["deny"]);

    // A job that drops, as when its process returns early, lets its requests go too.
    let mut job = Job::new(&state, JOB, None).unwrap();
    let turn = session.turn("approve").unwrap();
    asked(&mut job, &turn);
    assert_eq!(folder.waiting().unwrap().len(), 1);
    drop(job);
    assert!(folder.waiting().unwrap().is_empty());
    turn.interrupt().unwrap();
    finish(&turn);
    session.stop().unwrap();
}

#[test]
fn a_job_is_named_by_a_plain_id_and_a_one_line_context() {
    let state = Path::new("/nonexistent-state");
    for job in [
        "",
        ".",
        "..",
        "../chats",
        "a/b",
        ".hidden",
        &"x".repeat(101),
    ] {
        let error = Folder::new(state, job).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{job:?}: {error}");
    }
    Folder::new(state, JOB).unwrap();
    for context in ["", "  ", "two\nlines", &"x".repeat(CONTEXT_MAX + 1)] {
        let error = Job::new(state, JOB, Some(context)).map(|_| ()).unwrap_err();
        assert_eq!(error.kind, Kind::Refused, "{context:?}: {error}");
    }
    // A job that waits on nothing lists nothing, its folder not yet made.
    assert!(
        Folder::new(state, JOB)
            .unwrap()
            .waiting()
            .unwrap()
            .is_empty()
    );
}
