#!/bin/bash
# Idle memory after 1, 10 and 40 turns with 44 KB of tool output each (macOS), or 12 KB
# with `separate`, where a command shows no more.
# Usage: scripts/measure-memory.sh path/to/odla [separate]
# Then PASS or FAIL for limits that a debug build stays below, too. What it takes at
# first is 3.2 MB with the quick profile, and a turn adds 48 KB: its output, kept once.
FIRST=5000 TURN=75 # KB
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(mktemp -d); mkdir $T/work; cd $T/work; mkfifo $T/in; mkdir $T/home; [ "$2" != separate ] || echo 'defaults.tools = "separate"' > $T/home/init.lua
python3 -I "$here/mock-server.py" $T/port & mock=$!; while [ ! -s $T/port ]; do sleep 0.1; done
ODLE_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat $T/port) $B -m openrouter/z-ai/glm-5.3-flash < $T/in > $T/out 2>&1 & p=$!
exec 3>$T/in
for t in 1 10 40; do while [ $((i+=1)) -le $t ]; do echo "bigtool $i" >&3; done; i=$t
 for w in $(seq 150); do [ $(grep -c LAST-LINE $T/out) -ge $t ] && break; sleep .2; done; sleep .5
 kb=$(footprint -f bytes $p | awk '/Footprint: /{sub(/.*Footprint: /,""); print int($1/1024); exit}'); replies=$(grep -c LAST-LINE $T/out)
 echo "MEM after $t turns with 44 KB tool output each: $(ps -o rss= -p $p | awk '{printf "%.0f MB rss",$1/1024}') Footprint: $kb KB session $(du -k $T/home/sessions/*/*.jsonl | cut -f1) KB replies $replies"
 all="$all$replies/"; eval "kb$t=\${kb:-0}"; done
exec 3>&-; kill $mock
# below <name> <KB> <limit>: nothing measured is a failure, too.
below(){ if [ $2 -gt 0 ] && [ $2 -le $3 ]; then echo "PASS $1: $2 KB"; else echo "FAIL $1: $2 KB, want 1 to $3"; fi; }
[ "$all" = 1/10/40/ ] && echo "PASS every turn was answered" || echo "FAIL every turn was answered: got $all, want 1/10/40/"
below "memory after a turn" $kb1 $FIRST
below "memory that each further turn adds" $(((kb40-kb10)/30)) $TURN
