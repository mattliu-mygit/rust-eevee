//! Each CLI's login on a provider: the secret carrying it, the hosts its environment may reach,
//! and the script writing the login into place from the secret.
//!
//! The scripts are POSIX `sh`. Each reads only its secret, by name, and the variable saying where
//! the CLI keeps its login (`CODEX_HOME` for Codex, `HOME` for Devin), holds no secret itself,
//! prints nothing, and writes the file only for its owner to read (`umask 077`). Ported from the
//! login preambles of the experiment calls' secret mode, with two differences on purpose: a script
//! whose secret is unset or empty fails (`${NAME:?}`) rather than write an empty login, and Codex's
//! empties the login's refresh token (`CODEX_LOGIN_SCRIPT` says why).

use std::io::ErrorKind;
use std::path::Path;

use crate::error::{Error, Kind};

/// The provider secret holding each CLI's login.
pub(crate) const CLAUDE_SECRET: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// The text of Codex's `auth.json`.
pub(crate) const CODEX_SECRET: &str = "CODEX_AUTH_JSON";
/// The text of Devin's `credentials.toml`.
pub(crate) const DEVIN_SECRET: &str = "DEVIN_CREDS";
pub(crate) const CURSOR_SECRET: &str = "CURSOR_API_KEY";

pub(crate) const CLAUDE_HOSTS: [&str; 1] = ["api.anthropic.com"];
pub(crate) const CODEX_HOSTS: [&str; 2] = ["api.openai.com", "chatgpt.com"];
/// Devin's API host, and its login and session service.
pub(crate) const DEVIN_HOSTS: [&str; 2] = ["api.devin.ai", "app.devin.ai"];
pub(crate) const CURSOR_HOSTS: [&str; 2] = ["api2.cursor.sh", "api2direct.cursor.sh"];

// The scripts rely on `printf` being an `sh` builtin, so the secret is never in a process's argv.

/// Writes Codex's `auth.json` in `$CODEX_HOME` from `CODEX_AUTH_JSON`, with its refresh token
/// emptied. It exits [`CODEX_LOGIN_KEPT_REFRESH`] when a `refresh_token` it can't empty is left,
/// and with `perl`'s or the shell's own status on any other failure, leaving no `auth.json`.
///
/// OpenAI rotates a ChatGPT login's refresh token on each use and refuses one already used
/// (Codex's `refresh_token_reused`), so a Codex that refreshed in an environment would leave the
/// secret, and the machine its `auth.json` was copied from, holding a spent token, and the next
/// run signed out. Codex refreshes only when its access token is within 5 minutes of expiring or
/// is refused, at `auth.openai.com`, which [`CODEX_HOSTS`] leaves out, so the environment can't
/// reach it; the emptied token keeps that so when a run's `additions.hosts` adds it, and keeps
/// the refresh token out of the file the agent reads. `perl` reads the login on stdin, never in
/// its argv; the redaction runs `perl` too. An API-key login has no refresh token and is written
/// as is.
pub(crate) const CODEX_LOGIN_SCRIPT: &str = concat!(
    "set -e; umask 077; : \"${CODEX_AUTH_JSON:?}\"; mkdir -p \"$CODEX_HOME\"; ",
    "trap 'rm -f \"$CODEX_HOME/auth.json\"' EXIT; ",
    "printf %s \"$CODEX_AUTH_JSON\" | perl -0777 -pe '",
    r#"s/"refresh_token"\s*:\s*"(?:[^"\\]|\\.)*"/"refresh_token": ""/g; "#,
    r#"/refresh_token(?!": "")/ and exit 3"#,
    "' > \"$CODEX_HOME/auth.json\"; trap - EXIT",
);

/// The Codex login step's exit code when the secret's refresh token couldn't be emptied.
pub(crate) const CODEX_LOGIN_KEPT_REFRESH: i32 = 3;

/// Writes Devin's `credentials.toml` in `$HOME/.local/share/devin` from `DEVIN_CREDS`.
pub(crate) const DEVIN_LOGIN_SCRIPT: &str = "set -e; umask 077; : \"${DEVIN_CREDS:?}\"; \
mkdir -p \"$HOME/.local/share/devin\"; \
printf %s \"$DEVIN_CREDS\" > \"$HOME/.local/share/devin/credentials.toml\"";

/// Devin's stored login, under a home.
pub(crate) const DEVIN_LOGIN: &str = ".local/share/devin/credentials.toml";

/// The keys of Devin's stored login that name the servers an enterprise account's Devin talks to
/// (its model list included), which fails without them. Only these: the allowed hosts are where a
/// run can send what it read, so a login key added later stays out until it is named here.
const LOGIN_SERVER_KEYS: [&str; 3] = ["api_server_url", "devin_webapp_host", "devin_api_url"];

/// Devin's hosts: its own, then each server its stored login in `home` names in a
/// [`LOGIN_SERVER_KEYS`] value. A home without Devin's login adds none; a login that exists but
/// can't be read (permissions, not UTF-8) is `Failed`, naming the file, rather than an allowlist
/// missing the servers it names.
pub(crate) fn devin_hosts(home: &Path) -> Result<Vec<String>, Error> {
    let path = home.join(DEVIN_LOGIN);
    let login = match std::fs::read_to_string(&path) {
        Ok(login) => login,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(Error::new(
                Kind::Failed,
                format!(
                    "Devin's login could not be read from {}: {e}",
                    path.display()
                ),
            ));
        }
    };
    Ok(allowed_hosts(&DEVIN_HOSTS, &login))
}

/// `own`, then each plain host name ([`plain_host`]) a [`LOGIN_SERVER_KEYS`] line of `login`
/// names, lowercased, as a URL or a bare host.
fn allowed_hosts(own: &[&str], login: &str) -> Vec<String> {
    let mut hosts: Vec<String> = own.iter().map(|host| host.to_string()).collect();
    for line in login.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !LOGIN_SERVER_KEYS.contains(&key.trim()) {
            continue;
        }
        let value = value.trim().trim_matches(['"', '\'']);
        let address = value.split_once("://").map_or(value, |(_, rest)| rest);
        let host = address
            .split(['/', ':', '?', '#'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if plain_host(&host) && !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// Whether `host` is a plain host name, as an allowlist takes it: two or more dot-separated
/// labels of lowercase letters, digits, and `-`, none empty or starting or ending with `-`. Not
/// a URL, a port, a path, or a wildcard.
pub(crate) fn plain_host(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').count() >= 2
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}
