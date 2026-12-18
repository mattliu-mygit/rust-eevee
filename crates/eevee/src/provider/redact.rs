//! Reading a run's files in its environment without the CLI's login, so eevee gets them only
//! from the redaction step's output, never by `get`, and never sees the login.
//!
//! Ported from the experiment calls' in-environment redaction, with three differences on
//! purpose: the login file is a path relative to `/` like the files, and is opened as they are
//! (without following a link, and it must then be a plain file); every token-like quoted value in
//! a structured login (JSON or TOML) is replaced, not only `key = value` lines; and the script
//! reads no `HOME`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

/// The most the redaction reads of one file: 64 MiB.
pub(crate) const REDACT_LIMIT: usize = 64 * 1024 * 1024;

/// Reads files in an environment and prints them without the login the environment was given.
/// Run from `/` as `perl -e REDACT_SCRIPT -- <limit> <secret> <login file> <n> <trees> <files>`:
/// `<limit>` is the most it reads of one file, and of one tree ([`REDACT_LIMIT`]), `<secret>`
/// names the variable holding the login (the provider's secret, which eevee's own steps get),
/// `<login file>` is where the login was written, relative to `/` (empty for none), read now in
/// case the CLI refreshed it, `<n>` is how many trees follow, and each tree and file is a path
/// relative to `/`.
///
/// What it replaces, with `[redacted]`, longest first, as written, as a JSON string escapes it,
/// and each of those with `/` escaped as `\/`: each login's whole text; the value of each of its
/// `key = value` lines whose key names a key, token, secret, or password; and each quoted string
/// value in it (not a JSON key) that looks like a token: only letters, digits, and `._~+/=-`.
/// Each at least 8 characters.
///
/// Each file, the login file included, is opened once without following a link and must then be
/// a plain file; its contents are read once, up to the limit, and redacted in memory, so nothing
/// that writes the file afterwards, such as a child the CLI left running, changes what eevee
/// gets. It prints one line per file, in order: `missing`, or `file <base64 of the redacted
/// contents>`, all at the end. Anything else at a path, such as a link, a folder, or a file it
/// can't read, makes it exit 1 having printed nothing; a file over the limit makes it exit 2
/// having printed only `too-large <size> <path>`. The values reach it only through its
/// environment and the login file; it never prints one, and writes nothing to stderr.
///
/// A tree, such as a CLI's session folder, is read whole and never redacted, since replacing a
/// value would break it (a session database, a session file's offsets): after the files'
/// lines, each tree prints `tree <count>` and then a line per folder (`folder <base64 of its
/// path>`) and file (`entry <base64 of its path> <base64 of its contents>`) in it, the tree's
/// own path first, folders before what they hold, names in byte order; a missing tree prints
/// `tree 0`. Each path is the one it read, relative to `/`. Every file is opened as above, once;
/// a link or anything but a plain file or folder in a tree makes it exit 1, trees whose files
/// together pass the limit make it exit 2 having printed only `too-large <size> <tree>`, the
/// tree it was reading, and
/// any value it would replace, in a path or a file of a tree, makes it exit 3 having printed
/// nothing: a tree comes back whole without the login, or not at all.
pub(crate) const REDACT_SCRIPT: &str = r#"use strict;
use Fcntl qw(O_RDONLY O_NOFOLLOW O_NONBLOCK);
use Errno qw(ENOENT);
my ($limit, $name, $login, $count, @files) = @ARGV;
my @trees = splice(@files, 0, $count);
sub slurp {
  my ($path) = @_;
  my $in;
  if (!sysopen($in, $path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)) {
    exit 1 unless $! == ENOENT;
    return undef;
  }
  exit 1 unless -f $in;
  binmode $in;
  my $content = "";
  while (1) {
    my $read = read($in, $content, $limit + 1 - length($content), length($content));
    exit 1 unless defined $read;
    last if $read == 0 || length($content) > $limit;
  }
  if (length($content) > $limit) {
    my $size = -s $in;
    $size = length($content) if !defined $size || $size < length($content);
    binmode STDOUT;
    print "too-large $size $path\n";
    exit 2;
  }
  close $in;
  return $content;
}
my @texts = grep { defined && length } ($ENV{$name});
if (length $login) {
  my $text = slurp($login);
  push @texts, $text if defined $text && length $text;
}
my %found;
for my $text (@texts) {
  (my $whole = $text) =~ s/^\s+|\s+$//g;
  $found{$whole} = 1 if length($whole) >= 8;
  for my $line (split /\n/, $text) {
    my ($key, $value) = split /=/, $line, 2;
    next unless defined $value && lc($key) =~ /key|token|secret|password/;
    $value =~ s/^\s+|\s+$//g;
    $value =~ s/^["']+|["']+$//g;
    $found{$value} = 1 if length($value) >= 8;
  }
  while ($text =~ /"((?:[^"\\]|\\.)*)"(\s*:)?|'([^'\n]*)'/g) {
    next if defined $2;
    my $value = defined $1 ? $1 : $3;
    $value =~ s{\\/}{/}g if defined $1;
    $found{$value} = 1 if length($value) >= 8 && $value =~ m{\A[A-Za-z0-9._~+/=-]+\z};
  }
}
my @secrets;
for my $secret (keys %found) {
  push @secrets, $secret;
  (my $json = $secret) =~ s/(["\\])/\\$1/g;
  $json =~ s/\n/\\n/g; $json =~ s/\r/\\r/g; $json =~ s/\t/\\t/g;
  $json =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
  push @secrets, $json;
  for my $form ($secret, $json) {
    (my $slashed = $form) =~ s{/}{\\/}g;
    push @secrets, $slashed if $slashed ne $form;
  }
}
@secrets = sort { length($b) <=> length($a) } @secrets;
sub base64 {
  my $encoded = pack("u", $_[0]);
  $encoded =~ s/^.//mg;
  $encoded =~ tr/\n//d;
  $encoded =~ tr|` -_|AA-Za-z0-9+/|;
  my $padding = (3 - length($_[0]) % 3) % 3;
  $encoded =~ s/.{$padding}$/"=" x $padding/e if $padding;
  return $encoded;
}
sub walk {
  my ($path, $tree, $entries, $total) = @_;
  if (!lstat $path) {
    exit 1 unless $! == ENOENT;
    return;
  }
  exit 1 if -l _;
  for my $secret (@secrets) { exit 3 if index($path, $secret) >= 0; }
  if (-d _) {
    push @$entries, "folder " . base64($path) . "\n";
    opendir(my $dir, $path) or exit 1;
    my @names = sort grep { $_ ne '.' && $_ ne '..' } readdir $dir;
    closedir $dir;
    walk("$path/$_", $tree, $entries, $total) for @names;
    return;
  }
  exit 1 unless -f _;
  my $content = slurp($path);
  return unless defined $content;
  $$total += length $content;
  if ($$total > $limit) {
    binmode STDOUT;
    print "too-large $$total $tree\n";
    exit 2;
  }
  for my $secret (@secrets) { exit 3 if index($content, $secret) >= 0; }
  push @$entries, "entry " . base64($path) . " " . base64($content) . "\n";
}
my $out = "";
for my $file (@files) {
  my $content = slurp($file);
  if (!defined $content) {
    $out .= "missing\n";
    next;
  }
  for my $secret (@secrets) { $content =~ s/\Q$secret\E/[redacted]/g; }
  $out .= "file " . base64($content) . "\n";
}
my $total = 0;
for my $tree (@trees) {
  my @entries;
  walk($tree, $tree, \@entries, \$total);
  $out .= "tree " . scalar(@entries) . "\n" . join("", @entries);
}
binmode STDOUT;
print $out;
"#;

/// The command line that runs [`REDACT_SCRIPT`] from `/` on `trees` and `files`, for the login
/// in the secret `secret`, also written at `login_file`; every path is absolute in the
/// environment and given relative to `/`, so a provider that runs commands outside the
/// environment's own `/` (the fake) still reads the environment's files.
pub(crate) fn redact_command(
    secret: &str,
    login_file: &str,
    trees: &[&str],
    files: &[&str],
) -> Vec<String> {
    let limit = REDACT_LIMIT.to_string();
    let mut command: Vec<String> = ["perl", "-e", REDACT_SCRIPT, "--", &limit, secret]
        .into_iter()
        .map(String::from)
        .collect();
    command.push(login_file.trim_start_matches('/').to_string());
    command.push(trees.len().to_string());
    command
        .extend((trees.iter().chain(files)).map(|path| path.trim_start_matches('/').to_string()));
    command
}

/// A folder or a file of a tree [`REDACT_SCRIPT`] read: its path relative to `/`, as the
/// environment's bytes, which need not be UTF-8, and a file's contents, as read (`None` for a
/// folder).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TreeEntry {
    pub path: Vec<u8>,
    pub contents: Option<Vec<u8>>,
}

/// What the redaction read: each file's redacted contents, or `None` when it was missing, and
/// each tree's folders and files, whole.
pub(crate) type Redacted = (Vec<Option<Vec<u8>>>, Vec<Vec<TreeEntry>>);

/// What [`REDACT_SCRIPT`] printed for `count` files and `trees` trees: each file's redacted
/// contents, or `None` when it was missing, and each tree's entries.
pub(crate) fn redacted(stdout: &[u8], count: usize, trees: usize) -> Result<Redacted, String> {
    let unexpected = || "the redaction printed something unexpected".to_string();
    let decode = |text: &str| BASE64.decode(text).map_err(|_| unexpected());
    let stdout = std::str::from_utf8(stdout).map_err(|_| unexpected())?;
    let mut lines = stdout.lines();
    let mut files = Vec::new();
    for line in lines.by_ref().take(count) {
        files.push(match line {
            "missing" => None,
            _ => Some(decode(line.strip_prefix("file ").ok_or_else(unexpected)?)?),
        });
    }
    if files.len() != count {
        return Err(format!(
            "the redaction reported {} of {count} files",
            files.len()
        ));
    }
    let mut read = Vec::new();
    for _ in 0..trees {
        let size: usize = (lines.next())
            .and_then(|line| line.strip_prefix("tree "))
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| format!("the redaction reported {} of {trees} trees", read.len()))?;
        let mut entries = Vec::new();
        for line in lines.by_ref().take(size) {
            let entry = match line.split(' ').collect::<Vec<_>>()[..] {
                ["folder", path] => (path, None),
                ["entry", path, contents] => (path, Some(decode(contents)?)),
                _ => return Err(unexpected()),
            };
            entries.push(TreeEntry {
                path: decode(entry.0)?,
                contents: entry.1,
            });
        }
        if entries.len() != size {
            return Err(unexpected());
        }
        read.push(entries);
    }
    match lines.next() {
        None => Ok((files, read)),
        Some(_) => Err(unexpected()),
    }
}

/// What [`REDACT_SCRIPT`] printed for `count` files and no tree.
#[cfg(test)]
fn redacted_files(stdout: &[u8], count: usize) -> Result<Vec<Option<Vec<u8>>>, String> {
    redacted(stdout, count, 0).map(|(files, _)| files)
}

/// The size and path, relative to `/`, of the file over [`REDACT_LIMIT`] that [`REDACT_SCRIPT`]
/// named when it exited 2.
pub(crate) fn too_large(stdout: &[u8]) -> Option<(u64, String)> {
    let line = std::str::from_utf8(stdout).ok()?.strip_suffix('\n')?;
    let (size, path) = line.strip_prefix("too-large ")?.split_once(' ')?;
    Some((size.parse().ok()?, path.to_string()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;

    /// Runs the script in `root` with the secret `CRED` set to `secret`.
    fn redact(root: &Path, secret: &str, login: &str, files: &[&str]) -> (i32, Vec<u8>) {
        redact_trees(root, secret, login, &[], files)
    }

    /// [`redact`] with `trees`.
    fn redact_trees(
        root: &Path,
        secret: &str,
        login: &str,
        trees: &[&str],
        files: &[&str],
    ) -> (i32, Vec<u8>) {
        let command = redact_command("CRED", login, trees, files);
        let output = Command::new(&command[0])
            .args(&command[1..])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CRED", secret)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.stderr.is_empty(), "{output:?}");
        (output.status.code().unwrap(), output.stdout)
    }

    fn folder(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("eevee-redact-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn every_secret_and_token_in_a_structured_login_is_replaced() {
        let root = folder("structured");
        let json = r#"{"OPENAI_API_KEY": null, "tokens": {"access_token": "acc.ess-Tok_en+1/2=", "account_id": "acct-1234-5678"}, "auth_mode": "chatgpt", "last_refresh": "2026-12-01T00:00:00Z"}"#;
        // The login file, refreshed since: another token, and a JSON-escaped slash.
        std::fs::write(
            root.join("auth.json"),
            r#"{"tokens": {"access_token": "refreshed-token\/9"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("out.txt"),
            format!(
                "whole {json}\nescaped {}\nparts acc.ess-Tok_en+1/2= acct-1234-5678 \
                 refreshed-token/9\nslashes {}\nkept access_token tokens chatgpt \
                 2026-12-01T00:00:00Z\n",
                serde_json::to_string(json).unwrap(),
                r"acc.ess-Tok_en+1\/2= refreshed-token\/9",
            ),
        )
        .unwrap();
        let (code, stdout) = redact(&root, json, "/auth.json", &["/out.txt", "/none.txt"]);
        assert_eq!(code, 0);
        let files = redacted_files(&stdout, 2).unwrap();
        assert_eq!(files[1], None);
        assert_eq!(
            String::from_utf8(files[0].clone().unwrap()).unwrap(),
            "whole [redacted]\nescaped \"[redacted]\"\nparts [redacted] [redacted] \
             [redacted]\nslashes [redacted] [redacted]\nkept access_token tokens chatgpt \
             2026-12-01T00:00:00Z\n"
        );

        // TOML: a key line's value, and a quoted token-like value under any key.
        let toml = "devin_api_key = \"toml-key-value-1\"\nother = 'literal-token-22'\n\
                    url = \"https://example.com/x\"\n";
        std::fs::write(
            root.join("out.txt"),
            "toml-key-value-1 literal-token-22 https://example.com/x",
        )
        .unwrap();
        let (code, stdout) = redact(&root, toml, "", &["out.txt"]);
        assert_eq!(code, 0);
        let files = redacted_files(&stdout, 1).unwrap();
        assert_eq!(
            files[0].as_deref(),
            Some(&b"[redacted] [redacted] https://example.com/x"[..])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_over_the_limit_fails_naming_it_and_its_size() {
        let root = folder("too-large");
        std::fs::write(root.join("small.txt"), "small").unwrap();
        let big = std::fs::File::create(root.join("big.txt")).unwrap();
        big.set_len(REDACT_LIMIT as u64 + 1).unwrap();
        let (code, stdout) = redact(&root, "secret-login-value", "", &["small.txt", "big.txt"]);
        assert_eq!(code, 2);
        assert_eq!(
            String::from_utf8(stdout.clone()).unwrap(),
            format!("too-large {} big.txt\n", REDACT_LIMIT + 1)
        );
        assert_eq!(
            too_large(&stdout),
            Some((REDACT_LIMIT as u64 + 1, "big.txt".to_string()))
        );
        // At the limit it is read.
        big.set_len(REDACT_LIMIT as u64).unwrap();
        let (code, stdout) = redact(&root, "secret-login-value", "", &["big.txt"]);
        assert_eq!(code, 0);
        let files = redacted_files(&stdout, 1).unwrap();
        assert_eq!(files[0].as_ref().unwrap().len(), REDACT_LIMIT);
        // So is a login file.
        let (code, stdout) = redact(&root, "secret-login-value", "small.txt", &["small.txt"]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stdout));
        big.set_len(REDACT_LIMIT as u64 + 1).unwrap();
        let (code, stdout) = redact(&root, "secret-login-value", "big.txt", &["small.txt"]);
        assert_eq!(code, 2);
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            format!("too-large {} big.txt\n", REDACT_LIMIT + 1)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_or_folder_fails_and_prints_nothing() {
        let root = folder("not-files");
        std::fs::write(root.join("login"), "secret-login-value").unwrap();
        std::os::unix::fs::symlink(root.join("login"), root.join("link")).unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        for (login, file) in [("", "link"), ("", "dir"), ("link", "login")] {
            let (code, stdout) = redact(&root, "secret-login-value", login, &[file]);
            assert_eq!(code, 1, "{login} {file}");
            assert!(stdout.is_empty(), "{login} {file}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_key_lines_value_that_isnt_token_like_is_replaced() {
        // The quoted-value scan skips this value (it holds `:` and `@`); only the key-line rule
        // catches it.
        let root = folder("key-line");
        let toml = "devin_api_key = \"user@host:tok3n-value\"\nother = 1\n";
        std::fs::write(root.join("out.txt"), "leak user@host:tok3n-value end").unwrap();
        let (code, stdout) = redact(&root, toml, "", &["out.txt"]);
        assert_eq!(code, 0);
        let files = redacted_files(&stdout, 1).unwrap();
        assert_eq!(files[0].as_deref(), Some(&b"leak [redacted] end"[..]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tree_comes_back_whole_or_not_at_all() {
        let root = folder("trees");
        std::fs::create_dir_all(root.join("sessions/a")).unwrap();
        std::fs::write(
            root.join("sessions/a/one.jsonl"),
            "token-like-looking-x but kept\n",
        )
        .unwrap();
        std::fs::write(root.join("sessions/b.db"), [0u8, 1, 2]).unwrap();
        std::fs::write(root.join("out.txt"), "secret-login-value").unwrap();
        let secret = "secret-login-value";
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions", "none"], &["out.txt"]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stdout));
        let (files, trees) = redacted(&stdout, 1, 2).unwrap();
        assert_eq!(files[0].as_deref(), Some(&b"[redacted]"[..]));
        let entry = |path: &str, contents: Option<&[u8]>| TreeEntry {
            path: path.as_bytes().to_vec(),
            contents: contents.map(<[u8]>::to_vec),
        };
        assert_eq!(
            trees,
            [
                vec![
                    entry("sessions", None),
                    entry("sessions/a", None),
                    entry(
                        "sessions/a/one.jsonl",
                        Some(b"token-like-looking-x but kept\n")
                    ),
                    entry("sessions/b.db", Some(&[0, 1, 2])),
                ],
                vec![],
            ]
        );

        // The login's value, in a file or a name, fails it, printing nothing.
        std::fs::write(root.join("sessions/a/two.jsonl"), format!("x {secret} y")).unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (3, &b""[..]));
        std::fs::remove_file(root.join("sessions/a/two.jsonl")).unwrap();
        std::fs::write(root.join(format!("sessions/{secret}")), "x").unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (3, &b""[..]));
        std::fs::remove_file(root.join(format!("sessions/{secret}"))).unwrap();

        // So does a link, or files over the limit together.
        std::os::unix::fs::symlink(root.join("out.txt"), root.join("sessions/link")).unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (1, &b""[..]));
        std::fs::remove_file(root.join("sessions/link")).unwrap();
        let big = std::fs::File::create(root.join("sessions/big")).unwrap();
        big.set_len(REDACT_LIMIT as u64 - 10).unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!(code, 2);
        assert_eq!(
            too_large(&stdout),
            Some((REDACT_LIMIT as u64 + 23, "sessions".into()))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tree_path_need_not_be_utf8() {
        let path = b"tmp/home/.claude/projects/caf\xe9.jsonl";
        let stdout = format!(
            "tree 1\nentry {} {}\n",
            BASE64.encode(path),
            BASE64.encode("x")
        );
        let (_, trees) = redacted(stdout.as_bytes(), 0, 1).unwrap();
        assert_eq!(trees[0][0].path, path);
    }
}
