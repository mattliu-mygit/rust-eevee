//! The `eevee-env` command, which runs the machine's dependency stores ([`crate::shared`]):
//!
//! - `eevee-env store status [--json]`: each repository with stores or a recipe, its stores, and
//!   its last build.
//! - `eevee-env store sync [--quiet]`: starts the builds that are due, then evicts; what a timer or
//!   a product runs, such as every 15 minutes.
//! - `eevee-env store build <owner/name>`: builds a store of the repository now, in this process,
//!   or waits for the build of it that runs and says what that built.
//! - `eevee-env store rebuild <owner/name>`: starts that build in a session of its own.
//! - `eevee-env store evict`: evicts only.
//! - `eevee-env env init <owner/name> [--image <reference>]`: writes the repository's starter
//!   environment file ([`crate::starter`]) from the lockfiles on its default branch, never over a
//!   file there; without `--image`, it names a placeholder image for the user to replace.
//!
//! A product that ships eevee-env as a library runs the same commands through [`run`], giving the
//! command line that runs them in a new process, which a sync starts builds with.

use std::io::Write;

use crate::shared::{self, Stores};

const USAGE: &str = "usage: eevee-env store [status [--json] | sync [--quiet] | build <owner/name> | rebuild <owner/name> | evict], or eevee-env env init <owner/name> [--image <reference>]";

/// Runs args, such as `["store", "sync"]`, on stores, where me is the command line that runs
/// this program, such as `["/usr/local/bin/eevee-env"]`, which a sync's builds start with.
/// Prints what it did on standard output and why it failed on standard error; returns the exit
/// code.
pub fn run(args: &[String], stores: &Stores, me: &[String]) -> i32 {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let said = match args.as_slice() {
        ["store"] | ["store", "status"] => Ok(stores.status()),
        ["store", "status", "--json"] => Ok(vec![
            serde_json::to_string_pretty(&stores.status_json()).expect("JSON values encode"),
        ]),
        ["store", "sync"] => {
            shared::stop_on_signals();
            stores.sync(me, false)
        }
        ["store", "sync", "--quiet"] => {
            shared::stop_on_signals();
            stores.sync(me, true)
        }
        ["store", "build", repo] => {
            shared::stop_on_signals();
            stores.build(repo)
        }
        ["store", "rebuild", repo] => stores.spawn_build(me, repo).map(|()| {
            vec![format!(
                "{repo}: started a build of its store from the default branch; eevee-env store status shows it, and {}/repos its output",
                stores.folder().display()
            )]
        }),
        ["store", "evict"] => stores.evict(),
        ["env", "init", repo] => stores.init_environment(repo, None),
        ["env", "init", repo, "--image", image] => stores.init_environment(repo, Some(image)),
        _ => Err(USAGE.to_string()),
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
            1
        }
    }
}
