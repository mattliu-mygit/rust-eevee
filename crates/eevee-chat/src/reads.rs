//! The read-only command preset: commands an agent runs without asking at `ask` and `auto`
//! ([`crate::ChatConfig::reads`]), so it can look around the machine, such as `du -sh
//! ~/.cache`, while everything else follows its level. Rendered per CLI: Claude Code's
//! `--allowedTools` rules and Devin's allow rules; Codex has no rules by command, and its
//! sandbox decides what runs.
//!
//! Each command matches any arguments, so it is here only when no option of it writes a file,
//! runs another command, or changes anything: that is why `git log`, `git show`, and
//! `git diff` aren't (`--output=<file>` writes a file), and `git branch` is only in its listing
//! forms, matched whole (it creates and deletes branches otherwise), as Whooper's review allow
//! list keeps them out for the same reasons.

/// The commands allowed with any arguments, by the words they start with.
const COMMANDS: &[&str] = &[
    "du",
    "ls",
    "ps",
    "lsof",
    "git status",
    "gh pr view",
    "docker ps",
    "docker inspect",
    "docker volume ls",
    "docker volume inspect",
];

/// The commands allowed only exactly as written: `git branch`'s listing forms.
const EXACT: &[&str] = &[
    "git branch",
    "git branch -a",
    "git branch -r",
    "git branch -v",
    "git branch -vv",
    "git branch --show-current",
];

/// The preset in Claude Code's syntax: `Bash(du)` allows the word alone and `Bash(du *)` it
/// with any arguments; Claude Code checks each command of a compound one, such as
/// `du -sh x && rm y`, so `rm` there still asks.
pub fn claude() -> Vec<String> {
    let commands = COMMANDS
        .iter()
        .flat_map(|c| [format!("Bash({c})"), format!("Bash({c} *)")]);
    commands
        .chain(EXACT.iter().map(|c| format!("Bash({c})")))
        .collect()
}

/// The preset in Devin's syntax: `Exec(du)` allows each command that starts with the word
/// `du`, and `ExecExact(git branch)` only that command.
pub fn devin() -> Vec<String> {
    let commands = COMMANDS.iter().map(|c| format!("Exec({c})"));
    commands
        .chain(EXACT.iter().map(|c| format!("ExecExact({c})")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_and_devin_allow_the_reads_in_their_own_syntax() {
        let claude = claude();
        for rule in [
            "Bash(du)",
            "Bash(du *)",
            "Bash(ls *)",
            "Bash(git status *)",
            "Bash(gh pr view *)",
            "Bash(docker volume inspect *)",
            "Bash(lsof *)",
            "Bash(git branch)",
            "Bash(git branch -a)",
        ] {
            assert!(claude.iter().any(|r| r == rule), "no {rule} in {claude:#?}");
        }
        let devin = devin();
        for rule in [
            "Exec(du)",
            "Exec(git status)",
            "Exec(docker ps)",
            "ExecExact(git branch)",
        ] {
            assert!(devin.iter().any(|r| r == rule), "no {rule} in {devin:#?}");
        }
    }

    #[test]
    fn nothing_that_writes_or_deletes_is_allowed() {
        for rule in claude().iter().chain(&devin()) {
            for word in [
                "rm",
                "git log",
                "git diff",
                "git show",
                "find",
                "sed",
                "docker rm",
            ] {
                assert!(!rule.contains(&format!("({word}")), "{rule} allows {word}");
            }
            // git branch only as a whole command, never with arguments.
            assert!(
                !rule.contains("git branch") || !rule.contains('*') && !rule.starts_with("Exec("),
                "{rule}"
            );
        }
    }
}
