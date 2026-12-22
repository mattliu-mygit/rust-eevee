//! Preparing a provider's environment for work on a repository: the scripts a product runs there
//! to set up, to check that no setup secret is left behind, and to make and use a dependency store
//! (`crate::stores`), with what they take and print.
//!
//! The product owns the environments (it creates, snapshots, and deletes them, and records them
//! for its own cleanup); these are what it runs in them, each in the environment's root folder,
//! the one its snapshots keep, such as `/workspace`:
//!
//! - [`SETUP_RUN`] runs a setup ([`crate::Setup::script`]) with its secrets, replaces each
//!   secret's value in what it printed, and says its newest line as it runs. The setup and the
//!   secrets the product made both go on its standard input ([`setup_input`]), never on its
//!   command line: a steps script for a large change can pass the 128 KiB one argument may hold
//!   on Linux, and an argument shows in `ps`.
//! - [`SECRETS_LEFT`] lists the files under the root that hold a setup secret's value, which the
//!   snapshot would give everything started from it.
//! - [`Layout::archive`], [`PRUNE`], [`Layout::rearchive`], and [`Layout::checkout`] keep a
//!   store's many-file folders as one compressed archive and unpack them, into memory when there
//!   is room, and check commits out over a store's checkout from a pack
//!   ([`crate::stores::Git::pack`]).
//!
//! Commands there should run with the network's dead proxy
//! ([`eevee_sandbox::types::Network::dead_proxy`]), so a request to a host the network doesn't
//! allow, such as a registry's redirect to a host the list lacks, fails at once rather than hangs.

use crate::Minted;
use crate::file::Error;

/// What starts each line [`SETUP_RUN`] prints on standard error while the setup runs, which
/// holds the setup's newest line of output, its secrets replaced; the rest of the line is that
/// line.
pub const SETUP_LINE: &[u8] = b"\x1eeevee-setup-line\t";

/// Runs a setup and prints what it printed with each setup secret's value replaced, so only that
/// leaves the environment. Run in the root as `perl -e SETUP_RUN -- <seconds> <root> <names of the
/// provider's secrets>`, with [`setup_input`] on its standard input: the secrets the product made,
/// a `NAME=value` line each, then an empty line, then the setup's script, which it writes to a
/// temporary file outside the root and sources in `sh`, so what the setup exports is seen after.
/// The provider's secrets are variables already; the product's can't be, since a command's
/// arguments and environment would show them, so they come on its input, which a provider never
/// logs, and it adds them to the setup's environment.
///
/// It runs the setup in its own process group, which a provider's cancel stops whole, its output
/// in files outside the root; stops it after seconds, exiting 124; then replaces, longest first,
/// each secret's whole value and each line of it, trimmed, of at least 8 characters, as written
/// and as a JSON string escapes it, with `[setup secret NAME]`, and prints the setup's output on
/// stdout and its errors on stderr, each its last 4 MiB, starting at a whole line. While the setup
/// runs, it looks at its output every second and, when the setup printed whole lines since,
/// prints on stderr [`SETUP_LINE`] and the newest of them, its secrets replaced and cut to what a
/// terminal shows last (after a carriage return, without color codes). A line it read only part
/// of, as one longer than the 64 KiB it reads, it leaves out, since a secret's value in it could
/// be cut where no replacement matches. Then it warns, on stderr, when Go's module cache or npm's
/// cache, as go and npm report them, or as `GOMODCACHE` and `npm_config_cache` say where those
/// tools are missing, is outside the root, which the snapshot keeps alone. It exits as the setup
/// exited.
pub const SETUP_RUN: &str = r#"use strict;
use warnings;
use File::Temp qw(tempfile);
use POSIX ();
use Time::HiRes ();
my ($seconds, $root, @names) = @ARGV;
binmode STDIN;
while (my $line = <STDIN>) {
  chomp $line;
  last if $line eq '';
  my ($name, $value) = split(/=/, $line, 2);
  next unless defined $value;
  $ENV{$name} = $value;
  push @names, $name;
}
my ($setup_fh, $setup) = tempfile();
{
  local $/;
  my $script = <STDIN>;
  print $setup_fh (defined $script ? $script : '');
  close $setup_fh or exit 125;
}
my $wrap = <<'SH';
status=0
ee_setup=$1 ee_root=$2
shift 2
. "$ee_setup" || status=$?
warn_outside() {
  case "$2" in
    ''|"$ee_root"|"$ee_root"/*) ;;
    *) echo "setup: $1 is $2, outside $ee_root: the snapshot keeps only $ee_root, so what starts from it won't find what the setup put there; set $3 under $ee_root" >&2 ;;
  esac
}
if command -v go >/dev/null 2>&1; then
  warn_outside "go env GOMODCACHE" "$(go env GOMODCACHE 2>/dev/null)" GOMODCACHE
else
  warn_outside GOMODCACHE "${GOMODCACHE-}" GOMODCACHE
fi
if command -v npm >/dev/null 2>&1; then
  warn_outside "npm config get cache" "$(npm config get cache 2>/dev/null)" npm_config_cache
else
  warn_outside npm_config_cache "${npm_config_cache-}" npm_config_cache
fi
exit $status
SH
my @found;
for my $name (@names) {
  my $value = $ENV{$name};
  next unless defined $value;
  for my $text ($value, split(/\r?\n/, $value)) {
    (my $trimmed = $text) =~ s/^\s+|\s+$//g;
    next unless length($trimmed) >= 8;
    push @found, [$trimmed, $name];
    (my $json = $trimmed) =~ s/(["\\])/\\$1/g;
    $json =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
    push @found, [$json, $name] if $json ne $trimmed;
  }
}
@found = sort { length($b->[0]) <=> length($a->[0]) } @found;
sub scrub {
  my ($text) = @_;
  for my $secret (@found) {
    my ($value, $name) = @$secret;
    $text =~ s/\Q$value\E/[setup secret $name]/g;
  }
  return $text;
}
my ($out_fh, $out) = tempfile();
my ($err_fh, $err) = tempfile();
my $pid = fork();
exit 125 unless defined $pid;
if ($pid == 0) {
  open(STDIN, '<', '/dev/null');
  open(STDOUT, '>&', $out_fh);
  open(STDERR, '>&', $err_fh);
  exec('sh', '-c', $wrap, 'sh', $setup, $root) or POSIX::_exit(127);
}
# How far each file's whole lines were read, which starts a line.
my %read = ($out => 0, $err => 0);
sub note {
  my ($line, $when);
  for my $path ($out, $err) {
    my @stat = Time::HiRes::stat($path) or next;
    my ($size, $old) = ($stat[7], $read{$path});
    next if $size <= $old;
    my $from = $size - $old > 65536 ? $size - 65536 : $old;
    open(my $in, '<', $path) or next;
    binmode $in;
    seek($in, $from, 0);
    my $got = '';
    read($in, $got, $size - $from);
    close $in;
    my $end = rindex($got, "\n");
    next if $end < 0;
    $read{$path} = $from + $end + 1;
    my $start = $end > 0 ? rindex($got, "\n", $end - 1) : -1;
    my $text = $start < 0 && $from != $old ? '' : substr($got, $start + 1, $end - $start - 1);
    ($line, $when) = ($text, $stat[9]) if !defined $when || $stat[9] >= $when;
  }
  return unless defined $line;
  $line = scrub($line);
  $line =~ s/\r\z//;
  $line =~ s/.*\r//s;
  $line =~ s/\e\[[0-9;?]*[ -\/]*[\@-~]//g;
  $line =~ s/[\x00-\x1f\x7f]+/ /g;
  $line =~ s/^\s+|\s+$//g;
  syswrite(STDERR, "\x1eeevee-setup-line\t" . substr($line, 0, 1000) . "\n");
}
my $deadline = time + $seconds;
my $next_note = Time::HiRes::time() + 1;
my ($status, $late) = (0, 0);
while (1) {
  my $done = waitpid($pid, POSIX::WNOHANG());
  if ($done == $pid) { $status = $?; last; }
  if (time >= $deadline) {
    $SIG{TERM} = 'IGNORE';
    kill('TERM', -getpgrp());
    sleep 3;
    kill('KILL', $pid);
    waitpid($pid, 0);
    $late = 1;
    last;
  }
  if (Time::HiRes::time() >= $next_note) {
    note();
    $next_note = Time::HiRes::time() + 1;
  }
  select(undef, undef, undef, 0.2);
}
sub shown {
  my ($path) = @_;
  open(my $in, '<', $path) or return '';
  binmode $in;
  local $/;
  my $text = <$in>;
  close $in;
  $text = '' unless defined $text;
  my $most = 4 * 1024 * 1024;
  if (length($text) > $most) {
    $text = substr($text, -$most);
    $text =~ s/\A[^\n]*\n?//;
  }
  return scrub($text);
}
binmode STDOUT;
binmode STDERR;
print STDOUT shown($out);
print STDERR shown($err);
unlink $out, $err, $setup;
exit 124 if $late;
exit(($status & 127) ? 128 + ($status & 127) : $status >> 8);
"#;

/// [`SETUP_RUN`]'s standard input: the made secrets, then an empty line, then the script.
pub fn setup_input(minted: &Minted, script: &str) -> Vec<u8> {
    let mut input = minted.lines();
    input.push(b'\n');
    input.extend_from_slice(script.as_bytes());
    input
}

/// [`SETUP_RUN`]'s command line, the setup stopped after seconds, root the folder its snapshot
/// keeps, as the environment names it, with the names of the provider's secrets, which it replaces
/// too.
pub fn setup_argv(seconds: u64, root: &str, provider_secrets: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "perl".to_string(),
        "-e".into(),
        SETUP_RUN.into(),
        "--".into(),
        seconds.to_string(),
        root.to_string(),
    ];
    argv.extend(provider_secrets.iter().map(|s| s.to_string()));
    argv
}

/// Lists the files under the folder it runs in, the root, that hold the value of a setup secret,
/// as `NAME<tab><path>`, the path relative to the root, never the value: run as `sh -c SECRETS_LEFT sh <names of the
/// provider's secrets>`, with the secrets the product made on its input as [`Minted::lines`]
/// writes them. It looks for each line of a value of at least 8 characters with `grep -rlF`, which
/// follows no link.
pub const SECRETS_LEFT: &str = r#"while IFS= read -r line; do
  export "${line%%=*}=${line#*=}"
  set -- "$@" "${line%%=*}"
done
patterns=$(mktemp) || exit 125
for name; do
  eval "value=\${$name-}"
  printf '%s\n' "$value" | awk 'length($0) >= 8' > "$patterns"
  if [ -s "$patterns" ]; then
    grep -rlF -f "$patterns" -- . 2>/dev/null | while IFS= read -r file; do
      printf '%s\t%s\n' "$name" "${file#./}"
    done
  fi
done
rm -f "$patterns""#;

/// Drops from each folder it is given, under the root, where it runs, what no work runs, before a
/// store's build archives them (a recipe's `prune`): source maps (`*.js.map` and the like),
/// packages' own tests (`__tests__`, `__fixtures__`), Go modules' tests and test data
/// (`*_test.go` and `testdata` in a module cache's `<module>@<version>` folders, which Go never
/// builds for a module that imports them), and other platforms' binaries (Mach-O and Windows
/// executables and libraries, which a Linux environment can't run). It prints how many KiB it
/// dropped.
pub const PRUNE: &str = r#"before=$(du -sk "$@" 2>/dev/null | awk '{s+=$1} END {print s+0}')
for p; do
  [ -d "$p" ] || continue
  find "$p" \( -type d \( -name __tests__ -o -name __fixtures__ -o \( -name testdata -path '*@*' \) \) -prune -print0 \) -o \
    \( -type f \( -name '*.js.map' -o -name '*.mjs.map' -o -name '*.cjs.map' -o -name '*.css.map' -o -name '*.d.ts.map' -o \( -name '*_test.go' -path '*@*' \) \) -print0 \) 2>/dev/null |
    xargs -0 sh -c 'for f; do chmod u+w "${f%/*}" 2>/dev/null; chmod -R u+w "$f" 2>/dev/null; rm -rf "$f"; done' sh
  find "$p" -type f -size +64k \( -name '*.node' -o -name '*.dylib' -o -name '*.dll' -o -name '*.exe' -o ! -name '*.*' \) -print0 2>/dev/null |
    perl -0ne 'chomp; open(my $f, "<", $_) or next; read($f, my $m, 4); close $f;
      unlink $_ if $m =~ /\A(\xcf\xfa\xed\xfe|\xce\xfa\xed\xfe|\xfe\xed\xfa\xcf|\xfe\xed\xfa\xce|MZ)/'
done
after=$(du -sk "$@" 2>/dev/null | awk '{s+=$1} END {print s+0}')
echo "pruned $((before - after)) KiB""#;

/// Where a store's archives and checkouts are, under the root, which the product's own layout
/// decides: `archives` the folder the archives go in, `checkout` the store's checkout, whose
/// commit a store holds, `worktree` the folder a second commit is checked out at beside it, and
/// `tag` what names the folders made in memory. Each is one plain name of letters, digits, and
/// `._-`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    archives: String,
    checkout: String,
    worktree: String,
    tag: String,
}

/// Packs each group of folders the archives' folder names in a `<group>.path` file, a folder
/// under the root on each line, from where the group is: in place, or where [`CHECKOUT`]
/// unpacked it in memory, which its folders link to. Each group becomes one tar of its folders
/// from the root, compressed with zstd (`-3 --long=27`) when the environment has it, else with
/// gzip, `<group>.tar.zst` or `<group>.tar.gz`; `<group>.kib` notes the folders' size, the room
/// a checkout needs in memory. It then removes the folders and their links, all groups at once.
/// A group none of whose folders is there is left as it was; one whose folders are there in part
/// keeps only those.
///
/// zstd's level 3 with a 128 MiB window took a Rust store's 2.2 GB `target` folder to 442 MB in
/// 2.2 s on 4 cores, and back in 1.2 s on one; gzip's default took 584 MB in 54 s and 8 s back,
/// and zstd's level 19 took 314 MB in 111 s. The window fits zstd's default limit when
/// unpacking, so no flag is needed there.
const PACK: &str = r#"if command -v zstd >/dev/null 2>&1; then z=zst; else z=gz; fi
root=$PWD packs=
for f in @ARCHIVES@/*.path; do
  [ -f "$f" ] || continue
  (
    n=$root/${f%.path} at=.
    while IFS= read -r p; do
      [ -L "$p" ] || continue
      d=$(readlink "$p")
      case $d in
        */"$p") at=${d%/"$p"} ;;
        *) echo "the store's $p links to $d, not to where its archive was unpacked" >&2; exit 1 ;;
      esac
    done < "$f"
    set --
    while IFS= read -r p; do
      if [ -e "$at/$p" ]; then set -- "$@" "$p"; fi
    done < "$f"
    [ "$#" -gt 0 ] || exit 0
    cd "$at"
    du -sk "$@" | awk '{s += $1} END {print s + 0}' > "$n.kib"
    s=$( { { tar -cf - "$@" 3>&-; echo "$?" >&3; } |
      if [ "$z" = zst ]; then zstd -q -T0 -3 --long=27 -c; else gzip -c; fi > "$n.tar.$z.new" 3>&- || echo failed >&3; } 3>&1 )
    [ "$s" = 0 ]
    mv "$n.tar.$z.new" "$n.tar.$z"
    rm -rf "$@"
    cd "$root"
    while IFS= read -r p; do
      if [ -L "$p" ]; then rm "$p"; fi
    done < "$f"
    printf '%s\n' "$@" > "$f"
    for o in "$n.tar" "$n.tar.gz" "$n.tar.zst"; do
      if [ "$o" != "$n.tar.$z" ]; then rm -f "$o"; fi
    done
  ) &
  packs="$packs $!"
done
for t in $packs; do wait "$t" || { echo "couldn't archive the store's folders" >&2; exit 1; }; done"#;

/// The store's archives as [`Layout::archive`] keeps them, with the names put in.
const ARCHIVE: &str = r#"set -e
rm -rf @ARCHIVES@
mkdir @ARCHIVES@
for p; do
  [ -e "$p" ] || continue
  printf '%s\n' "$p" >> @ARCHIVES@/deps.path
done
@PACK@"#;

const REARCHIVE: &str = r#"set -e
@PACK@"#;

const CHECKOUT: &str = r#"set -e
pack=$1 head=$2 base=$3 memory=$4
shm=${EEVEE_SHM:-/dev/shm}
free=$(df -Pk "$shm" 2>/dev/null | awk 'NR == 2 {print $4}')
free=${free:-0}
to=
# unpack <archive> <folder> <its .path file>: a store's archive into folder, failing when the
# archive or its compression is damaged, which the decompressor finds by its checksum after tar
# has read every file, so tar's input is read to its end. A plain tar is a store's from before
# archives were compressed, one folder each, its entries under the folder's parent.
unpack() {
  case $1 in
    *.tar) p=$(cat "$3"); mkdir -p "$2/$(dirname "$p")"; tar -xf "$1" -C "$2/$(dirname "$p")" ;;
    *) mkdir -p "$2"
      case $1 in *.zst) d='zstd -q -d -c' ;; *) d='gzip -d -c' ;; esac
      s=$( { { $d < "$1" 3>&-; echo "$?" >&3; } | { tar -xf - -C "$2" && cat > /dev/null; } 3>&- >&2; } 3>&1 ) &&
        [ "$s" = 0 ] ;;
  esac
}
if [ -d @ARCHIVES@ ]; then
  need=0
  for f in @ARCHIVES@/*.path; do
    [ -f "$f" ] || continue
    n=${f%.path}
    if [ -f "$n.kib" ]; then k=$(cat "$n.kib"); else k=$(du -sk "$n.tar" 2>/dev/null | cut -f1); fi
    need=$((need + ${k:-0}))
  done
  if [ "$need" -gt 0 ] && [ "$free" -gt $((need + need / 4)) ]; then
    to=$(mktemp -d "$shm/@TAG@-store.XXXXXX" 2>/dev/null) || to=
    # Every user there reads the folders, as where they were.
    [ -z "$to" ] || chmod 755 "$to" || to=
  fi
  [ -z "$to" ] || free=$((free - need - need / 4))
fi
checkouts=
if [ -n "$head" ]; then (
  if [ -d "$pack" ]; then
    cat "$pack"/part-* | git -C @CHECKOUT@ index-pack --stdin >/dev/null
    rm -rf "$pack"
  elif [ -s "$pack" ]; then
    git -C @CHECKOUT@ index-pack --stdin < "$pack" >/dev/null
  fi
  for c in "$head" "$base"; do
    [ -n "$c" ] || continue
    grep -qx "$c" @CHECKOUT@/.git/shallow 2>/dev/null || echo "$c" >> @CHECKOUT@/.git/shallow
  done
  git -C @CHECKOUT@ config core.checkStat minimal
  git -C @CHECKOUT@ config core.trustctime false
  if [ -z "$base" ]; then
    git -C @CHECKOUT@ checkout -q -f --detach "$head"
    exit
  fi
  rm -rf @WORKTREE@
  at=../@WORKTREE@
  if [ -n "$memory" ]; then
    size=$(git -C @CHECKOUT@ ls-tree -r -l "$base" | awk '$4 != "-" {s += $4} END {print int(s / 1024)}')
    # Every user reads it, as where it is linked from.
    if [ "$free" -gt $((size + size / 4)) ] && m=$(mktemp -d "$shm/@TAG@-@WORKTREE@.XXXXXX" 2>/dev/null) &&
      chmod 755 "$m"; then
      at=$m/@WORKTREE@
    fi
  fi
  git -C @CHECKOUT@ checkout -q -f --detach "$head" & checkout=$!
  git -C @CHECKOUT@ worktree add -q -f --detach "$at" "$base" & worktree=$!
  wait "$checkout" && wait "$worktree"
  [ "$at" = ../@WORKTREE@ ] || ln -s "$at" @WORKTREE@
) & checkouts=$!
elif [ -f @WORKTREE@/.git ] && [ -d @CHECKOUT@/.git/worktrees/@WORKTREE@ ]; then
  printf 'gitdir: %s\n' "$PWD/@CHECKOUT@/.git/worktrees/@WORKTREE@" > @WORKTREE@/.git
  printf '%s\n' "$PWD/@WORKTREE@/.git" > @CHECKOUT@/.git/worktrees/@WORKTREE@/gitdir
fi
if [ -d @ARCHIVES@ ]; then
  unpacks=
  for f in @ARCHIVES@/*.path; do
    [ -f "$f" ] || continue
    n=${f%.path} t=
    for x in "$n.tar.zst" "$n.tar.gz" "$n.tar"; do
      if [ -f "$x" ]; then t=$x; break; fi
    done
    [ -n "$t" ] || { echo "the store's archive of $(cat "$f") is missing" >&2; exit 1; }
    case $t in *.zst) command -v zstd >/dev/null 2>&1 ||
      { echo "the store's archives are compressed with zstd, which this environment lacks" >&2; exit 1; } ;; esac
    at=.
    [ -z "$to" ] || at=$to/${n##*/}
    while IFS= read -r p; do
      rm -rf "$p"
      case $p in @CHECKOUT@/*) mkdir -p @CHECKOUT@/.git/info; echo "/${p#@CHECKOUT@/}" >> @CHECKOUT@/.git/info/exclude ;; esac
    done < "$f"
    { unpack "$t" "$at" "$f" && if [ "$at" != . ]; then
      while IFS= read -r p; do ln -s "$at/$p" "$p"; done < "$f"
    fi; } &
    unpacks="$unpacks $!"
  done
  for u in $unpacks; do wait "$u" || { echo "couldn't unpack the store's archives" >&2; exit 1; }; done
  for f in @ARCHIVES@/*.path; do
    [ -f "$f" ] || continue
    while IFS= read -r p; do
      [ -e "$p" ] || { echo "couldn't unpack the store's $p" >&2; exit 1; }
    done < "$f"
  done
fi
[ -z "$checkouts" ] || wait "$checkouts" || { echo "couldn't check out the commits over the store" >&2; exit 1; }"#;

/// The first checkouts in an environment from the image, with the names put in.
const FIRST_CHECKOUT: &str = r#"cat @PARTS@/part-* | tar -x -p -o -f - && rm -rf @PARTS@ && git -C @CHECKOUT@ checkout -q -f --detach "$1" && { [ -z "$2" ] || { git clone -q --no-checkout @CHECKOUT@ @WORKTREE@ && git -C @WORKTREE@ checkout -q --detach "$2"; }; }"#;

/// Whether name is one plain folder name the scripts can hold unquoted.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Layout {
    pub fn new(archives: &str, checkout: &str, worktree: &str, tag: &str) -> Result<Layout, Error> {
        if ![archives, checkout, worktree, tag]
            .iter()
            .all(|n| plain_name(n))
        {
            return Err(Error::new(format!(
                "a store's layout ({archives}, {checkout}, {worktree}, {tag}) must name plain folders of letters, digits, and ._-"
            )));
        }
        Ok(Layout {
            archives: archives.into(),
            checkout: checkout.into(),
            worktree: worktree.into(),
            tag: tag.into(),
        })
    }

    /// The folder, under the root, the archives go in.
    pub fn archives(&self) -> &str {
        &self.archives
    }

    /// The folder, under the root, of the store's checkout.
    pub fn checkout_name(&self) -> &str {
        &self.checkout
    }

    fn fill(&self, script: &str) -> String {
        script
            .replace("@PACK@", PACK)
            .replace("@ARCHIVES@", &self.archives)
            .replace("@CHECKOUT@", &self.checkout)
            .replace("@WORKTREE@", &self.worktree)
            .replace("@TAG@", &self.tag)
    }

    /// Checks commits out in an environment from the image, run in the root as `sh -c <it> sh
    /// <commit> [<second commit>]`: joins the parts of a repository's tar in the folder parts,
    /// under the root, in order (a tar of `<checkout>/.git`, as [`crate::stores::Git::shallow`]
    /// makes), unpacks it as files of this user's, removes the parts, checks the commit out at the
    /// checkout, and, given a second commit, clones the checkout to the worktree's folder and
    /// checks that out there. parts is a plain name, as the layout's.
    pub fn first_checkout(&self, parts: &str) -> Result<String, Error> {
        if !plain_name(parts) {
            return Err(Error::new(format!(
                "the parts' folder ({parts}) must be a plain folder of letters, digits, and ._-"
            )));
        }
        Ok(self.fill(FIRST_CHECKOUT).replace("@PARTS@", parts))
    }

    /// Keeps the folders it is given, under the root, where it runs, as one compressed tar in the
    /// archives' folder ([`PACK`]'s group `deps`), and removes them, after a store's setup: a
    /// provider restores a snapshot file by file, so a `node_modules` folder of 300,000 files took
    /// CoreWeave minutes, where one archive of the same bytes took seconds, and stores it at full
    /// size, so the compression is the snapshot's (a Rust store's 248 MB of folders took 86 MB).
    /// One tar keeps a file hardlinked into two of the folders once, as pnpm links its store's
    /// files into `node_modules`. Run as `sh -c <it> sh <folder>...`.
    pub fn archive(&self) -> String {
        self.fill(ARCHIVE)
    }

    /// After a setup topped up a store's dependencies (a near miss), keeps each group of folders
    /// the store keeps as an archive as one again, run in the root: from where
    /// [`Layout::checkout`] unpacked it, in memory or in place, replacing the store's own archive
    /// in this environment's copy with a compressed one ([`PACK`]), and removes the folders, all
    /// at once, so the next snapshot restores as quickly as the store's.
    pub fn rearchive(&self) -> String {
        self.fill(REARCHIVE)
    }

    /// Checks commits out in an environment made from a store, whose checkout holds a shallow
    /// repository of the store's commit with its dependencies installed beside the files, run in
    /// the root as `sh -c <it> sh <pack> <commit> <second commit> [memory]`. It adds the pack, a
    /// file or a folder of parts named `part-*`, to the repository; marks the commits shallow, as
    /// their history isn't there; and checks the commit out in place, leaving the files the setup
    /// added that git doesn't track, such as `node_modules`, while it adds the second commit, when
    /// given (an empty argument gives none), as a worktree beside it. Meanwhile it unpacks the
    /// folders the store keeps as archives, each archive streamed through its decompressor into
    /// tar, all at once, into a folder of its own in `/dev/shm` (or `$EEVEE_SHM`), which is in
    /// memory, linked from where they were, when it has room for them with a quarter to spare,
    /// else in place, and has git ignore those in the checkout. It fails, naming the archives,
    /// when one is damaged or its decompressor fails or is missing. A store's archives from
    /// before they were compressed, a plain `<n>.tar` of one folder from its parent, unpack the
    /// same way, so those stores work until they are rebuilt. With no commit, as from a snapshot
    /// that holds the checkouts already, it only unpacks, and points the worktree and the
    /// repository at each other where this environment's root is, which a provider may put
    /// elsewhere than the snapshot's.
    ///
    /// With `memory`, in an environment no snapshot is taken of, the worktree goes in a folder of
    /// its own in memory too, linked from where it would be, when what is left there holds its
    /// files with a quarter to spare: on CoreWeave, writing 30,000 files there took 1.3 s against
    /// 11.6 s on the environment's disk. It takes the environment's memory, about 0.5 GB for such
    /// a checkout. An environment whose snapshot is taken after passes none.
    ///
    /// The repository compares only a file's size and modification time with what its index
    /// noted (`core.checkStat=minimal`, `core.trustctime=false`): a provider restores a
    /// snapshot's files with new inode numbers and change times, so git would otherwise read
    /// every file again to check out over them (0.6 s against about 10 s for 30,000 files). The
    /// cost is that git misses an edit made in the same second as the file's last write that
    /// keeps its size; every file of the checkout comes from the pack or the snapshot, written
    /// before this script ran, and work's edits come seconds later.
    pub fn checkout(&self) -> String {
        self.fill(CHECKOUT)
    }
}
