#!/bin/bash
# Compare the size of RustyRAR's Ultra 7Z archives with 7-Zip's best (-mx=9) on two sets of files
# from this repository. Fails if RustyRAR is more than 5% larger on one of them.
set -euo pipefail

cd "$(dirname "$0")/.."
command -v 7z >/dev/null || { echo "7z is not installed" >&2; exit 2; }
cargo build --release --quiet -p rustyrar-cli
rustyrar="$PWD/target/release/rustyrar"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/source/desktop" "$work/mixed"
for crate in crates/*/; do
    mkdir -p "$work/source/$crate"
    cp -R "${crate}src" "$work/source/$crate"
done
cp -R desktop/src "$work/source/desktop"
cp "$rustyrar" "$work/source"
cp -R .github/assets website docs design-system "$work/mixed"

# Everything is packed at the same time.
cd "$work"
jobs=()
for set in source mixed; do
    "$rustyrar" create "$set-ours.7z" "$set" --level ultra >"$set-ours.log" 2>&1 &
    jobs+=($!)
    7z a -mx=9 "$set-7zip.7z" "$set" >"$set-7zip.log" 2>&1 &
    jobs+=($!)
done
for job in "${jobs[@]}"; do
    wait "$job" || { cat ./*.log >&2; exit 2; }
done

result=0
printf '%-8s %12s %12s %12s %9s\n' set files ultra "7-zip -mx=9" ratio
for set in source mixed; do
    files=$(find "$set" -type f -exec cat {} + | wc -c | tr -d ' ')
    ours=$(wc -c <"$set-ours.7z" | tr -d ' ')
    theirs=$(wc -c <"$set-7zip.7z" | tr -d ' ')
    ratio=$(awk -v a="$ours" -v b="$theirs" 'BEGIN { printf "%.2f%%", a * 100 / b }')
    printf '%-8s %12s %12s %12s %9s\n' "$set" "$files" "$ours" "$theirs" "$ratio"
    if ((ours * 100 > theirs * 105)); then
        echo "$set: more than 5% larger than 7-Zip" >&2
        result=1
    fi
    7z t "$set-ours.7z" >/dev/null || { echo "$set: 7-Zip cannot read it" >&2; result=1; }
done
exit $result
