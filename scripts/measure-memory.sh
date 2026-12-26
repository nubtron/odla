#!/bin/bash
# Idle memory after 1, 10 and 40 turns with 44 KB of tool output each (macOS).
# Usage: scripts/measure-memory.sh path/to/odle [separate]
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(mktemp -d); mkdir $T/work; cd $T/work; mkfifo $T/in; mkdir $T/home; [ "$2" != separate ] || echo 'models: {"*": {tools: separate}}' > $T/home/models.yaml
python3 -I "$here/mock-server.py" $T/port & mock=$!; while [ ! -s $T/port ]; do sleep 0.1; done
ODLE_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat $T/port) $B -m openrouter/z-ai/glm-5.3-flash < $T/in > $T/out 2>&1 & p=$!
exec 3>$T/in
for t in 1 10 40; do while [ $((i+=1)) -le $t ]; do echo "bigtool $i" >&3; done; i=$t
 for w in $(seq 150); do [ $(grep -c LAST-LINE $T/out) -ge $t ] && break; sleep .2; done; sleep .5
 echo "MEM after $t turns with 44 KB tool output each: $(ps -o rss= -p $p | awk '{printf "%.0f MB rss",$1/1024}') $(footprint $p | grep -m1 -o 'Footprint: [0-9.]* [KMG]B') session $(du -k $T/home/sessions/*/*.jsonl | cut -f1) KB replies $(grep -c LAST-LINE $T/out)"; done
exec 3>&-; kill $mock
