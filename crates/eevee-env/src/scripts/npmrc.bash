ee_npmrc() {
  [ -n "$1" ] || return 0
  local ee_rc ee_own ee_registries ee_r
  # Not local: the trap runs as the install's subshell ends, after this function returned.
  ee_npmrc_dir=$(mktemp -d "${TMPDIR:-/tmp}/eevee-env.XXXXXX") || return
  trap 'rm -rf "$ee_npmrc_dir"' EXIT
  ee_rc="$ee_npmrc_dir/npmrc"
  ee_own=${NPM_CONFIG_USERCONFIG:-${npm_config_userconfig:-$HOME/.npmrc}}
  if [ -f "$ee_own" ]; then cat "$ee_own" > "$ee_rc"; else : > "$ee_rc"; fi
  ee_registries=$(sed -n -E 's/^[[:space:]]*(@[^:=[:space:]]+:)?registry[[:space:]]*=[[:space:]]*([^[:space:];#]+).*/\2/p' .npmrc 2>/dev/null)
  if [ -z "$ee_registries" ]; then
    ee_registries=${npm_config_registry:-${NPM_CONFIG_REGISTRY:-https://registry.npmjs.org/}}
  fi
  while IFS= read -r ee_r; do
    [ -n "$ee_r" ] || continue
    ee_r=${ee_r#*:}
    ee_r=${ee_r%/}
    printf '%s/:_authToken=${%s}\n' "$ee_r" "$1" >> "$ee_rc"
  done <<EE_REGISTRIES
$ee_registries
EE_REGISTRIES
  unset npm_config_userconfig
  export NPM_CONFIG_USERCONFIG="$ee_rc"
}
