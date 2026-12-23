//! `README.md`'s CLI-versions table is `eevee::registry`'s versions: the test renders it from
//! [`Cli::minimum_version`] and [`Cli::last_tested_version`] and fails when the README's differs.
//! `EEVEE_WRITE_README=1 cargo test -p eevee --test readme` writes it.

use std::path::Path;

use eevee::registry::Cli;

/// The table's header, which the test finds it by.
const HEADER: &str =
    "| CLI | `--version` prints | Minimum | Last tested |\n| --- | --- | --- | --- |\n";

/// The table, one row per CLI.
fn table() -> String {
    let mut table = HEADER.to_string();
    for cli in [Cli::Claude, Cli::Codex, Cli::Devin, Cli::Cursor] {
        let last = cli.last_tested_version();
        let (name, prints) = match cli {
            Cli::Claude => ("Claude Code", format!("{last} (Claude Code)")),
            Cli::Codex => ("Codex", format!("codex-cli {last}")),
            Cli::Devin => ("Devin", format!("devin {last} (<hash>)")),
            Cli::Cursor => ("Cursor", format!("{last}-<hash>")),
        };
        table.push_str(&format!(
            "| {name} (`{}`) | `{prints}` | {} | {last} |\n",
            cli.binary(),
            cli.minimum_version()
        ));
    }
    table
}

#[test]
fn the_cli_versions_table_is_the_registrys() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
    let readme = std::fs::read_to_string(&path).unwrap();
    let start = readme
        .find(HEADER)
        .expect("README.md has the CLI-versions table");
    let end = start
        + readme[start..]
            .find("\n\n")
            .expect("a blank line ends the table")
        + 1;
    let wanted = table();
    if readme[start..end] == wanted {
        return;
    }
    if std::env::var_os("EEVEE_WRITE_README").is_some() {
        let written = format!("{}{wanted}{}", &readme[..start], &readme[end..]);
        std::fs::write(&path, written).unwrap();
        return;
    }
    panic!(
        "README.md's CLI-versions table is stale; run `EEVEE_WRITE_README=1 cargo test -p eevee \
         --test readme`. Want:\n{wanted}"
    );
}
