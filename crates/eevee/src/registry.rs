//! The coding-agent CLIs eevee runs, and where each one's binary is.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use crate::error::{Error, Kind};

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
