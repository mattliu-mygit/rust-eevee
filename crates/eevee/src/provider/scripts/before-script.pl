use strict;
use POSIX qw(setsid setpgid _exit);
my ($command) = @ARGV;
sub stop {
  my ($session, $skip) = @_;
  my $stopped = 0;
  for (1 .. 100) {
    my @left;
    if (opendir(my $proc, '/proc')) {
      for my $pid (grep { /^\d+$/ && $_ != $$ && $_ != $skip } readdir $proc) {
        open(my $stat, '<', "/proc/$pid/stat") or next;
        my $line = <$stat>;
        next unless defined $line && $line =~ /^.*\) (\S+) \S+ \S+ (\d+)/;
        push @left, $pid if $2 == $session && $1 ne 'Z';
      }
      kill 'KILL', @left if @left;
    } else {
      @left = (1) if kill 'KILL', -$session;
    }
    return $stopped unless @left;
    $stopped = 1;
    select undef, undef, undef, 0.02;
  }
  return $stopped;
}
pipe(my $ended, my $alive) or exit 125;
pipe(my $told, my $tell) or exit 125;
my $child = fork;
exit 125 unless defined $child;
if (!$child) {
  POSIX::close(3);
  setsid();
  my $session = $$;
  my $watcher = fork;
  if (defined $watcher && !$watcher) {
    close $alive; close $tell;
    setpgid(0, 0);
    my $byte;
    sysread($ended, $byte, 1);
    stop($session, 0);
    _exit(0);
  }
  syswrite($tell, ($watcher || 0) . "\n");
  close $ended; close $alive; close $tell;
  exec 'sh', '-c', $command;
  _exit(127);
}
close $ended; close $tell;
my $watcher = <$told>;
$watcher = (defined $watcher && $watcher =~ /^(\d+)$/) ? $1 : 0;
waitpid($child, 0);
my $status = $?;
if (stop($child, $watcher) && open(my $out, '>&=', 3)) {
  syswrite($out, 'stopped');
}
exit(($status & 127) ? 128 + ($status & 127) : $status >> 8);
