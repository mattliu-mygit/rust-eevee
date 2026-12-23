use strict;
use POSIX ();
my $id = shift @ARGV;
exit 126 unless defined $id && $id =~ /\A[1-9][0-9]{0,9}\z/ && $id < 4294967295 && @ARGV;
for my $handle (\*STDOUT, \*STDERR) { chown $id, $id, $handle if -p $handle; }
for my $folder (split /:/, defined $ENV{PATH} ? $ENV{PATH} : '') {
  next unless $folder =~ m{\A/};
  my $setpriv = "$folder/setpriv";
  next unless -f $setpriv && -x _;
  exec { $setpriv } 'setpriv', "--reuid=$id", "--regid=$id", '--clear-groups',
    '--no-new-privs', '--', @ARGV;
  exit 126;
}
my $prctl = { x86_64 => 157, aarch64 => 167 }->{(POSIX::uname())[4]} or exit 126;
$) = "$id $id";
POSIX::setgid($id) or exit 126;
POSIX::setuid($id) or exit 126;
exit 126 unless $< == $id && $> == $id && "$(" eq "$id $id" && "$)" eq "$id $id";
exit 126 unless syscall($prctl, 38, 1, 0, 0, 0) == 0;
exec { $ARGV[0] } @ARGV;
exit 127;
