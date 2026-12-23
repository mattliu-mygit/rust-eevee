//! The product's own tools for its chats' agent, served over MCP from the product's binary.
//!
//! A product declares its tools ([`Tool`]: a name, a description, a JSON schema of the input,
//! and the function that runs it) and names the command line that serves them in each chat's
//! plan ([`ToolServer`], such as `["/path/to/product", "mcp"]`; [`crate::Plan::tools`]). The
//! host adds that server to the chat's session, with the chat's id in [`CHAT_VAR`], and lets the agent call its tools without
//! asking ([`crate::Plan::session_spec`] says how, per CLI). The agent's CLI starts the
//! command, whose `main` opens the product's store and calls [`serve`]:
//!
//! ```no_run
//! # fn tools() -> Vec<eevee_chat::tools::Tool> { Vec::new() }
//! # let state = std::path::Path::new("/tmp/state");
//! let store = eevee_chat::store::FileStore::new(state)?;
//! let chat = eevee_chat::tools::chat_from_env()?;
//! let (input, output) = (std::io::stdin().lock(), std::io::stdout().lock());
//! eevee_chat::tools::serve(&tools(), &store, &chat, input, output)?;
//! # Ok::<(), eevee_chat::Error>(())
//! ```
//!
//! [`serve`] speaks MCP's stdio transport: one JSON-RPC message per line, `initialize`,
//! `tools/list`, `tools/call`, and `ping`; it ignores notifications. Each call's input is
//! checked against its tool's schema first, and an input that doesn't fit, like a tool's own
//! error, is the call's error result (`isError`), which the agent reads; a tool nobody declared
//! is a protocol error. Besides the product's tools it always offers `propose`, which puts a
//! card in the chat pointing the user at one of the page's own buttons ([`Change::Propose`]):
//! an action the user confirms is never a tool, since the agent would then run it without the
//! user's confirmation.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use crate::store::{Change, Store};
use crate::{ChatId, Error, Result};

/// The variable holding the chat's id in its tool server's environment, which the host sets.
pub const CHAT_VAR: &str = "EEVEE_CHAT_ID";

/// The built-in tool that adds a proposal to the chat.
pub const PROPOSE: &str = "propose";

/// The MCP protocol versions [`serve`] speaks: they differ in nothing it uses. A client asking
/// for another gets the newest.
const VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// One of the product's tools: the name the agent calls it by, what it does, as the agent reads
/// it, the JSON schema its input must fit, and the function that runs it, whose `Ok` is the
/// call's result (a JSON string is given as its text, anything else as JSON) and whose `Err` is
/// the error the agent reads.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub run: fn(&Value) -> std::result::Result<Value, String>,
}

/// The command line that serves the product's tools, and the name the agent knows the server
/// by, which its tools' rules carry (Claude's `mcp__<name>`): letters, digits, `-`, and `_`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolServer {
    pub name: String,
    pub command: Vec<String>,
}

/// The chat whose tools this process serves: the id in [`CHAT_VAR`].
pub fn chat_from_env() -> Result<ChatId> {
    let id = std::env::var(CHAT_VAR)
        .map_err(|_| Error::refused(format!("{CHAT_VAR} doesn't name a chat")))?;
    id.parse()
}

/// Serves `tools` and `propose`, for `chat` of `store`, to the MCP client on `input` and
/// `output` until `input` ends. Refused before reading anything when a tool's schema isn't a
/// valid JSON schema, or two tools share a name, or one is named `propose`; fails when `input`
/// or `output` does.
pub fn serve(
    tools: &[Tool],
    store: &dyn Store,
    chat: &ChatId,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    let mut checked = Vec::new();
    for tool in tools {
        if tool.name == PROPOSE
            || checked
                .iter()
                .any(|(t, _): &(&Tool, _)| t.name == tool.name)
        {
            return Err(Error::refused(format!(
                "two tools are named {}; propose is the chat's own",
                tool.name
            )));
        }
        let validator = jsonschema::validator_for(&tool.input_schema).map_err(|e| {
            Error::refused(format!(
                "{}'s input schema isn't a JSON schema: {e}",
                tool.name
            ))
        })?;
        checked.push((tool, validator));
    }
    let server = Server {
        tools: checked,
        store,
        chat,
    };
    for line in input.lines() {
        let line = line.map_err(|e| Error::failed(format!("can't read the client: {e}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let Some(reply) = server.reply(&line) else {
            continue;
        };
        writeln!(output, "{reply}")
            .and_then(|()| output.flush())
            .map_err(|e| Error::failed(format!("can't write to the client: {e}")))?;
    }
    Ok(())
}

struct Server<'a> {
    tools: Vec<(&'a Tool, jsonschema::Validator)>,
    store: &'a dyn Store,
    chat: &'a ChatId,
}

impl Server<'_> {
    /// The reply to the message `line`, or none for a notification.
    fn reply(&self, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(e) => return Some(error(Value::Null, -32700, &format!("not JSON: {e}"))),
        };
        if !message.is_object() {
            return Some(error(Value::Null, -32600, "not a request"));
        }
        // A notification, such as `notifications/initialized`, has no id, and a response no
        // method; this server answers neither.
        let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) else {
            return None;
        };
        let id = id.clone();
        let params = &message["params"];
        let result = match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str();
                let version = asked.filter(|v| VERSIONS.contains(v));
                json!({
                    "protocolVersion": version.unwrap_or(VERSIONS[VERSIONS.len() - 1]),
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "eevee-chat", "version": env!("CARGO_PKG_VERSION")},
                })
            }
            "ping" => json!({}),
            "tools/list" => self.list(),
            "tools/call" => match self.call(params) {
                Some(result) => result,
                None => {
                    let name = params["name"].as_str().unwrap_or_default();
                    return Some(error(id, -32602, &format!("no tool is named {name:?}")));
                }
            },
            _ => return Some(error(id, -32601, &format!("no method {method}"))),
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn list(&self) -> Value {
        let mut listed: Vec<Value> = (self.tools.iter())
            .map(|(tool, _)| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                })
            })
            .collect();
        listed.push(json!({
            "name": PROPOSE,
            "description": "Shows the user a card in the chat proposing that they press one of \
                the page's own buttons: a short title, a body saying why, and the button's \
                target. It runs nothing itself; the user decides.",
            "inputSchema": propose_schema(),
        }));
        json!({"tools": listed})
    }

    /// The result of the call `params` asks for; none when no tool has its name.
    fn call(&self, params: &Value) -> Option<Value> {
        let name = params["name"].as_str()?;
        let input = match &params["arguments"] {
            Value::Null => json!({}),
            given => given.clone(),
        };
        let ran = if name == PROPOSE {
            self.propose(&input)
        } else {
            let (tool, validator) = self.tools.iter().find(|(tool, _)| tool.name == name)?;
            fits(validator, &input).and_then(|()| (tool.run)(&input))
        };
        Some(match ran {
            Ok(Value::String(text)) => json!({"content": [{"type": "text", "text": text}]}),
            Ok(value) => json!({"content": [{"type": "text", "text": value.to_string()}]}),
            Err(why) => json!({"content": [{"type": "text", "text": why}], "isError": true}),
        })
    }

    fn propose(&self, input: &Value) -> std::result::Result<Value, String> {
        let validator = jsonschema::validator_for(&propose_schema()).expect("a valid schema");
        fits(&validator, input)?;
        let text = |key: &str| input[key].as_str().unwrap_or_default().to_string();
        let change = Change::Propose {
            title: text("title"),
            body: text("body"),
            target: text("target"),
        };
        self.store
            .update(self.chat, change)
            .map_err(|e| e.message)?;
        Ok("The card is in the chat; the user decides whether to press it.".into())
    }
}

/// `Ok` when `input` fits the schema `validator` checks, else every way it doesn't.
fn fits(validator: &jsonschema::Validator, input: &Value) -> std::result::Result<(), String> {
    let errors: Vec<String> = validator
        .iter_errors(input)
        .map(|e| e.to_string())
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the input doesn't fit the tool's schema: {}",
        errors.join("; ")
    ))
}

fn propose_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "minLength": 1},
            "body": {"type": "string"},
            "target": {"type": "string", "minLength": 1},
        },
        "required": ["title", "body", "target"],
        "additionalProperties": false,
    })
}

/// A JSON-RPC error response.
fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{Item, Status};
    use crate::store::{FileStore, Step};
    use crate::{HostId, random_hex};

    /// A temporary state folder, removed when dropped.
    struct Temp(std::path::PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn greet(input: &Value) -> std::result::Result<Value, String> {
        match input["name"].as_str().unwrap() {
            "nobody" => Err("nobody to greet".into()),
            name => Ok(json!(format!("Hello, {name}."))),
        }
    }

    fn count(input: &Value) -> std::result::Result<Value, String> {
        Ok(json!({"count": input["items"].as_array().unwrap().len()}))
    }

    fn tools() -> Vec<Tool> {
        vec![
            Tool {
                name: "greet",
                description: "Greets someone.",
                input_schema: json!({"type": "object", "properties": {"name": {"type": "string"}},
                                     "required": ["name"]}),
                run: greet,
            },
            Tool {
                name: "count",
                description: "Counts items.",
                input_schema: json!({"type": "object", "properties": {"items": {"type": "array"}},
                                     "required": ["items"]}),
                run: count,
            },
        ]
    }

    /// A store in a new temporary folder, with a chat whose turn runs when `running`.
    fn world(running: bool) -> (Temp, FileStore, ChatId) {
        let temp =
            Temp(std::env::temp_dir().join(format!("eevee-chat-tools-{}", random_hex(8).unwrap())));
        let store = FileStore::new(&temp.0).unwrap();
        let chat = store.create(json!({}), None).unwrap();
        if running {
            let host = HostId::new().unwrap();
            store
                .update(&chat, Change::Send { text: "Go".into() })
                .unwrap();
            assert!(store.claim(&chat, &host).unwrap());
            let start = Change::Host {
                host,
                step: Step::Start,
            };
            store.update(&chat, start).unwrap();
        }
        (temp, store, chat)
    }

    /// The replies `serve` writes to the messages `sent`, one per line.
    fn exchange(store: &FileStore, chat: &ChatId, sent: &[Value]) -> Vec<Value> {
        let input: String = sent.iter().map(|m| format!("{m}\n")).collect();
        let mut output = Vec::new();
        serve(&tools(), store, chat, input.as_bytes(), &mut output).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn call(id: u64, name: &str, arguments: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}})
    }

    #[test]
    fn it_initializes_ignores_notifications_and_lists_the_tools_and_propose() {
        let (_temp, store, chat) = world(false);
        let replies = exchange(
            &store,
            &chat,
            &[
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                       "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                  "clientInfo": {"name": "claude-code", "version": "2"}}}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": "list", "method": "tools/list"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
            ],
        );
        assert_eq!(replies.len(), 3, "{replies:#?}");
        assert_eq!(replies[0]["id"], 0);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            replies[0]["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        assert_eq!(replies[1]["id"], "list");
        let tools = replies[1]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["greet", "count", "propose"]);
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["name"]));
        assert_eq!(
            tools[2]["inputSchema"]["required"],
            json!(["title", "body", "target"])
        );
        assert_eq!(replies[2], json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
    }

    #[test]
    fn a_client_asking_for_an_unknown_version_gets_the_newest() {
        let (_temp, store, chat) = world(false);
        let replies = exchange(
            &store,
            &chat,
            &[json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                     "params": {"protocolVersion": "1999-01-01"}})],
        );
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    }

    #[test]
    fn a_call_runs_its_tool_and_a_bad_input_or_a_tools_error_is_an_error_result() {
        let (_temp, store, chat) = world(false);
        let replies = exchange(
            &store,
            &chat,
            &[
                call(1, "greet", json!({"name": "Ada"})),
                call(2, "count", json!({"items": [1, 2, 3]})),
                call(3, "greet", json!({"name": 3})),
                call(4, "greet", json!({})),
                call(5, "greet", json!({"name": "nobody"})),
            ],
        );
        let text = |reply: &Value| {
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(text(&replies[0]), "Hello, Ada.");
        assert_eq!(replies[0]["result"].get("isError"), None);
        assert_eq!(text(&replies[1]), r#"{"count":3}"#);
        for (reply, says) in [
            (
                &replies[2],
                "the input doesn't fit the tool's schema: 3 is not of type \"string\"",
            ),
            (
                &replies[3],
                "the input doesn't fit the tool's schema: \"name\" is a required property",
            ),
            (&replies[4], "nobody to greet"),
        ] {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert_eq!(text(reply), says);
        }
    }

    #[test]
    fn an_unknown_tool_or_method_and_a_line_that_isnt_json_are_protocol_errors() {
        let (_temp, store, chat) = world(false);
        let input = format!(
            "{}\n{}\nnot json\n[]\n",
            call(1, "delete_everything", json!({})),
            json!({"jsonrpc": "2.0", "id": 2, "method": "resources/list"})
        );
        let mut output = Vec::new();
        serve(&tools(), &store, &chat, input.as_bytes(), &mut output).unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let codes: Vec<(Value, i64)> = (replies.iter())
            .map(|r| (r["id"].clone(), r["error"]["code"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            codes,
            [
                (json!(1), -32602),
                (json!(2), -32601),
                (Value::Null, -32700),
                (Value::Null, -32600)
            ]
        );
        assert_eq!(
            replies[0]["error"]["message"],
            "no tool is named \"delete_everything\""
        );
    }

    #[test]
    fn propose_adds_a_proposal_while_a_turn_runs_and_is_an_error_otherwise() {
        let proposal = json!({"title": "Add 3 folders", "body": "They hold 2 GB of caches.",
                              "target": "add-to-selection"});
        let (_temp, store, chat) = world(true);
        let replies = exchange(&store, &chat, &[call(1, PROPOSE, proposal.clone())]);
        assert_eq!(replies[0]["result"].get("isError"), None, "{replies:#?}");
        let items = store.read(&chat).unwrap().items;
        let Some(Item::Proposal {
            title,
            body,
            target,
            ..
        }) = items.last()
        else {
            panic!("{items:#?}");
        };
        assert_eq!(
            (title.as_str(), body.as_str(), target.as_str()),
            (
                "Add 3 folders",
                "They hold 2 GB of caches.",
                "add-to-selection"
            )
        );
        assert_eq!(store.read(&chat).unwrap().head.status, Status::Running);

        // No turn runs in an idle chat, and an input that doesn't fit writes nothing.
        let (_temp, store, chat) = world(false);
        let replies = exchange(
            &store,
            &chat,
            &[
                call(1, PROPOSE, proposal),
                call(2, PROPOSE, json!({"title": "No target"})),
            ],
        );
        for reply in &replies {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
        }
        assert_eq!(
            replies[0]["result"]["content"][0]["text"],
            "nothing proposed: no turn of the agent's runs"
        );
        assert!(store.read(&chat).unwrap().items.is_empty());
    }

    #[test]
    fn tools_named_twice_or_propose_and_a_bad_schema_are_refused() {
        let (_temp, store, chat) = world(false);
        let refused = |tools: Vec<Tool>| {
            let error = serve(&tools, &store, &chat, "".as_bytes(), Vec::new()).unwrap_err();
            assert_eq!(error.kind, crate::Kind::Refused);
            error.message
        };
        let mut twice = tools();
        twice[1].name = "greet";
        assert!(refused(twice).contains("greet"));
        let mut propose = tools();
        propose[0].name = PROPOSE;
        assert!(refused(propose).contains("propose"));
        let mut bad = tools();
        bad[0].input_schema = json!({"type": "nothing"});
        assert!(refused(bad).contains("greet's input schema isn't a JSON schema"));
    }
}
