//! The models a CLI offers, as the CLI lists them, for a product that lets the user choose one.
//!
//! [`devin`] runs `devin models list --format json` (Devin 3000.11.234), which lists Devin's
//! model families, each with its variants:
//!
//! ```text
//! {"families": [{"family_label": "Claude Opus 5.5", "slug": "claude-opus-5.5", ...,
//!                "variants": [{"model_uid": "claude-opus-5-5-medium-fast",
//!                              "label": "Claude Opus 5.5 Medium Fast",
//!                              "max_context_tokens": 1000000, ...}]}]}
//! ```
//!
//! and reads only those keys, refusing anything else as `Protocol`, never a partial list; a
//! variant without a whole `max_context_tokens` has no known window.
//! A variant's id carries its thought level and speed ([`DevinModel`]), which `devin acp
//! --model` takes. Codex's list is its app-server's `model/list`
//! ([`crate::session::CodexServer::models`]); Claude Code lists none.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use eevee_os::process::{self, Limits, RunError};
use serde_json::Value;

use crate::error::{Error, Kind, tail};

/// The longest `devin models list` may run.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of its output is read: Devin 3000.11.234 lists about 100 KiB.
const LIST_LIMIT: usize = 16 * 1024 * 1024;

/// One of Devin's model families, as `devin models list` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevinFamily {
    /// Its name in Devin's `/model` (`slug`), such as `claude-opus-5.5`.
    pub id: String,
    /// Its name for people (`family_label`), such as `Claude Opus 5.5`.
    pub label: String,
    /// Its variants, in Devin's order.
    pub variants: Vec<DevinVariant>,
}

/// A variant of a Devin model family: the id `devin acp --model` takes (`model_uid`), its
/// name for people (`label`), and its context window in tokens (`max_context_tokens`), when
/// Devin lists one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevinVariant {
    pub id: String,
    pub label: String,
    pub window: Option<u64>,
}

/// Devin's models: `binary models list --format json`, with `env` as its whole environment, from
/// `/`, for at most [`LIST_TIMEOUT`]. `Failed` when it can't start, exits non-zero, or runs
/// past it; `Protocol` when what it prints isn't such a list ([`devin_families`]).
pub fn devin(binary: &Path, env: &BTreeMap<String, String>) -> Result<Vec<DevinFamily>, Error> {
    let failed = |why: String| Error::failed(format!("`devin models list` {why}"));
    let mut command = Command::new(binary);
    command
        .args(["models", "list", "--format", "json"])
        .env_clear()
        .envs(env)
        .current_dir("/");
    let limits = Limits {
        limit: Some(LIST_TIMEOUT),
        stop: None,
    };
    match process::run(&mut command, None, LIST_LIMIT, limits) {
        Ok(ran) if ran.status.success() => devin_families(&String::from_utf8_lossy(&ran.stdout)),
        Ok(ran) => Err(failed(format!(
            "failed ({}): {}",
            ran.status,
            tail(&ran.stderr)
        ))),
        Err(RunError::TimedOut) => Err(failed(format!("ran past {} s", LIST_TIMEOUT.as_secs()))),
        Err(RunError::Stopped) => Err(failed("was stopped".into())),
        Err(RunError::Spawn(e)) => Err(failed(format!("couldn't start: {e}"))),
        Err(RunError::Output(e)) => Err(failed(format!("couldn't be read: {e}"))),
    }
}

/// The families `devin models list --format json` printed as `printed`; `Protocol` unless it is
/// an object whose `families` each have a `slug`, a `family_label`, and `variants`, each variant
/// a non-empty `model_uid` and a `label`, all strings.
pub fn devin_families(printed: &str) -> Result<Vec<DevinFamily>, Error> {
    let unread = |why: &str| {
        Error::new(
            Kind::Protocol,
            format!("`devin models list` printed no list eevee can read: {why}"),
        )
    };
    let listed: Value = serde_json::from_str(printed).map_err(|e| unread(&e.to_string()))?;
    let text = |value: &Value, key: &str| {
        value[key]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| unread(&format!("a {key} isn't a string")))
    };
    let families = listed["families"]
        .as_array()
        .ok_or_else(|| unread("no families"))?;
    families
        .iter()
        .map(|family| {
            let variants = family["variants"]
                .as_array()
                .ok_or_else(|| unread("a family has no variants"))?;
            Ok(DevinFamily {
                id: text(family, "slug")?,
                label: text(family, "family_label")?,
                variants: (variants.iter())
                    .map(|variant| {
                        let id = text(variant, "model_uid")?;
                        if id.is_empty() {
                            return Err(unread("a model_uid is empty"));
                        }
                        let label = text(variant, "label")?;
                        let window = variant["max_context_tokens"].as_u64();
                        Ok(DevinVariant { id, label, window })
                    })
                    .collect::<Result<_, Error>>()?,
            })
        })
        .collect()
}

/// The thought levels a Devin model id may end in, as `devin models list` named them in Devin
/// 3000.11.234.
const DEVIN_EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// A Devin model id read as Devin names a family's variants: the family's base, its thought
/// level (effort), then `-fast` or `-priority` for the fast speed, as in
/// `claude-opus-5-5-xhigh-fast` (base `claude-opus-5-5`, effort `xhigh`, fast) or
/// `gpt-6-sol-none-priority`. A Fusion id, `fusion-<main>-sidekick-<sidekick>`, reads by its
/// main model's part. An id without such endings, such as `swe-1-6`, is its own base, with no
/// effort, and not fast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevinModel<'a> {
    pub base: &'a str,
    pub effort: Option<&'a str>,
    pub fast: bool,
}

impl<'a> DevinModel<'a> {
    pub fn parse(id: &'a str) -> DevinModel<'a> {
        let main = id.split_once("-sidekick-").map_or(id, |(main, _)| main);
        let (rest, fast) = match main.rsplit_once('-') {
            Some((rest, "fast" | "priority")) => (rest, true),
            _ => (main, false),
        };
        let (base, effort) = match rest.rsplit_once('-') {
            Some((base, effort)) if DEVIN_EFFORTS.contains(&effort) => (base, Some(effort)),
            _ => (rest, None),
        };
        DevinModel { base, effort, fast }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_devin_model_id_reads_as_its_base_effort_and_speed() {
        let read = |id| {
            let model = DevinModel::parse(id);
            (model.base, model.effort, model.fast)
        };
        assert_eq!(
            read("claude-opus-5-5-xhigh-fast"),
            ("claude-opus-5-5", Some("xhigh"), true)
        );
        assert_eq!(
            read("gpt-6-sol-none-priority"),
            ("gpt-6-sol", Some("none"), true)
        );
        assert_eq!(read("swe-2-medium"), ("swe-2", Some("medium"), false));
        assert_eq!(read("swe-1-6"), ("swe-1-6", None, false));
        assert_eq!(
            read("claude-opus-4-6-thinking-1m"),
            ("claude-opus-4-6-thinking-1m", None, false)
        );
        assert_eq!(
            read("fusion-claude-opus-5-5-high-fast-sidekick-swe-2-medium"),
            ("fusion-claude-opus-5-5", Some("high"), true)
        );
    }

    #[test]
    fn devins_list_reads_as_its_families_and_variants_or_not_at_all() {
        let listed = r#"{"families": [{"family_label": "SWE-2", "slug": "swe-2",
            "aliases": ["swe"], "variants": [{"model_uid": "swe-2-high", "label": "SWE-2 High",
            "max_context_tokens": 262000, "cost_tier": "High cost"},
            {"model_uid": "swe-2-low", "label": "SWE-2 Low"}]}]}"#;
        assert_eq!(
            devin_families(listed).unwrap(),
            [DevinFamily {
                id: "swe-2".into(),
                label: "SWE-2".into(),
                variants: vec![
                    DevinVariant {
                        id: "swe-2-high".into(),
                        label: "SWE-2 High".into(),
                        window: Some(262_000),
                    },
                    DevinVariant {
                        id: "swe-2-low".into(),
                        label: "SWE-2 Low".into(),
                        window: None,
                    },
                ],
            }]
        );
        for broken in [
            "",
            "[]",
            r#"{"families": [{"slug": "x", "family_label": "X"}]}"#,
            r#"{"families": [{"slug": "x", "family_label": "X", "variants": [{"model_uid": ""}]}]}"#,
            r#"{"families": [{"slug": "x", "family_label": "X",
                "variants": [{"model_uid": "x-1", "label": 1}]}]}"#,
        ] {
            let refused = devin_families(broken).unwrap_err();
            assert_eq!(refused.kind, Kind::Protocol, "{broken}: {refused}");
        }
    }
}
