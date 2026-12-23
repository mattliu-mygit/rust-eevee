unset "$1"
id=$2 as=$3
shift 3
command -v id >/dev/null 2>&1 || exit 25
[ "$(id -u)" = 0 ] || exit 20
perl -e "$as" -- "$id" sh -c '
[ "$(id -u)" = "$1" ] && [ "$(id -g)" = "$1" ] && [ "$(id -G)" = "$1" ] || exit 22
if { true >>"/proc/$2/fd/1"; } 2>/dev/null; then exit 23; fi
exit 0' sh "$id" "$$" </dev/null >/dev/null 2>&1
checked=$?
case $checked in 0) ;; 22|23) exit $checked ;; *) exit 21 ;; esac
if [ $# -gt 0 ]; then chown -R -h "$id:$id" -- "$@" >/dev/null 2>&1 || exit 24; fi
exit 0
