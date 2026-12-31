#!/bin/bash
# Runs every check script at the same time, and reports together at the end.
# Usage: scripts/check-all.sh [path/to/odla]
# CHECK_JOBS limits how many run at once (default: 4; 0 for all of them). The
# tmux-based scripts already run their parts at the same time, so more than a
# few at once only starves their waits. The check
# scripts print PASS or FAIL and exit 0 either way, so this counts the FAILs:
# it exits 1 if any check failed, and then shows those scripts' output.
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "${1:-target/debug/odla}") || exit 1
out=$(mktemp -d); trap 'rm -rf "$out"' EXIT
start=$(date +%s); limit=${CHECK_JOBS:-4}; running=0
run(){
    local name=$1; shift; local t0=$(date +%s)
    ( "$@" > "$out/$name.log" 2>&1; echo $? > "$out/$name.code"; echo $(( $(date +%s) - t0 )) > "$out/$name.time" ) &
    running=$((running + 1))
    if [ "$limit" -gt 0 ] && [ "$running" -ge "$limit" ]; then wait -n; running=$((running - 1)); fi
}
checks="acp agents decide extensions mcp session sleep tmux trust tui"
for part in $checks; do run "check-$part" "$here/check-$part.sh" "$B"; done
run check-tui-separate "$here/check-tui.sh" "$B" separate
wait
failed=""
for name in $(for part in $checks; do echo "check-$part"; done) check-tui-separate; do
    p=$(grep -c '^PASS' "$out/$name.log"); f=$(grep -c '^FAIL' "$out/$name.log"); code=$(cat "$out/$name.code")
    printf '%-18s %4ss PASS=%s FAIL=%s\n' "$name" "$(cat "$out/$name.time")" "$p" "$f"
    if [ "$f" -gt 0 ] || [ "$code" -ne 0 ]; then failed="$failed $name"; fi
done
echo "all checks: $(( $(date +%s) - start ))s wall"
[ -z "$failed" ] || { for name in $failed; do echo "=== $name"; cat "$out/$name.log"; done; exit 1; }
