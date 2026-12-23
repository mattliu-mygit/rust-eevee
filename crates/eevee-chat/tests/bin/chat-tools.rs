//! The tool server the chat tests give their agent, as a product's `mcp` subcommand would be:
//! `chat-tools <state folder>` serves the tool `greet` and the built-in `propose` for the chat
//! its environment names, in the file store in that folder.

use eevee_chat::store::FileStore;
use eevee_chat::tools::{self, Tool};
use serde_json::{Value, json};

fn greet(input: &Value) -> Result<Value, String> {
    let name = input["name"].as_str().unwrap_or_default();
    Ok(json!(format!("Hello, {name}, from the chat's tool.")))
}

fn main() {
    let Some(state) = std::env::args_os().nth(1) else {
        eprintln!("usage: chat-tools <state folder>");
        std::process::exit(2);
    };
    let greet = Tool {
        name: "greet",
        description: "Greets someone by name.",
        input_schema: json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        }),
        run: greet,
    };
    let served = FileStore::new(std::path::Path::new(&state)).and_then(|store| {
        let chat = tools::chat_from_env()?;
        let (input, output) = (std::io::stdin().lock(), std::io::stdout().lock());
        tools::serve(&[greet], &store, &chat, input, output)
    });
    if let Err(error) = served {
        eprintln!("chat-tools: {error}");
        std::process::exit(1);
    }
}
