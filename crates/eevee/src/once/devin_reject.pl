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
# and their options (`sudo -u root`, `env`, `nice -n 10`, `timeout 5`, `xargs`, `NAME=value`).
if ($tool eq 'exec' && defined $input->{command} && !ref $input->{command}) {
  my $command = $input->{command};
  for my $words (commands($command, 0)) {
    for my $rule (@exec) {
      reject('The command `' . short($command) . '`', $rule->[0]) if starts($words, $rule->[1]);
    }
  }
}

# A path is rejected when a rule's glob matches it or a folder holding it: Read rules for every
# tool's path, Write rules for every tool's but the reading ones'. A tool's path is its
# `file_path`, `path`, or `notebook_path`, or a file a patch it is given names (`apply_patch`'s
# `*** Update File: <path>`).
my $reads = $tool =~ /\A(?:read|notebook_read|grep|glob|ls)\z/;
my @named = grep { defined && !ref && length } map { $input->{$_} } qw(file_path path notebook_path);
unless ($reads) {
  for my $value (grep { defined && !ref } values %$input) {
    push @named, $1 while $value =~ /^\*\*\* (?:Add File|Update File|Delete File|Move to): ?(.+?)[ \t]*$/mg;
  }
}
for my $path (@named) {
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
# targets are dropped, and so are heredocs' bodies but the substitutions an unquoted one's holds
# (`$(...)`, backquotes). Not a shell: `eval`, aliases, functions, and variables are not followed.
sub commands {
  my ($text, $depth) = @_;
  return () if $depth > 8;
  my (@out, @words, @heredocs);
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
      # The bodies of the line's heredocs follow its end.
      if ($c eq "\n") {
        for my $heredoc (splice @heredocs) {
          my ($body, $next) = heredoc_body($text, $i, @$heredoc);
          push @out, substitutions($body, $depth) unless $heredoc->[1];
          $i = $next;
        }
      }
    } elsif ($c eq '<' || $c eq '>') {
      # A file descriptor's number before it (`2>`) is part of the redirection.
      ($word, $in_word) = ('', 0) if $in_word && !$redirect && $word =~ /\A\d+\z/;
      $end_word->();
      my $from = $i;
      $i++;
      $i++ while $i < $n && substr($text, $i, 1) =~ /[<>&|]/;
      my @heredoc = substr($text, $from, $i - $from) eq '<<' ? heredoc_word($text, $i) : ();
      if (@heredoc) {
        $i = pop @heredoc;
        push @heredocs, \@heredoc;
      } else {
        $redirect = 1;
      }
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
  my @heredocs;
  while ($i < $n) {
    my $c = substr $text, $i, 1;
    if ($c eq '\\') { $i += 2; next }
    # A heredoc's body, which may hold quotes and parentheses of its own, is skipped.
    if ($c eq '<' && substr($text, $i, 3) =~ /\A<<[^<]/) {
      my @heredoc = heredoc_word($text, $i + 2);
      if (@heredoc) {
        $i = pop @heredoc;
        push @heredocs, \@heredoc;
        next;
      }
    }
    if ($c eq "\n" && @heredocs) {
      $i++;
      for my $heredoc (splice @heredocs) {
        (undef, $i) = heredoc_body($text, $i, @$heredoc);
      }
      next;
    }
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

# At $i, just past a heredoc's `<<`: its delimiter, whether it was quoted (`'EOF'`, `"EOF"`,
# `\EOF`), which leaves its body unexpanded, whether `<<-` strips the body's leading tabs, and the
# index after it; nothing when no delimiter follows.
sub heredoc_word {
  my ($text, $i) = @_;
  pos($text) = $i;
  $text =~ /\G(-?)[ \t]*(?:'([^']*)'|"([^"]*)"|(\\?)([^\s;&|<>()'"]+))/gc or return;
  return ($2 // $3 // $5, defined $2 || defined $3 || $4 ne '', $1 ne '', pos $text);
}

# From $i, the start of a heredoc's body, to its delimiter's line: the body, and the index after
# that line.
sub heredoc_body {
  my ($text, $i, $word, $quoted, $tabs) = @_;
  my ($body, $n) = ('', length $text);
  while ($i < $n) {
    my $eol = index $text, "\n", $i;
    $eol = $n if $eol < 0;
    my $line = substr $text, $i, $eol - $i;
    $i = $eol + 1;
    $line =~ s/\A\t+// if $tabs;
    return ($body, $i) if $line eq $word;
    $body .= "$line\n";
  }
  return ($body, $n);
}

# The commands of the substitutions in a heredoc's body: `$(...)` and backquotes.
sub substitutions {
  my ($text, $depth) = @_;
  my ($i, $n, @out) = (0, length $text);
  while ($i < $n) {
    my $c = substr $text, $i, 1;
    if ($c eq '\\') {
      $i += 2;
    } elsif ($c eq '$' && substr($text, $i + 1, 1) eq '(') {
      my ($inner, $next) = balanced($text, $i + 2);
      push @out, commands($inner, $depth + 1);
      $i = $next;
    } elsif ($c eq '`') {
      my ($inner, $next) = backquoted($text, $i + 1);
      push @out, commands($inner, $depth + 1);
      $i = $next;
    } else {
      $i++;
    }
  }
  return @out;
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

# A command's words, and the forms that start where a command may: after a `NAME=value`, and
# after a word that runs another command (`sudo`, `env`, `nice`, `timeout`, `xargs`, ...) at its
# first word that isn't an option, and at each next one while the word before is an option or this
# one a number, which may be a value (`sudo -u root pkill x` holds `root pkill x` and `pkill x`,
# `timeout 5 pkill x` `5 pkill x` and `pkill x`, but `xargs grep pkill` only `grep pkill`); and the
# commands of `sh -c '...'`. `command -v` only looks a command up.
sub forms {
  my ($words, $depth) = @_;
  my @w = @$words;
  shift @w while @w && $w[0] =~ /\A(?:!|\{|\}|if|then|else|elif|fi|do|done|while|until)\z/;
  my (@out, %starts);
  $starts{0} = 1 if @w;
  for my $i (0 .. $#w) {
    next unless $starts{$i};
    push @out, [@w[$i .. $#w]];
    my $name = $w[$i] =~ s{.*/}{}r;
    if ($w[$i] =~ /\A[A-Za-z_][A-Za-z0-9_]*=/) {
      $starts{$i + 1} = 1;
    } elsif ($name =~ /\A(?:sudo|doas|env|command|exec|nohup|nice|time|timeout|builtin|xargs)\z/) {
      for my $j ($i + 1 .. $#w) {
        last if $name eq 'command' && $w[$j] =~ /\A-[A-Za-z]*[vV]/;
        next if $w[$j] =~ /\A-/;
        $starts{$j} = 1;
        last unless $w[$j - 1] =~ /\A-/ || $w[$j] =~ /\A\d+(?:\.\d+)?[smhd]?\z/;
      }
    } elsif ($name =~ /\A(?:sh|bash|zsh|dash|ksh)\z/) {
      for my $j ($i + 1 .. $#w - 1) {
        if ($w[$j] =~ /\A-[A-Za-z]*c[A-Za-z]*\z/) {
          push @out, commands($w[$j + 1], $depth + 1);
          last;
        }
      }
    }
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
