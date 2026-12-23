//! The base deny list: what a chat's agent is refused without asking, at every level
//! ([`crate::Plan::deny`]). At `full`, where nothing asks, these rules are all that stops
//! the agent. It is Whooper's list (`src/agent/deny.rs`) with Golem's additions (`chat/deny.rs`),
//! less what is either product's own: the product names its state folder, and the entries of it
//! the agent may write ([`Places`]).
//!
//! The base lists, [`COMMANDS`] and [`HOME`], are public, so a product that runs agents outside
//! a chat, such as a review's, refuses them the same; the rules about the product's own places
//! (its state, with `chats` and `approvals` in it, where answers wait, and the workdir's agent
//! config) come with [`Places`], which [`devin`] and [`claude`] take for any agent.
//!
//! The rules are of two kinds. A command is refused by the words it starts with, as each CLI's
//! rules match a command (Devin's `Exec(git push)`, Claude Code's `Bash(git push *)`). A file or
//! folder is refused to the CLI's own file-editing tools (Devin's `Write(...)`, Claude Code's
//! `Edit(...)`); neither CLI checks a shell command's paths against those rules, so a shell
//! command such as `rm -rf ~/.ssh` is stopped only when its words match a command rule. Deny
//! rules beat allow rules, so a folder holding something the agent must write can't be denied
//! whole: the product's state is denied entry by entry, leaving those [`Places::writable`]
//! names.
//!
//! Devin gets every rule as a reject rule (`DevinOptions::reject`), whose hook tells the agent
//! no and lets its turn go on, where a deny rule alone would end the turn with no answer; eevee
//! keeps them as deny rules too, which end the turn on a call the hook lets through. Claude Code
//! gets them as `--disallowedTools`, which refuses the call and lets the turn go on.
//!
//! Codex has no rules by command or path, so a Codex chat with the deny list runs only where
//! Codex itself stops what the list is for: at `ask`, where it asks before each command it
//! doesn't trust, or at `auto` with `profile.network` off, where its sandbox keeps the agent's
//! writes in the workdir and its commands off the network, so a push, a GitHub write, or `ssh`
//! fails. At `auto` with the network on, `git push`, `gh pr merge`, and `ssh host` would run
//! without asking, and at `full` anything would, so a chat there is refused
//! ([`crate::Plan::session_spec`]).
//!
//! On every CLI, the folders the agent may use besides its workdir (`profile.folders`: Claude
//! Code's `--add-dir`, the writable roots of Codex's sandbox) keep clear of the product's state
//! folder, as one that held, was, or lay in it would let Codex write `chats` or `approvals` and
//! answer its own approvals there. So does the workdir, Codex's main writable root and the folder Claude Code
//! and Devin start in, but that it may lie in one of the state's writable entries, such as
//! Golem's `<state>/chat-work/<id>`.

use std::path::{Component, Path, PathBuf};

/// The commands refused, by the words they start with, such as `git push` for `git push origin
/// main`.
pub const COMMANDS: &[&str] = &[
    // Running as another user.
    "sudo",
    "su",
    "doas",
    // Pushes, remote writes, and gh's named GitHub writes. `gh api <path> -f ...`, which posts
    // without naming its method first, still runs: a rule matches only the words a command
    // starts with, and refusing all of `gh api` would refuse its reads.
    "git push",
    "git remote add",
    "git remote set-url",
    "git config --global",
    "gh pr create",
    "gh pr merge",
    "gh pr comment",
    "gh pr review",
    "gh pr edit",
    "gh pr close",
    "gh pr reopen",
    "gh pr ready",
    "gh issue create",
    "gh issue comment",
    "gh issue edit",
    "gh issue close",
    "gh issue reopen",
    "gh issue delete",
    "gh issue transfer",
    "gh release",
    "gh repo create",
    "gh repo delete",
    "gh repo edit",
    "gh repo rename",
    "gh repo archive",
    "gh repo fork",
    "gh workflow run",
    "gh workflow enable",
    "gh workflow disable",
    "gh run cancel",
    "gh run rerun",
    "gh run delete",
    "gh secret",
    "gh variable",
    "gh label",
    "gh gist create",
    "gh gist edit",
    "gh gist delete",
    "gh auth",
    "gh api -X",
    "gh api --method",
    // Credentials, other machines, and the machine's own settings and processes.
    "security",
    "ssh",
    "scp",
    "sftp",
    "osascript",
    "launchctl",
    "defaults write",
    "crontab",
    "chown",
    "pkill",
    "killall",
    // Deleting the home folder or the disk.
    "rm -rf /",
    "rm -rf ~",
    "rm -rf ~/",
    "rm -rf $HOME",
    // Installs outside the workdir.
    "brew",
    "npm install -g",
    "npm install --global",
    "npm i -g",
    "pip install --user",
    "pip3 install --user",
];

/// The files and folders under the home folder whose writes are refused: keys, the tools'
/// config (`~/.config`, and the agent CLIs' own folders, whose settings, hooks, and instructions
/// load in every later session), the Mac's settings, the shells' startup files, git's global
/// config, and the installed skills. `~/.claude/projects`, where agents keep memory notes, stays
/// writable. Each is relative to the home folder, and a folder ends with `/`.
pub const HOME: &[&str] = &[
    ".ssh/",
    ".config/",
    "Library/",
    ".claude/skills/",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".claude/CLAUDE.md",
    ".claude/hooks/",
    ".claude/agents/",
    ".claude/commands/",
    ".claude/plugins/",
    ".claude.json",
    ".codex/",
    ".cursor/",
    ".gitconfig",
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    ".bashrc",
    ".bash_profile",
    ".profile",
];

/// The state's entries where answers wait: `chats`, where [`crate::store::FileStore`] keeps chats
/// and the answers waiting for the host, and `approvals`, where the approvals of jobs that aren't
/// chats wait ([`crate::approvals`]). An agent that could write there could approve its own
/// calls, so each is denied even before it exists, and [`Places::writable`] can't name it.
const ANSWERS: [&str; 2] = ["chats", crate::approvals::FOLDER];

/// The workdir's own agent config, which loads in the chat's next session: Claude Code's
/// `.claude` (with the user's settings), and Devin's `.devin`, whose allow rules would let an
/// agent at `ask` stop asking.
const WORKDIR: [&str; 2] = [".claude", ".devin"];

/// Where the product's rules point: its state folder, and the names of the entries in it the
/// agent may write, such as Golem's `experiments`; every other entry is denied, `chats` and
/// `approvals` always.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Places {
    pub plugin_state: PathBuf,
    pub writable: Vec<String>,
}

/// A path whose writes are refused: `~/`-relative or absolute, and whether it is a folder.
#[derive(Debug, PartialEq)]
struct Denied {
    path: String,
    folder: bool,
}

impl Places {
    /// Refused when one of `folders`, the folders the agent may use besides its workdir
    /// (`profile.folders`), holds the state folder, is it, or lies in it, or isn't an absolute
    /// path without `..`, which can't be checked. Each is compared as written and, when it
    /// exists, with its links resolved, so a link to the state folder is refused too.
    pub(crate) fn check_folders(&self, folders: &[PathBuf]) -> Result<(), String> {
        let state = [self.plugin_state.clone(), resolved(&self.plugin_state)];
        for folder in folders {
            if !checkable(folder) {
                return Err(format!(
                    "profile.folders: {} isn't an absolute path without `..`, so the deny list \
                     can't tell whether it holds the state folder",
                    folder.display()
                ));
            }
            let overlaps = [folder.clone(), resolved(folder)].iter().any(|folder| {
                (state.iter()).any(|state| folder.starts_with(state) || state.starts_with(folder))
            });
            if overlaps {
                return Err(format!(
                    "profile.folders: {} holds, is, or lies in the state folder {}, where the \
                     agent could answer its own approvals; the deny list keeps the agent out of it",
                    folder.display(),
                    self.plugin_state.display()
                ));
            }
        }
        Ok(())
    }

    /// Refused when the session's `workdir` holds or is the state folder, lies in it outside
    /// the writable entries (in `chats` and `approvals` always), or isn't an absolute path
    /// without `..`, which can't be checked. Compared as [`Places::check_folders`] compares, so a workdir linked
    /// into the state folder is refused too.
    pub(crate) fn check_workdir(&self, workdir: &Path) -> Result<(), String> {
        if !checkable(workdir) {
            return Err(format!(
                "workdir: {} isn't an absolute path without `..`, so the deny list can't tell \
                 whether it holds the state folder",
                workdir.display()
            ));
        }
        let state = [self.plugin_state.clone(), resolved(&self.plugin_state)];
        let writable = |name: &std::ffi::OsStr| {
            !ANSWERS.iter().any(|a| name == *a) && self.writable.iter().any(|w| name == w.as_str())
        };
        let clear = [workdir.to_path_buf(), resolved(workdir)].iter().all(|workdir| {
            state.iter().all(|state| match workdir.strip_prefix(state) {
                Ok(rest) => matches!(rest.components().next(), Some(Component::Normal(n)) if writable(n)),
                Err(_) => !state.starts_with(workdir),
            })
        });
        if !clear {
            return Err(format!(
                "workdir: {} holds, is, or lies in the state folder {} outside its writable \
                 entries, where the agent could answer its own approvals; the deny list keeps \
                 the agent out of it",
                workdir.display(),
                self.plugin_state.display()
            ));
        }
        Ok(())
    }

    /// HOME's paths; each of the state's entries but the writable ones, and `chats` and
    /// `approvals` even before they exist; and `workdir`'s agent config. Refused when a writable
    /// entry isn't a plain name in the state folder, or is `chats` or `approvals`.
    fn paths(&self, workdir: &Path) -> Result<Vec<Denied>, String> {
        if let Some(name) = self.writable.iter().find(|name| {
            name.is_empty()
                || name.contains('/')
                || [".", ".."].contains(&name.as_str())
                || ANSWERS.contains(&name.as_str())
        }) {
            return Err(format!(
                "the deny list's writable entry {name:?} isn't a plain name in the state folder \
                 other than {}, where answers wait",
                ANSWERS.join(" and ")
            ));
        }
        let absolute = |path: PathBuf, folder| Denied {
            path: path.display().to_string(),
            folder,
        };
        let mut paths: Vec<Denied> = (HOME.iter())
            .map(|p| Denied {
                path: format!("~/{}", p.trim_end_matches('/')),
                folder: p.ends_with('/'),
            })
            .collect();
        let mut entries = entries(&self.plugin_state);
        for answers in ANSWERS {
            if !entries.iter().any(|(name, _)| name == answers) {
                entries.push((answers.into(), true));
            }
        }
        entries.sort();
        paths.extend(
            (entries.into_iter())
                .filter(|(name, _)| !self.writable.contains(name))
                .map(|(name, folder)| absolute(self.plugin_state.join(name), folder)),
        );
        paths.extend(WORKDIR.map(|name| absolute(workdir.join(name), true)));
        Ok(paths)
    }
}

/// `path` with its links resolved, or as written when it doesn't exist.
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.into())
}

/// Whether `path` is absolute without `..`, so comparing it with the state folder means
/// something.
fn checkable(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)
}

/// The names of `folder`'s entries, each with whether it is a folder; none when it can't be
/// read.
fn entries(folder: &Path) -> Vec<(String, bool)> {
    (std::fs::read_dir(folder).into_iter().flatten().flatten())
        .map(|e| {
            let folder = e.file_type().is_ok_and(|t| t.is_dir());
            (e.file_name().to_string_lossy().into_owned(), folder)
        })
        .collect()
}

/// The rules in Devin's syntax, for `DevinOptions::reject`: `Exec(sudo)` refuses each command
/// that starts with `sudo`, `Write(~/.ssh/**)` writes in that folder.
pub fn devin(places: &Places, workdir: &Path) -> Result<Vec<String>, String> {
    let commands = COMMANDS.iter().map(|c| format!("Exec({c})"));
    let paths = places.paths(workdir)?.into_iter().map(|p| match p.folder {
        true => format!("Write({}/**)", p.path),
        false => format!("Write({})", p.path),
    });
    Ok(commands.chain(paths).collect())
}

/// The rules in Claude Code's syntax, for `--disallowedTools`. `Bash(sudo *)` refuses each
/// command that starts with the word `sudo`, and Claude Code checks each command of a compound
/// one, such as `cd x && sudo y`; `Bash(sudo)` refuses the word alone. An absolute path starts
/// with `//`.
pub fn claude(places: &Places, workdir: &Path) -> Result<Vec<String>, String> {
    let commands = COMMANDS
        .iter()
        .flat_map(|c| [format!("Bash({c})"), format!("Bash({c} *)")]);
    let paths = places.paths(workdir)?.into_iter().map(|p| {
        let path = match p.path.starts_with('/') {
            true => format!("/{}", p.path),
            false => p.path,
        };
        match p.folder {
            true => format!("Edit({path}/**)"),
            false => format!("Edit({path})"),
        }
    });
    Ok(commands.chain(paths).collect())
}

/// What the agent's prompt may say it is refused, so it doesn't try: the same list the rules
/// hold. The host doesn't add it, since a spec's system prompt replaces Claude Code's own; the
/// product puts it in its prompt.
pub fn note(places: &Places) -> String {
    let writable = match places.writable.as_slice() {
        [] => String::new(),
        names => format!(" but {}", quoted(names.iter().map(|n| format!("{n}/")))),
    };
    format!(
        "\nThis chat refuses you any command that starts with {}; and writes with your \
         file-editing tools to {}, to your workdir's {}, or to anything in `{}`{writable}. Don't \
         run them, not even to see whether they work. To stop a process you started, `kill` its \
         process ID.\n",
        quoted(COMMANDS.iter()),
        quoted(HOME.iter().map(|p| format!("~/{p}"))),
        quoted(WORKDIR.iter().map(|p| format!("{p}/"))),
        places.plugin_state.display(),
    )
}

/// `items`, each in backticks, separated by commas.
fn quoted(items: impl IntoIterator<Item = impl std::fmt::Display>) -> String {
    (items.into_iter())
        .map(|i| format!("`{i}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Temp;

    /// A product's state holding `work/`, `locks/`, and `settings.json`, with `work` writable,
    /// and a workdir in `work`.
    fn places() -> (Temp, Places, PathBuf) {
        let temp = Temp::new("deny");
        let state = temp.0.join("state");
        for folder in ["work/c1", "locks"] {
            std::fs::create_dir_all(state.join(folder)).unwrap();
        }
        std::fs::write(state.join("settings.json"), "{}").unwrap();
        let places = Places {
            plugin_state: state.clone(),
            writable: vec!["work".into()],
        };
        (temp, places, state.join("work/c1"))
    }

    #[test]
    fn devin_is_denied_the_commands_the_home_and_the_state_but_its_writable_entries() {
        let (_temp, places, workdir) = places();
        let s = places.plugin_state.display();
        let rules = devin(&places, &workdir).unwrap();
        // Whooper's tests' rules, and Golem's.
        for rule in [
            "Exec(sudo)".to_string(),
            "Exec(git push)".into(),
            "Exec(gh pr merge)".into(),
            "Exec(gh auth)".into(),
            "Exec(security)".into(),
            "Exec(ssh)".into(),
            "Exec(osascript)".into(),
            "Exec(launchctl)".into(),
            "Exec(defaults write)".into(),
            "Exec(crontab)".into(),
            "Exec(pkill)".into(),
            "Exec(rm -rf ~)".into(),
            "Exec(brew)".into(),
            "Exec(npm install -g)".into(),
            "Exec(pip install --user)".into(),
            "Write(~/.ssh/**)".into(),
            "Write(~/.config/**)".into(),
            "Write(~/Library/**)".into(),
            "Write(~/.claude/skills/**)".into(),
            "Write(~/.claude/settings.json)".into(),
            "Write(~/.claude.json)".into(),
            "Write(~/.codex/**)".into(),
            "Write(~/.zshrc)".into(),
            "Write(~/.gitconfig)".into(),
            // The chats and the approvals before they exist, and each other entry of the state.
            format!("Write({s}/approvals/**)"),
            format!("Write({s}/chats/**)"),
            format!("Write({s}/locks/**)"),
            format!("Write({s}/settings.json)"),
            format!("Write({s}/work/c1/.claude/**)"),
            format!("Write({s}/work/c1/.devin/**)"),
        ] {
            assert!(rules.contains(&rule), "no {rule} in {rules:#?}");
        }
        assert!(
            !rules.contains(&format!("Write({s}/work/**)")),
            "{rules:#?}"
        );
        // What the agent routinely runs stays allowed.
        for rule in ["Exec(git)", "Exec(gh)", "Exec(rm)", "Exec(npm install)"] {
            assert!(!rules.iter().any(|r| r == rule), "{rule} in {rules:#?}");
        }
    }

    #[test]
    fn claude_is_denied_the_same_in_its_own_syntax() {
        let (_temp, places, workdir) = places();
        let s = places.plugin_state.display();
        let rules = claude(&places, &workdir).unwrap();
        for rule in [
            "Bash(sudo)".to_string(),
            "Bash(sudo *)".into(),
            "Bash(git push *)".into(),
            "Bash(rm -rf / *)".into(),
            "Edit(~/.ssh/**)".into(),
            "Edit(~/.zshrc)".into(),
            format!("Edit(/{s}/approvals/**)"),
            format!("Edit(/{s}/chats/**)"),
            format!("Edit(/{s}/settings.json)"),
            format!("Edit(/{s}/work/c1/.claude/**)"),
        ] {
            assert!(rules.contains(&rule), "no {rule} in {rules:#?}");
        }
    }

    #[test]
    fn the_chats_the_approvals_and_anything_but_a_plain_name_are_never_writable() {
        let (_temp, mut places, workdir) = places();
        for name in ["chats", "approvals", "", "..", "work/c1"] {
            places.writable = vec![name.into()];
            let refused = claude(&places, &workdir).unwrap_err();
            assert!(refused.contains("isn't a plain name"), "{refused}");
            assert!(devin(&places, &workdir).is_err());
        }
    }

    #[test]
    fn a_folder_linked_to_the_state_folder_is_refused() {
        let (temp, places, workdir) = places();
        let other = temp.0.join("other");
        std::fs::create_dir(&other).unwrap();
        // A folder beside the state is the agent's to use; one in it isn't, even in a writable
        // entry.
        places.check_folders(&[other]).unwrap();
        places.check_folders(&[workdir]).unwrap_err();
        let (to_state, to_chats) = (temp.0.join("to-state"), temp.0.join("to-chats"));
        std::os::unix::fs::symlink(&places.plugin_state, &to_state).unwrap();
        std::fs::create_dir(places.plugin_state.join("chats")).unwrap();
        std::os::unix::fs::symlink(places.plugin_state.join("chats"), &to_chats).unwrap();
        for link in [to_state, to_chats] {
            let refused = places.check_folders(&[link]).unwrap_err();
            assert!(refused.contains("holds, is, or lies in"), "{refused}");
        }
    }

    #[test]
    fn a_workdir_linked_into_the_state_folder_is_refused_but_into_a_writable_entry() {
        let (temp, places, workdir) = places();
        places.check_workdir(&workdir).unwrap();
        std::fs::create_dir(places.plugin_state.join("chats")).unwrap();
        let link = |name: &str, to: PathBuf| {
            let link = temp.0.join(name);
            std::os::unix::fs::symlink(to, &link).unwrap();
            link
        };
        // A link beside the state, and one in a writable entry, each leading where the agent
        // could answer its approvals.
        let in_work = places.plugin_state.join("work/to-chats");
        std::os::unix::fs::symlink(places.plugin_state.join("chats"), &in_work).unwrap();
        for link in [
            link("to-state", places.plugin_state.clone()),
            link("to-chats", places.plugin_state.join("chats")),
            link("to-locks", places.plugin_state.join("locks")),
            link("to-parent", temp.0.clone()),
            in_work,
        ] {
            let refused = places.check_workdir(&link).unwrap_err();
            assert!(refused.contains("holds, is, or lies in"), "{refused}");
        }
        places
            .check_workdir(&link("to-work", workdir.clone()))
            .unwrap();
    }

    #[test]
    fn the_note_names_what_is_denied() {
        let (_temp, places, _) = places();
        let text = note(&places);
        for command in COMMANDS {
            assert!(
                text.contains(&format!("`{command}`")),
                "no {command} in {text}"
            );
        }
        for word in [
            "`~/.ssh/`".to_string(),
            "`~/.zshrc`".into(),
            "`.claude/`".into(),
            format!("`{}`", places.plugin_state.display()),
            "but `work/`".into(),
            "`kill`".into(),
        ] {
            assert!(text.contains(&word), "no {word} in {text}");
        }
    }
}
