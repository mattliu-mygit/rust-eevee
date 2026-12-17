//! Each CLI's output stream read into `events-v1` events and how the run ended.

use crate::events::{EndReason, Event};
use crate::once::Usage;

pub(crate) mod claude;
pub(crate) mod codex;

/// A CLI's stream, read one line at a time.
pub(crate) trait Stream: Send {
    /// The events one line of the stream says, in order. A line the reader doesn't recognize is
    /// an [`Event::Raw`], never dropped.
    fn line(&mut self, line: &str) -> Vec<Event>;

    /// The CLI's session id, once the stream has named it.
    fn session_id(&self) -> Option<String>;

    /// How the run ended, once the stream has said.
    fn result(&self) -> Option<&Finished>;
}

/// What a stream's last word says.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Finished {
    pub answer: String,
    pub structured: Option<serde_json::Value>,
    pub usage: Option<Usage>,
    pub end: EndReason,
    pub error: Option<String>,
}
