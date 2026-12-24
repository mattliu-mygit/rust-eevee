//! Who hosts a store ([`host::run`]): of two would-be hosts one serves, and the other finds the
//! store served or waits for it; a host serving until idle returns once the store has no work,
//! but stays while a turn waits on the user; a message sent while such a host hands over is
//! served; a crashed host's lock is taken over; a long-lived host keeps serving. The agent is
//! eevee's stand-in Claude (`claude-session`, `eevee::fake`) on a temporary `PATH`.

#[path = "../../eevee/tests/support/mod.rs"]
mod support;

mod common;

use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Base, Chats, STOPPED, World, item, needs_you, option, said};
use eevee::spec::{Agent, ClaudeOptions, Level, RunSpec, Settings};
use eevee_chat::format::Status;
use eevee_chat::host::{Hosted, Until};
use eevee_chat::store::{Change, Head, Store, Stored};
use eevee_chat::{ChatId, Closed, HostId, Keep, actions};
use eevee_os::spawn::Spawn;
use serde_json::{Value, json};

/// Set to a world's folder, it makes `host_process_for_the_lock_test` run a host there.
const HOST_VAR: &str = "EEVEE_CHAT_TEST_LOCK_HOST";

/// Claude at `ask`, whatever the chat's settings.
fn claude(_: &Value, base: Base) -> Result<RunSpec, String> {
    let agent = Agent::Claude {
        model: None,
        options: ClaudeOptions::default(),
    };
    Ok(base.spec(agent, Level::Ask, Settings::None))
}

/// The host's chats, whose sessions stay open while the host runs ([`eevee_chat::Plan::new`]).
fn chats(world: &World) -> Chats {
    world.config(1, claude)
}

/// Chats whose `open` sets `opened`, so a test sees whether their host ever served.
fn watched(world: &World, opened: &Arc<AtomicBool>) -> Chats {
    let opened = Arc::clone(opened);
    world.chats(1, move |opening, base| {
        opened.store(true, Ordering::SeqCst);
        claude(opening.settings, base).map(eevee_chat::Plan::new)
    })
}

/// Sends "trickle", which streams "Working" and runs until interrupted, and waits until the store
/// has that text.
#[track_caller]
fn trickle(world: &World, chat: &ChatId) {
    actions::send(&world.store, chat, "trickle").unwrap();
    world.wait(chat, |read| {
        said(read).iter().any(|said| said.1 == "Working")
    });
}

/// The items of a turn the agent answered "Hello.".
fn hello(text: &str) -> [(&'static str, String, String); 3] {
    [
        item("user", text, ""),
        item("assistant", "Hello.", "streaming false"),
        item("ended", "Completed", ""),
    ]
}

/// A few of the test host's polls, long enough for a host to have ended had it been going to.
fn a_few_polls() {
    std::thread::sleep(Duration::from_millis(200));
}

/// Sets the flag when dropped, also when the test panics, so a host it stops ends: made inside
/// the thread scope, which waits for the host before a panic leaves it.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_command_serves_the_store_until_it_is_idle_then_returns() {
    let world = World::new("chat-host-idle");
    let config = chats(&world);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();

    // No host serves the store, so the command that sent the message serves it, and returns
    // once the turn has ended, closing the session the plan keeps while the host runs.
    actions::send(&world.store, &chat, "Hello?").unwrap();
    let stop = AtomicBool::new(false);
    let hosted = config.run_until(&world.store, Until::Idle, &stop).unwrap();
    assert_eq!(hosted, Hosted::Served);
    let read = actions::read(&world.store, &chat).unwrap();
    assert_eq!(said(&read), hello("Hello?"));
    assert_eq!(world.store.head(&chat).unwrap().claim, None);
    assert_eq!(config.closes(), [(chat.clone(), Closed::HostStopped)]);

    // A store with no work returns at once.
    let since = Instant::now();
    let hosted = config.run_until(&world.store, Until::Idle, &stop).unwrap();
    assert_eq!(hosted, Hosted::Served);
    assert!(
        since.elapsed() < Duration::from_secs(5),
        "{:?}",
        since.elapsed()
    );

    // A session the plan keeps for an idle time keeps the host that long, then closes as idle.
    let idle = Duration::from_millis(300);
    let config = chats(&world).planning(move |_, plan| plan.keep = Keep::UntilIdle(idle));
    actions::send(&world.store, &chat, "Again?").unwrap();
    let since = Instant::now();
    let hosted = config.run_until(&world.store, Until::Idle, &stop).unwrap();
    assert_eq!(hosted, Hosted::Served);
    assert!(since.elapsed() >= idle, "{:?}", since.elapsed());
    assert_eq!(said(&world.ended(&chat, 2))[3..], hello("Again?"));
    assert_eq!(config.closes(), [(chat, Closed::Idle)]);
}

#[test]
fn a_turn_waiting_on_the_user_keeps_the_host_serving_until_idle() {
    let world = World::new("chat-host-approval");
    let config = chats(&world);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    // "approve" asks before a Write.
    actions::send(&world.store, &chat, "approve").unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = Stop(&stop);
        let running = scope.spawn(|| config.run_until(&world.store, Until::Idle, &stop));
        let (approval, _) = needs_you(&world, &chat);
        a_few_polls();
        assert!(
            !running.is_finished(),
            "the host left a turn waiting on the user"
        );

        world.answer(&chat, &approval, option("allow", None));
        world.ended(&chat, 1);
        assert_eq!(running.join().unwrap().unwrap(), Hosted::Served);
    });
    assert_eq!(world.store.head(&chat).unwrap().status, Status::Idle);
}

#[test]
fn of_two_would_be_hosts_one_serves_and_the_other_finds_it_or_waits() {
    let world = World::new("chat-host-two");
    let first = chats(&world);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    let stop = AtomicBool::new(false);
    let (later, waiter) = (Arc::default(), Arc::default());
    let long = AtomicBool::new(false);
    let later_chats = watched(&world, &later);
    let waiting_chats = watched(&world, &waiter);
    std::thread::scope(|scope| {
        let (_stop, _long) = (Stop(&stop), Stop(&long));
        let serving = scope.spawn(|| {
            actions::send(&world.store, &chat, "trickle").unwrap();
            first.run_until(&world.store, Until::Idle, &stop)
        });
        world.wait(&chat, |read| {
            said(read).iter().any(|said| said.1 == "Working")
        });

        // A second command finds the store served and returns at once, serving nothing.
        let hosted = later_chats.run_until(&world.store, Until::Idle, &stop);
        assert_eq!(hosted.unwrap(), Hosted::Elsewhere);
        assert!(!later.load(Ordering::SeqCst));

        // The long-lived process waits for the lock while the command's host serves.
        let waiting = scope.spawn(|| waiting_chats.run_until(&world.store, Until::Stopped, &long));
        a_few_polls();
        assert!(!waiting.is_finished());
        assert!(!waiter.load(Ordering::SeqCst));

        // Once the turn ends, the command's host is idle and returns, and the long-lived one
        // serves the next message.
        actions::stop(&world.store, &chat).unwrap();
        assert_eq!(serving.join().unwrap().unwrap(), Hosted::Served);
        actions::send(&world.store, &chat, "Hello?").unwrap();
        let read = world.ended(&chat, 2);
        assert_eq!(said(&read)[3..], hello("Hello?"));
        assert!(waiter.load(Ordering::SeqCst));
        long.store(true, Ordering::SeqCst);
        assert_eq!(waiting.join().unwrap().unwrap(), Hosted::Served);
    });
    assert_eq!(first.closes(), [(chat.clone(), Closed::HostStopped)]);
    assert_eq!(waiting_chats.closes(), [(chat, Closed::HostStopped)]);
    assert!(later_chats.closes().is_empty());
}

/// The file store, hiding one chat's message from the host while it holds the host lock, as if
/// the message came after the host found the store idle and before it let the lock go; and
/// recording which host claimed each chat.
struct Handover {
    store: eevee_chat::store::FileStore,
    /// The chat hidden, and how many writes of its the change counter hides.
    hidden: Mutex<Option<(ChatId, u64)>>,
    claims: Mutex<Vec<(ChatId, HostId)>>,
}

impl Handover {
    /// Sends `text` to `chat`, which the host doesn't see until it has let the lock go.
    fn send_hidden(&self, chat: &ChatId, text: &str) {
        let mut hidden = self.hidden.lock().unwrap();
        actions::send(&self.store, chat, text).unwrap();
        *hidden = Some((chat.clone(), 1));
    }

    /// Whether no host holds the lock.
    fn lock_free(&self) -> bool {
        let file = File::options()
            .write(true)
            .open(self.store.host_lock())
            .unwrap();
        file.try_lock().is_ok()
    }

    fn host_of(&self, chat: &ChatId) -> HostId {
        let claims = self.claims.lock().unwrap();
        let found = claims.iter().find(|(claimed, _)| claimed == chat);
        found.unwrap().1.clone()
    }
}

impl Store for Handover {
    fn create(&self, settings: Value, context: Option<String>) -> eevee_chat::Result<ChatId> {
        self.store.create(settings, context)
    }

    fn read(&self, chat: &ChatId) -> eevee_chat::Result<Stored> {
        self.store.read(chat)
    }

    fn head(&self, chat: &ChatId) -> eevee_chat::Result<Head> {
        self.store.head(chat)
    }

    fn update(&self, chat: &ChatId, change: Change) -> eevee_chat::Result<()> {
        self.store.update(chat, change)
    }

    fn active(&self) -> eevee_chat::Result<Vec<(ChatId, Head)>> {
        let mut hidden = self.hidden.lock().unwrap();
        let mut active = self.store.active()?;
        match hidden.clone() {
            Some(_) if self.lock_free() => *hidden = None,
            Some((chat, _)) => active.retain(|(listed, _)| *listed != chat),
            None => {}
        }
        Ok(active)
    }

    fn list(&self) -> eevee_chat::Result<Vec<(ChatId, Head)>> {
        self.store.list()
    }

    fn claim(&self, chat: &ChatId, host: &HostId) -> eevee_chat::Result<bool> {
        let claimed = self.store.claim(chat, host)?;
        if claimed {
            self.claims
                .lock()
                .unwrap()
                .push((chat.clone(), host.clone()));
        }
        Ok(claimed)
    }

    fn changes(&self) -> eevee_chat::Result<u64> {
        let hidden = self.hidden.lock().unwrap();
        let writes = hidden.as_ref().map_or(0, |(_, writes)| *writes);
        Ok(self.store.changes()? - writes)
    }

    fn host_lock(&self) -> PathBuf {
        self.store.host_lock()
    }
}

#[test]
fn a_message_sent_while_the_host_hands_over_is_served() {
    let world = World::new("chat-host-handover");
    let config = chats(&world);
    let store = Handover {
        store: world.store.clone(),
        hidden: Mutex::default(),
        claims: Mutex::default(),
    };
    let first = actions::new_chat(&world.store, json!({}), None).unwrap();
    let second = actions::new_chat(&world.store, json!({}), None).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = Stop(&stop);
        let serving = scope.spawn(|| config.run_until(&store, Until::Idle, &stop));
        trickle(&world, &first);

        // The second message's sender finds the lock held, so leaves it to the host, which
        // doesn't see it before it is idle.
        store.send_hidden(&second, "Hello?");
        let hosted = config.run_until(&world.store, Until::Idle, &stop);
        assert_eq!(hosted.unwrap(), Hosted::Elsewhere);
        actions::stop(&world.store, &first).unwrap();

        // The host, idle, lets the lock go, finds the message, and takes the lock again for it.
        assert_eq!(serving.join().unwrap().unwrap(), Hosted::Served);
    });
    let read = actions::read(&world.store, &second).unwrap();
    assert_eq!(said(&read), hello("Hello?"));
    assert_ne!(store.host_of(&first), store.host_of(&second));
}

/// The lock test's host: runs only in the process that test starts, until it is killed.
#[test]
fn host_process_for_the_lock_test() {
    let Some(root) = std::env::var_os(HOST_VAR) else {
        return;
    };
    support::use_test_timing();
    let world = World::at(PathBuf::from(root));
    (chats(&world).run(&world.store, &AtomicBool::new(false))).unwrap();
}

#[test]
fn a_crashed_hosts_lock_is_taken_over() {
    /// Kills the host process when dropped, also when the test panics.
    struct Killed(Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let world = World::new("chat-host-crash");
    let config = chats(&world);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    let mut host = Killed(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host_process_for_the_lock_test",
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
    trickle(&world, &chat);
    let stop = AtomicBool::new(false);
    let hosted = config.run_until(&world.store, Until::Idle, &stop).unwrap();
    assert_eq!(hosted, Hosted::Elsewhere);

    // SIGKILL: the host lets nothing go itself, but the OS drops its lock.
    host.0.kill().unwrap();
    host.0.wait().unwrap();
    assert_eq!(world.store.head(&chat).unwrap().status, Status::Running);

    // The next host takes the lock, ends the turn the crash left with a note, and serves.
    actions::send(&world.store, &chat, "Hello?").unwrap();
    let hosted = config.run_until(&world.store, Until::Idle, &stop).unwrap();
    assert_eq!(hosted, Hosted::Served);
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
    // The crash held the queue, so the message waits for the user to let it go.
    assert_eq!(read.queue.len(), 1);
    actions::queue_resume(&world.store, &chat).unwrap();
    let hosted = config.run_until(&world.store, Until::Idle, &stop).unwrap();
    assert_eq!(hosted, Hosted::Served);
    assert_eq!(said(&world.ended(&chat, 2))[4..], hello("Hello?"));
}

#[test]
fn a_long_lived_host_keeps_serving_until_stopped() {
    let world = World::new("chat-host-long");
    let config = chats(&world);
    let chat = actions::new_chat(&world.store, json!({}), None).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| config.run_until(&world.store, Until::Stopped, &stop));
        let _stop = Stop(&stop);
        actions::send(&world.store, &chat, "Hello?").unwrap();
        world.ended(&chat, 1);

        // Idle, it keeps serving, and keeps the session open.
        a_few_polls();
        assert!(!running.is_finished());
        assert!(config.closes().is_empty());
        actions::send(&world.store, &chat, "Again?").unwrap();
        assert_eq!(said(&world.ended(&chat, 2))[3..], hello("Again?"));
        assert!(config.closes().is_empty());

        stop.store(true, Ordering::SeqCst);
        assert_eq!(running.join().unwrap().unwrap(), Hosted::Served);
    });
    assert_eq!(config.closes(), [(chat, Closed::HostStopped)]);
}
