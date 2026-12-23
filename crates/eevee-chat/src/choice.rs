//! A chat's choice of AI, model, and effort, which its settings hold as the keys `ai`, `model`,
//! and `effort`, beside any of the product's own, such as
//! `{"ai": "codex", "model": "gpt-5.5", "effort": "high"}`, or, on Devin, whose model id carries
//! its effort and speed, `{"ai": "devin", "model": "claude-opus-5-5-medium-fast"}`.
//!
//! The page makes a chat with a choice in its settings ([`crate::actions::new_chat`]), and
//! changes its model and effort with [`crate::actions::choose`]; a chat keeps its AI, so another
//! AI is a new chat. The host opens the chat's session again, resuming it, at the first turn
//! after a change, so the change applies from the next message, and a turn running keeps its
//! model ([`crate::host`]). The product's [`crate::Product::open`] then makes the session's spec
//! from the settings with [`apply`], rather than reading them itself.

use eevee::spec::{Agent, ClaudeOptions, CodexOptions, DevinOptions, Effort, RunSpec};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::choices::{Ai, Choices};

/// The AI, model, and effort a chat's settings choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Choice {
    pub ai: Ai,
    /// The model as the CLI's `--model` takes it ([`crate::choices::ModelOption::model`]);
    /// none is the CLI's default, or the product's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
    /// The effort, such as `high`, on Claude and Codex; none is the CLI's default. Devin takes
    /// none: its model's id carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub effort: Option<String>,
}

impl Choice {
    /// The choice `settings` hold; `None` when they name no `ai`, as a product's own settings
    /// may not. Refused when `ai`, `model`, or `effort` doesn't read as a choice's.
    pub fn of(settings: &serde_json::Value) -> Result<Option<Choice>, String> {
        if settings.get("ai").is_none() {
            return Ok(None);
        }
        let read = |key: &str| settings.get(key).cloned().unwrap_or_default();
        let choice =
            serde_json::json!({"ai": read("ai"), "model": read("model"), "effort": read("effort")});
        serde_json::from_value(choice)
            .map(Some)
            .map_err(|e| format!("the chat's settings choose no AI, model, and effort: {e}"))
    }

    /// Why `list`, the AI's models, doesn't offer this choice: a model it doesn't list, or an
    /// effort it doesn't list with that model (with any model, when the choice names none).
    /// `None` when it offers it.
    pub fn unoffered(&self, list: &Choices) -> Option<String> {
        let options = || list.families.iter().flat_map(|family| &family.options);
        if let Some(model) = &self.model
            && !options().any(|option| option.model == *model)
        {
            return Some(format!("{} has no model {model}", self.ai.name()));
        }
        let effort = self.effort.as_ref()?;
        let fits = options().any(|option| {
            option.effort.as_ref() == Some(effort)
                && self
                    .model
                    .as_ref()
                    .is_none_or(|model| option.model == *model)
        });
        (!fits).then(|| match &self.model {
            Some(model) => format!("{}'s {model} takes no effort {effort}", self.ai.name()),
            None => format!("{} takes no effort {effort}", self.ai.name()),
        })
    }
}

/// Why a Devin choice can't name an effort.
pub(crate) const DEVIN_EFFORT: &str =
    "devin takes no effort of its own; its model's id carries it, such as one ending -high";

/// Makes `spec` run the choice `settings` hold ([`Choice::of`]), so a product's
/// [`crate::Product::open`] doesn't read it itself: the spec's agent becomes the chosen AI's,
/// keeping its options when it already is that AI and taking that AI's defaults otherwise (so
/// a product sets its own options after, matching on the agent); the choice's model and effort,
/// when it names them, replace the spec's. Settings that name no AI leave the spec as it is.
/// Refused for settings that don't read as a choice, an effort eevee doesn't know, or an effort
/// on Devin.
pub fn apply(settings: &serde_json::Value, spec: &mut RunSpec) -> Result<(), String> {
    let Some(choice) = Choice::of(settings)? else {
        return Ok(());
    };
    let effort = match choice.effort.as_deref() {
        None => None,
        Some(_) if choice.ai == Ai::Devin => return Err(DEVIN_EFFORT.into()),
        Some(name) => Some(effort(name)?),
    };
    let model = |was: &mut Option<String>| {
        if let Some(model) = &choice.model {
            *was = Some(model.clone());
        }
    };
    match (choice.ai, &mut spec.agent) {
        (Ai::Claude, Agent::Claude { model: was, .. })
        | (Ai::Codex, Agent::Codex { model: was, .. })
        | (Ai::Devin, Agent::Devin { model: was, .. }) => model(was),
        (ai, agent) => {
            *agent = match ai {
                Ai::Claude => Agent::Claude {
                    model: choice.model.clone(),
                    options: ClaudeOptions::default(),
                },
                Ai::Codex => Agent::Codex {
                    model: choice.model.clone(),
                    options: CodexOptions::default(),
                },
                Ai::Devin => Agent::Devin {
                    model: choice.model.clone(),
                    options: DevinOptions::default(),
                },
            };
        }
    }
    if effort.is_some() {
        spec.profile.effort = effort;
    }
    Ok(())
}

/// The effort named `name`, as Claude's `--effort` and Codex's efforts write it.
fn effort(name: &str) -> Result<Effort, String> {
    Ok(match name {
        "minimal" => Effort::Minimal,
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        "xhigh" => Effort::XHigh,
        "max" => Effort::Max,
        "ultra" => Effort::Ultra,
        other => return Err(format!("eevee knows no effort {other:?}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choices::{ModelFamily, ModelOption};
    use eevee::spec::{Additions, Level, Login, Placement, Profile, Settings};
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::Duration;

    fn spec(agent: Agent) -> RunSpec {
        RunSpec {
            agent,
            profile: Profile {
                level: Level::Ask,
                settings: Settings::User,
                folders: Vec::new(),
                network: true,
                web: true,
                effort: Some(Effort::Low),
                keep_session: true,
            },
            workdir: PathBuf::from("/work"),
            placement: Placement::Local,
            login: Login::Stored,
            additions: Additions::default(),
            system_prompt: None,
            answer_schema: None,
            resume: None,
            timeout: Duration::from_secs(60),
            transcript_dir: PathBuf::from("/transcript"),
            allow_full_locally: false,
            parent_env: None,
            before: Vec::new(),
            services: Vec::new(),
            after: Vec::new(),
        }
    }

    #[test]
    fn apply_runs_the_chosen_ai_model_and_effort() {
        let claude = Agent::Claude {
            model: Some("sonnet".into()),
            options: ClaudeOptions {
                partial_messages: true,
                ..ClaudeOptions::default()
            },
        };
        // The same AI keeps the product's options.
        let mut made = spec(claude.clone());
        let settings = json!({"ai": "claude", "model": "opus", "effort": "max", "mine": 1});
        apply(&settings, &mut made).unwrap();
        let Agent::Claude { model, options } = &made.agent else {
            panic!("{:?}", made.agent);
        };
        assert_eq!(
            (model.as_deref(), options.partial_messages),
            (Some("opus"), true)
        );
        assert_eq!(made.profile.effort, Some(Effort::Max));

        // Another AI takes its defaults; no model or effort keeps the spec's.
        let mut made = spec(claude.clone());
        apply(&json!({"ai": "devin"}), &mut made).unwrap();
        assert_eq!(
            made.agent,
            Agent::Devin {
                model: None,
                options: DevinOptions::default()
            }
        );
        assert_eq!(made.profile.effort, Some(Effort::Low));

        // Settings without an AI leave the spec alone.
        let mut made = spec(claude.clone());
        apply(&json!({"model": "opus"}), &mut made).unwrap();
        assert_eq!(made.agent, claude);

        for (settings, refused) in [
            (
                json!({"ai": "devin", "effort": "high"}),
                "devin takes no effort",
            ),
            (
                json!({"ai": "codex", "effort": "huge"}),
                "no effort \"huge\"",
            ),
            (json!({"ai": "cursor"}), "choose no AI"),
            (json!({"ai": "codex", "model": 5}), "choose no AI"),
        ] {
            let why = apply(&settings, &mut spec(claude.clone())).unwrap_err();
            assert!(why.contains(refused), "{settings}: {why}");
        }
    }

    #[test]
    fn a_choice_is_offered_only_as_the_list_has_it() {
        let option = |model: &str, effort: Option<&str>| ModelOption {
            model: model.into(),
            effort: effort.map(str::to_string),
            fast: false,
            label: model.into(),
        };
        let list = |ai| Choices {
            ai,
            fetched_at: "2026-12-24T00:00:00Z".into(),
            stale: false,
            families: vec![ModelFamily {
                id: "m".into(),
                label: "M".into(),
                options: vec![option("m-1", Some("low")), option("m-2", Some("high"))],
            }],
        };
        let choice = |ai, model: Option<&str>, effort: Option<&str>| Choice {
            ai,
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        };
        let codex = list(Ai::Codex);
        for offered in [
            choice(Ai::Codex, Some("m-1"), Some("low")),
            choice(Ai::Codex, Some("m-2"), None),
            choice(Ai::Codex, None, Some("high")),
            choice(Ai::Codex, None, None),
        ] {
            assert_eq!(offered.unoffered(&codex), None, "{offered:?}");
        }
        for (unoffered, why) in [
            (
                choice(Ai::Codex, Some("m-3"), None),
                "codex has no model m-3",
            ),
            (
                choice(Ai::Codex, Some("m-1"), Some("high")),
                "codex's m-1 takes no effort high",
            ),
            (
                choice(Ai::Codex, None, Some("max")),
                "codex takes no effort max",
            ),
        ] {
            assert_eq!(unoffered.unoffered(&codex).as_deref(), Some(why));
        }
    }
}
