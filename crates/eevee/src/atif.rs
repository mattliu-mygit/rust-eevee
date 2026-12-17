//! Agent transcripts in ATIF v1.7 (Harbor's Agent Trajectory Interchange Format), the format
//! Devin's `--export` writes and trajectory viewers show as a chat, built from a run's
//! `events-v1` events ([`from_events`]) the same way for every CLI. Devin's trajectory is its
//! export, kept as Devin wrote it ([`crate::once::Transcript::export`]). A subagent's steps are
//! embedded in its parent (`subagent_trajectories`), linked from the tool result that launched it.

use serde::Serialize;
use serde_json::Value;

use crate::events::{EndReason, Event, TokenCounts, ToolCall as EventCall};

const SCHEMA_VERSION: &str = "ATIF-v1.7";
/// The agent's name or version when no event says it.
const UNKNOWN: &str = "unknown";

/// What the run was sent: the system prompt when the CLI takes it apart, and the user prompt as
/// the CLI received it. The events don't repeat either, so they open the trajectory.
pub struct Prompt<'a> {
    pub system: Option<&'a str>,
    pub user: &'a str,
}

#[derive(Clone, Debug, Serialize)]
pub struct Trajectory {
    pub schema_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Set on an embedded subagent, which a `SubagentRef` names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trajectory_id: Option<String>,
    pub agent: Agent,
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_metrics: Option<FinalMetrics>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subagent_trajectories: Vec<Trajectory>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Agent {
    /// The CLI's name in transcripts, as its turn's start says, else "unknown".
    pub name: String,
    /// The CLI's version when it reports one, else "unknown".
    pub version: String,
    pub model_name: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Step {
    pub step_id: usize,
    pub source: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<Metrics>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub function_name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Observation {
    pub results: Vec<ObservationResult>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ObservationResult {
    pub source_call_id: String,
    pub content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subagent_trajectory_ref: Vec<SubagentRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SubagentRef {
    pub trajectory_id: String,
}

/// `prompt_tokens` counts every input token, cached ones included, as ATIF defines it.
#[derive(Clone, Debug, Serialize)]
pub struct Metrics {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct FinalMetrics {
    pub total_prompt_tokens: i64,
    pub total_completion_tokens: i64,
    pub total_cached_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
    pub total_steps: usize,
}

/// The trajectory of a run that was sent `prompt` and asked for `model`, from its events:
///
/// - The prompt opens it: the system prompt when there is one, then the user's.
/// - Events naming a model message (a message, thinking, a tool call, or the message's model and
///   counts) gather into one agent step per message. Thinking that names none goes with the next
///   step, and a tool call that names none is a step of its own.
/// - A tool step or subagent repeats as it goes: the latest says the call's arguments, and its
///   output is the call's result, which ends the step's message. A result for a call that
///   launched a subagent links to the subagent's trajectory.
/// - A subagent's events build its own trajectory, embedded in this one, opened by the messages
///   it was given.
/// - Status text and a turn that failed or was interrupted are system steps; the turn's usage is
///   the final metrics.
pub fn from_events(prompt: &Prompt, model: &str, events: &[Event]) -> Trajectory {
    let mut builder = Builder {
        model,
        main: Thread::new(Trajectory::opened(model, prompt)),
        subagents: Vec::new(),
    };
    for event in events {
        builder.event(None, event);
    }
    builder.finish()
}

struct Builder<'a> {
    model: &'a str,
    main: Thread,
    /// Each subagent's thread, by the id of the call that launched it, in the order they first
    /// said something.
    subagents: Vec<(String, Thread)>,
}

impl Builder<'_> {
    /// Takes `event`, from the subagent `agent` or else the main agent.
    fn event(&mut self, agent: Option<&str>, event: &Event) {
        match event {
            Event::SubAgentEvent { agent_id, event } => self.event(Some(agent_id), event),
            Event::TurnStarted {
                session_id,
                agent: info,
                ..
            } => {
                if agent.is_none() {
                    let main = &mut self.main.trajectory;
                    if let Some(id) = session_id {
                        main.session_id = Some(id.clone());
                    }
                    if let Some(info) = info {
                        main.agent.name = info.name.clone();
                        if let Some(version) = &info.version {
                            main.agent.version = version.clone();
                        }
                    }
                }
            }
            Event::ToolStep {
                step_id: id,
                title,
                call,
                ..
            }
            | Event::SubAgent {
                agent_id: id,
                title,
                call,
                ..
            } => {
                let launched = self.subagents.iter().any(|(known, _)| known == id);
                self.thread(agent).tool(id, title, call.as_ref(), launched);
            }
            _ => self.thread(agent).event(event),
        }
    }

    /// The thread of the subagent `agent`, started now when it's new, else the main one.
    fn thread(&mut self, agent: Option<&str>) -> &mut Thread {
        let Some(agent) = agent else {
            return &mut self.main;
        };
        let index = match self.subagents.iter().position(|(known, _)| known == agent) {
            Some(index) => index,
            None => {
                let main = &self.main.trajectory;
                let mut trajectory = Trajectory::new(self.model);
                trajectory.trajectory_id = Some(agent.to_string());
                trajectory.session_id = main.session_id.clone();
                trajectory.agent.name = main.agent.name.clone();
                trajectory.agent.version = main.agent.version.clone();
                self.subagents
                    .push((agent.to_string(), Thread::new(trajectory)));
                self.subagents.len() - 1
            }
        };
        &mut self.subagents[index].1
    }

    fn finish(self) -> Trajectory {
        let mut main = self.main.finish();
        main.subagent_trajectories = self
            .subagents
            .into_iter()
            .map(|(_, thread)| thread.finish())
            .collect();
        main
    }
}

/// One agent's trajectory as it is built.
struct Thread {
    trajectory: Trajectory,
    /// The model message the last step holds, while more of it may come.
    open: Option<String>,
    /// Thinking for the next step.
    reasoning: Option<String>,
    usage: Option<Metrics>,
    cost: Option<f64>,
}

impl Thread {
    fn new(trajectory: Trajectory) -> Thread {
        Thread {
            trajectory,
            open: None,
            reasoning: None,
            usage: None,
            cost: None,
        }
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::Message { message_id, text } => {
                self.message(message_id).message = text.clone();
            }
            Event::Thinking {
                text,
                message_id: Some(id),
            } => append(&mut self.message(id).reasoning_content, text),
            Event::Thinking {
                text,
                message_id: None,
            } => append(&mut self.reasoning, text),
            Event::MessageInfo {
                message_id,
                model,
                usage,
            } => {
                let step = self.message(message_id);
                if step.model_name.is_none() {
                    step.model_name = model.clone();
                }
                if let Some(usage) = usage {
                    step.metrics = Some(metrics(usage));
                }
            }
            Event::UserMessage { text } => self.said("user", text.clone()),
            Event::Status { text } => self.said("system", text.clone()),
            Event::TurnEnded { reason, error } => {
                let said = match reason {
                    EndReason::Completed => return,
                    EndReason::Failed => "The turn failed",
                    EndReason::Interrupted => "The turn was interrupted",
                };
                let said = match error {
                    Some(error) => format!("{said}: {error}"),
                    None => said.to_string(),
                };
                self.said("system", said);
            }
            Event::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cost_usd,
            } => {
                self.usage = Some(metrics(&TokenCounts {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cache_read_tokens: *cache_read_tokens,
                    cache_write_tokens: *cache_write_tokens,
                }));
                self.cost = *cost_usd;
            }
            _ => {}
        }
    }

    fn push(&mut self, mut step: Step) {
        step.step_id = self.trajectory.steps.len() + 1;
        self.trajectory.steps.push(step);
    }

    /// A step of its own, which ends the open message.
    fn said(&mut self, source: &'static str, message: String) {
        self.push(Step {
            source,
            message,
            ..Step::default()
        });
        self.open = None;
    }

    /// A new agent step, with the thinking waiting for it.
    fn agent_step(&mut self) -> &mut Step {
        let reasoning = self.reasoning.take();
        self.push(Step {
            source: "agent",
            reasoning_content: reasoning,
            ..Step::default()
        });
        self.trajectory.steps.last_mut().expect("a step was pushed")
    }

    /// The step of the model message `id`: the open one, else a new one.
    fn message(&mut self, id: &str) -> &mut Step {
        if self.open.as_deref() != Some(id) {
            self.open = Some(id.to_string());
            return self.agent_step();
        }
        self.trajectory
            .steps
            .last_mut()
            .expect("an open message has a step")
    }

    /// The agent step that made tool call `id`.
    fn caller(&mut self, id: &str) -> Option<&mut Step> {
        self.trajectory
            .steps
            .iter_mut()
            .rev()
            .find(|step| step.tool_calls.iter().any(|call| call.tool_call_id == id))
    }

    /// The tool call `id` as the latest event says it (`title` names it when the event holds no
    /// call), `launched` saying whether it launched a subagent.
    fn tool(&mut self, id: &str, title: &str, call: Option<&EventCall>, launched: bool) {
        let name = call.map_or(title, |call| call.name.as_str()).to_string();
        let arguments = call.map_or_else(|| Value::Object(Default::default()), |c| c.input.clone());
        match self.caller(id) {
            Some(step) => {
                let made = step
                    .tool_calls
                    .iter_mut()
                    .find(|made| made.tool_call_id == id)
                    .expect("the caller made the call");
                made.function_name = name;
                made.arguments = arguments;
            }
            None => {
                let step = match call.and_then(|call| call.message_id.as_deref()) {
                    Some(message) => self.message(message),
                    None => {
                        self.open = None;
                        self.agent_step()
                    }
                };
                step.tool_calls.push(ToolCall {
                    tool_call_id: id.to_string(),
                    function_name: name,
                    arguments,
                });
            }
        }
        let Some(output) = call.and_then(|call| call.output.as_ref()) else {
            return;
        };
        let result = ObservationResult {
            source_call_id: id.to_string(),
            content: output.clone(),
            subagent_trajectory_ref: launched
                .then(|| SubagentRef {
                    trajectory_id: id.to_string(),
                })
                .into_iter()
                .collect(),
            extra: call.and_then(|call| call.outcome.clone()),
        };
        let step = self.caller(id).expect("the call has a step");
        let results = &mut step
            .observation
            .get_or_insert_with(Observation::default)
            .results;
        match results.iter_mut().find(|known| known.source_call_id == id) {
            Some(known) => *known = result,
            None => results.push(result),
        }
        self.open = None;
    }

    /// The trajectory, with thinking no step took, as when a timeout killed the run mid-thought,
    /// as a last agent step of its own, and its final metrics when the turn reported usage.
    fn finish(mut self) -> Trajectory {
        if self.reasoning.is_some() {
            self.agent_step();
        }
        let mut trajectory = self.trajectory;
        if let Some(usage) = self.usage {
            trajectory.final_metrics = Some(FinalMetrics {
                total_prompt_tokens: usage.prompt_tokens,
                total_completion_tokens: usage.completion_tokens,
                total_cached_tokens: usage.cached_tokens,
                total_cost_usd: self.cost,
                total_steps: trajectory.steps.len(),
            });
        }
        trajectory
    }
}

impl Trajectory {
    fn new(model: &str) -> Trajectory {
        Trajectory {
            schema_version: SCHEMA_VERSION,
            session_id: None,
            trajectory_id: None,
            agent: Agent {
                name: UNKNOWN.into(),
                version: UNKNOWN.into(),
                model_name: model.into(),
            },
            steps: Vec::new(),
            final_metrics: None,
            subagent_trajectories: Vec::new(),
        }
    }

    /// A trajectory opening with what the run was sent.
    fn opened(model: &str, prompt: &Prompt) -> Trajectory {
        let mut trajectory = Trajectory::new(model);
        let mut said = |source, message: &str| {
            let step_id = trajectory.steps.len() + 1;
            trajectory.steps.push(Step {
                step_id,
                source,
                message: message.into(),
                ..Step::default()
            });
        };
        if let Some(system) = prompt.system.filter(|s| !s.is_empty()) {
            said("system", system);
        }
        said("user", prompt.user);
        trajectory
    }
}

/// Text added to what is held for a step.
fn append(held: &mut Option<String>, text: &str) {
    match held {
        Some(held) => held.push_str(text),
        None => *held = Some(text.into()),
    }
}

/// ATIF's counts: its prompt tokens count cache reads and writes, which eevee's input doesn't.
fn metrics(usage: &TokenCounts) -> Metrics {
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    Metrics {
        prompt_tokens: count(
            usage
                .input_tokens
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens),
        ),
        completion_tokens: count(usage.output_tokens),
        cached_tokens: count(usage.cache_read_tokens),
    }
}

/// Each CLI's recorded stream, read into events by its stream reader, gives the trajectory the
/// per-CLI converters this replaces gave, kept as golden JSON under `tests/fixtures/atif/`.
/// Devin's trajectory is its own export, kept as Devin wrote it (`tests/once_devin.rs`).
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use serde_json::json;

    use super::*;
    use crate::registry::Cli;
    use crate::streams::Stream;
    use crate::streams::claude::ClaudeStream;
    use crate::streams::codex::CodexStream;
    use crate::streams::cursor::CursorStream;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    fn read(path: &str) -> String {
        std::fs::read_to_string(fixtures().join(path)).unwrap()
    }

    /// The events `cli`'s reader says for the printed stream `raw`, line by line, then for a
    /// clean exit.
    fn events(cli: Cli, raw: &str) -> Vec<Event> {
        let mut stream: Box<dyn Stream> = match cli {
            Cli::Claude => Box::new(ClaudeStream::new()),
            Cli::Codex => Box::new(CodexStream::new()),
            Cli::Cursor => Box::new(CursorStream::new()),
            Cli::Devin => unreachable!("Devin's events come from its export"),
        };
        let mut events: Vec<Event> = raw.lines().flat_map(|line| stream.line(line)).collect();
        events.extend(stream.exited(true));
        events
    }

    /// `raw`'s trajectory as JSON, read as `cli`'s stream.
    fn trajectory(cli: Cli, prompt: &Prompt, model: &str, raw: &str) -> Value {
        serde_json::to_value(from_events(prompt, model, &events(cli, raw))).unwrap()
    }

    /// Each step's source and message, in order, checking the steps are numbered from 1.
    fn turns(atif: &Value) -> Vec<(String, String)> {
        atif["steps"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, step)| {
                assert_eq!(step["step_id"], json!(index + 1));
                let source = step["source"].as_str().unwrap().to_string();
                (source, step["message"].as_str().unwrap().to_string())
            })
            .collect()
    }

    fn pairs(turns: &[(&str, &str)]) -> Vec<(String, String)> {
        turns
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn each_clis_fixture_gives_the_same_trajectory_as_before() {
        let cases = [
            (
                Cli::Claude,
                "claude/tool-and-subagent.jsonl",
                Prompt {
                    system: Some("Answer with one JSON object."),
                    user: "Run echo hi.",
                },
                "sonnet",
                "atif/claude/tool-and-subagent.json",
            ),
            (
                Cli::Codex,
                "codex/echo.jsonl",
                Prompt {
                    system: None,
                    user: "Run echo hi.",
                },
                "gpt-6",
                "atif/codex/echo.json",
            ),
            (
                Cli::Cursor,
                "cursor/read.jsonl",
                Prompt {
                    system: None,
                    user: "Read note.txt.",
                },
                "gemini-4-neon",
                "atif/cursor/read.json",
            ),
        ];
        for (cli, stream, prompt, model, golden) in cases {
            let trajectory = from_events(&prompt, model, &events(cli, &read(stream)));
            let written = serde_json::to_string_pretty(&trajectory).unwrap() + "\n";
            assert!(
                written == read(golden),
                "{stream} should give {golden}, but gave:\n{written}"
            );
        }
    }

    #[test]
    fn a_run_cut_off_mid_thought_keeps_its_last_thinking() {
        let prompt = Prompt {
            system: None,
            user: "Draft a reply.",
        };
        let cursor = [
            json!({"type": "system", "subtype": "init", "session_id": "s1"}),
            json!({"type": "thinking", "subtype": "delta", "text": "Reading the note"}),
        ]
        .map(|event| event.to_string())
        .join("\n");
        let codex = json!({"type": "item.completed",
                           "item": {"type": "reasoning", "text": "Reading the note"}})
        .to_string();
        for atif in [
            trajectory(Cli::Cursor, &prompt, "m", &cursor),
            trajectory(Cli::Codex, &prompt, "m", &codex),
        ] {
            let last = atif["steps"].as_array().unwrap().last().unwrap().clone();
            assert_eq!(
                (&last["source"], &last["reasoning_content"]),
                (&json!("agent"), &json!("Reading the note"))
            );
        }
    }

    #[test]
    fn a_failed_turn_says_why() {
        let prompt = Prompt {
            system: None,
            user: "Hi",
        };
        let atif = trajectory(Cli::Codex, &prompt, "m", &read("codex/failed.jsonl"));
        assert_eq!(
            turns(&atif),
            pairs(&[
                ("user", "Hi"),
                ("system", "Reconnecting... 1/5"),
                (
                    "system",
                    "The turn failed: stream disconnected before completion"
                ),
            ])
        );

        // An interrupted turn says so too; a completed one adds nothing.
        let events = [
            Event::TurnEnded {
                reason: EndReason::Interrupted,
                error: Some("cancelled".into()),
            },
            Event::TurnEnded {
                reason: EndReason::Completed,
                error: None,
            },
        ];
        let atif = serde_json::to_value(from_events(&prompt, "m", &events)).unwrap();
        assert_eq!(
            turns(&atif),
            pairs(&[
                ("user", "Hi"),
                ("system", "The turn was interrupted: cancelled")
            ])
        );
    }

    #[test]
    fn output_that_isnt_a_stream_still_gives_the_prompt() {
        let prompt = Prompt {
            system: None,
            user: "Hi",
        };
        for (cli, raw) in [
            (Cli::Claude, "not json\n"),
            (Cli::Cursor, ""),
            (Cli::Codex, "Reading prompt from stdin...\n"),
        ] {
            let atif = trajectory(cli, &prompt, "m", raw);
            assert_eq!(turns(&atif), pairs(&[("user", "Hi")]));
            assert_eq!(atif["agent"]["name"], "unknown");
        }
    }
}
