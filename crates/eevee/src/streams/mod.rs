//! Each CLI's output stream read into `events-v1` events and how the run ended.

use serde_json::Value;

use crate::events::{EndReason, Event};
use crate::once::Usage;

pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod cursor;
pub(crate) mod devin;

/// A CLI's stream, read one line at a time.
pub(crate) trait Stream: Send {
    /// The events one line of the stream says, in order: nothing for a blank line, else what
    /// [`Stream::json`] says of it, a line that isn't JSON going there as a JSON string, which
    /// no reader recognizes.
    fn line(&mut self, text: &str) -> Vec<Event> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let line = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.into()));
        self.json(line)
    }

    /// The events one line says. A line the reader doesn't recognize is an [`Event::Raw`], never
    /// dropped.
    fn json(&mut self, line: Value) -> Vec<Event>;

    /// The CLI's session id, once the stream has named it.
    fn session_id(&self) -> Option<String>;

    /// How the run ended, once the stream has said.
    fn finished(&self) -> Option<&Finished>;

    /// The events the CLI's exit says, `success` being whether it exited 0, once its last line
    /// was read; for a CLI whose events come from a file it writes, such as Devin's export.
    fn exited(&mut self, _success: bool) -> Vec<Event> {
        Vec::new()
    }
}

/// A tool result's or a message's text: the text itself, the text parts of a content list joined
/// by line, or else its JSON; nothing for `null`.
pub(crate) fn result_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// What a stream's last word says.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Finished {
    pub answer: String,
    pub structured: Option<Value>,
    pub usage: Option<Usage>,
    pub end: EndReason,
    pub error: Option<String>,
}

/// `value` kept as the CLI `source` wrote it, which no reader recognized.
pub(crate) fn raw(source: &str, value: Value) -> Event {
    Event::Raw {
        source: source.into(),
        value,
    }
}

/// A stream's turns, counted from 1, each id `turn-<n>`.
#[derive(Default)]
pub(crate) struct Turns(u32);

impl Turns {
    /// The next turn's id.
    pub(crate) fn start(&mut self) -> String {
        self.0 += 1;
        format!("turn-{}", self.0)
    }
}
