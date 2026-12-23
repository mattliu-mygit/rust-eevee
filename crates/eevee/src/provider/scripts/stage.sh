d=$1 c=$2; shift 2
for t in gzip tee sha256sum base64 wc cut cat rm mkdir; do command -v "$t" >/dev/null || exit 125; done
mkdir -p tmp && rm -rf "$d" && mkdir -m 700 "$d" || exit 125
{ "$@"; echo $? >"$d/code"; } | gzip -1 | tee "$d/staged" | sha256sum >"$d/sum"
r=$(cat "$d/code") || r=125
if [ "$r" != 0 ]; then gzip -dc <"$d/staged"; rm -rf "$d"; exit "$r"; fi
s=$(wc -c <"$d/staged") && h=$(cut -c1-64 "$d/sum") || { rm -rf "$d"; exit 125; }
s=$((s))
if [ "$s" -le "$c" ]; then echo "inline $s $h"; base64 <"$d/staged"; rm -rf "$d"; else echo "staged $s $h"; fi