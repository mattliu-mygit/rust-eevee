//! The run spec every test starts from: a test sets only the fields it is about.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use eevee::spec::{Additions, Agent, Level, Login, Placement, Profile, RunSpec, Settings};

/// `agent` once at level `none` with `settings: none`, nothing allowed, on this machine with the
/// stored login: its workdir `dir/work` and its transcripts in `dir/transcripts`, within 30
/// seconds, and nothing else given.
pub fn spec(agent: Agent, dir: &Path) -> RunSpec {
    RunSpec {
        agent,
        profile: Profile {
            level: Level::None,
            settings: Settings::None,
            folders: Vec::new(),
            network: false,
            web: false,
            effort: None,
            keep_session: false,
        },
        workdir: dir.join("work"),
        placement: Placement::Local,
        login: Login::Stored,
        additions: Additions::default(),
        system_prompt: None,
        answer_schema: None,
        resume: None,
        timeout: Duration::from_secs(30),
        transcript_dir: dir.join("transcripts"),
        allow_full_locally: false,
        parent_env: None,
        before: Vec::new(),
        services: Vec::new(),
        after: Vec::new(),
    }
}

/// `PATH` as a run on this machine gets it: the stand-ins' `bin`, then `/usr/bin:/bin`, which
/// hold no agent CLI.
pub fn path_env(bin: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", bin.display()),
    )])
}
