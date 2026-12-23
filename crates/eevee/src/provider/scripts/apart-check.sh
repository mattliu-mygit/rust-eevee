id=$1 agent=$2 as=$3
shift 3
command -v id >/dev/null 2>&1 || exit 25
[ "$(id -u)" = 0 ] || exit 20
case $id in ''|*[!0-9]*) exit 27 ;; esac
[ "$id" -ne 0 ] && [ "$id" -lt 4294967295 ] || exit 27
for other in "$agent" "$@"; do
  case $other in ''|*[!0-9]*) exit 27 ;; esac
  [ "$id" -ne "$other" ] || exit 27
done
canary=$(mktemp -d) || exit 28
held=
trap 'for h in $held; do kill "$h" 2>/dev/null; done; rm -rf "$canary"' EXIT
{ mkdir "$canary/root" && printf x >"$canary/root/file" && chmod 755 "$canary" &&
  chmod 700 "$canary/root" && chmod 600 "$canary/root/file"; } >/dev/null 2>&1 || exit 28
for other in "$agent" "$@"; do
  [ -d "$canary/$other" ] && continue
  { mkdir "$canary/$other" && printf x >"$canary/$other/file" && chmod 700 "$canary/$other" &&
    chmod 600 "$canary/$other/file" && chown -R "$other:$other" "$canary/$other"; } \
    >/dev/null 2>&1 || exit 28
  perl -e "$as" -- "$other" sleep 60 </dev/null >/dev/null 2>&1 &
  pid=$!
  held="$held $pid"
  if [ -d /proc/self ]; then
    i=0
    until [ "$(awk '/^Uid:/ {print $2; exit}' "/proc/$pid/status" 2>/dev/null)" = "$other" ]; do
      i=$((i + 1))
      [ "$i" -le 100 ] || exit 29
      sleep 0.05
    done
  fi
done
{ printf '%s\n' "$canary/root/file"
  for other in "$agent" "$@"; do printf '%s\n' "$canary/$other/file"; done
  for home in /tmp/eevee-run-*/home; do [ -d "$home" ] && find "$home" -type f 2>/dev/null; done
} | perl -e "$as" -- "$id" sh -c '
[ "$(id -u)" = "$1" ] && [ "$(id -g)" = "$1" ] && [ "$(id -G)" = "$1" ] || exit 22
if [ "$2" != 0 ] && head -c 1 "/proc/$2/environ" >/dev/null 2>&1; then exit 23; fi
for f in /proc/[0-9]*/environ; do
  p=${f#/proc/}; p=${p%/environ}
  u=$(awk "/^Uid:/ {print \$2; exit}" "/proc/$p/status" 2>/dev/null) || continue
  [ -n "$u" ] && [ "$u" != "$1" ] || continue
  if head -c 1 "$f" >/dev/null 2>&1; then exit 24; fi
done
while IFS= read -r f; do
  if head -c 1 -- "$f" >/dev/null 2>&1; then exit 26; fi
done
exit 0' sh "$id" "$$" >/dev/null 2>&1
checked=$?
case $checked in 0|22|23|24|26) exit $checked ;; *) exit 21 ;; esac
