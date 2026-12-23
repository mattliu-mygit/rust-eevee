before=$(du -sk "$@" 2>/dev/null | awk '{s+=$1} END {print s+0}')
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
echo "pruned $((before - after)) KiB"