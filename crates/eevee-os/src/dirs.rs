//! Where a program keeps its state, and what it can make again, on this machine.

use std::io;
use std::path::PathBuf;

use etcetera::BaseStrategy;

/// The state folder of the program `name`: the folder the variable `override_var` names, when it
/// is set and not empty; else `$XDG_STATE_HOME/<name>`, when that is an absolute path; else
/// `~/.local/state/<name>`, on macOS too. A relative `XDG_STATE_HOME` is ignored, as the XDG
/// specification says. When `HOME` is unset or empty and no override is set, it fails, naming the
/// variable to set, rather than guess a home (`/`, or the one the user database gives).
///
/// For eevee, `state_dir("eevee", Some("EEVEE_STATE"))`.
pub fn state_dir(name: &str, override_var: Option<&str>) -> io::Result<PathBuf> {
    let set = |var: &str| std::env::var_os(var).filter(|v| !v.is_empty());
    if let Some(path) = override_var.and_then(set) {
        return Ok(PathBuf::from(path));
    }
    let unknown = |why: &str| {
        let instead = match override_var {
            Some(var) => format!("; set {var}"),
            None => String::new(),
        };
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{why}, so {name}'s state folder can't be found{instead}"),
        )
    };
    if set("HOME").is_none() {
        return Err(unknown("HOME is not set"));
    }
    let base = etcetera::choose_base_strategy().map_err(|e| unknown(&e.to_string()))?;
    let state = base
        .state_dir()
        .ok_or_else(|| unknown("this system has no XDG state folder"))?;
    Ok(state.join(name))
}

/// The cache folder of the program `name`, for what it can make again: `$XDG_CACHE_HOME/<name>`,
/// when that is an absolute path; else `~/.cache/<name>`, on macOS too. A relative
/// `XDG_CACHE_HOME` is ignored, as the XDG specification says. When `HOME` is unset or empty, it
/// fails rather than guess a home, as [`state_dir`] does.
pub fn cache_dir(name: &str) -> io::Result<PathBuf> {
    let unknown = |why: &str| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{why}, so {name}'s cache folder can't be found"),
        )
    };
    if std::env::var_os("HOME").is_none_or(|home| home.is_empty()) {
        return Err(unknown("HOME is not set"));
    }
    let base = etcetera::choose_base_strategy().map_err(|e| unknown(&e.to_string()))?;
    Ok(base.cache_dir().join(name))
}
