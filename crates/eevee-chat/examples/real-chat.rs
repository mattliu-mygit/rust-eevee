//! A chat with the real Claude Code, Devin, or Codex at level `ask`, for the hand check of the
//! product's tools, the read-only preset, and the deny list. It runs the real CLI with the user's stored
//! login and spends model calls, so nothing runs it but a person:
//!
//! ```text
//! cargo build -p eevee-chat --bin chat-tools
//! cargo run -p eevee-chat --example real-chat -- target/debug/chat-tools claude [MODEL]
//! cargo run -p eevee-chat --example real-chat -- target/debug/chat-tools devin [MODEL]
//! cargo run -p eevee-chat --example real-chat -- target/debug/chat-tools codex [MODEL]
//! REAL_CHAT_LEVEL=auto cargo run -p eevee-chat --example real-chat -- target/debug/chat-tools codex [MODEL]
//! ```
//!
//! It makes a state folder and an empty workdir holding `scratch.txt` in the system's temporary
//! folder, prints both, and runs a host there whose chat has the tool server `chat` (the fixture
//! `chat-tools`: `greet` and `propose`), the reads, and the deny list. Claude runs with no
//! settings of the user's (`settings: none`); Devin, whose sessions take only `settings: user`
//! on this machine, and Codex, whose session keeps its thread only with them, with the user's
//! own config. `REAL_CHAT_LEVEL=auto` runs it at `auto` instead (Codex's `on-request`, where
//! `ask` is its `untrusted`). Each line typed is a message; it prints each item as it settles,
//! and asks for the answer to each approval, printing the text it confirms the answer with, which
//! names the chat's context. An empty line or end of input stops it.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use eevee::spec::{
    Additions, Agent, ClaudeOptions, CodexOptions, DevinOptions, Level, Login, Placement, Profile,
    RunSpec, Settings,
};
use eevee_chat::deny::Places;
use eevee_chat::format::{Asked, Item, Status};
use eevee_chat::host::Until;
use eevee_chat::store::{FileStore, Reply};
use eevee_chat::tools::ToolServer;
use eevee_chat::{ChatId, Host, Opening, Plan, Product, actions, host};

fn main() {
    let usage = "usage: [REAL_CHAT_LEVEL=ask|auto] real-chat <path to chat-tools> \
                 claude|devin|codex [MODEL]";
    let mut args = std::env::args().skip(1);
    let tools = args.next().expect(usage);
    let cli = args.next().expect(usage);
    let model = args.next();
    let tools = std::fs::canonicalize(tools).expect("chat-tools exists");
    let root = std::env::temp_dir().join(format!("eevee-chat-manual-{}", std::process::id()));
    let (state, workdir) = (root.join("state"), root.join("work"));
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::write(workdir.join("scratch.txt"), "delete me\n").unwrap();
    let store = FileStore::new(&state).unwrap();
    println!("state: {}\nworkdir: {}", state.display(), workdir.display());

    let (agent, settings) = match cli.as_str() {
        "claude" => (
            Agent::Claude {
                model,
                options: ClaudeOptions {
                    partial_messages: true,
                    disable_auto_memory: true,
                    disable_project_instructions: true,
                    ..ClaudeOptions::default()
                },
            },
            Settings::None,
        ),
        "devin" => (
            Agent::Devin {
                model,
                options: DevinOptions::default(),
            },
            Settings::User,
        ),
        "codex" => (
            Agent::Codex {
                model,
                options: CodexOptions::default(),
            },
            Settings::User,
        ),
        _ => panic!("{usage}"),
    };
    let level = match std::env::var("REAL_CHAT_LEVEL").as_deref() {
        Ok("auto") => Level::Auto,
        Ok("ask") | Err(_) => Level::Ask,
        Ok(_) => panic!("{usage}"),
    };
    // Devin can't turn its web tools off.
    let web = cli == "devin";
    // Codex at auto with the user's settings runs their MCP servers outside its sandbox, so eevee-chat
    // refuses it the deny list (`session_spec`); that check runs without one.
    let deny = !(cli == "codex" && level == Level::Auto);
    let mut plan = Plan::new(RunSpec {
        agent,
        profile: Profile {
            level,
            settings,
            folders: Vec::new(),
            network: true,
            web,
            effort: None,
            keep_session: true,
        },
        workdir: workdir.clone(),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(600),
        // Each chat's, as it opens.
        transcript_dir: std::path::PathBuf::new(),
        allow_full_locally: false,
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    });
    plan.tools = vec![ToolServer {
        name: "chat".into(),
        command: vec![tools.display().to_string(), state.display().to_string()],
    }];
    plan.reads = true;
    plan.deny = deny.then(|| Places {
        plugin_state: state.clone(),
        writable: Vec::new(),
    });
    let product = HandCheck {
        plan,
        store: store.clone(),
    };

    let chat = actions::new_chat(
        &store,
        serde_json::json!({}),
        Some("A hand check of the chat layer"),
    )
    .unwrap();
    println!(
        "chat: {chat}\ntranscript: {}",
        store.folder(&chat).join("transcript").display()
    );
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let running =
            scope.spawn(|| host::run(&store, &product, &Host::default(), Until::Stopped, &stop));
        talk(&store, &chat);
        stop.store(true, Ordering::SeqCst);
        running.join().unwrap().unwrap();
    });
}

/// The example's product: every chat's session opens with `plan`, its transcript in the chat's
/// folder.
struct HandCheck {
    plan: Plan,
    store: FileStore,
}

impl Product for HandCheck {
    fn open(&self, opening: &Opening) -> Result<Plan, String> {
        let mut plan = self.plan.clone();
        plan.spec.transcript_dir = self.store.folder(opening.chat).join("transcript");
        Ok(plan)
    }
}

/// Sends each line typed, printing the chat's items as they settle, until an empty line.
fn talk(store: &FileStore, chat: &ChatId) {
    let mut lines = std::io::stdin().lock().lines();
    let mut printed: Vec<Item> = Vec::new();
    let mut ended = 0;
    // Approvals answered, which read as waiting until the host takes the answer.
    let mut answered: Vec<String> = Vec::new();
    loop {
        print!("> ");
        std::io::stdout().flush().unwrap();
        let Some(Ok(line)) = lines.next() else { return };
        if line.trim().is_empty() {
            return;
        }
        actions::send(store, chat, &line).unwrap();
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let read = actions::read(store, chat).unwrap();
            for item in &read.items {
                let settled = !matches!(
                    item,
                    Item::Assistant {
                        streaming: true,
                        ..
                    }
                );
                if settled && !printed.contains(item) {
                    println!("{}", serde_json::to_string(item).unwrap());
                    printed.retain(|seen| seen.id() != item.id());
                    printed.push(item.clone());
                }
            }
            let waiting = read.items.iter().find_map(|item| match item {
                Item::Approval {
                    id,
                    options,
                    status: Asked::Waiting,
                    ..
                } if !answered.contains(id) => Some((id.clone(), options.clone())),
                _ => None,
            });
            if let (Status::NeedsYou, Some((id, options))) = (read.status, waiting) {
                let ids: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
                print!("answer with one of {}: ", ids.join(", "));
                std::io::stdout().flush().unwrap();
                let Some(Ok(option)) = lines.next() else {
                    return;
                };
                let reply = Reply::Option {
                    option: option.trim().to_string(),
                    guidance: None,
                };
                match actions::answer_text(store, chat, &id, &reply) {
                    Ok(text) => {
                        print!("confirmed:\n{text}");
                        let fingerprint = actions::fingerprint(&text);
                        actions::answer_apply(store, chat, &id, reply, &fingerprint).unwrap();
                        answered.push(id);
                    }
                    Err(error) => println!("not answered: {error}"),
                }
            }
            let turns = (read.items.iter())
                .filter(|item| matches!(item, Item::Ended { .. }))
                .count();
            if read.status == Status::Idle && turns > ended {
                ended = turns;
                break;
            }
        }
    }
}
