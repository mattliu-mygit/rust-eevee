//! The models and efforts a chat's page offers for each AI ([`choices`]), read from the CLI and
//! kept in a folder the product names, such as `<state>/choices/`.
//!
//! - Devin: `devin models list --format json` ([`eevee::models::devin`]), each family's variants
//!   as its options; a variant's id carries its effort and speed ([`DevinModel`]), as in
//!   `claude-opus-5-5-medium-fast`, so its option's `model` is the whole id. Devin lists each
//!   variant's context window, which its option keeps ([`ModelOption::window`]).
//! - Codex: its app-server's `model/list` ([`CodexServer::models`]), a family for each model
//!   Codex doesn't hide, an option for each effort it supports that eevee knows, or one without
//!   an effort when none is left.
//! - Claude Code lists no models, so its list is eevee's own: the aliases its `--model` takes
//!   (`opus`, `sonnet`, `haiku`, and `fable`, which Claude Code 2.1.314's help names), each with
//!   the efforts its `--effort` takes. It is never read, kept, or stale.
//!
//! A list is kept as `<ai>.json` in the folder with the CLI's version (`<cli> --version`, which
//! [`eevee::version::check`] reads) and when it was read. [`choices`] returns a kept list at once
//! when the CLI's version is the same, and once it is older than [`FRESH_FOR`], says it is stale
//! and reads it again on a thread of its own, replacing the file. A product's action that prints
//! the list and exits ends that thread with it, the file untouched, so the page, seeing `stale`,
//! asks for the list again with a refresh ([`crate::actions::choices`]), which reads it before it
//! returns. A list kept for another version, or none, is read before [`choices`] returns. The
//! host drops a list ([`forget`]) when a turn fails with an error naming the chat's chosen model
//! ([`crate::Plan::choices`]), so the next read lists the models the CLI has now.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::Duration;

use eevee::models::DevinModel;
use eevee::registry::Cli;
use eevee::session::{CodexServer, ModelInfo};
use eevee::spec::{
    Additions, Agent, CodexOptions, Level, Login, Placement, Profile, RunSpec, Settings,
};
use eevee_os::fs::write_atomic;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{Error, Result, now_ms};

/// How long a kept list is fresh: an hour.
pub const FRESH_FOR: Duration = Duration::from_secs(60 * 60);

/// An AI a chat runs: the CLI its agent is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum Ai {
    Claude,
    Codex,
    Devin,
}

impl Ai {
    /// Its name in a chat's settings and the page's JSON, such as `devin`.
    pub fn name(self) -> &'static str {
        match self {
            Ai::Claude => "claude",
            Ai::Codex => "codex",
            Ai::Devin => "devin",
        }
    }

    fn cli(self) -> Cli {
        match self {
            Ai::Claude => Cli::Claude,
            Ai::Codex => Cli::Codex,
            Ai::Devin => Cli::Devin,
        }
    }
}

impl FromStr for Ai {
    type Err = Error;

    /// `claude`, `codex`, or `devin`; anything else is refused.
    fn from_str(name: &str) -> Result<Ai> {
        [Ai::Claude, Ai::Codex, Ai::Devin]
            .into_iter()
            .find(|ai| ai.name() == name)
            .ok_or_else(|| {
                Error::refused(format!(
                    "no AI {name:?}: a chat runs claude, codex, or devin"
                ))
            })
    }
}

/// The models and efforts an AI offers, as [`choices`] returns them and the page reads them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Choices {
    pub ai: Ai,
    /// When the list was read from the CLI, in RFC 3339, UTC, such as `2026-12-24T09:30:00Z`.
    pub fetched_at: String,
    /// Whether it is older than [`FRESH_FOR`], so a newer list is being read; the page asks
    /// again with a refresh to wait for it.
    pub stale: bool,
    pub families: Vec<ModelFamily>,
}

/// A family of models, such as Devin's `Claude Opus 5.5` or one of Codex's models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ModelFamily {
    /// The CLI's own id for it, such as Devin's `claude-opus-5.5`, unique in the list.
    pub id: String,
    pub label: String,
    /// What the user may choose in it, in the CLI's order.
    pub options: Vec<ModelOption>,
}

/// A model the user may choose: what a chat's choice ([`crate::choice::Choice`]) names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    /// The model as the CLI's `--model` takes it, such as `claude-opus-5-5-medium-fast`.
    pub model: String,
    /// Its effort, such as `medium`: the choice's own on Claude and Codex, the id's ending on
    /// Devin; `null` when it names none.
    pub effort: Option<String>,
    /// Whether it runs at the fast speed: a Devin id ending `-fast` or `-priority`.
    pub fast: bool,
    pub label: String,
    /// Its context window in tokens, when the CLI lists it: Devin's `max_context_tokens`.
    /// Codex's `model/list` and Claude Code list none, so theirs are `null`.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub window: Option<u64>,
}

/// What `<ai>.json` in the folder holds.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Kept {
    /// The CLI's version when it was read.
    version: String,
    /// When it was read, in milliseconds since the Unix epoch.
    fetched_ms: u64,
    families: Vec<ModelFamily>,
}

/// `ai`'s list as the module docs say: kept in `dir`, read again in the background once stale,
/// and read before it returns when none is kept for the CLI's version. `Failed` when the CLI
/// isn't installed, is older than eevee runs, or can't list its models, or the folder can't be
/// written.
pub fn choices(ai: Ai, dir: &Path) -> Result<Choices> {
    if ai == Ai::Claude {
        return Ok(claude());
    }
    let env = eevee::env::process_env();
    let (binary, version) = installed(ai, &env)?;
    match kept(ai, dir) {
        Some(kept) if kept.version == version => {
            let stale = now_ms().saturating_sub(kept.fetched_ms) >= FRESH_FOR.as_millis() as u64;
            if stale {
                in_background(ai, dir);
            }
            Ok(kept.choices(ai, stale))
        }
        _ => read(ai, dir, &binary, version, &env),
    }
}

/// `ai`'s list read from the CLI now, replacing the one kept in `dir`; fails as [`choices`]
/// does.
pub fn refresh(ai: Ai, dir: &Path) -> Result<Choices> {
    if ai == Ai::Claude {
        return Ok(claude());
    }
    let env = eevee::env::process_env();
    let (binary, version) = installed(ai, &env)?;
    read(ai, dir, &binary, version, &env)
}

/// Drops `ai`'s list kept in `dir`, if there is one, so the next [`choices`] reads it again.
pub fn forget(ai: Ai, dir: &Path) -> Result<()> {
    let path = dir.join(format!("{}.json", ai.name()));
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::failed(format!(
            "can't remove {}: {e}",
            path.display()
        ))),
        _ => Ok(()),
    }
}

/// `ai`'s list as kept in `dir`, without asking the CLI anything, whatever its version; `None`
/// when none is kept or it doesn't read. Claude's is always there.
pub fn cached(ai: Ai, dir: &Path) -> Option<Choices> {
    if ai == Ai::Claude {
        return Some(claude());
    }
    let kept = kept(ai, dir)?;
    let stale = now_ms().saturating_sub(kept.fetched_ms) >= FRESH_FOR.as_millis() as u64;
    Some(kept.choices(ai, stale))
}

impl Kept {
    fn choices(self, ai: Ai, stale: bool) -> Choices {
        Choices {
            ai,
            fetched_at: rfc3339(self.fetched_ms),
            stale,
            families: self.families,
        }
    }
}

/// The list kept in `dir` for `ai`, when it reads.
fn kept(ai: Ai, dir: &Path) -> Option<Kept> {
    let text = std::fs::read_to_string(dir.join(format!("{}.json", ai.name()))).ok()?;
    serde_json::from_str(&text).ok()
}

/// `ai`'s CLI as found on `env`'s `PATH`, and its version.
fn installed(ai: Ai, env: &BTreeMap<String, String>) -> Result<(PathBuf, String)> {
    let cli = ai.cli();
    let path = OsString::from(env.get("PATH").cloned().unwrap_or_default());
    let binary = cli.check(&path).map_err(|e| Error::failed(e.message))?;
    let checked = eevee::version::check(cli, &binary, env).map_err(|e| Error::failed(e.message))?;
    Ok((binary, checked.version))
}

/// Reads `ai`'s list from its CLI `binary`, at `version`, and keeps it in `dir`.
fn read(
    ai: Ai,
    dir: &Path,
    binary: &Path,
    version: String,
    env: &BTreeMap<String, String>,
) -> Result<Choices> {
    let families = match ai {
        Ai::Devin => {
            devin(eevee::models::devin(binary, env).map_err(|e| Error::failed(e.message))?)
        }
        Ai::Codex => codex(&codex_models(dir)?),
        Ai::Claude => return Ok(claude()),
    };
    let kept = Kept {
        version,
        fetched_ms: now_ms(),
        families,
    };
    let path = dir.join(format!("{}.json", ai.name()));
    let json = serde_json::to_vec(&kept).expect("a list encodes");
    // Written whole, so another process reading or writing it at once sees one whole list; only
    // the user whose product reads it needs it.
    write_atomic(&path, &json, 0o600)
        .map_err(|e| Error::failed(format!("can't write {}: {e}", path.display())))?;
    Ok(kept.choices(ai, false))
}

/// Reads `ai`'s list again on a thread of its own, unless one already does for `dir`.
fn in_background(ai: Ai, dir: &Path) {
    static READING: Mutex<Vec<(Ai, PathBuf)>> = Mutex::new(Vec::new());
    let key = (ai, dir.to_path_buf());
    {
        let mut reading = READING.lock().unwrap_or_else(|e| e.into_inner());
        if reading.contains(&key) {
            return;
        }
        reading.push(key.clone());
    }
    std::thread::spawn(move || {
        // A failure leaves the stale list, which the next call tries again.
        let _ = refresh(key.0, &key.1);
        let mut reading = READING.lock().unwrap_or_else(|e| e.into_inner());
        reading.retain(|other| *other != key);
    });
}

/// Devin's families as the page reads them, each variant's effort and speed read from its id.
pub(crate) fn devin(families: Vec<eevee::models::DevinFamily>) -> Vec<ModelFamily> {
    (families.into_iter())
        .map(|family| ModelFamily {
            id: family.id,
            label: family.label,
            options: (family.variants.into_iter())
                .map(|variant| {
                    let read = DevinModel::parse(&variant.id);
                    let (effort, fast) = (read.effort.map(str::to_string), read.fast);
                    ModelOption {
                        model: variant.id,
                        effort,
                        fast,
                        label: variant.label,
                        window: variant.window,
                    }
                })
                .collect(),
        })
        .collect()
}

/// Codex's models, from an app-server started in `dir`'s `.codex-models/`, which goes once it
/// has listed them.
fn codex_models(dir: &Path) -> Result<Vec<ModelInfo>> {
    let folder = dir.join(".codex-models");
    std::fs::create_dir_all(&folder)
        .map_err(|e| Error::failed(format!("can't create {}: {e}", folder.display())))?;
    let listed = CodexServer::start(&codex_spec(&folder)).and_then(|server| {
        let models = server.models();
        server.stop();
        models
    });
    let _ = std::fs::remove_dir_all(&folder);
    listed.map_err(|e| Error::failed(e.message))
}

/// The spec of the app-server that lists Codex's models: the user's own Codex, at `ask`,
/// starting in `folder`, where its transcript goes too; it opens no thread.
fn codex_spec(folder: &Path) -> RunSpec {
    RunSpec {
        agent: Agent::Codex {
            model: None,
            options: CodexOptions::default(),
        },
        profile: Profile {
            level: Level::Ask,
            settings: Settings::User,
            folders: Vec::new(),
            network: true,
            web: true,
            effort: None,
            keep_session: false,
        },
        workdir: folder.to_path_buf(),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(60),
        transcript_dir: folder.join("transcript"),
        allow_full_locally: false,
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    }
}

/// Codex's models as the page reads them: a family for each one Codex doesn't hide, with an
/// option for each effort it lists that eevee can apply ([`crate::choice::apply`]). Codex may
/// list one eevee doesn't know, such as `none`, which a chat couldn't run, so it is left out; a
/// model with no effort left has one option without an effort, Codex's default.
pub(crate) fn codex(models: &[ModelInfo]) -> Vec<ModelFamily> {
    (models.iter().filter(|model| !model.hidden))
        .map(|model| {
            let label = model
                .display_name
                .clone()
                .unwrap_or_else(|| model.id.clone());
            let option = |effort: Option<&String>| ModelOption {
                model: model.id.clone(),
                effort: effort.cloned(),
                fast: false,
                label: match effort {
                    Some(effort) => format!("{label} {}", effort_label(effort)),
                    None => label.clone(),
                },
                window: None,
            };
            let efforts: Vec<&String> = (model.supported_efforts.iter())
                .filter(|effort| crate::choice::effort(effort).is_ok())
                .collect();
            let options = match efforts.as_slice() {
                [] => vec![option(None)],
                efforts => efforts.iter().copied().map(Some).map(option).collect(),
            };
            ModelFamily {
                id: model.id.clone(),
                label,
                options,
            }
        })
        .collect()
}

/// Claude Code's aliases, as its `--model` takes them, and their names for people.
const CLAUDE_MODELS: [(&str, &str); 4] = [
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
    ("fable", "Fable"),
];

/// The efforts Claude Code's `--effort` takes: eevee's efforts but `minimal` and `ultra`.
const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Claude's list: each alias with each effort.
fn claude() -> Choices {
    let families = (CLAUDE_MODELS.iter())
        .map(|(model, label)| ModelFamily {
            id: model.to_string(),
            label: label.to_string(),
            options: (CLAUDE_EFFORTS.iter())
                .map(|effort| ModelOption {
                    model: model.to_string(),
                    effort: Some(effort.to_string()),
                    fast: false,
                    label: format!("{label} {}", effort_label(effort)),
                    window: None,
                })
                .collect(),
        })
        .collect();
    Choices {
        ai: Ai::Claude,
        fetched_at: rfc3339(now_ms()),
        stale: false,
        families,
    }
}

/// An effort's name for people, as Devin's labels write them: `XHigh`, else capitalized.
fn effort_label(effort: &str) -> String {
    if effort == "xhigh" {
        return "XHigh".into();
    }
    let mut chars = effort.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// `ms`, milliseconds since the Unix epoch, as RFC 3339 in UTC to the second.
fn rfc3339(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, time) = ((secs / 86_400) as i64, secs % 86_400);
    // The proleptic Gregorian date of `days` since 1970-01-01 (Howard Hinnant's
    // `civil_from_days`).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use eevee::models::{DevinFamily, DevinVariant};

    #[test]
    fn a_time_reads_as_rfc3339_in_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_798_160_645_999), "2026-12-25T01:04:05Z");
    }

    #[test]
    fn devins_variants_read_as_options_with_the_effort_and_speed_their_ids_end_in() {
        let variant = |id: &str, label: &str| DevinVariant {
            id: id.into(),
            label: label.into(),
            window: id.starts_with("claude").then_some(1_000_000),
        };
        let families = devin(vec![DevinFamily {
            id: "claude-opus-5.5".into(),
            label: "Claude Opus 5.5".into(),
            variants: vec![
                variant("claude-opus-5-5-medium", "Claude Opus 5.5 Medium"),
                variant("claude-opus-5-5-medium-fast", "Claude Opus 5.5 Medium Fast"),
                variant("gpt-6-sol-none-priority", "GPT-6 Sol No Thinking Fast"),
                variant("swe-1-6", "SWE-1.6"),
            ],
        }]);
        let json = serde_json::to_value(&families).unwrap();
        assert_eq!(
            json,
            serde_json::json!([{"id": "claude-opus-5.5", "label": "Claude Opus 5.5", "options": [
                {"model": "claude-opus-5-5-medium", "effort": "medium", "fast": false,
                 "label": "Claude Opus 5.5 Medium", "window": 1_000_000},
                {"model": "claude-opus-5-5-medium-fast", "effort": "medium", "fast": true,
                 "label": "Claude Opus 5.5 Medium Fast", "window": 1_000_000},
                {"model": "gpt-6-sol-none-priority", "effort": "none", "fast": true,
                 "label": "GPT-6 Sol No Thinking Fast", "window": null},
                {"model": "swe-1-6", "effort": null, "fast": false, "label": "SWE-1.6",
                 "window": null},
            ]}])
        );
    }

    #[test]
    fn codexs_list_leaves_out_efforts_eevee_cant_apply() {
        let model = |id: &str, efforts: &[&str]| ModelInfo {
            id: id.into(),
            display_name: None,
            supported_efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default_effort: None,
            hidden: false,
            is_default: false,
        };
        let families = codex(&[
            model("m-1", &["none", "low", "high"]),
            model("m-2", &["none"]),
        ]);
        let options: Vec<(&str, Option<&str>)> = (families.iter())
            .flat_map(|family| &family.options)
            .map(|o| (o.model.as_str(), o.effort.as_deref()))
            .collect();
        assert_eq!(
            options,
            [("m-1", Some("low")), ("m-1", Some("high")), ("m-2", None)]
        );
        let list = Choices {
            ai: Ai::Codex,
            fetched_at: rfc3339(0),
            stale: false,
            families,
        };
        let none = crate::choice::Choice {
            ai: Ai::Codex,
            model: Some("m-1".into()),
            effort: Some("none".into()),
            context_budget: None,
        };
        assert_eq!(
            none.unoffered(&list).as_deref(),
            Some("codex's m-1 takes no effort none")
        );
    }

    #[test]
    fn claudes_list_is_each_alias_at_each_effort_its_flag_takes() {
        let list = claude();
        let opus = &list.families[0];
        assert_eq!((opus.id.as_str(), opus.label.as_str()), ("opus", "Opus"));
        let options: Vec<(&str, Option<&str>, &str)> = (opus.options.iter())
            .map(|o| (o.model.as_str(), o.effort.as_deref(), o.label.as_str()))
            .collect();
        assert_eq!(
            options,
            [
                ("opus", Some("low"), "Opus Low"),
                ("opus", Some("medium"), "Opus Medium"),
                ("opus", Some("high"), "Opus High"),
                ("opus", Some("xhigh"), "Opus XHigh"),
                ("opus", Some("max"), "Opus Max"),
            ]
        );
        let json = serde_json::to_value(&list).unwrap();
        assert_eq!(json["ai"], "claude");
        assert_eq!(json["stale"], false);
        assert!(json["fetchedAt"].as_str().unwrap().ends_with('Z'));
    }
}
