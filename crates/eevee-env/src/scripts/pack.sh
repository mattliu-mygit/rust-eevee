if command -v zstd >/dev/null 2>&1; then z=zst; else z=gz; fi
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
for t in $packs; do wait "$t" || { echo "couldn't archive the store's folders" >&2; exit 1; }; done