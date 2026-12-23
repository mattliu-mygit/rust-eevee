use strict;
use IO::Socket::UNIX;
use IO::Select;
use Socket qw(SOCK_STREAM);
use POSIX qw(EAGAIN EINTR);
use File::Path qw(make_path);
use File::Basename qw(dirname);
$SIG{PIPE} = 'IGNORE';
my ($max, $window, $cap, @paths) = @ARGV;
my @bound;
sub finish { unlink @bound; exit $_[0]; }
my @listeners;
my %index_of;
for my $i (0 .. $#paths) {
  my $path = $paths[$i];
  my $folder = dirname($path);
  eval { make_path($folder) } unless -d $folder;
  finish(10 + $i) unless -d $folder;
  if (-e $path || -l $path) { finish(10 + $i) unless -S $path && unlink $path; }
  my $listener = IO::Socket::UNIX->new(Type => SOCK_STREAM, Local => $path, Listen => 64)
    or finish(10 + $i);
  push @bound, $path;
  $listener->blocking(0);
  $index_of{$listener} = $i;
  push @listeners, $listener;
}
binmode STDIN; binmode STDOUT;
STDIN->blocking(0); STDOUT->blocking(0);
my ($in, $out) = ('', '');
my (%conns, %id_of);
my $next = 1;
sub frame { my ($id, $kind, $data) = @_; $data = '' unless defined $data;
  $out .= pack('NCN', $id, $kind, length $data) . $data; }
sub forget { my $c = delete $conns{$_[0]}; return unless $c;
  delete $id_of{$c->{fh}}; close $c->{fh}; }
sub abort { frame($_[0], 3, "\x01"); forget($_[0]); }
sub passing { return $! == EAGAIN || $! == EINTR; }
frame(0, 5);
while (1) {
  my $read = IO::Select->new(\*STDIN, @listeners);
  my $write = IO::Select->new;
  $write->add(\*STDOUT) if length $out;
  for my $c (values %conns) {
    $read->add($c->{fh}) if !$c->{rclosed} && $c->{credit} > 0;
    $write->add($c->{fh}) if length $c->{out};
  }
  my ($readable, $writable) = IO::Select->select($read, $write, undef);
  next unless $readable || $writable;
  for my $fh (@{$writable || []}) {
    if ($fh == \*STDOUT) {
      my $n = syswrite(STDOUT, $out);
      if (defined $n) { substr($out, 0, $n) = ''; } elsif (!passing()) { finish(0); }
      next;
    }
    my $id = $id_of{$fh};
    next unless defined $id;
    my $c = $conns{$id};
    my $n = syswrite($fh, $c->{out});
    if (!defined $n) { abort($id) unless passing(); next; }
    substr($c->{out}, 0, $n) = '';
    frame($id, 4, pack('N', $n));
    if (!length $c->{out} && $c->{wclosed}) {
      shutdown($fh, 1);
      forget($id) if $c->{rclosed};
    }
  }
  for my $fh (@{$readable || []}) {
    if ($fh == \*STDIN) {
      my $n = sysread(STDIN, $in, 1 << 20, length $in);
      if (!defined $n) { next if passing(); finish(0); }
      finish(0) if $n == 0;
      while (length($in) >= 9) {
        my ($id, $kind, $len) = unpack('NCN', $in);
        finish(3) if $len > $max;
        last if length($in) < 9 + $len;
        my $data = substr($in, 9, $len);
        substr($in, 0, 9 + $len) = '';
        my $c = $conns{$id};
        if ($kind == 2) {
          finish(3) if $len == 0;
          next unless $c && !$c->{wclosed};
          finish(3) if length($c->{out}) + $len > $window;
          $c->{out} .= $data;
        } elsif ($kind == 3) {
          finish(3) if $len > 1;
          next unless $c;
          if ($len) { forget($id); next; }
          $c->{wclosed} = 1;
          if (!length $c->{out}) { shutdown($c->{fh}, 1); forget($id) if $c->{rclosed}; }
        } elsif ($kind == 4) {
          finish(3) unless $len == 4;
          next unless $c;
          $c->{credit} += unpack('N', $data);
          finish(3) if $c->{credit} > $window;
        } else {
          finish(3);
        }
      }
      next;
    }
    if (exists $index_of{$fh}) {
      my $client = $fh->accept;
      next unless $client;
      if (keys %conns >= $cap) { close $client; next; }
      $client->blocking(0);
      my $id = $next++;
      $conns{$id} = { fh => $client, credit => $window, out => '', rclosed => 0, wclosed => 0 };
      $id_of{$client} = $id;
      frame($id, 1, pack('N', $index_of{$fh}));
      next;
    }
    my $id = $id_of{$fh};
    next unless defined $id;
    my $c = $conns{$id};
    my $want = $c->{credit} < $max ? $c->{credit} : $max;
    my $buffer;
    my $n = sysread($fh, $buffer, $want);
    if (!defined $n) { abort($id) unless passing(); next; }
    if ($n == 0) {
      frame($id, 3);
      $c->{rclosed} = 1;
      forget($id) if $c->{wclosed} && !length $c->{out};
      next;
    }
    $c->{credit} -= $n;
    frame($id, 2, $buffer);
  }
}
