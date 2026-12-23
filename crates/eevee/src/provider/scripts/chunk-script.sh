f=$1 o=$2 n=$3
[ -f "$f" ] || exit 125
h=$(tail -c +$((o + 1)) "$f" | head -c "$n" | sha256sum) || exit 125
echo "${h%% *}"
tail -c +$((o + 1)) "$f" | head -c "$n" | base64