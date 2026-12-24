//! What the chat tests share: a world of eevee's stand-in CLIs on a temporary `PATH` and a file
//! store, a host running in it, and the chat as `(kind, text, detail)` items to compare. Each
//! test file declares `mod support;` (eevee's `tests/support/mod.rs`) beside `mod common;`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eevee::spec::{Additions, Agent, Level, Login, Placement, Profile, RunSpec, Settings};
use eevee_chat::format::{Asked, Chat, Item, Status};
use eevee_chat::host::{Hosted, Until};
use eevee_chat::store::{FileStore, Reply, Store};
use eevee_chat::{ChatId, Closed, Host, Opening, Plan, Product, actions, host};
use serde_json::Value;

use crate::support::Folder;

/// How long a test waits for the chat to get somewhere before it fails: long, since a chat may
/// wait for other chats' turns, each starting a stand-in, which a loaded machine starts slowly.
pub const WAIT: Duration = Duration::from_secs(60);

/// The note of a turn its host's stop cut off.
pub const STOPPED: &str = "The plugin stopped during this turn, so it stopped.";

/// The note of an answer whose fingerprint isn't that of the text the host makes.
pub const NOT_CONFIRMED: &str =
    "An answer wasn't the one you confirmed, so it answered nothing; the request still waits.";

/// The note of an answer to a request the agent didn't ask.
pub const NOT_ASKED: &str =
    "An answer came for a request the agent didn't ask, so it answered nothing.";

/// The `python3` on this process's `PATH`, which runs the stand-ins.
pub fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|folder| folder.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH")
}

/// A temporary folder with eevee's stand-ins on its `bin/`: `claude` (`claude-session`),
/// `devin` and Cursor's `agent` (`acp-agent`, the latter acting as Cursor's), and `codex`
/// (`codex-app-server`); the agent's workdir, where they log to `agent-log.jsonl`; an empty
/// home; and the product's state folder, which holds the store.
pub struct World {
    pub root: PathBuf,
    pub store: FileStore,
    /// Removes the folder once the test ends; none in the crash test's host process, which
    /// uses the test's folder.
    _folder: Option<Folder>,
}

impl World {
    pub fn new(name: &str) -> World {
        let folder = Folder::new(name);
        crate::support::stand_ins()
            .install(&folder.bin(), &python())
            .unwrap();
        for made in ["work", "home"] {
            std::fs::create_dir_all(folder.path().join(made)).unwrap();
        }
        let mut world = World::at(folder.path().to_path_buf());
        world._folder = Some(folder);
        world
    }

    /// The world another process made in `root`.
    pub fn at(root: PathBuf) -> World {
        let store = FileStore::new(&root.join("state")).unwrap();
        World {
            root,
            store,
            _folder: None,
        }
    }

    /// What the host runs, polling and ticking fast, whose chats' sessions open as `open` plans
    /// them from the opening and a [`Base`] spec.
    pub fn chats(
        &self,
        concurrency: usize,
        open: impl Fn(&Opening, Base) -> Result<Plan, String> + Send + Sync + 'static,
    ) -> Chats {
        Chats {
            product: Planner {
                open: Box::new(open),
                closes: Mutex::default(),
                root: self.root.clone(),
                store: self.store.clone(),
            },
            host: Host {
                concurrency,
                poll: Duration::from_millis(5),
                tick: Duration::from_millis(10),
            },
        }
    }

    /// [`World::chats`] whose plans are the spec `spec` makes of the chat's settings and a
    /// [`Base`] spec, and nothing else.
    pub fn config(
        &self,
        concurrency: usize,
        spec: impl Fn(&Value, Base) -> Result<RunSpec, String> + Send + Sync + 'static,
    ) -> Chats {
        self.chats(concurrency, move |opening, base| {
            spec(opening.settings, base).map(Plan::new)
        })
    }

    /// The spec a test's agent starts from outside a chat, as a product's job's would, keeping
    /// its transcripts in the world's `transcript/`.
    pub fn base(&self) -> Base {
        Base::new(&self.root, self.root.join("transcript"))
    }

    /// What the stand-ins logged, in order.
    pub fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("work/agent-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    /// The entries the stand-ins logged as `event`.
    pub fn logged(&self, event: &str) -> Vec<Value> {
        let log = self.log().into_iter();
        log.filter(|entry| entry["event"] == event).collect()
    }

    /// The command lines the stand-ins started with, in order.
    pub fn argvs(&self) -> Vec<Vec<String>> {
        (self.logged("started").into_iter())
            .map(|entry| serde_json::from_value(entry["argv"].clone()).unwrap())
            .collect()
    }

    /// Runs `body` while a host runs the store's chats as `chats` says, then stops the host and
    /// waits for it to return.
    pub fn with_host<T>(&self, chats: &Chats, body: impl FnOnce() -> T) -> T {
        self.with_host_on(&self.store, chats, body)
    }

    /// [`World::with_host`] with the host on `store`.
    pub fn with_host_on<T>(&self, store: &dyn Store, chats: &Chats, body: impl FnOnce() -> T) -> T {
        /// Stops the host when dropped, also when `body` panics, so the test ends.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let running = scope.spawn(|| chats.run(store, &stop));
            let result = {
                let _stop = Stop(&stop);
                body()
            };
            running.join().unwrap().unwrap();
            result
        })
    }

    /// Waits until the chat reads as `done` says, and returns it.
    #[track_caller]
    pub fn wait(&self, chat: &ChatId, done: impl Fn(&Chat) -> bool) -> Chat {
        let since = Instant::now();
        loop {
            let read = actions::read(&self.store, chat).unwrap();
            if done(&read) {
                return read;
            }
            assert!(since.elapsed() < WAIT, "{read:#?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until the chat's `n`th turn has ended, and returns it.
    #[track_caller]
    pub fn ended(&self, chat: &ChatId, n: usize) -> Chat {
        self.wait(chat, |read| {
            read.status == Status::Idle
                && read
                    .items
                    .iter()
                    .filter(|item| matches!(item, Item::Ended { .. }))
                    .count()
                    == n
        })
    }

    /// Answers the approval or question `request` with `reply`, as the product's answer action
    /// does once the user confirmed the text it shows.
    #[track_caller]
    pub fn answer(&self, chat: &ChatId, request: &str, reply: Reply) {
        let text = actions::answer_text(&self.store, chat, request, &reply).unwrap();
        let fingerprint = actions::fingerprint(&text);
        actions::answer_apply(&self.store, chat, request, reply, &fingerprint).unwrap();
    }
}

type Open = dyn Fn(&Opening, Base) -> Result<Plan, String> + Send + Sync;

/// The test's product, as the host gets it, and the host's settings.
pub struct Chats {
    pub product: Planner,
    pub host: Host,
}

impl Chats {
    /// These chats, with `change` made to each plan.
    pub fn planning(self, change: impl Fn(&Opening, &mut Plan) + Send + Sync + 'static) -> Chats {
        let Chats { product, host } = self;
        let open = product.open;
        Chats {
            product: Planner {
                open: Box::new(move |opening, base| {
                    let mut plan = open(opening, base)?;
                    change(opening, &mut plan);
                    Ok(plan)
                }),
                ..product
            },
            host,
        }
    }

    /// Runs the host on `store` until `stop` is set, the product's long-lived process's way.
    pub fn run(&self, store: &dyn Store, stop: &AtomicBool) -> eevee_chat::Result<()> {
        self.run_until(store, Until::Stopped, stop).map(|_| ())
    }

    /// Runs the host on `store` as `until` says.
    pub fn run_until(
        &self,
        store: &dyn Store,
        until: Until,
        stop: &AtomicBool,
    ) -> eevee_chat::Result<Hosted> {
        host::run(store, &self.product, &self.host, until, stop)
    }

    /// Each close the product was told of, in order.
    pub fn closes(&self) -> Vec<(ChatId, Closed)> {
        self.product.closes.lock().unwrap().clone()
    }
}

/// The test's product: plans each session with its `open`, and records each close.
pub struct Planner {
    open: Box<Open>,
    closes: Mutex<Vec<(ChatId, Closed)>>,
    root: PathBuf,
    store: FileStore,
}

impl Product for Planner {
    fn open(&self, opening: &Opening) -> Result<Plan, String> {
        let transcript = self.store.folder(opening.chat).join("transcript");
        (self.open)(opening, Base::new(&self.root, transcript))
    }

    fn closed(&self, chat: &ChatId, why: Closed) {
        self.closes.lock().unwrap().push((chat.clone(), why));
    }
}

/// The spec a test's chat starts from: the agent and level are the test's, the rest the
/// world's. With the user's settings, which sessions that keep their session need, but whose
/// `HOME` is the world's empty one, so nothing of the user's is read.
pub struct Base {
    root: PathBuf,
    transcript: PathBuf,
}

impl Base {
    fn new(root: &Path, transcript: PathBuf) -> Base {
        Base {
            root: root.to_path_buf(),
            transcript,
        }
    }

    pub fn spec(self, agent: Agent, level: Level, settings: Settings) -> RunSpec {
        let path = format!("{}:/usr/bin:/bin", self.root.join("bin").display());
        RunSpec {
            agent,
            profile: Profile {
                level,
                settings,
                folders: Vec::new(),
                network: true,
                web: true,
                effort: None,
                keep_session: true,
            },
            workdir: self.root.join("work"),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions {
                env: BTreeMap::from([("PATH".to_string(), path.clone())]),
                ..Additions::default()
            },
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(60),
            transcript_dir: self.transcript,
            allow_full_locally: false,
            parent_env: Some(BTreeMap::from([
                (
                    "HOME".to_string(),
                    self.root.join("home").display().to_string(),
                ),
                ("PATH".to_string(), path),
            ])),
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        }
    }
}

/// The items without their ids and times, as `(kind, text, detail)`: an approval's title, and
/// its status and answer; a question's questions, and its status and answers.
pub fn said(chat: &Chat) -> Vec<(&'static str, String, String)> {
    (chat.items.iter())
        .map(|item| match item {
            Item::User { text, .. } => ("user", text.clone(), String::new()),
            Item::Assistant {
                text, streaming, ..
            } => ("assistant", text.clone(), format!("streaming {streaming}")),
            Item::Approval {
                title,
                status,
                answer,
                ..
            } => {
                let answer = answer.as_deref().unwrap_or_default();
                ("approval", title.clone(), format!("{status:?} {answer}"))
            }
            Item::Question {
                questions,
                status,
                answers,
                ..
            } => {
                let asked: Vec<&str> = questions.iter().map(|q| q.question.as_str()).collect();
                let answers = answers.join(", ");
                (
                    "question",
                    asked.join(", "),
                    format!("{status:?} {answers}"),
                )
            }
            Item::Step { title, status, .. } => ("step", title.clone(), format!("{status:?}")),
            Item::Note { text, .. } => ("note", text.clone(), String::new()),
            Item::Proposal {
                title,
                body,
                target,
                ..
            } => ("proposal", title.clone(), format!("{body} -> {target}")),
            Item::Ended { reason, error, .. } => (
                "ended",
                format!("{reason:?}"),
                error.clone().unwrap_or_default(),
            ),
            other => panic!("{other:?}"),
        })
        .collect()
}

pub fn item(kind: &'static str, text: &str, detail: &str) -> (&'static str, String, String) {
    (kind, text.into(), detail.into())
}

/// The queued messages' texts, and whether the queue is held.
pub fn queue(chat: &Chat) -> (Vec<&str>, bool) {
    let texts = chat.queue.iter().map(|m| m.text.as_str()).collect();
    (texts, chat.queue_held)
}

/// The id of the queued message `text`.
pub fn queued(chat: &Chat, text: &str) -> String {
    let found = chat.queue.iter().find(|m| m.text == text);
    found
        .unwrap_or_else(|| panic!("{text} isn't queued"))
        .id
        .clone()
}

/// The approval or question the chat waits on, once it does: its id, and its title or first
/// question.
#[track_caller]
pub fn needs_you(world: &World, chat: &ChatId) -> (String, String) {
    let read = world.wait(chat, |read| read.status == Status::NeedsYou);
    let asked = read.items.iter().find_map(|item| match item {
        Item::Approval {
            id, title, status, ..
        } if *status == Asked::Waiting => Some((id.clone(), title.clone())),
        Item::Question {
            id,
            questions,
            status,
            ..
        } if *status == Asked::Waiting => Some((id.clone(), questions[0].question.clone())),
        _ => None,
    });
    asked.unwrap_or_else(|| panic!("{read:#?}"))
}

/// How many notes the chat has.
pub fn notes(chat: &Chat) -> usize {
    let notes = chat.items.iter().filter(|i| matches!(i, Item::Note { .. }));
    notes.count()
}

pub fn option(option: &str, guidance: Option<&str>) -> Reply {
    Reply::Option {
        option: option.into(),
        guidance: guidance.map(str::to_string),
    }
}
