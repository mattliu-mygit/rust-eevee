//! Stand-in CLIs for tests of eevee and of the products that run it, behind the `fake` feature:
//! [`stand_ins`] writes them into a folder, and [`StandIns::install`] puts them on a test's
//! `PATH` under each CLI's name. They are Python 3 scripts that speak each session protocol as
//! the recordings they are ported from do, and log what they read to `agent-log.jsonl` in their
//! working folder; each script's own docs say what a turn's text makes it do. None reads a login
//! or calls a model.
//!
//! - `acp-agent`: an ACP agent, Devin's `devin acp` or, with `--cursor`, Cursor's `agent acp`.
//! - `claude-session`: Claude Code's interactive print mode (`claude --print --input-format
//!   stream-json`); `replay NAME` replays `claude/NAME.jsonl`, written beside it.
//! - `codex-app-server`: `codex app-server`, which reads the recorded protocol in `codex-app/`,
//!   written beside it.
//!
//! eevee's own tests use these same files, so a product's stand-ins can't drift from eevee's.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::registry::Cli;

const ACP_AGENT: &str = include_str!("fake/acp-agent");
const CLAUDE_SESSION: &str = include_str!("fake/claude-session");
const CODEX_APP_SERVER: &str = include_str!("fake/codex-app-server");

/// The recorded `codex app-server` protocol `codex-app-server` reads, by file name.
const CODEX_APP: [(&str, &str); 3] = [
    (
        "model_list.jsonl",
        include_str!("fake/codex-app/model_list.jsonl"),
    ),
    (
        "session.jsonl",
        include_str!("fake/codex-app/session.jsonl"),
    ),
    (
        "unknown_notification.jsonl",
        include_str!("fake/codex-app/unknown_notification.jsonl"),
    ),
];

/// The recorded Claude streams `claude-session`'s `replay NAME` replays, by file name: eevee's
/// own `tests/fixtures/claude`.
const CLAUDE_STREAMS: [(&str, &str); 8] = [
    (
        "partial-messages.jsonl",
        include_str!("../tests/fixtures/claude/partial-messages.jsonl"),
    ),
    (
        "resumed.jsonl",
        include_str!("../tests/fixtures/claude/resumed.jsonl"),
    ),
    (
        "retries-exhausted.jsonl",
        include_str!("../tests/fixtures/claude/retries-exhausted.jsonl"),
    ),
    (
        "structured-missing.jsonl",
        include_str!("../tests/fixtures/claude/structured-missing.jsonl"),
    ),
    (
        "structured-unfit.jsonl",
        include_str!("../tests/fixtures/claude/structured-unfit.jsonl"),
    ),
    (
        "structured.jsonl",
        include_str!("../tests/fixtures/claude/structured.jsonl"),
    ),
    (
        "text-blocks.jsonl",
        include_str!("../tests/fixtures/claude/text-blocks.jsonl"),
    ),
    (
        "tool-and-subagent.jsonl",
        include_str!("../tests/fixtures/claude/tool-and-subagent.jsonl"),
    ),
];

/// Where [`stand_ins`] wrote each stand-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandIns {
    pub acp_agent: PathBuf,
    pub claude_session: PathBuf,
    pub codex_app_server: PathBuf,
    /// The recorded protocol `codex_app_server` reads.
    pub codex_app: PathBuf,
}

/// Writes the stand-ins into the folder `dir`, made if missing, each script with mode 0755,
/// with the recordings they read beside them, and says where.
pub fn stand_ins(dir: &Path) -> io::Result<StandIns> {
    let script = |name: &str, text: &str| -> io::Result<PathBuf> {
        let path = dir.join(name);
        std::fs::write(&path, text)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    };
    let files = |folder: &str, files: &[(&str, &str)]| -> io::Result<PathBuf> {
        let folder = dir.join(folder);
        std::fs::create_dir_all(&folder)?;
        for (name, text) in files {
            std::fs::write(folder.join(name), text)?;
        }
        Ok(folder)
    };
    std::fs::create_dir_all(dir)?;
    files("claude", &CLAUDE_STREAMS)?;
    Ok(StandIns {
        acp_agent: script("acp-agent", ACP_AGENT)?,
        claude_session: script("claude-session", CLAUDE_SESSION)?,
        codex_app_server: script("codex-app-server", CODEX_APP_SERVER)?,
        codex_app: files("codex-app", &CODEX_APP)?,
    })
}

impl StandIns {
    /// Writes into the folder `bin`, made if missing, a `/bin/sh` script for each CLI eevee
    /// runs, named [`Cli::binary`]: it answers `--version` with [`version_line`], and otherwise
    /// runs its stand-in with `python`, a Python 3 (Cursor's `agent` runs `acp-agent --cursor`).
    /// Put `bin` first on the `PATH` a run's spec gets.
    pub fn install(&self, bin: &Path, python: &Path) -> io::Result<()> {
        std::fs::create_dir_all(bin)?;
        for cli in [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor] {
            let (script, flags) = match cli {
                Cli::Claude => (&self.claude_session, ""),
                Cli::Codex => (&self.codex_app_server, ""),
                Cli::Devin => (&self.acp_agent, ""),
                Cli::Cursor => (&self.acp_agent, " --cursor"),
            };
            let path = bin.join(cli.binary());
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '{}'; exit 0; }}\n\
                     exec '{}' '{}'{flags} \"$@\"\n",
                    version_line(cli),
                    python.display(),
                    script.display()
                ),
            )?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }
}

/// What `cli --version` prints, in the CLI's own format, at its
/// [`Cli::last_tested_version`]: what a stand-in named after the CLI answers, so eevee's version
/// check passes it without a warning.
pub fn version_line(cli: Cli) -> String {
    let version = cli.last_tested_version();
    match cli {
        Cli::Claude => format!("{version} (Claude Code)"),
        Cli::Codex => format!("codex-cli {version}"),
        Cli::Devin => format!("devin {version} (0123456789ab)"),
        Cli::Cursor => format!("{version}-3564be9"),
    }
}

#[cfg(test)]
mod tests {
    use eevee_os::spawn::Spawn;

    use super::*;
    use crate::home::TempFolder;

    #[test]
    fn installed_stand_ins_answer_as_each_cli_at_its_last_tested_version() {
        let folder = TempFolder::new("eevee-fake-test").unwrap();
        let stand_ins = stand_ins(&folder.path().join("stand-ins")).unwrap();
        for script in [
            &stand_ins.acp_agent,
            &stand_ins.claude_session,
            &stand_ins.codex_app_server,
        ] {
            let mode = std::fs::metadata(script).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "{}", script.display());
        }
        assert!(stand_ins.codex_app.join("session.jsonl").is_file());
        assert!(
            folder
                .path()
                .join("stand-ins/claude/text-blocks.jsonl")
                .is_file()
        );

        let bin = folder.path().join("bin");
        stand_ins
            .install(&bin, Path::new("/usr/bin/false"))
            .unwrap();
        for cli in [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor] {
            let out = std::process::Command::new(bin.join(cli.binary()))
                .arg("--version")
                .output_locked()
                .unwrap();
            assert!(out.status.success(), "{cli:?}");
            let printed = String::from_utf8(out.stdout).unwrap();
            assert_eq!(printed.trim(), version_line(cli));
            assert!(printed.contains(cli.last_tested_version()), "{printed}");
        }
    }
}
