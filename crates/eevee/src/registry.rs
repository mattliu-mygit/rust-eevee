//! The coding-agent CLIs eevee runs, and where each one's binary is.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, Kind};
use crate::provider::login;

/// A coding-agent CLI eevee knows how to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cli {
    /// Claude Code.
    Claude,
    Codex,
    Devin,
    /// Cursor's `agent`.
    Cursor,
}

impl Cli {
    /// The CLI's binary name.
    pub fn binary(self) -> &'static str {
        match self {
            Cli::Claude => "claude",
            Cli::Codex => "codex",
            Cli::Devin => "devin",
            Cli::Cursor => "agent",
        }
    }

    /// The CLI's name in eevee's messages and a provider's labels: its binary's, but Cursor's,
    /// whose binary is `agent`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Cli::Cursor => "cursor",
            cli => cli.binary(),
        }
    }

    /// The CLI's binary: the first executable file named [`Cli::binary`] in the folders of
    /// `path`, a `PATH` value; `CliMissing` naming the binary when none is.
    pub fn check(self, path: &OsStr) -> Result<PathBuf, Error> {
        which(self.binary(), path).ok_or_else(|| {
            Error::new(
                Kind::CliMissing,
                format!("`{}` isn't on PATH", self.binary()),
            )
        })
    }

    /// The oldest version of the CLI eevee runs, the oldest known to work with eevee's command
    /// lines and protocols: one older is refused with [`Kind::CliVersion`], naming the version
    /// found and this one, since an older CLI may ignore a flag eevee relies on to keep a run
    /// safe. Codex's is 0.153.4, which the session protocol eevee's is ported from ran on; the
    /// others' are their last tested versions until a live check on an older one lowers them.
    /// Raised when eevee starts relying on a newer CLI's flag or protocol.
    pub fn minimum_version(self) -> &'static str {
        match self {
            Cli::Claude => "2.1.314",
            Cli::Codex => "0.153.4",
            Cli::Devin => "3000.11.234",
            Cli::Cursor => "2026.12.04",
        }
    }

    /// The newest version of the CLI eevee's command lines and protocols were checked against.
    /// A newer CLI still runs, with one [`crate::events::Event::Status`] warning naming its
    /// version and this one; it is never refused, since these CLIs update themselves. Bumped
    /// after the checks in `AGENTS.md`'s "Bumping a CLI" pass on the new version.
    pub fn last_tested_version(self) -> &'static str {
        match self {
            Cli::Claude => "2.1.314",
            Cli::Codex => "0.162.1",
            Cli::Devin => "3000.11.234",
            Cli::Cursor => "2026.12.04",
        }
    }

    /// The provider secret holding the CLI's login on a provider ([`crate::spec::Login::Secret`]):
    /// Claude's `CLAUDE_CODE_OAUTH_TOKEN`, Codex's `CODEX_AUTH_JSON` (the text of its
    /// `auth.json`), Devin's `DEVIN_CREDS` (the text of its `credentials.toml`), and Cursor's
    /// `CURSOR_API_KEY`.
    pub fn secret(self) -> &'static str {
        match self {
            Cli::Claude => login::CLAUDE_SECRET,
            Cli::Codex => login::CODEX_SECRET,
            Cli::Devin => login::DEVIN_SECRET,
            Cli::Cursor => login::CURSOR_SECRET,
        }
    }

    /// The hosts the CLI's provider environment may reach, before the spec's `additions.hosts`:
    /// Claude `api.anthropic.com`; Codex `api.openai.com` and `chatgpt.com`; Devin `api.devin.ai`
    /// and `app.devin.ai`, then each server its stored login in `home` names in
    /// `api_server_url`, `devin_webapp_host`, or `devin_api_url` (an enterprise account's Devin
    /// fails without them); Cursor `api2.cursor.sh` and `api2direct.cursor.sh`. Only Devin reads
    /// `home`: a missing login adds no hosts, and one that exists but can't be read (permissions,
    /// not UTF-8) is `Failed`, naming the file.
    pub fn hosts(self, home: &Path) -> Result<Vec<String>, Error> {
        let own: &[&str] = match self {
            Cli::Claude => &login::CLAUDE_HOSTS,
            Cli::Codex => &login::CODEX_HOSTS,
            Cli::Devin => return login::devin_hosts(home),
            Cli::Cursor => &login::CURSOR_HOSTS,
        };
        Ok(own.iter().map(|host| host.to_string()).collect())
    }

    /// Where the CLI keeps its sessions in a provider run's home (Codex's `CODEX_HOME`, the
    /// others' `HOME`), relative to it: what session carry packs and restores
    /// ([`crate::spec::SessionCarry`]). Claude's project folders, each holding a session's
    /// `<id>.jsonl` and its sub-agents' files (`claude --resume <id>` finds a session in any
    /// of them); Codex's rollouts (`sessions/<yyyy>/<mm>/<dd>/rollout-…-<id>.jsonl`, which
    /// `codex exec resume <id>` finds there); Devin's session store, a SQLite database with
    /// its write-ahead log (its shared-memory index is rebuilt from them), and the summaries it
    /// keeps beside it. None holds the CLI's login ([`Cli::login_file`]). `None` for Cursor,
    /// whose session store eevee doesn't carry.
    pub fn session_paths(self) -> Option<&'static [SessionPath]> {
        const fn folder(path: &'static str) -> SessionPath {
            SessionPath { path, folder: true }
        }
        const fn file(path: &'static str) -> SessionPath {
            SessionPath {
                path,
                folder: false,
            }
        }
        const CLAUDE: &[SessionPath] = &[folder(".claude/projects")];
        const CODEX: &[SessionPath] = &[folder("sessions")];
        const DEVIN: &[SessionPath] = &[
            file(".local/share/devin/cli/sessions.db"),
            file(".local/share/devin/cli/sessions.db-wal"),
            folder(".local/share/devin/cli/summaries"),
        ];
        match self {
            Cli::Claude => Some(CLAUDE),
            Cli::Codex => Some(CODEX),
            Cli::Devin => Some(DEVIN),
            Cli::Cursor => None,
        }
    }

    /// Where a provider run's login step writes the CLI's login, relative to the run's home
    /// (Codex's `CODEX_HOME`, the others' `HOME`): Codex's `auth.json` and Devin's
    /// `credentials.toml`. `None` for Claude and Cursor, whose login is their variable.
    pub fn login_file(self) -> Option<&'static str> {
        match self {
            Cli::Codex => Some("auth.json"),
            Cli::Devin => Some(login::DEVIN_LOGIN),
            Cli::Claude | Cli::Cursor => None,
        }
    }

    /// The `sh` script that writes the CLI's login into place from its [`Cli::secret`] in a
    /// provider's environment: Codex's `$CODEX_HOME/auth.json` and Devin's
    /// `$HOME/.local/share/devin/credentials.toml`, readable only by their owner. `None` for
    /// Claude and Cursor, which read their variable themselves. A script fails when its secret is
    /// unset or empty, and holds no secret itself.
    pub fn login_script(self) -> Option<&'static str> {
        match self {
            Cli::Codex => Some(login::CODEX_LOGIN_SCRIPT),
            Cli::Devin => Some(login::DEVIN_LOGIN_SCRIPT),
            Cli::Claude | Cli::Cursor => None,
        }
    }
}

/// One of a CLI's session paths ([`Cli::session_paths`]), relative to the run's home: a folder,
/// which carries with everything in it, or a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionPath {
    pub path: &'static str,
    pub folder: bool,
}

impl SessionPath {
    /// Whether a folder (`folder`) or a file at `path`, relative to the run's home, is one of
    /// `paths` or in one of its folders: what a session archive may hold.
    pub fn carries(paths: &[SessionPath], path: &Path, folder: bool) -> bool {
        paths.iter().any(|session| {
            let at = Path::new(session.path);
            (path == at && folder == session.folder)
                || (session.folder && path != at && path.starts_with(at))
        })
    }
}

/// The first executable file named `name` in the folders of `path`, a `PATH` value.
pub(crate) fn which(name: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|folder| !folder.as_os_str().is_empty())
        .map(|folder| folder.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}
