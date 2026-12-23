//! The `eevee-env` command, which runs the machine's dependency stores ([`crate::shared`]):
//!
//! - `eevee-env store status [--json]`: each repository with stores or a recipe, its stores, and
//!   its last build.
//! - `eevee-env store sync [--quiet]`: starts the builds that are due, then evicts; what a timer or
//!   a product runs, such as every 15 minutes.
//! - `eevee-env store build [--force] <owner/name>`: builds a store of the repository now, in this
//!   process, or waits for the build of it that runs and says what that built. When the
//!   repository's last build, from the same environment file, failed less than
//!   [`crate::shared::RETRY_AFTER`] ago, it builds nothing: it says that failure, starting with
//!   [`crate::shared::HeldOff::PREFIX`], and exits [`HELD_OFF`]. `--force` builds anyway, as after
//!   fixing what the file doesn't hold, such as a secret. A signal (`SIGINT`, `SIGTERM`, or
//!   `SIGHUP`) stops it, deleting what it made: it says so, starting with
//!   [`crate::shared::NotBuilt::STOPPED`], and exits [`STOPPED`]. A stop is no failure: its record
//!   says `stopped`, and it holds no build off.
//! - `eevee-env store rebuild [--force] <owner/name>`: starts that build in a session of its own,
//!   unless it is held off the same way.
//! - `eevee-env store evict`: evicts only.
//! - `eevee-env env init <owner/name> [--image <reference>]`: writes the repository's starter
//!   environment file ([`crate::starter`]) from the lockfiles on its default branch, never over a
//!   file there; without `--image`, it names a placeholder image for the user to replace.
//!
//! A product that ships eevee-env as a library runs the same commands through [`run`], giving the
//! command line that runs them in a new process, which a sync starts builds with.

use std::io::Write;

use crate::shared::{AfterFailure, NotBuilt, Stores};

const USAGE: &str = "usage: eevee-env store [status [--json] | sync [--quiet] | build [--force] <owner/name> | rebuild [--force] <owner/name> | evict], or eevee-env env init <owner/name> [--image <reference>]";

/// The exit code of a build held off by a recent failure ([`NotBuilt::HeldOff`]); any other
/// failure exits 1.
pub const HELD_OFF: i32 = 3;

/// The exit code of a build a signal stopped ([`NotBuilt::Stopped`]), which holds no build off.
pub const STOPPED: i32 = 4;

/// Runs args, such as `["store", "sync"]`, on stores, where me is the command line that runs
/// this program, such as `["/usr/local/bin/eevee-env"]`, which a sync's builds start with.
/// Prints what it did on standard output and why it failed on standard error; returns the exit
/// code.
pub fn run(args: &[String], stores: &Stores, me: &[String]) -> i32 {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let failed = |said: Result<Vec<String>, String>| said.map_err(NotBuilt::from);
    let said = match args.as_slice() {
        ["store"] | ["store", "status"] => Ok(stores.status()),
        ["store", "status", "--json"] => Ok(vec![
            serde_json::to_string_pretty(&stores.status_json()).expect("JSON values encode"),
        ]),
        ["store", "sync"] => {
            eevee_os::signals::catch();
            failed(stores.sync(me, false))
        }
        ["store", "sync", "--quiet"] => {
            eevee_os::signals::catch();
            failed(stores.sync(me, true))
        }
        ["store", "build", repo] => {
            eevee_os::signals::catch();
            stores.build(repo, AfterFailure::HoldOff)
        }
        ["store", "build", "--force", repo] | ["store", "build", repo, "--force"] => {
            eevee_os::signals::catch();
            stores.build(repo, AfterFailure::Build)
        }
        ["store", "rebuild", repo] => match stores.held(repo) {
            Ok(Some(held)) => Err(NotBuilt::HeldOff(held)),
            Ok(None) => rebuild(stores, me, repo),
            Err(why) => Err(NotBuilt::Failed(why)),
        },
        ["store", "rebuild", "--force", repo] | ["store", "rebuild", repo, "--force"] => {
            rebuild(stores, me, repo)
        }
        ["store", "evict"] => failed(stores.evict()),
        ["env", "init", repo] => failed(stores.init_environment(repo, None)),
        ["env", "init", repo, "--image", image] => {
            failed(stores.init_environment(repo, Some(image)))
        }
        _ => Err(NotBuilt::Failed(USAGE.to_string())),
    };
    match said {
        Ok(lines) => {
            let mut out = std::io::stdout().lock();
            for line in lines {
                let _ = writeln!(out, "{line}");
            }
            0
        }
        Err(why) => {
            eprintln!("eevee-env: {why}");
            match why {
                NotBuilt::HeldOff(_) => HELD_OFF,
                NotBuilt::Stopped(_) => STOPPED,
                NotBuilt::Failed(_) => 1,
            }
        }
    }
}

/// `store rebuild`: starts repo's build in a session of its own.
fn rebuild(stores: &Stores, me: &[String], repo: &str) -> Result<Vec<String>, NotBuilt> {
    stores.spawn_build(me, repo).map_err(NotBuilt::Failed)?;
    Ok(vec![format!(
        "{repo}: started a build of its store from the default branch; eevee-env store status shows it, and {}/repos its output",
        stores.folder().display()
    )])
}
