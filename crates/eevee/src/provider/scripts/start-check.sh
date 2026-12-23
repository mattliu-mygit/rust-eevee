unset "$1"
top=$2 start=$3 answer=$4 empty=$5
shift 5
if [ -n "$start" ]; then
  d=$start
  while :; do
    if [ "$d" != "$top" ] && [ -L "$d" ]; then exit 4; fi
    [ -d "$d" ] || exit 3
    i=10
    for n in "$@"; do
      p=$d rest=$n
      while :; do
        part=${rest%%/*}
        p=$p/$part
        if [ "$part" = "$rest" ]; then
          if [ -e "$p" ] || [ -L "$p" ]; then exit $i; fi
          break
        fi
        rest=${rest#*/}
        if [ -L "$p" ]; then exit $i; fi
        [ -e "$p" ] || break
        [ -d "$p" ] || exit $i
      done
      i=$((i+1))
    done
    [ "$d" = "$top" ] && break
    d=${d%/*}
  done
  if [ "$empty" = 1 ]; then
    for f in "$start"/* "$start"/.*; do
      case ${f##*/} in .|..) continue ;; esac
      if [ -e "$f" ] || [ -L "$f" ]; then exit 6; fi
    done
  fi
fi
if [ -n "$answer" ] && { [ -e "$answer" ] || [ -L "$answer" ]; }; then exit 5; fi
exit 0
