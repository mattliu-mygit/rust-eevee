while IFS= read -r line; do
  export "${line%%=*}=${line#*=}"
  set -- "$@" "${line%%=*}"
done
patterns=$(mktemp) || exit 125
for name; do
  eval "value=\${$name-}"
  printf '%s\n' "$value" | awk 'length($0) >= 8' > "$patterns"
  if [ -s "$patterns" ]; then
    grep -rlF -f "$patterns" -- . 2>/dev/null | while IFS= read -r file; do
      printf '%s\t%s\n' "$name" "${file#./}"
    done
  fi
done
rm -f "$patterns"