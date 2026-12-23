set -e
rm -rf @ARCHIVES@
mkdir @ARCHIVES@
for p; do
  [ -e "$p" ] || continue
  printf '%s\n' "$p" >> @ARCHIVES@/deps.path
done
@PACK@