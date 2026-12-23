set -e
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
[ -z "$checkouts" ] || wait "$checkouts" || { echo "couldn't check out the commits over the store" >&2; exit 1; }