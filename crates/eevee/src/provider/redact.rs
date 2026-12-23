//! Reading a run's files in its environment without the CLI's login, so eevee gets them only
//! from the redaction step's output, never by `get`, and never sees the login.
//!
//! Ported from the experiment calls' in-environment redaction, with three differences on
//! purpose: the login file is a path relative to `/` like the files, and is opened as they are
//! (without following a link, and it must then be a plain file); every token-like quoted value in
//! a structured login (JSON or TOML) is replaced, not only `key = value` lines; and the script
//! reads no `HOME`.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::session::SESSION_LIMIT;

/// The most the redaction reads of one file: 64 MiB.
pub(crate) const REDACT_LIMIT: usize = 64 * 1024 * 1024;

/// The values the redaction replaces, as Perl that turns the logins' texts in `@texts` into
/// `@secrets`, longest first; [`REDACT_SCRIPT`] and [`REDACT_STREAM`] share it, so both replace
/// the same values.
macro_rules! secrets_perl {
    () => {
        r#"my %found;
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
"#
    };
}

/// Reads files in an environment and prints them without the login the environment was given.
/// Run from `/` as `perl -e REDACT_SCRIPT -- <form> <limit> <tree limit> <secret> <login file>
/// <n> <trees> <files>`: `<form>` is how it prints each path and contents ([`Form`]), `<limit>`
/// is the most it reads of one file ([`REDACT_LIMIT`]), `<tree
/// limit>` the most it reads of the trees together, and so of any file in them
/// ([`SESSION_LIMIT`]), `<secret>`
/// names the variable holding the login (the provider's secret, which eevee's own steps get),
/// then those holding the run's other secrets (`ProviderPlacement::secrets`), each after a
/// comma, whose values it replaces as the login's,
/// `<login file>` is where the login was written, relative to `/` (empty for none), read now in
/// case the CLI refreshed it, `<n>` is how many trees follow, and each tree and file is a path
/// relative to `/`.
///
/// What it replaces, with `[redacted]`, longest first, as written, as a JSON string escapes it,
/// and each of those with `/` escaped as `\/`: each login's whole text, and each other secret's; the value of each of its
/// `key = value` lines whose key names a key, token, secret, or password; and each quoted string
/// value in it (not a JSON key) that looks like a token: only letters, digits, and `._~+/=-`.
/// Each at least 8 characters.
///
/// Each file, the login file included, is opened once without following a link and must then be
/// a plain file; its contents are read once, up to the limit, and redacted in memory, so nothing
/// that writes the file afterwards, such as a child the CLI left running, changes what eevee
/// gets. It prints one line per file, in order: `missing`, or `file <the redacted contents>`,
/// all at the end; each path and contents is printed in its `<form>` ([`Form`]). Anything else at a path, such as a link, a folder, or a file it
/// can't read, makes it exit 1 having printed nothing; a file over the limit makes it exit 2
/// having printed only `too-large <size> <path>`. The values reach it only through its
/// environment and the login file; it never prints one, and writes nothing to stderr.
///
/// A tree, such as a CLI's session folder, is read whole and never redacted, since replacing a
/// value would break it (a session database, a session file's offsets): after the files'
/// lines, each tree prints `tree <count>` and then a line per folder (`folder <its path>`) and
/// file (`entry <its path> <its contents>`) in it, the tree's
/// own path first, folders before what they hold, names in byte order; a missing tree prints
/// `tree 0`. Each path is the one it read, relative to `/`. Every file is opened as above, once;
/// a link or anything but a plain file or folder in a tree makes it exit 1, a file in a tree
/// over the tree limit makes it exit 2 as a file over the limit does, trees whose files
/// together pass the tree limit make it exit 2 having printed only `too-large <size> <tree>`,
/// the tree it was reading, and
/// any value it would replace, in a path or a file of a tree, makes it exit 3 having printed
/// nothing: a tree comes back whole without the login, or not at all.
pub(crate) const REDACT_SCRIPT: &str = concat!(
    r#"use strict;
use Fcntl qw(O_RDONLY O_NOFOLLOW O_NONBLOCK);
use Errno qw(ENOENT);
my ($form, $limit, $tree_limit, $name, $login, $count, @files) = @ARGV;
my $raw = $form eq 'raw';
my @trees = splice(@files, 0, $count);
sub slurp {
  my ($path, $max) = @_;
  my $in;
  if (!sysopen($in, $path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)) {
    exit 1 unless $! == ENOENT;
    return undef;
  }
  exit 1 unless -f $in;
  binmode $in;
  my $content = "";
  while (1) {
    my $read = read($in, $content, $max + 1 - length($content), length($content));
    exit 1 unless defined $read;
    last if $read == 0 || length($content) > $max;
  }
  if (length($content) > $max) {
    my $size = -s $in;
    $size = length($content) if !defined $size || $size < length($content);
    binmode STDOUT;
    print "too-large $size $path\n";
    exit 2;
  }
  close $in;
  return $content;
}
my @texts = grep { defined && length } map { $ENV{$_} } split /,/, $name;
if (length $login) {
  my $text = slurp($login, $limit);
  push @texts, $text if defined $text && length $text;
}
"#,
    secrets_perl!(),
    r#"sub base64 {
  my $encoded = pack("u", $_[0]);
  $encoded =~ s/^.//mg;
  $encoded =~ tr/\n//d;
  $encoded =~ tr|` -_|AA-Za-z0-9+/|;
  my $padding = (3 - length($_[0]) % 3) % 3;
  $encoded =~ s/.{$padding}$/"=" x $padding/e if $padding;
  return $encoded;
}
sub record {
  my ($tag, @fields) = @_;
  return "$tag " . join(" ", map { base64($_) } @fields) . "\n" unless $raw;
  return "$tag " . join(" ", map { length } @fields) . "\n" . join("", @fields);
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
    push @$entries, record("folder", $path);
    opendir(my $dir, $path) or exit 1;
    my @names = sort grep { $_ ne '.' && $_ ne '..' } readdir $dir;
    closedir $dir;
    walk("$path/$_", $tree, $entries, $total) for @names;
    return;
  }
  exit 1 unless -f _;
  my $content = slurp($path, $tree_limit);
  return unless defined $content;
  $$total += length $content;
  if ($$total > $tree_limit) {
    binmode STDOUT;
    print "too-large $$total $tree\n";
    exit 2;
  }
  for my $secret (@secrets) { exit 3 if index($content, $secret) >= 0; }
  push @$entries, record("entry", $path, $content);
}
my $out = "";
for my $file (@files) {
  my $content = slurp($file, $limit);
  if (!defined $content) {
    $out .= "missing\n";
    next;
  }
  for my $secret (@secrets) { $content =~ s/\Q$secret\E/[redacted]/g; }
  $out .= record("file", $content);
}
my $total = 0;
my @out = ($out);
for my $tree (@trees) {
  my @entries;
  walk($tree, $tree, \@entries, \$total);
  push @out, "tree " . scalar(@entries) . "\n", @entries;
}
binmode STDOUT;
print @out;
"#
);

/// How [`REDACT_SCRIPT`] prints each path and contents after its line's tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    /// Each in base64 on the line, the fields split by a space: output that goes back as one
    /// command's, which a provider may carry as text ([`redact_command`]'s callers).
    Base64,
    /// Each one's length in bytes on the line, the fields split by a space, and then the bytes
    /// themselves after the line's newline, in order: output that goes into a file there, which
    /// eevee compresses and brings back in chunks ([`super::staged`]).
    Raw,
}

impl Form {
    fn arg(self) -> &'static str {
        match self {
            Form::Base64 => "base64",
            Form::Raw => "raw",
        }
    }
}

/// The command line that runs [`REDACT_SCRIPT`] from `/` on `trees` and `files`, printing in
/// `form`, for the login
/// in the secret `secret` (then the run's other secrets, each after a comma), also written at
/// `login_file`; every path is absolute in the
/// environment and given relative to `/`, so a provider that runs commands outside the
/// environment's own `/` (the fake) still reads the environment's files.
pub(crate) fn redact_command(
    form: Form,
    secret: &str,
    login_file: &str,
    trees: &[&str],
    files: &[&str],
) -> Vec<String> {
    redact_within(
        form,
        REDACT_LIMIT,
        SESSION_LIMIT,
        secret,
        login_file,
        trees,
        files,
    )
}

/// [`redact_command`] reading at most `limit` of a file and `tree_limit` of the trees.
fn redact_within(
    form: Form,
    limit: usize,
    tree_limit: u64,
    secret: &str,
    login_file: &str,
    trees: &[&str],
    files: &[&str],
) -> Vec<String> {
    let (limit, tree_limit) = (limit.to_string(), tree_limit.to_string());
    let mut command: Vec<String> = [
        "perl",
        "-e",
        REDACT_SCRIPT,
        "--",
        form.arg(),
        &limit,
        &tree_limit,
        secret,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    command.push(login_file.trim_start_matches('/').to_string());
    command.push(trees.len().to_string());
    command
        .extend((trees.iter().chain(files)).map(|path| path.trim_start_matches('/').to_string()));
    command
}

/// The longest line [`REDACT_STREAM`] passes on: 16 MiB, without its newline.
pub(crate) const STREAM_LINE_CAP: usize = 16 * 1024 * 1024;

/// What [`REDACT_STREAM`] prints, as a line of its own, when a line passes
/// [`STREAM_LINE_CAP`], before it exits having printed nothing of that line.
pub(crate) const STREAM_OVER_CAP: &str = "eevee-redact-stream: over-cap";
/// What [`REDACT_STREAM`] prints, as a line of its own, when it can't go on, such as when the
/// login file became a link, before it exits.
pub(crate) const STREAM_FAILED: &str = "eevee-redact-stream: failed";

/// Passes a stream through, a line at a time, with the login the environment was given
/// replaced, for an agent whose output streams back while it runs (a session's). Run as
/// `perl -e REDACT_STREAM -- <cap> <secret> <login file>`, from `/`, the arguments as
/// [`REDACT_SCRIPT`]'s, `<cap>` being [`STREAM_LINE_CAP`]: it replaces the same values,
/// longest first, with `[redacted]` (`secrets_perl!`), from the secrets' variables and the login
/// file, which it reads again before each line, so a login the CLI refreshes is replaced too;
/// values it learned stay replaced. It reads the file as [`REDACT_SCRIPT`] does, once per look,
/// without following a link; a missing file adds nothing.
///
/// Each line goes out, redacted, as soon as its newline comes, and a last line without one at
/// the end. A value inside a JSON string becomes `[redacted]` there, which keeps the string
/// valid; when replacing the values as text would leave a line that was JSON no longer JSON (a
/// value that was a number, or one that started inside an escape), the line is decoded and
/// each string, key, and number holding a value is replaced in it instead, the number by the
/// string `[redacted]`, and the line encoded again, with `JSON::PP` (core Perl; without it,
/// the text replacement stands). A line longer than `<cap>` is never printed: it prints
/// [`STREAM_OVER_CAP`] and exits 1. A login file that isn't a plain file, one over `<cap>`, or
/// a read that fails prints [`STREAM_FAILED`] and exits 1. It prints nothing else of its own.
///
/// What it misses, beyond [`REDACT_SCRIPT`]'s limits: a value split across two lines.
pub(crate) const REDACT_STREAM: &str = concat!(
    r#"use strict;
use Fcntl qw(O_RDONLY O_NOFOLLOW O_NONBLOCK);
use Errno qw(ENOENT EINTR);
my ($cap, $name, $login) = @ARGV;
binmode STDIN;
binmode STDOUT;
sub fail {
  syswrite(STDOUT, "eevee-redact-stream: $_[0]\n");
  exit 1;
}
my (%known, @all, $last);
sub learn {
  my @texts = grep { defined && length } @_;
"#,
    secrets_perl!(),
    r#"  $known{$_} = 1 for @secrets;
  @all = sort { length($b) <=> length($a) } keys %known;
}
sub reread {
  return unless length $login;
  my $in;
  if (!sysopen($in, $login, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)) {
    fail('failed') unless $! == ENOENT;
    return;
  }
  fail('failed') unless -f $in;
  binmode $in;
  my $content = "";
  while (1) {
    my $read = read($in, $content, $cap + 1 - length($content), length($content));
    fail('failed') unless defined $read;
    last if $read == 0 || length($content) > $cap;
  }
  close $in;
  fail('failed') if length($content) > $cap;
  return if defined $last && $content eq $last;
  $last = $content;
  learn($content);
}
sub scrub {
  my ($text) = @_;
  for my $secret (@all) { $text =~ s/\Q$secret\E/[redacted]/g; }
  return $text;
}
my $json = eval { require JSON::PP; JSON::PP->new->utf8->allow_nonref };
# A decoded string holds characters and the values are bytes, so it is scrubbed as UTF-8.
sub scrub_text {
  my ($text) = @_;
  my $bytes = $text;
  utf8::encode($bytes);
  my $out = scrub($bytes);
  return $text if $out eq $bytes;
  utf8::decode($out);
  return $out;
}
sub tree {
  my ($value) = @_;
  if (ref $value eq 'HASH') {
    my %out;
    $out{scrub_text($_)} = tree($value->{$_}) for keys %$value;
    return \%out;
  }
  return [map { tree($_) } @$value] if ref $value eq 'ARRAY';
  return $value if !defined $value || ref $value;
  my $text = scrub_text("$value");
  return $text eq "$value" ? $value : $text;
}
sub parses {
  my ($text) = @_;
  return eval { $json->decode($text); 1 };
}
sub put {
  my ($line) = @_;
  reread();
  my $out = scrub($line);
  if ($json && $out ne $line) {
    my ($body, $end) = $line =~ /\A(.*?)(\r?\n?)\z/s;
    my ($outbody) = $out =~ /\A(.*?)\r?\n?\z/s;
    my $value;
    if (!parses($outbody) && eval { $value = $json->decode($body); 1 }) {
      $out = $json->encode(tree($value)) . $end;
    }
  }
  $line = $out;
  my $at = 0;
  while ($at < length $line) {
    my $wrote = syswrite(STDOUT, $line, length($line) - $at, $at);
    if (!defined $wrote) { next if $! == EINTR; exit 1; }
    $at += $wrote;
  }
}
learn(map { $ENV{$_} } split /,/, $name);
reread();
my $buffer = "";
my $from = 0;
while (1) {
  my $read = sysread(STDIN, $buffer, 65536, length $buffer);
  if (!defined $read) { next if $! == EINTR; fail('failed'); }
  last if $read == 0;
  while ((my $at = index($buffer, "\n", $from)) >= 0) {
    fail('over-cap') if $at > $cap;
    put(substr($buffer, 0, $at + 1, ""));
    $from = 0;
  }
  $from = length $buffer;
  fail('over-cap') if $from > $cap;
}
put($buffer) if length $buffer;
exit 0;
"#
);

/// Runs a session's agent, `$9` on, in the folder `$5`, as the user `$7` through the switch
/// `$8` ([`super::user::AS_AGENT`]), run by the `perl` the `PATH` names, found from `/` before
/// the `cd`, as the setup's check finds it (an absolute path, else exit 125), so a relative folder
/// of the `PATH` can't find another in the workdir, its stdout and stderr each through [`REDACT_STREAM`] (`$6`)
/// to the command's own, from `/`, where it starts: `$1` names the login's variable, which the
/// agent runs without when `$2` is `1` (a CLI whose login is a file), then the variables of the
/// run's other secrets, which the agent keeps, each after a comma; the redactors read them all.
/// `$3` is the login file relative to `/` (empty for none), and `$4` the line cap. The agent
/// reads the command's stdin; the redactors have the variables and stay this command's user,
/// root, which the agent's user can't reach; the agent's subshell has no login variable.
pub(crate) const STREAM: &str = include_str!("scripts/stream.sh");

/// The command that runs `agent` in the folder `start` with its output through
/// [`REDACT_STREAM`] ([`STREAM`]), for the login in the secret `secret` (then the run's other
/// secrets, each after a comma), also written at `login_file`, the agent without the secret's variable when `unset` and as its own user
/// ([`super::user::AGENT_ID`]); paths absolute in the environment, given relative to `/`.
pub(crate) fn stream_command(
    secret: &str,
    unset: bool,
    login_file: &str,
    start: &str,
    agent: &[String],
) -> Vec<String> {
    let mut command: Vec<String> = ["sh", "-c", STREAM, "sh", secret]
        .into_iter()
        .map(String::from)
        .collect();
    command.extend([
        if unset { "1" } else { "0" }.to_string(),
        login_file.trim_start_matches('/').to_string(),
        STREAM_LINE_CAP.to_string(),
        start.trim_start_matches('/').to_string(),
        REDACT_STREAM.to_string(),
        super::user::AGENT_ID.to_string(),
        super::user::AS_AGENT.to_string(),
    ]);
    command.extend(agent.iter().cloned());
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

/// What [`REDACT_SCRIPT`] printed in `form` for `count` files and `trees` trees: each file's
/// redacted contents, or `None` when it was missing, and each tree's entries.
pub(crate) fn redacted(
    form: Form,
    stdout: &[u8],
    count: usize,
    trees: usize,
) -> Result<Redacted, String> {
    let unexpected = || "the redaction printed something unexpected".to_string();
    let mut printed = Printed { form, rest: stdout };
    let mut files = Vec::new();
    for _ in 0..count {
        files.push(match printed.record()? {
            Some(("missing", fields)) if fields.is_empty() => None,
            Some(("file", mut fields)) if fields.len() == 1 => fields.pop(),
            Some(_) => return Err(unexpected()),
            None => break,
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
        let size: usize = (printed.line())
            .and_then(|line| line.strip_prefix("tree "))
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| format!("the redaction reported {} of {trees} trees", read.len()))?;
        let mut entries = Vec::new();
        for _ in 0..size {
            let entry = match printed.record()? {
                Some(("folder", mut fields)) if fields.len() == 1 => TreeEntry {
                    path: fields.remove(0),
                    contents: None,
                },
                Some(("entry", mut fields)) if fields.len() == 2 => TreeEntry {
                    contents: fields.pop(),
                    path: fields.remove(0),
                },
                _ => return Err(unexpected()),
            };
            entries.push(entry);
        }
        read.push(entries);
    }
    match printed.rest.is_empty() {
        true => Ok((files, read)),
        false => Err(unexpected()),
    }
}

/// A line's tag and its fields, decoded.
type Record<'a> = (&'a str, Vec<Vec<u8>>);

/// What [`REDACT_SCRIPT`] printed, read from the start: `rest` is what is left.
struct Printed<'a> {
    form: Form,
    rest: &'a [u8],
}

impl<'a> Printed<'a> {
    /// The next line, without its newline; `None` at the end or for a line that isn't UTF-8.
    fn line(&mut self) -> Option<&'a str> {
        if self.rest.is_empty() {
            return None;
        }
        let end = (self.rest.iter().position(|b| *b == b'\n')).unwrap_or(self.rest.len());
        let line = &self.rest[..end];
        self.rest = self.rest.get(end + 1..).unwrap_or_default();
        std::str::from_utf8(line).ok()
    }

    /// The next line's tag and fields, each a path or contents, decoded; `None` at the end.
    fn record(&mut self) -> Result<Option<Record<'a>>, String> {
        let unexpected = || "the redaction printed something unexpected".to_string();
        if self.rest.is_empty() {
            return Ok(None);
        }
        let line = self.line().ok_or_else(unexpected)?;
        let mut words = line.split(' ');
        let tag = words.next().unwrap_or_default();
        let mut fields = Vec::new();
        for word in words {
            fields.push(match self.form {
                Form::Base64 => BASE64.decode(word).map_err(|_| unexpected())?,
                Form::Raw => {
                    let size: usize = word.parse().map_err(|_| unexpected())?;
                    let (field, rest) =
                        (self.rest.split_at_checked(size)).ok_or_else(unexpected)?;
                    self.rest = rest;
                    field.to_vec()
                }
            });
        }
        Ok(Some((tag, fields)))
    }
}

/// What [`REDACT_SCRIPT`] printed for `count` files and no tree.
#[cfg(test)]
fn redacted_files(stdout: &[u8], count: usize) -> Result<Vec<Option<Vec<u8>>>, String> {
    redacted(Form::Base64, stdout, count, 0).map(|(files, _)| files)
}

/// The size and path, relative to `/`, of the file over [`REDACT_LIMIT`] that [`REDACT_SCRIPT`]
/// named when it exited 2.
pub(crate) fn too_large(stdout: &[u8]) -> Option<(u64, String)> {
    let line = std::str::from_utf8(stdout).ok()?.strip_suffix('\n')?;
    let (size, path) = line.strip_prefix("too-large ")?.split_once(' ')?;
    Some((size.parse().ok()?, path.to_string()))
}

/// Why the redaction of `files` and `trees` (relative to `/`, as [`redact_command`] got them)
/// for the CLI `name` exited `code`, not 0, having printed `stdout` in `form`, as the run's
/// message: what failed, never what a file held. A save's code 125 is its staging step's
/// ([`super::staged::stage_failed`]).
pub(crate) fn failed(
    name: &str,
    code: i32,
    stdout: &[u8],
    form: Form,
    files: &[&str],
    trees: &[&str],
) -> String {
    let unread = |why: String| format!("{name}'s output couldn't be read without its login: {why}");
    let large = too_large(stdout);
    match code {
        3 if !trees.is_empty() => format!(
            "{name}'s session holds its login, or a value of it the redaction would replace, so \
             eevee keeps no archive of it: a session can't be redacted without breaking it"
        ),
        2 if large.as_ref().is_some_and(|(_, path)| {
            (trees.iter()).any(|tree| Path::new(path).starts_with(tree.trim_start_matches('/')))
        }) =>
        {
            let (size, path) = large.expect("matched above");
            format!(
                "{name}'s session at /{path} holds {size} bytes, over the {SESSION_LIMIT} bytes \
                 (256 MiB) its archive may hold"
            )
        }
        2 => unread(match large {
            Some((size, path)) => format!(
                "/{path} is {size} bytes, over the {REDACT_LIMIT} bytes (64 MiB) the redaction \
                 reads of one file"
            ),
            None => "the redaction printed something unexpected".into(),
        }),
        1 if !trees.is_empty() => {
            let paths: Vec<String> = (trees.iter())
                .map(|tree| format!("/{}", tree.trim_start_matches('/')))
                .collect();
            unread(format!(
                "the redaction exited 1; each of {} must be a plain file or missing, and \
                 {name}'s session at {} hold only folders and plain files, no link",
                files.join(", "),
                paths.join(", ")
            ))
        }
        code if form == Form::Raw
            && let Some(why) = super::staged::stage_failed(code) =>
        {
            unread(why.into())
        }
        code => unread(format!(
            "the redaction exited {code}; each of {} must be a plain file or missing",
            files.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;
    use eevee_os::spawn::Spawn;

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
        redact_in(Form::Base64, root, secret, login, trees, files)
    }

    /// [`redact_trees`] printing in `form`.
    fn redact_in(
        form: Form,
        root: &Path,
        secret: &str,
        login: &str,
        trees: &[&str],
        files: &[&str],
    ) -> (i32, Vec<u8>) {
        let command = redact_command(form, "CRED", login, trees, files);
        let output = Command::new(&command[0])
            .args(&command[1..])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CRED", secret)
            .current_dir(root)
            .output_locked()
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
        let entry = |path: &str, contents: Option<&[u8]>| TreeEntry {
            path: path.as_bytes().to_vec(),
            contents: contents.map(<[u8]>::to_vec),
        };
        // Either form reads the same, the raw one with each contents after its line.
        for form in [Form::Base64, Form::Raw] {
            let (code, stdout) =
                redact_in(form, &root, secret, "", &["sessions", "none"], &["out.txt"]);
            assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stdout));
            if form == Form::Raw {
                assert!(
                    (stdout.windows(16)).any(|w| w == b"sessions/b.db\0\x01\x02"),
                    "the raw form prints b.db's bytes as they are"
                );
            }
            let (files, trees) = redacted(form, &stdout, 1, 2).unwrap();
            assert_eq!(files[0].as_deref(), Some(&b"[redacted]"[..]));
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
            // A raw record cut short, or followed by anything, isn't read.
            if form == Form::Raw {
                let cut = stdout.len() - b"tree 0\n".len() - 1;
                assert!(redacted(form, &stdout[..cut], 1, 2).is_err());
                assert!(redacted(form, &[&stdout[..], b"x"].concat(), 1, 2).is_err());
            }
        }

        // The login's value, in a file or a name, fails it, printing nothing.
        std::fs::write(root.join("sessions/a/two.jsonl"), format!("x {secret} y")).unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (3, &b""[..]));
        std::fs::remove_file(root.join("sessions/a/two.jsonl")).unwrap();
        std::fs::write(root.join(format!("sessions/{secret}")), "x").unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (3, &b""[..]));
        std::fs::remove_file(root.join(format!("sessions/{secret}"))).unwrap();

        // So does a link.
        std::os::unix::fs::symlink(root.join("out.txt"), root.join("sessions/link")).unwrap();
        let (code, stdout) = redact_trees(&root, secret, "", &["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (1, &b""[..]));
        std::fs::remove_file(root.join("sessions/link")).unwrap();

        // A file in a tree may pass the limit of a file, up to the trees' limit: here 16 bytes
        // of a file, and 1 KiB, 128 bytes, or 64 bytes of the trees.
        std::fs::write(root.join("sessions/big"), [b'x'; 100]).unwrap();
        let limited = |tree_limit: u64| {
            let command =
                redact_within(Form::Base64, 16, tree_limit, "CRED", "", &["sessions"], &[]);
            let output = Command::new(&command[0])
                .args(&command[1..])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("CRED", secret)
                .current_dir(&root)
                .output_locked()
                .unwrap();
            assert!(output.stderr.is_empty(), "{output:?}");
            (output.status.code().unwrap(), output.stdout)
        };
        let (code, stdout) = limited(1024);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stdout));
        let (_, trees) = redacted(Form::Base64, &stdout, 0, 1).unwrap();
        assert_eq!(trees[0][4], entry("sessions/big", Some(&[b'x'; 100])));
        // Files over the trees' limit together: 30, 3, and 100 bytes.
        let (code, stdout) = limited(128);
        assert_eq!(code, 2);
        assert_eq!(too_large(&stdout), Some((133, "sessions".into())));
        // One file over it.
        let (code, stdout) = limited(64);
        assert_eq!(code, 2);
        assert_eq!(too_large(&stdout), Some((100, "sessions/big".into())));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_runs_other_secrets_are_replaced_and_refused_as_the_logins() {
        let root = folder("other-secrets");
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        std::fs::write(root.join("sessions/one.jsonl"), "kept\n").unwrap();
        std::fs::write(
            root.join("out.txt"),
            "login login-value-1234 gh gh-token-value-5678 short abc\n",
        )
        .unwrap();
        let run = |trees: &[&str], files: &[&str]| {
            let command = redact_command(
                Form::Base64,
                "CRED,GH_TOKEN,SHORT,UNSET_ONE",
                "",
                trees,
                files,
            );
            let output = Command::new(&command[0])
                .args(&command[1..])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("CRED", "login-value-1234")
                .env("GH_TOKEN", "gh-token-value-5678")
                .env("SHORT", "abc")
                .current_dir(&root)
                .output_locked()
                .unwrap();
            assert!(output.stderr.is_empty(), "{output:?}");
            (output.status.code().unwrap(), output.stdout)
        };
        // Each named secret's value is replaced as the login's, but one under 8 characters; one
        // the environment doesn't hold adds nothing.
        let (code, stdout) = run(&["sessions"], &["out.txt"]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stdout));
        let (files, _) = redacted(Form::Base64, &stdout, 1, 1).unwrap();
        assert_eq!(
            files[0].as_deref(),
            Some(&b"login [redacted] gh [redacted] short abc\n"[..])
        );
        // A tree holding one comes back not at all.
        std::fs::write(root.join("sessions/two.jsonl"), "gh-token-value-5678").unwrap();
        let (code, stdout) = run(&["sessions"], &[]);
        assert_eq!((code, stdout.as_slice()), (3, &b""[..]));

        // The stream redactor replaces each too.
        use std::io::Read;
        use std::io::Write;
        let mut child = Command::new("perl")
            .args(["-e", REDACT_STREAM, "--", "1024", "CRED,GH_TOKEN", ""])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CRED", "login-value-1234")
            .env("GH_TOKEN", "gh-token-value-5678")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn_locked()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "a login-value-1234 b gh-token-value-5678").unwrap();
        drop(stdin);
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(out, "a [redacted] b [redacted]\n");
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
        let (_, trees) = redacted(Form::Base64, stdout.as_bytes(), 0, 1).unwrap();
        assert_eq!(trees[0][0].path, path);
    }

    /// Starts the stream redactor in `root` with the secret `CRED` set to `secret`, the login
    /// file `login`, and the line cap `cap`.
    fn stream(root: &Path, secret: &str, login: &str, cap: usize) -> std::process::Child {
        use std::process::Stdio;
        Command::new("perl")
            .args(["-e", REDACT_STREAM, "--", &cap.to_string(), "CRED", login])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CRED", secret)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()
            .unwrap()
    }

    #[test]
    fn the_stream_replaces_the_login_a_line_at_a_time_and_keeps_json_valid() {
        use std::io::{BufRead, BufReader, Write};
        let root = folder("stream");
        std::fs::write(root.join("login.toml"), "api_key = \"file-key-12345678\"\n").unwrap();
        let mut child = stream(&root, "variable-secret-1234", "login.toml", 1024);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        // Each line goes out as soon as it ends, before stdin closes.
        let message =
            serde_json::json!({"text": "the key is file-key-12345678 and variable-secret-1234"});
        writeln!(stdin, "{message}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let read: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(read["text"], "the key is [redacted] and [redacted]");
        // A login the CLI refreshes is read again; what was learned stays replaced.
        std::fs::write(
            root.join("login.toml"),
            "api_key = \"refreshed-key-9999\"\n",
        )
        .unwrap();
        writeln!(stdin, "refreshed-key-9999 file-key-12345678").unwrap();
        line.clear();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line, "[redacted] [redacted]\n");
        // A last line without its newline goes out at the end.
        write!(stdin, "tail file-key-12345678").unwrap();
        drop(stdin);
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
        assert_eq!(rest, "tail [redacted]");
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn a_stream_line_past_the_cap_prints_only_the_marker() {
        use std::io::{Read, Write};
        let root = folder("stream-cap");
        let mut child = stream(&root, "variable-secret-1234", "", 16);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"short line\n0123456789abcdefXYZ").unwrap();
        drop(stdin);
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, format!("short line\n{STREAM_OVER_CAP}\n"));
        assert_eq!(child.wait().unwrap().code(), Some(1));
    }

    #[test]
    fn a_login_file_that_became_a_link_fails_the_stream() {
        use std::io::{Read, Write};
        let root = folder("stream-link");
        std::fs::write(root.join("elsewhere"), "api_key = \"file-key-12345678\"\n").unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("login.toml")).unwrap();
        let mut child = stream(&root, "variable-secret-1234", "login.toml", 1024);
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(b"file-key-12345678\n");
        drop(stdin);
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, format!("{STREAM_FAILED}\n"));
        assert_eq!(child.wait().unwrap().code(), Some(1));
    }

    #[test]
    fn a_redacted_line_that_was_json_still_parses() {
        use std::io::{Read, Write};
        let root = folder("stream-json");
        // A value the login holds that a JSON line may hold as a number, and one whose text
        // starts inside an escape: decoded, that string doesn't hold it.
        std::fs::write(
            root.join("login.toml"),
            "api_key = \"file-key-12345678\"\nversion = \"20261218\"\n",
        )
        .unwrap();
        let mut child = stream(&root, "nABCDEFGH9", "login.toml", 1024);
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(b"{\"id\":3,\"result\":{\"build\":20261218,\"text\":\"a\\nABCDEFGH9 file-key-12345678\"}}\n")
            .unwrap();
        drop(stdin);
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let read: serde_json::Value = serde_json::from_str(&out).expect("the line is still JSON");
        assert_eq!(
            read,
            serde_json::json!({"id": 3, "result": {"build": "[redacted]",
                                                   "text": "a\nABCDEFGH9 [redacted]"}})
        );
        assert!(out.ends_with('\n'));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn a_decoded_line_replaces_a_value_that_isnt_ascii() {
        use std::io::{Read, Write};
        let root = folder("stream-json-utf8");
        // The number makes the line decode; the other value is UTF-8 beside it, in a string.
        let mut child = stream(
            &root,
            "token=p\u{e4}ssw\u{f6}rd-12\npassword=20261218",
            "",
            1024,
        );
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(
                "{\"v\":20261218,\"t\":\"x p\u{e4}ssw\u{f6}rd-12 y\",\"k\":\"\u{e9}\"}\n"
                    .as_bytes(),
            )
            .unwrap();
        drop(stdin);
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let read: serde_json::Value = serde_json::from_str(&out).expect("the line is still JSON");
        assert_eq!(
            read,
            serde_json::json!({"v": "[redacted]", "t": "x [redacted] y", "k": "\u{e9}"})
        );
        assert!(child.wait().unwrap().success());
    }
}
