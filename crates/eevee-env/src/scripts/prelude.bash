ee_note() { printf 'setup: %s\n' "$*"; }
ee_limit() {
  local ee_seconds=$1
  shift
  if command -v timeout >/dev/null 2>&1; then timeout -k 10 "$ee_seconds" "$@"; else "$@"; fi
}
ee_nearest() {
  local ee_files=$1 ee_out= ee_d ee_f
  shift
  for ee_d in "$@"; do
    while :; do
      for ee_f in $ee_files; do
        if [ -f "$ee_checkout/$ee_d/$ee_f" ]; then
          case $'\n'"$ee_out" in
            *$'\n'"$ee_d"$'\n'*) ;;
            *) ee_out="$ee_out$ee_d"$'\n' ;;
          esac
          break 2
        fi
      done
      [ "$ee_d" = . ] && break
      case $ee_d in
        */*) ee_d=${ee_d%/*} ;;
        *) ee_d=. ;;
      esac
    done
  done
  printf '%s' "$ee_out"
}
ee_all() {
  local ee_names=() ee_f ee_p
  for ee_f in $1; do ee_names+=(-o -name "$ee_f"); done
  find "$ee_checkout" -mindepth 1 \( @SKIPPED@ \) -prune \
    -o -type f \( "${ee_names[@]:1}" \) -print 2>/dev/null |
    while IFS= read -r ee_p; do
      ee_p=${ee_p#"$ee_checkout"}
      ee_p=${ee_p#/}
      dirname "$ee_p"
    done | LC_ALL=C sort -u
}
ee_install() {
  local ee_tool=$1 ee_dir=$2 ee_seconds=$3 ee_token=$4 ee_program=$5 ee_where ee_f ee_found= ee_status ee_started
  if [ "$ee_dir" = . ]; then ee_where="at the checkout's root"; else ee_where="in $ee_dir"; fi
  for ee_f in $6; do
    if [ -f "$ee_checkout/$ee_dir/$ee_f" ]; then ee_found=1; fi
  done
  if [ -z "$ee_found" ]; then
    ee_note "$ee_tool $ee_where: skipped, the folder holds no ${6// / or }"
    return 0
  fi
  if ! command -v "$ee_program" >/dev/null 2>&1; then
    ee_note "$ee_tool $ee_where: skipped, the image has no $ee_program"
    return 0
  fi
  if [ -n "$ee_token" ] && [ -z "${!ee_token:-}" ]; then
    ee_note "$ee_tool $ee_where: skipped, setup secret $ee_token is missing"
    return 0
  fi
  ee_started=$SECONDS
  (
    cd "$ee_checkout/$ee_dir" || exit 1
    for ee_s in ${ee_secrets[@]+"${ee_secrets[@]}"}; do
      if [ "$ee_s" != "$ee_token" ]; then unset "$ee_s" 2>/dev/null; fi
    done
    "ee_$ee_tool" "$ee_seconds" "$ee_token"
  ) </dev/null >&2
  ee_status=$?
  case $ee_status in
    0) ee_note "$ee_tool $ee_where: installed in $((SECONDS - ee_started)) s" ;;
    124 | 137) ee_note "$ee_tool $ee_where: stopped after $ee_seconds s, so its dependencies may be missing" ;;
    *) ee_note "$ee_tool $ee_where: failed, exiting $ee_status (its output is on standard error), so its dependencies may be missing" ;;
  esac
  return 0
}
ee_each() {
  local ee_dir ee_any=
  while IFS= read -r ee_dir; do
    [ -n "$ee_dir" ] || continue
    ee_any=1
    ee_install "$1" "$ee_dir" "$2" "$3" "$4" "$5"
  done <<EE_PROJECTS
$6
EE_PROJECTS
  if [ -z "$ee_any" ]; then ee_note "$1: $7"; fi
}
ee_run() {
  local ee_status
  if [ -n "$2" ]; then ee_limit "$2" bash -c "$3" </dev/null; else bash -c "$3" </dev/null; fi
  ee_status=$?
  if [ "$ee_status" -ne 0 ]; then
    if [ -n "$2" ] && { [ "$ee_status" = 124 ] || [ "$ee_status" = 137 ]; }; then
      ee_note "step $1 (run): stopped after $2 s; the setup stops here"
    else
      ee_note "step $1 (run): failed, exiting $ee_status; the setup stops here"
    fi
    exit "$ee_status"
  fi
}
