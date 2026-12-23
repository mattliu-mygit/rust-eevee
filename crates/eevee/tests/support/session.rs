//! What the session tests share: their stand-ins' folder and log, and reading a turn's events.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eevee::events::{EndReason, Event};
use eevee::session::Turn;
use serde_json::Value;

use super::Folder;
use super::kill::gone;

/// How long a test waits for an event, or for a stand-in to log something, before it fails.
pub const WAIT: Duration = Duration::from_secs(15);

/// The `python3` on this process's `PATH`, which runs the session stand-ins and the provider
/// double.
pub fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

/// A temporary folder with an empty workdir, a transcripts folder beside it, and the stand-ins
/// on its `bin/`, which log what they do to `agent-log.jsonl` in the workdir. Each test file
/// adds its own `new`, which writes its stand-ins, and its spec.
pub struct Setup {
    pub folder: Folder,
}

impl Setup {
    /// The setup in `folder`, its workdir created.
    pub fn in_folder(folder: Folder) -> Setup {
        let setup = Setup { folder };
        std::fs::create_dir_all(setup.workdir()).unwrap();
        setup
    }

    pub fn workdir(&self) -> PathBuf {
        self.folder.path().join("work")
    }

    /// What the stand-in logged, in order.
    pub fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.workdir().join("agent-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The entries the stand-in logged as `event`.
    pub fn logged(&self, event: &str) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|entry| entry["event"] == event)
            .collect()
    }

    /// The messages the stand-in read, in order.
    pub fn read(&self) -> Vec<Value> {
        (self.logged("read").into_iter())
            .map(|entry| entry["message"].clone())
            .collect()
    }

    /// Waits until the stand-in has logged an `event` entry for which `matches` holds.
    #[track_caller]
    pub fn wait_logged(&self, event: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let since = Instant::now();
        loop {
            if let Some(entry) = self.logged(event).into_iter().find(|e| matches(e)) {
                return entry;
            }
            assert!(since.elapsed() < WAIT, "no {event} in {:?}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the stand-in has read a message for which `matches` holds.
    #[track_caller]
    pub fn wait_read(&self, matches: impl Fn(&Value) -> bool) -> Value {
        self.wait_logged("read", |entry| matches(&entry["message"]))["message"].clone()
    }
}

/// The turn's next event.
#[track_caller]
pub fn next(turn: &Turn) -> Event {
    turn.events().recv_timeout(WAIT).expect("an event")
}

/// The turn's events up to and including the first for which `stop` holds.
#[track_caller]
pub fn until(turn: &Turn, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        let event = next(turn);
        let done = stop(&event);
        events.push(event);
        if done {
            return events;
        }
    }
}

pub fn ended(event: &Event) -> bool {
    matches!(event, Event::TurnEnded { .. })
}

pub fn delta(id: &str, text: &str) -> Event {
    Event::MessageDelta {
        message_id: id.into(),
        text: text.into(),
    }
}

pub fn message(id: &str, text: &str) -> Event {
    Event::Message {
        message_id: id.into(),
        text: text.into(),
    }
}

pub fn end(reason: EndReason, error: Option<&str>) -> Event {
    Event::TurnEnded {
        reason,
        error: error.map(str::to_string),
    }
}

/// The events an events file holds.
pub fn read_events(path: &Path) -> Vec<Event> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Asserts both processes end, not even a zombie left, within [`WAIT`].
#[track_caller]
pub fn assert_gone(pids: [i32; 2]) {
    let since = Instant::now();
    while !pids.iter().all(|pid| gone(*pid)) {
        assert!(since.elapsed() < WAIT, "{pids:?} still run");
        std::thread::sleep(Duration::from_millis(20));
    }
}
