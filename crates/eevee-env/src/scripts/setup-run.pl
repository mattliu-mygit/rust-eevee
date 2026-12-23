use strict;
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
