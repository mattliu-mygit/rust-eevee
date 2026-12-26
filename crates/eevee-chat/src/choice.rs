//! A chat's choice of AI, model, effort, and context budget, which its settings hold as the keys
//! `ai`, `model`, `effort`, and `context_budget`, beside any of the product's own, such as
//! `{"ai": "codex", "model": "gpt-5.5", "effort": "high"}`, or, on Devin, whose model id carries
//! its effort and speed, `{"ai": "devin", "model": "claude-opus-5-5-medium-fast"}`.
//!
//! The page makes a chat with a choice in its settings ([`crate::actions::new_chat`]), and
//! changes its model and effort with [`crate::actions::choose`]; a chat keeps its AI, so another
//! AI is a new chat. A chat made before choices, whose settings have no `ai` (the product
//! recorded its AI elsewhere, such as the agent it started the chat on), takes its first
//! choice's `ai` with the rest, so the product names the AI the chat runs in that choice. The host opens the chat's session again, resuming it, at the first turn
//! after a change, so the change applies from the next message, and a turn running keeps its
//! model ([`crate::host`]). The product's [`crate::Product::open`] then makes the session's spec
//! from the settings with [`apply`], rather than reading them itself.
//!
//! The context budget is the size, in tokens, at which the agent compacts the conversation:
//! Claude's and Codex's `context_budget` (200 000, 300 000, 400 000, or 500 000), Devin's
//! `compaction_threshold_tokens` (50 000 to 1 000 000). A choice that names none on a model whose
//! window, as its list gives it ([`crate::choices::ModelOption::window`]), is 1 000 000 tokens or
//! more compacts at 500 000 ([`default_budget`]): the host sets it when the session opens, unless
//! the product's spec set one ([`crate::Plan::choices`]).

use eevee::spec::{Agent, ClaudeOptions, CodexOptions, DevinOptions, Effort, RunSpec};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::choices::{Ai, Choices};

/// The settings' keys a choice holds, which only [`crate::actions::choose`] changes in a chat;
/// [`crate::actions::set_setting`] refuses them.
pub const CHOICE_KEYS: [&str; 4] = ["ai", "model", "effort", "context_budget"];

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
    /// The context size, in tokens, at which the agent compacts the conversation
    /// ([`check_budget`] says what each AI takes); none is the default ([`default_budget`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context_budget: Option<u32>,
}

impl Choice {
    /// The choice `settings` hold; `None` when they name no `ai`, as a product's own settings
    /// may not. Refused when `ai`, `model`, `effort`, or `context_budget` doesn't read as a
    /// choice's.
    pub fn of(settings: &serde_json::Value) -> Result<Option<Choice>, String> {
        if settings.get("ai").is_none() {
            return Ok(None);
        }
        let read = |key: &str| settings.get(key).cloned().unwrap_or_default();
        let choice = serde_json::json!({"ai": read("ai"), "model": read("model"),
                                        "effort": read("effort"),
                                        "context_budget": read("context_budget")});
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

/// Why `ai` can't take a context budget of `tokens`: Claude and Codex take 200 000, 300 000,
/// 400 000, or 500 000 (eevee's `context_budget`), Devin 50 000 to 1 000 000 (its
/// `compaction_threshold_tokens`). `None` when it can.
pub fn check_budget(ai: Ai, tokens: u32) -> Option<String> {
    let fits = match ai {
        Ai::Claude | Ai::Codex => [200_000, 300_000, 400_000, 500_000].contains(&tokens),
        Ai::Devin => (50_000..=1_000_000).contains(&tokens),
    };
    (!fits).then(|| match ai {
        Ai::Devin => format!("devin's context_budget is 50000 to 1000000 tokens, not {tokens}"),
        ai => format!(
            "{}'s context_budget is 200000, 300000, 400000, or 500000 tokens, not {tokens}",
            ai.name()
        ),
    })
}

/// The context budget a choice that names none gets on a model whose context window is
/// `window` tokens: 500 000 on a window of 1 000 000 or more, which every AI takes; `None`
/// (the CLI's own) otherwise, or when the window isn't known.
pub fn default_budget(window: Option<u64>) -> Option<u32> {
    window.filter(|w| *w >= 1_000_000).map(|_| 500_000)
}

/// The default budget ([`default_budget`]) for the choice `settings` hold, when it names a model
/// and no budget, from that model's window in the AI's list kept in `lists`; `None` otherwise.
pub(crate) fn default_for(settings: &serde_json::Value, lists: &std::path::Path) -> Option<u32> {
    let choice = Choice::of(settings).ok().flatten()?;
    let model = choice
        .model
        .as_ref()
        .filter(|_| choice.context_budget.is_none())?;
    let list = crate::choices::cached(choice.ai, lists)?;
    let option = (list.families.iter())
        .flat_map(|family| &family.options)
        .find(|option| option.model == *model)?;
    default_budget(option.window)
}

/// The context budget `agent` runs with, when it is one of the AIs a chat runs.
pub(crate) fn budget_of(agent: &Agent) -> Option<u32> {
    match agent {
        Agent::Claude { options, .. } => options.context_budget,
        Agent::Codex { options, .. } => options.context_budget,
        Agent::Devin { options, .. } => options.context_budget,
        _ => None,
    }
}

/// Sets `agent`'s context budget to `tokens`, when it is one of the AIs a chat runs.
pub(crate) fn set_budget(agent: &mut Agent, tokens: u32) {
    match agent {
        Agent::Claude { options, .. } => options.context_budget = Some(tokens),
        Agent::Codex { options, .. } => options.context_budget = Some(tokens),
        Agent::Devin { options, .. } => options.context_budget = Some(tokens),
        _ => {}
    }
}

/// Why a Devin choice can't name an effort.
pub(crate) const DEVIN_EFFORT: &str =
    "devin takes no effort of its own; its model's id carries it, such as one ending -high";

/// Makes `spec` run the choice `settings` hold ([`Choice::of`]), so a product's
/// [`crate::Product::open`] doesn't read it itself: the spec's agent becomes the chosen AI's,
/// keeping its options when it already is that AI and taking that AI's defaults otherwise (so
/// a product sets its own options after, matching on the agent); the choice's model and effort,
/// when it names them, replace the spec's, and so does its context budget, as the AI's option
/// (Claude's and Codex's `context_budget`, Devin's). Settings that name no AI leave the spec as
/// it is. Refused for settings that don't read as a choice, an effort eevee doesn't know, an
/// effort on Devin, or a budget the AI doesn't take ([`check_budget`]).
pub fn apply(settings: &serde_json::Value, spec: &mut RunSpec) -> Result<(), String> {
    let Some(choice) = Choice::of(settings)? else {
        return Ok(());
    };
    if let Some(why) = (choice.context_budget).and_then(|tokens| check_budget(choice.ai, tokens)) {
        return Err(why);
    }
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
    if let Some(tokens) = choice.context_budget {
        set_budget(&mut spec.agent, tokens);
    }
    Ok(())
}

/// The effort named `name`, as Claude's `--effort` and Codex's efforts write it.
pub(crate) fn effort(name: &str) -> Result<Effort, String> {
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
    fn apply_sets_the_context_budget_each_ai_takes() {
        let agents = [
            (
                "claude",
                Agent::Claude {
                    model: None,
                    options: ClaudeOptions::default(),
                },
            ),
            (
                "codex",
                Agent::Codex {
                    model: None,
                    options: CodexOptions::default(),
                },
            ),
            (
                "devin",
                Agent::Devin {
                    model: None,
                    options: DevinOptions::default(),
                },
            ),
        ];
        for (ai, agent) in &agents {
            let mut made = spec(agent.clone());
            apply(&json!({"ai": ai, "context_budget": 500_000}), &mut made).unwrap();
            assert_eq!(budget_of(&made.agent), Some(500_000), "{ai}");
            // None keeps the spec's.
            apply(&json!({"ai": ai}), &mut made).unwrap();
            assert_eq!(budget_of(&made.agent), Some(500_000), "{ai}");
        }
        // Claude and Codex take eevee's four sizes; Devin 50 000 to 1 000 000.
        for (ai, tokens, refused) in [
            ("claude", 250_000, Some("200000, 300000, 400000, or 500000")),
            (
                "codex",
                1_000_000,
                Some("200000, 300000, 400000, or 500000"),
            ),
            ("codex", 300_000, None),
            ("devin", 750_000, None),
            ("devin", 49_999, Some("50000 to 1000000")),
            ("devin", 1_000_001, Some("50000 to 1000000")),
        ] {
            let settings = json!({"ai": ai, "context_budget": tokens});
            let mut made = spec(Agent::Devin {
                model: None,
                options: DevinOptions::default(),
            });
            match (apply(&settings, &mut made), refused) {
                (Ok(()), None) => assert_eq!(budget_of(&made.agent), Some(tokens)),
                (Err(why), Some(said)) => assert!(why.contains(said), "{settings}: {why}"),
                (got, _) => panic!("{settings}: {got:?}"),
            }
        }
        let mut made = spec(agents[0].1.clone());
        let why = apply(&json!({"ai": "devin", "context_budget": "big"}), &mut made).unwrap_err();
        assert!(why.contains("choose no AI"), "{why}");
    }

    #[test]
    fn a_model_of_a_million_tokens_or_more_compacts_at_500k_unless_chosen() {
        assert_eq!(default_budget(Some(1_000_000)), Some(500_000));
        assert_eq!(default_budget(Some(1_048_576)), Some(500_000));
        assert_eq!(default_budget(Some(999_999)), None);
        assert_eq!(default_budget(None), None);

        // From the window the kept list gives the chosen model.
        let lists = crate::Temp::new("default-budget");
        let families = crate::choices::devin(vec![eevee::models::DevinFamily {
            id: "f".into(),
            label: "F".into(),
            variants: [("big-high", Some(1_000_000)), ("small", Some(262_000))]
                .map(|(id, window)| eevee::models::DevinVariant {
                    id: id.into(),
                    label: id.into(),
                    window,
                })
                .to_vec(),
        }]);
        std::fs::create_dir_all(&lists.0).unwrap();
        let kept = json!({"version": "1", "fetchedMs": 0, "families": families});
        std::fs::write(lists.0.join("devin.json"), kept.to_string()).unwrap();
        for (settings, budget) in [
            (json!({"ai": "devin", "model": "big-high"}), Some(500_000)),
            (json!({"ai": "devin", "model": "small"}), None),
            // A chosen budget, no model, or a model the list doesn't have: no default.
            (
                json!({"ai": "devin", "model": "big-high", "context_budget": 200_000}),
                None,
            ),
            (json!({"ai": "devin"}), None),
            (json!({"ai": "devin", "model": "gone"}), None),
            (json!({"ai": "codex", "model": "big-high"}), None),
        ] {
            assert_eq!(default_for(&settings, &lists.0), budget, "{settings}");
        }
    }

    #[test]
    fn a_choice_is_offered_only_as_the_list_has_it() {
        let option = |model: &str, effort: Option<&str>| ModelOption {
            model: model.into(),
            effort: effort.map(str::to_string),
            fast: false,
            label: model.into(),
            window: None,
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
            context_budget: None,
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
