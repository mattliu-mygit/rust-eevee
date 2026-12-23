use strict;
my ($id) = @ARGV;
exit 0 if $> != 0;
opendir(my $proc, '/proc') or exit 0;
for (1 .. 100) {
  rewinddir $proc;
  my @left;
  for my $pid (grep { /^\d+$/ && $_ != $$ } readdir $proc) {
    open(my $file, '<', "/proc/$pid/status") or next;
    my ($uids, $state) = ('', '');
    while (my $line = <$file>) {
      $uids = $1 if $line =~ /^Uid:\s+(\d+)\s+(\d+)\s+(\d+)/ && ($1 == $id || $2 == $id || $3 == $id);
      $state = $1 if $line =~ /^State:\s+(\S)/;
    }
    push @left, $pid if length $uids && $state ne 'Z';
  }
  exit 0 unless @left;
  kill 'KILL', @left;
  select undef, undef, undef, 0.02;
}
exit 1;
