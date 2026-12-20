# Devin's PreToolUse hook for DevinOptions::reject (devin.rs). Devin gives it the tool call as
# JSON on stdin, such as {"tool_name":"exec","tool_input":{"command":"pkill x"}}, and the run's
# rules as arguments, such as `Exec(pkill)` and `Write(~/.ssh/**)`. A call a rule names exits 2
# with one line on stderr, which Devin hands the agent as the call's rejection, and the agent
# goes on; any other call exits 0, which leaves it to Devin's own rules. Perl's base modules
# only, as Debian's perl-base has them: no JSON module.
use strict;
use warnings;
use Cwd ();

my @rules = @ARGV;
my $in = do { local $/; <STDIN> };
my $event = eval { json($in) };
reject('This tool call', 'its input is not JSON this hook reads')
  unless ref $event eq 'HASH';
my $tool = $event->{tool_name};
$tool = '' unless defined $tool && !ref $tool;
my $input = ref $event->{tool_input} eq 'HASH' ? $event->{tool_input} : {};

my (@exec, @write, @read);
for my $rule (@rules) {
  if ($rule =~ /\AExec\((.+)\)\z/s) { push @exec, [$rule, $1] }
  elsif ($rule =~ /\AWrite\((.+)\)\z/s) { push @write, [$rule, $1] }
  elsif ($rule =~ /\ARead\((.+)\)\z/s) { push @read, [$rule, $1] }
}

# A command is rejected when any command in it starts with a rule's words: each command of a
# list or pipeline (`a && pkill x`, `a; b`, `a | b`), of a substitution (`$(pkill x)`, backquotes,
# `<(...)`), and of `sh -c '...'`, with or without the words before it that run another command
# (`sudo`, `env`, `command`, `exec`, `nohup`, `nice`, `time`, and `NAME=value`).
if ($tool eq 'exec' && defined $input->{command} && !ref $input->{command}) {
  my $command = $input->{command};
  for my $words (commands($command, 0)) {
    for my $rule (@exec) {
      reject('The command `' . short($command) . '`', $rule->[0]) if starts($words, $rule->[1]);
    }
  }
}

# A path is rejected when a rule's glob matches it or a folder holding it: Read rules for every
# tool's path, Write rules for every tool's but the reading ones'.
my $reads = $tool =~ /\A(?:read|grep|glob|ls)\z/;
for my $key (qw(file_path path notebook_path)) {
  my $path = $input->{$key};
  next unless defined $path && !ref $path && length $path;
  my @paths = path_forms($path);
  for my $rule (@read, $reads ? () : @write) {
    for my $pattern (glob_patterns($rule->[1])) {
      next unless grep { $_ =~ $pattern } @paths;
      my $what = $reads ? 'Reading' : 'Writing';
      reject("$what " . short($path), $rule->[0]);
    }
  }
}
exit 0;

sub reject {
  my ($what, $rule) = @_;
  print STDERR "$what is not allowed in this run: $rule. Skip it and continue.\n";
  exit 2;
}

sub short {
  my ($text) = @_;
  $text =~ s/\s+/ /g;
  return length $text > 200 ? substr($text, 0, 200) . '...' : $text;
}

# Whether a command's words start with a rule's: whole words, `*` alone matching any words
# from there on, and a first word that is a path, such as /usr/bin/pkill, matching by its name.
sub starts {
  my ($words, $prefix) = @_;
  my @want = split ' ', $prefix;
  for my $i (0 .. $#want) {
    return 1 if $want[$i] eq '*';
    return 0 if $i > $#$words;
    my $word = $words->[$i];
    next if $word eq $want[$i];
    next if $i == 0 && $want[0] !~ m{/} && $word =~ m{/\Q$want[0]\E\z};
    return 0;
  }
  return @want > 0;
}

# The commands in a shell command line, each as its list of words, unquoted, with each form a
# wrapper word leaves (`sudo pkill x` is both itself and `pkill x`). Redirections and their
# targets are dropped. Not a shell: `eval`, aliases, functions, and variables are not followed.
sub commands {
  my ($text, $depth) = @_;
  return () if $depth > 8;
  my (@out, @words);
  my ($word, $in_word, $redirect) = ('', 0, 0);
  my $end_word = sub {
    if ($in_word) {
      if ($redirect) { $redirect = 0 } else { push @words, $word }
    }
    ($word, $in_word) = ('', 0);
  };
  my $end_command = sub {
    $end_word->();
    push @out, forms([@words], $depth) if @words;
    @words = ();
    $redirect = 0;
  };
  my $n = length $text;
  my $i = 0;
  while ($i < $n) {
    my $c = substr $text, $i, 1;
    if ($c eq "'") {
      my $close = index $text, "'", $i + 1;
      $close = $n if $close < 0;
      $word .= substr $text, $i + 1, $close - $i - 1;
      $in_word = 1;
      $i = $close + 1;
    } elsif ($c eq '"') {
      $in_word = 1;
      $i++;
      while ($i < $n) {
        my $d = substr $text, $i, 1;
        last if $d eq '"';
        if ($d eq '\\' && $i + 1 < $n) {
          my $e = substr $text, $i + 1, 1;
          $word .= $e =~ /[\$`"\\\n]/ ? ($e eq "\n" ? '' : $e) : "\\$e";
          $i += 2;
        } elsif ($d eq '$' && substr($text, $i + 1, 1) eq '(') {
          my ($inner, $next) = balanced($text, $i + 2);
          push @out, commands($inner, $depth + 1);
          $word .= '$(...)';
          $i = $next;
        } elsif ($d eq '`') {
          my ($inner, $next) = backquoted($text, $i + 1);
          push @out, commands($inner, $depth + 1);
          $word .= '`...`';
          $i = $next;
        } else {
          $word .= $d;
          $i++;
        }
      }
      $i++;
    } elsif ($c eq '\\') {
      my $e = substr $text, $i + 1, 1;
      if ($e ne "\n") { $word .= $e; $in_word = 1 }
      $i += 2;
    } elsif ($c eq '$' && substr($text, $i + 1, 1) eq '(') {
      my ($inner, $next) = balanced($text, $i + 2);
      push @out, commands($inner, $depth + 1);
      $word .= '$(...)';
      $in_word = 1;
      $i = $next;
    } elsif ($c eq '`') {
      my ($inner, $next) = backquoted($text, $i + 1);
      push @out, commands($inner, $depth + 1);
      $word .= '`...`';
      $in_word = 1;
      $i = $next;
    } elsif ($c =~ /[;&|\n()]/) {
      $end_command->();
      $i++;
    } elsif ($c eq '<' || $c eq '>') {
      # A file descriptor's number before it (`2>`) is part of the redirection.
      ($word, $in_word) = ('', 0) if $in_word && !$redirect && $word =~ /\A\d+\z/;
      $end_word->();
      $i++;
      $i++ while $i < $n && substr($text, $i, 1) =~ /[<>&|]/;
      $redirect = 1;
    } elsif ($c =~ /\s/) {
      $end_word->();
      $i++;
    } elsif ($c eq '#' && !$in_word) {
      my $eol = index $text, "\n", $i;
      $i = $eol < 0 ? $n : $eol;
    } else {
      $word .= $c;
      $in_word = 1;
      $i++;
    }
  }
  $end_command->();
  return @out;
}

# The text of `$(...)` from $start, just past its `(`, to its closing `)`, and the index after.
sub balanced {
  my ($text, $start) = @_;
  my ($depth, $i, $n) = (1, $start, length $text);
  while ($i < $n) {
    my $c = substr $text, $i, 1;
    if ($c eq '\\') { $i += 2; next }
    if ($c eq "'" || $c eq '"') {
      my $close = index $text, $c, $i + 1;
      $i = $close < 0 ? $n : $close + 1;
      next;
    }
    $depth++ if $c eq '(';
    if ($c eq ')' && --$depth == 0) { return (substr($text, $start, $i - $start), $i + 1) }
    $i++;
  }
  return (substr($text, $start), $n);
}

# The text of a backquoted command from $start, just past its backquote, and the index after.
sub backquoted {
  my ($text, $start) = @_;
  my ($i, $n) = ($start, length $text);
  while ($i < $n) {
    my $c = substr $text, $i, 1;
    if ($c eq '\\') { $i += 2; next }
    return (substr($text, $start, $i - $start), $i + 1) if $c eq '`';
    $i++;
  }
  return (substr($text, $start), $n);
}

# A command's words, and the forms left after each word that runs another command, and the
# commands of `sh -c '...'`.
sub forms {
  my ($words, $depth) = @_;
  my @w = @$words;
  shift @w while @w && $w[0] =~ /\A(?:!|\{|\}|if|then|else|elif|fi|do|done|while|until)\z/;
  my @out;
  while (@w) {
    push @out, [@w];
    my $name = $w[0] =~ s{.*/}{}r;
    if ($w[0] =~ /\A[A-Za-z_][A-Za-z0-9_]*=/) {
      shift @w;
      next;
    }
    if ($name =~ /\A(?:sh|bash|zsh|dash|ksh)\z/) {
      for my $j (1 .. $#w - 1) {
        if ($w[$j] =~ /\A-[A-Za-z]*c[A-Za-z]*\z/) {
          push @out, commands($w[$j + 1], $depth + 1);
          last;
        }
      }
      last;
    }
    last unless $name =~ /\A(?:sudo|doas|env|command|exec|nohup|nice|time|builtin)\z/;
    shift @w;
    shift @w while @w && ($w[0] =~ /\A-/ || ($name eq 'env' && $w[0] =~ /\A[A-Za-z_][A-Za-z0-9_]*=/));
  }
  return @out;
}

# A tool's path as the rules see it: absolute, `~` expanded, `.` and `..` removed, and the same
# with links resolved, as Devin gives its own tools' paths (/tmp is /private/tmp on macOS).
sub path_forms {
  my ($path) = @_;
  my $plain = normal(absolute($path));
  my $real = real($plain);
  return defined $real && $real ne $plain ? ($plain, $real) : ($plain);
}

# A rule's glob as patterns matching a path it names or any path in it: `**` any characters,
# `*` and `?` any within one name; once as written and once with its folders' links resolved.
sub glob_patterns {
  my ($glob) = @_;
  my $plain = normal(absolute($glob));
  my @globs = ($plain);
  # The folders before the first name with a wildcard, resolved.
  my ($fixed, $rest) = $plain =~ m{\A(.*?)((?:/[^/]*[*?\[][^/]*.*)?)\z}s;
  my $real = real($fixed eq '' ? '/' : $fixed);
  push @globs, ($real eq '/' ? '' : $real) . $rest if defined $real && $real ne $fixed;
  return map {
    my $re = join '', map {
      $_ eq '/**' ? '(?:/.*)?' : $_ eq '**' ? '.*' : $_ eq '*' ? '[^/]*' : $_ eq '?' ? '[^/]'
        : quotemeta
    } split m{(/\*\*(?=/|\z)|\*\*|\*|\?)}, $_;
    qr{\A$re(?:/.*)?\z}s;
  } @globs;
}

sub absolute {
  my ($path) = @_;
  $path =~ s{\A~(?=/|\z)}{$ENV{HOME} // ''}e;
  return $path if $path =~ m{\A/};
  my $cwd = Cwd::getcwd() // '/';
  return "$cwd/$path";
}

sub normal {
  my ($path) = @_;
  my @parts;
  for my $part (split m{/+}, $path) {
    next if $part eq '' || $part eq '.';
    if ($part eq '..') { pop @parts; next }
    push @parts, $part;
  }
  return '/' . join '/', @parts;
}

# An absolute path with its links resolved, through its deepest folder that exists.
sub real {
  my ($path) = @_;
  my $rest = '';
  while ($path ne '/' && !-e $path) {
    my ($parent, $leaf) = $path =~ m{\A(.*)/([^/]*)\z}s or return undef;
    $rest = "/$leaf$rest";
    $path = $parent eq '' ? '/' : $parent;
  }
  my $real = Cwd::abs_path($path);
  return undef unless defined $real;
  $real = '' if $real eq '/';
  my $out = $real . $rest;
  return $out eq '' ? '/' : $out;
}

# A JSON text's value: objects as hashes, arrays as lists, strings as UTF-8 bytes.
sub json {
  my ($text) = @_;
  my $value = value(\$text);
  $text =~ /\G\s*\z/gc or die "trailing text\n";
  return $value;
}

sub value {
  my ($r) = @_;
  $$r =~ /\G\s+/gc;
  if ($$r =~ /\G\{/gc) {
    my %object;
    $$r =~ /\G\s+/gc;
    return \%object if $$r =~ /\G\}/gc;
    while (1) {
      $$r =~ /\G\s+/gc;
      my $key = string($r);
      $$r =~ /\G\s*:/gc or die "no colon\n";
      $object{$key} = value($r);
      $$r =~ /\G\s+/gc;
      next if $$r =~ /\G,/gc;
      $$r =~ /\G\}/gc or die "unclosed object\n";
      return \%object;
    }
  }
  if ($$r =~ /\G\[/gc) {
    my @array;
    $$r =~ /\G\s+/gc;
    return \@array if $$r =~ /\G\]/gc;
    while (1) {
      push @array, value($r);
      $$r =~ /\G\s+/gc;
      next if $$r =~ /\G,/gc;
      $$r =~ /\G\]/gc or die "unclosed array\n";
      return \@array;
    }
  }
  return string($r) if substr($$r, pos($$r) // 0, 1) eq '"';
  return $1 if $$r =~ /\G(-?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)/gc;
  return $1 eq 'true' ? 1 : $1 eq 'false' ? 0 : undef if $$r =~ /\G(true|false|null)/gc;
  die "not JSON\n";
}

sub string {
  my ($r) = @_;
  # A loop, not one regex: a regex's repeated group stops at Perl's recursion limit, about 65,000
  # characters, which a file's content passes.
  $$r =~ /\G"/gc or die "not a string\n";
  my $raw = '';
  $raw .= $1 while $$r =~ /\G([^"\\]+|\\.)/gcs;
  $$r =~ /\G"/gc or die "not a string\n";
  my %plain = ('"' => '"', '\\' => '\\', '/' => '/', b => "\b", f => "\f", n => "\n", r => "\r",
    t => "\t");
  $raw =~ s{\\u([dD][89abAB][0-9a-fA-F]{2})\\u([dD][c-fC-F][0-9a-fA-F]{2})|\\u([0-9a-fA-F]{4})|\\(.)}{
    defined $1 ? utf8_char(0x10000 + ((hex($1) - 0xD800) << 10) + (hex($2) - 0xDC00))
      : defined $3 ? utf8_char(hex $3)
      : exists $plain{$4} ? $plain{$4} : die "bad escape\n"
  }gse;
  return $raw;
}

sub utf8_char {
  my $char = chr shift;
  utf8::encode($char);
  return $char;
}
