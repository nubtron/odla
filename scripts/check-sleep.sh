#!/bin/bash
# Checks /sleep, `sleep_after` and odla-ghost, in its own tmux server and with a mock model.
# Usage: scripts/check-sleep.sh path/to/odla, with odla-ghost beside it
#        scripts/check-sleep.sh path/to/odla migration path/to/old/odle
# Its parts do not depend on each other, so they run at the same time.
if [ $# = 1 ]; then
    out=$(mktemp -d)
    for part in key paste resize message lock timer busy missing broken keys; do "$0" "$1" $part > "$out/$part" 2>&1 & done
    wait; cat "$out"/*; rm -r "$out"; exit
fi
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(realpath "$(mktemp -d)"); mkdir -p "$T/one" "$T/two" "$T/home"
unset TMUX TMUX_PANE ODLA_CHILD
X(){ tmux -L "odlasleep-$$" -f /dev/null "$@"; }
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown
trap 'X kill-server 2>/dev/null; kill $mock; rm -rf "$T"' EXIT
until [ -s "$T/port" ]; do sleep .1; done
export OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") PS1='$ '
state=$T/home
if [ "$2" = migration ]; then
    old=$(realpath "$3") || exit 1
    if ! "$old" --version | grep -q '^odle ' || [ ! -x "$(dirname "$old")/odle-ghost" ]; then
        echo "FAIL migration needs an old odle and its odle-ghost"; exit 1
    fi
    # Report the new binary from Cargo without building or installing on this host.
    mkdir -p "$T/bin" "$T/.odle"
    cat > "$T/bin/cargo" <<EOF
#!/bin/sh
echo '{"reason":"compiler-artifact","target":{"name":"odla"},"executable":"$B"}'
EOF
    chmod +x "$T/bin/cargo"
    export HOME=$T PATH=$T/bin:$PATH ODLA_RELOAD_FROM=$T
    unset ODLA_HOME ODLE_HOME
    state=$T/.odle
else
    export ODLA_HOME=$state
fi
echo '{"/": true}' > "$state/trust.json"
echo 'default_model = "openrouter/z-ai/glm-5.3-flash" show_results = true' > "$state/init.lua"
[ "$2" != timer ] || echo 'sleep_after = 0.03' >> "$T/home/init.lua"
if [ "$2" = keys ]; then
    # Not through a broker, so the tokens are this odla's own to keep over sleep:
    # two of them, more together than one pipe of 4096 bytes holds.
    export ODLA_NO_MCP_BROKER=1
    cat > "$T/token.sh" <<EOF
#!/bin/sh
echo run >> "$T/runs"
printf 'x%.0s' \$(seq 3000)
EOF
    chmod +x "$T/token.sh"
    cat > "$T/home/mcp.json" <<EOF
{"mcpServers": {"sig": {"command": "python3", "args": ["-I", "$here/mock-mcp.py", "stdio"], "env": {"KEY": "!$T/token.sh a", "KEY2": "!$T/token.sh b"}}}}
EOF
fi
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; for p in $(X list-panes -a -F '#{pane_id}'); do echo "--- $p"; X capture-pane -p -J -t "$p" -S -; done; fi; }
# until_is <seconds> <want> <command...>: what the command prints, once it is that or time is up.
until_is(){ local end=$((SECONDS+$1)) want=$2 got; shift 2; while got=$("$@"); [ "$got" != "$want" ] && [ $SECONDS -lt $end ]; do sleep .05; done; echo "$got"; }
shown(){ X capture-pane -p -J -t "$1" -S - | grep -cF -- "$2"; }
wrapped(){ X capture-pane -p -t %0 -S - | grep -c '^narrow, with code in it\.'; }
status(){ X show-options -pqv -t "$1" @pi_agent_status | sed 's/done-unseen/ready/'; }
# Of the odla or the ghost that a shell in the pane started.
pid(){ pgrep -P "$(X display -p -t "$1" '#{pane_pid}')"; }
runs(){ basename "$(ps -o comm= -p "$(pid "$1")")"; }
say(){ X send-keys -t "$1" -l "$2"; X send-keys -t "$1" Enter; }
prompts(){ cat "$T"/home/sessions/*/*.jsonl | grep -c '"role":"user"'; }
open(){ say "$1" "$B --hide-compact"; until_is 5 ready status "$1" > /dev/null; }
hello(){ say "$1" hello; until_is 5 1 shown "$1" LAST-LINE > /dev/null; until_is 5 ready status "$1" > /dev/null; }
asleep(){ say "$1" /sleep; ok "it sleeps" "$(until_is 5 odla-ghost runs "$1")/$(shown "$1" ' · asleep')" odla-ghost/1; }
X new-session -d -x 150 -y 50 -c "$T/one" "bash --norc"
[ "$2" = migration ] || open %0

case $2 in
migration)
owned(){ X list-panes -a -f "#{==:#{@$1_owner},%0}" -F '#{pane_id}'; }
marker(){ X show-options -pqv -t "$2" "@$1_session_resurrect_v1"; }
command_in(){ X display -p -t "$1" '#{pane_current_command}'; }
say %0 "'$old' --hide-compact"; until_is 5 ready status %0 > /dev/null
hello %0
say %0 "lua:trigger('rename-check', {at = '+1h', run = 'true'}); agent('legacy child', {cwd = '$T/two'})"
child=$(until_is 5 %1 owned odle)
ok "Odle started a child" "$child" %1
[ "$child" = %1 ] || exit 1
until_is 8 1 shown "$child" LAST-LINE > /dev/null
until_is 5 ready status "$child" > /dev/null
until_is 5 ready status %0 > /dev/null
say "$child" /sleep
ok "the old child sleeps" "$(until_is 5 odle-ghost command_in "$child")" odle-ghost
parent_before=$(marker odle %0); child_before=$(marker odle "$child"); parent_pid=$(pid %0)
ok "both old sessions were saved in the legacy home" "$(find "$state/sessions" -name '*.jsonl' | wc -l | tr -d ' ')" 2
X new-window -d -c "$T/two" "bash --norc"; open %2
say %2 '/reload-quick all'
ok "Odla hands off both peers" "$(until_is 10 1 shown %2 '2 other sessions reload once they are free.')" 1
ok "the old parent becomes Odla in place" "$(until_is 10 1 shown %0 'Reloaded Odla.')/$(runs %0)/$(pid %0)" "1/odla/$parent_pid"
ok "the old ghost wakes and becomes Odla" "$(until_is 10 1 shown "$child" 'Reloaded Odla.')/$(command_in "$child")" 1/odla
ok "the same session files are open" "$(marker odla %0)/$(marker odla "$child")" "$parent_before/$child_before"
ok "both session markers are present" "$([ -n "$parent_before" ] && [ -n "$child_before" ] && echo yes)" yes
ok "the child still belongs to the parent" "$(owned odla)" "$child"
say %0 /triggers
ok "the old trigger is loaded" "$(until_is 5 1 shown %0 'rename-check · once')" 1
say %0 "lua:agent_send('$child', 'after the rename')"
ok "the parent can still send to the child" "$(until_is 5 1 shown "$child" 'after the rename')" 1
until_is 5 ready status %0 > /dev/null
say %0 /quit; until_is 5 "" pid %0 > /dev/null
# No running process should still hold or write state when the directory moves.
say %2 /quit; until_is 5 "" pid %2 > /dev/null
X kill-pane -t "$child" 2>/dev/null || :
mv "$T/.odle" "$T/.odla"
X new-window -d -c "$T/one" "bash --norc"; say %3 "'$B' --continue --hide-compact"
ok "the conversation reopens from the new home" "$(until_is 5 1 shown %3 '› hello')" 1
id(){ printf '%s' "$1" | python3 -I -c 'import base64,json,sys; s=sys.stdin.read(); print(json.loads(base64.urlsafe_b64decode(s+"="*(-len(s)%4)))["sessionId"])'; }
ok "it is the same conversation" "$(id "$(marker odla %3)")" "$(id "$parent_before")"
say %3 /triggers
ok "its trigger moved with it" "$(until_is 5 1 shown %3 'rename-check · once')" 1
ok "nothing recreated the old home" "$([ ! -e "$T/.odle" ] && echo yes)" yes
;;
key)
say %0 /sleep; ok "not without a session" "$(until_is 5 1 shown %0 'Not now: ')/$(runs %0)" 1/odla
hello %0; before=$(pid %0); asleep %0
ok "in the same process" "$(pid %0)" "$before"
X send-keys -t %0 x; ok "a key wakes it" "$(until_is 5 odla runs %0)" odla
ok "and is not lost" "$(until_is 5 1 shown %0 '› x')" 1
ok "in the same process again" "$(pid %0)" "$before"
ok "nothing is shown twice" "$(shown %0 '› hello')/$(shown %0 LAST-LINE)/$(shown %0 asleep)/$(shown %0 'glm-5.3-flash 1M')" 1/1/0/1
X send-keys -t %0 BSpace; say %0 again; ok "it goes on" "$(until_is 5 2 shown %0 LAST-LINE)" 2; until_is 5 ready status %0 > /dev/null
say %0 '!!echo files-$(ls /dev/fd | wc -l | tr -d " ") sparing-$(env | grep -c MallocSpace)'; new=$(until_is 5 1 shown %0 '  files-' > /dev/null; X capture-pane -p -t %0 | grep -o '^  files-.*')
ok "commands get nothing of it" "$new" "  files-5 sparing-0"
X send-keys -t %0 C-o; until_is 5 1 shown %0 'results hidden' > /dev/null; asleep %0; X send-keys -t %0 x; until_is 5 1 shown %0 '› x' > /dev/null
ok "results stay hidden" "$(shown %0 'results hidden')" 1; X send-keys -t %0 BSpace C-o; until_is 5 0 shown %0 'results hidden' > /dev/null
asleep %0; X send-keys -t %0 C-d; until_is 5 "" pid %0 > /dev/null; say %0 "clear; stty -a | grep -oE -- '-?(icanon|echo) ' | xargs"
ok "the terminal is as before after an exit" "$(until_is 5 1 shown %0 'icanon echo')/$(shown %0 '-icanon')/$(X display -p -t %0 '#{cursor_flag}')" 1/0/1
;;
paste)
hello %0; asleep %0; X set-buffer $'one\ntwo\nthree'; X paste-buffer -p -t %0
ok "pasted lines wake it" "$(until_is 5 1 shown %0 '› one')/$(shown %0 '  three')" 1/1
sleep .5; ok "and are not sent" "$(prompts)" 1
;;
resize)
hello %0; asleep %0; X resize-window -x 70 -y 40
ok "it wraps again for a new size without a key" "$(until_is 8 1 wrapped)" 1
ok "and sleeps again" "$(until_is 8 odla-ghost runs %0)" odla-ghost
ok "nothing is shown twice" "$(shown %0 '› hello')/$(shown %0 LAST-LINE)/$(shown %0 asleep)" 1/1/1
X send-keys -t %0 x; until_is 5 1 shown %0 '› x' > /dev/null; sleep .5
ok "a key still wakes it" "$(shown %0 '› x')/$(shown %0 asleep)" 1/0
;;
message)
hello %0; before=$(ls "$T/home/run"); X new-window -d -c "$T/two" "bash --norc"; open %1; asleep %0
say %1 /agents; ok "others see it" "$(until_is 5 1 shown %1 "idle · $T/one · last asked: hello")/$(runs %0)" 1/odla-ghost
# About 1 MB; an odla takes 3 or more. Only now, as it has surely started once it answered.
if command -v footprint > /dev/null; then
    kb=$(footprint -f bytes "$(pid %0)" | awk '/Footprint: /{sub(/.*Footprint: /,""); print int($1/1024); exit}')
    ok "it takes little memory: ${kb:-0} KB" "$([ "${kb:-0}" -gt 0 ] && [ "$kb" -le 2000 ] && echo yes)" yes
fi
say %1 'lua:print(agent_send("%0", "ping one"))'
ok "a message wakes it" "$(until_is 5 1 shown %0 'ping one')/$(until_is 5 2 shown %0 LAST-LINE)" 1/2
ok "the sender knows" "$(until_is 5 2 shown %1 '  Delivered.')" 2
ok "at the same address" "$(ls "$T/home/run" | grep -c "$before")" 1
until_is 5 ready status %0 > /dev/null; until_is 5 ready status %1 > /dev/null; asleep %0
say %1 'lua:for i = 1, 8 do print(pcall(agent_send, "%0", "many " .. i)) end'
ok "several at once arrive" "$(until_is 10 8 shown %0 'many ')" 8
for round in 1 2 3; do until_is 9 ready status %0 > /dev/null; until_is 9 ready status %1 > /dev/null
    say %0 /sleep; say %1 "lua:print(agent_send('%0', 'race $round'))"; done
ok "also while it falls asleep" "$(until_is 10 3 shown %0 'race ')" 3
until_is 9 ready status %0 > /dev/null; asleep %0
# As /reload all does.
python3 -I -c 'import json,socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.sendall(json.dumps({"restart": {"binary": sys.argv[2]}}).encode()+b"\n"); s.recv(99)' "$T/home/run/$before" "$B"
ok "it reloads with the others" "$(until_is 6 1 shown %0 'Reloaded Odla.')" 1
;;
lock)
hello %0; asleep %0; id=$(basename "$T"/home/sessions/*/*.jsonl .jsonl)
X new-window -d -c "$T/one" "bash --norc"; say %1 "$B --session $id --hide-compact"
ok "nobody else can open the session" "$(until_is 5 1 shown %1 'Another odla has this session open')" 1
X send-keys -t %0 x; until_is 5 1 shown %0 '› x' > /dev/null; say %1 "clear; $B --session $id --hide-compact"
ok "also not after it" "$(until_is 5 1 shown %1 'Another odla has this session open')" 1
X send-keys -t %0 BSpace C-d; until_is 5 "" pid %0 > /dev/null; say %1 "clear; $B --session $id --hide-compact"
ok "until it ends" "$(until_is 5 1 shown %1 'glm-5.3-flash 1M')" 1
;;
timer)
sleep 3; ok "an empty session stays" "$(runs %0)" odla
hello %0; ok "it sleeps by itself" "$(until_is 6 odla-ghost runs %0)" odla-ghost
X send-keys -t %0 x; until_is 5 1 shown %0 '› x' > /dev/null
ok "also with a draft" "$(until_is 6 odla-ghost runs %0)" odla-ghost
X send-keys -t %0 y; ok "and the draft is still there" "$(until_is 5 1 shown %0 '› xy')" 1
;;
busy)
hello %0; say %0 'lua:trigger("later", {at = "+1h", run = "true"})'; until_is 5 2 shown %0 LAST-LINE > /dev/null; until_is 5 ready status %0 > /dev/null
say %0 /sleep; ok "not with a trigger" "$(until_is 5 1 shown %0 'Not now: an extension waits')/$(runs %0)" 1/odla
say %0 '/triggers delete later'; sleep .5; asleep %0
X kill-pane -t %0 2>/dev/null; sleep .3; ok "it ends with its pane" "$(pgrep -f "odla-ghost.*$T" | wc -l | tr -d ' ')" 0
;;
missing)
# As after a reload of an odla from before the ghost, which installs only odla.
hello %0; X send-keys -t %0 C-d; until_is 5 "" pid %0 > /dev/null
mkdir -p "$T/new" "$T/bin" "$T/from/crates/odla-cli/src/bin"; cp "$B" "$T/new/odla"; touch "$T/from/crates/odla-cli/src/bin/odla-ghost.rs"
printf '#!/bin/sh\necho x >> "%s/builds"; cp "%s" "%s/new/"\necho '"'"'{"reason":"compiler-artifact","target":{"name":"odla"},"executable":"%s/new/odla"}'"'"'\n' "$T" "$(dirname "$B")/odla-ghost" "$T" "$T" > "$T/bin/cargo"; chmod +x "$T/bin/cargo"
say %0 "clear; PATH=$T/bin:\$PATH ODLA_RELOAD_FROM=$T/from $T/new/odla -c --reloaded --hide-compact"
ok "a missing ghost is installed after a reload" "$(until_is 8 1 shown %0 'Building and installing')/$(until_is 5 yes sh -c "[ -x $T/new/odla-ghost ] && echo yes")" 1/yes
sleep 1.5; ok "once, without another reload" "$(wc -l < "$T/builds" | tr -d ' ')/$(shown %0 'Reloaded Odla.')" 1/1; asleep %0
;;
broken)
hello %0; asleep %0
printf 'x = = 1\\n' > "$T/home/init.lua"
X send-keys -t %0 x; ok "a mistake in init.lua does not end it" "$(until_is 5 odla runs %0)" odla
ok "and it says so" "$(until_is 5 1 shown %0 'built-in settings instead')" 1
ok "and the history is still there" "$(shown %0 '› hello')/$(shown %0 LAST-LINE)" 1/1
X send-keys -t %0 BSpace; say %0 again; ok "and it goes on" "$(until_is 5 2 shown %0 LAST-LINE)" 2
;;
keys)
hello %0
say %0 'lua:print(mcp.sig.search_issues{text = "keyed"}.data.found[1])'
ok "large tokens are fetched once each" "$(until_is 5 1 shown %0 '  keyed')/$(grep -c run "$T/runs")" 1/2
say %0 'lua:trigger("later", {at = "+1h", run = "true"})'; until_is 5 2 shown %0 LAST-LINE > /dev/null; until_is 5 ready status %0 > /dev/null
say %0 /sleep; ok "a refused sleep stops nothing" "$(until_is 5 1 shown %0 'Not now: ')/$(runs %0)" 1/odla
say %0 '/triggers delete later'; sleep .5
asleep %0
X send-keys -t %0 x; until_is 5 1 shown %0 '› x' > /dev/null
X send-keys -t %0 BSpace
say %0 'lua:print(mcp.sig.search_issues{text = "keyed"}.data.found[1])'
ok "they are kept over sleep, not fetched again" "$(until_is 10 2 shown %0 '  keyed')/$(grep -c run "$T/runs")" 2/2
;;
esac
