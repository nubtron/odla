#!/bin/bash
# Checks what odle does with tmux: the pane's status, work in panes, popups.
# It uses its own tmux server with a client attached, and a mock model.
# Usage: scripts/check-tmux.sh path/to/odle
# Its parts do not depend on each other, so they run at the same time.
if [ $# = 1 ]; then
    out=$(mktemp -d)
    for part in status jobs agent scout popups separate; do "$0" "$1" $part > "$out/$part" 2>&1 & done
    wait; cat "$out"/*; rm -r "$out"; exit
fi
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(realpath "$(mktemp -d)"); mkdir -p "$T/work" "$T/home"
git -C "$T/work" init -q; echo old > "$T/work/file"; git -C "$T/work" add .
git -C "$T/work" -c user.name=x -c user.email=x@x -c commit.gpgsign=false commit -qm one; echo changed > "$T/work/file"
unset TMUX TMUX_PANE ODLE_CHILD
X(){ tmux -L "odletmux-$$" "$@"; }
O(){ tmux -L "odleouter-$$" "$@"; }
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown
trap '{ O kill-server; X kill-server; } 2>/dev/null; kill $mock; rm -rf "$T"; :' EXIT
until [ -s "$T/port" ]; do sleep .1; done
run="ODLE_HOME=$T/home OPENROUTER_API_KEY=x ONLY_HERE=\"it's here\" OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") $B -m openrouter/z-ai/glm-5.3-flash"
X -f /dev/null new-session -d -x 120 -y 40 -c "$T/work" -n main sh; X new-window -d -n other sh
O -f /dev/null new-session -d -x 122 -y 42 "TMUX= tmux -L odletmux-$$ attach"
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; X capture-pane -p -t %0 -S -30; X list-panes -a; fi; }
# until_is <seconds> <want> <command...>: what the command prints, once it is that or time is up.
until_is(){ local end=$((SECONDS+$1)) want=$2 got; shift 2; while got=$("$@"); [ "$got" != "$want" ] && [ $SECONDS -lt $end ]; do sleep .1; done; echo "$got"; }
opt(){ X show-options -pqv -t "$1" "$2"; }
status(){ opt %0 @pi_agent_status; }
say(){ X send-keys -t %0 -l "$1"; X send-keys -t %0 Enter; }
shown(){ X capture-pane -p -J -t %0 -S - | grep -cF -- "$1"; }
jobs_(){ X list-panes -a -f '#{==:#{@odle_owner},%0}' -F '#{pane_id}' | tr '\n' ' '; }
popup(){ O capture-pane -p | grep -cF -- "$1"; }

[ "$2" != separate ] || echo 'models: {"*": {tools: separate}}' > "$T/home/models.yaml"
if [ "$2" = scout ]; then
    server="\"command\": \"python3\", \"args\": [\"-I\", \"$here/mock-mcp.py\", \"stdio\"]"
    echo "{\"mcpServers\": {\"web\": {$server, \"scout\": true, \"description\": \"Finds pages\", \"env\": {\"KEY\": \"!echo x >> $T/asked; echo k\"}}, \"own\": {$server}}}" > "$T/home/mcp.json"
    echo 'roles: {scout: openrouter/z-ai/small}' > "$T/home/models.yaml"
    # The model of a scout is not that of the environment.
    run="ODLE_MODEL=openrouter/z-ai/glm-5.3-flash $run"
fi
X send-keys -t %0 "clear; $run" Enter; until_is 5 ready status >/dev/null

case $2 in
status)
ok "ready at the start" "$(until_is 5 ready status)" ready
X select-window -t other; say "hello"; ok "done out of view" "$(until_is 5 done-unseen status)" done-unseen
ok "the result names the session" "$(opt %0 @odle_result)" "done $(ls "$T"/home/sessions/*/*.jsonl)"
marker=$(opt %0 @odle_session_resurrect_v1 | python3 -c 'import base64,json,sys; t=sys.stdin.read().strip(); m=json.loads(base64.urlsafe_b64decode(t+"="*(-len(t)%4))); h=json.loads(open(m["sessionFile"]).readline()); print(m["version"], m["sessionId"]==h["id"], m["cwd"]==h["cwd"])')
ok "the marker matches the session" "$marker" "1 True True"
X select-window -t main

say "slow one"; ok "working" "$(until_is 5 working status)" working
X send-keys -t %0 Escape; ok "ready after a stop" "$(until_is 5 ready status)" ready
ok "a stop is no result" "$(opt %0 @odle_result)" ""
X send-keys -t %0 C-c; X send-keys -t %0 C-c; sleep .5
ok "the pane is cleared at the end" "$(X show-options -p -t %0 | grep -cE 'odle|agent')" 0
;;
jobs)
still(){ [ "$(shown "[Still running in %")" -gt 0 ] && echo yes; }
closed(){ [ "$(shown "was closed")" -gt 0 ] && echo yes; }
got(){ echo "$(X capture-pane -p -J -t %0 -S - | grep -cE "^  got\s+3\s+it's here")/$(shown "  $T/work")/$(shown '  opened %')"; }
say 'lua:local id = tmux_run([[echo "$ONLY_HERE"; pwd; sleep 1; exit 3]]) print("opened " .. id) local r = tmux_wait(id) print("got", r.code, r.output)'
ok "a command's code, environment and directory" "$(until_is 8 1/2/1 got)" 1/2/1
ok "it is in a window of its own" "$(X list-windows -F '#{window_name}' | tr '\n' ' ')" "main main/jobs other "
until_is 5 ready status >/dev/null
say 'lua:local a, b = table.unpack(parallel({tmux_run, "sleep 30"}, {tmux_run, "echo second"})) print("two", tmux_wait(b)) print(pcall(tmux_wait, a, {timeout = 1})) bash("tmux kill-pane -t " .. a) print(pcall(tmux_wait, a))'
ok "a wait that is over" "$(until_is 8 yes still)" yes
ok "a pane that is closed" "$(until_is 8 yes closed)" yes
until_is 5 ready status >/dev/null
ok "one window holds them" "$(X list-windows | wc -l | tr -d ' ')" 3
ok "a collected pane is closed by the next" "$(jobs_ | wc -w | tr -d ' ')" 1
ok "no scripts are left" "$(grep -ls "$T" "${TMPDIR:-/tmp}"/odle-pane-* | wc -l | tr -d ' ')" 0

say 'lua:local id = tmux_run("sleep 20") print(tmux_wait(id))'; sleep 1; X send-keys -t %0 Escape
ok "a stop ends the wait" "$(until_is 5 ready status)" ready
ok "but not the command" "$(X list-panes -a -f '#{==:#{@odle_owner},%0}' -F '#{pane_dead}' | tr '\n' ' ')" "0 "

side=$(X split-window -d -h -f -l 20 -P -F '#{pane_id}' -t "$(jobs_ | tr -d ' ')" 'sleep 60')
place(){ X display-message -p -t "$side" '#{pane_left} #{pane_top} #{pane_width} #{pane_height}'; }
before=$(place); say 'lua:tmux_run("sleep 21") tmux_run("sleep 22")'
three(){ jobs_ | wc -w | tr -d ' '; }
ok "more commands open next to a pane of the user" "$(until_is 8 3 three)/$(X list-windows | wc -l | tr -d ' ')" 3/3
until_is 5 ready status >/dev/null
ok "which keeps its place" "$(place)" "$before"
;;
agent)
say 'lua:local id = agent("it'"'"'s your turn") print("reply", tmux_wait(id))'
ok "an agent replies" "$(until_is 5 working status)/$(until_is 10 ready status)" working/ready
ok "with its last message" "$(grep -c '"reply\\t# Plan' "$T"/home/sessions/*/*.jsonl | awk -F: '{n+=$2} END {print n}')" 1
child=$(X list-panes -a -f '#{&&:#{==:#{@odle_owner},%0},#{@odle_result}}' -F '#{pane_id}')
ok "its reply was collected" "$(opt "$child" @odle_seen | grep -c .)" 1
ok "it stays open, with its task" "$(X capture-pane -p -t "$child" -S - | grep -c "› it's your turn")" 1
X send-keys -t "$child" -l 'lua:print("no", agent, tmux_run ~= nil)'; X send-keys -t "$child" Enter; sleep 1
ok "new work makes it unseen again" "$(opt "$child" @odle_seen)" ""
ok "an agent starts no others" "$(X capture-pane -p -t "$child" -S - | grep -cE '^ *no\s+nil\s+true')" 1
;;
scout)
lines(){ X capture-pane -p -J -t %0 -S - | grep -cE "$1"; }
say 'lua:print("mine", pcall(mcp.web.fail)) print("own", mcp.own.search_issues{text = "a"}.data.found[1])'
ok "only scouts have the servers for scouts" "$(until_is 8 1 lines '^ +mine +false.*there is own$')/$(until_is 5 1 lines '^ +own +a$')" 1/1
until_is 5 ready status >/dev/null
say 'lua:local id = scout([[lua:print("found", mcp.web.search_issues{text = "b"}.data.found[1], write, edit, tmux_run, scout, pcall(mcp.own.fail))]]) print("reply", tmux_wait(id))'
until_is 5 working status >/dev/null; until_is 15 ready status >/dev/null
ok "a scout reports" "$(grep -c '"reply\\t# Plan' "$T"/home/sessions/*/*.jsonl | awk -F: '{n+=$2} END {print n}')" 1
child=$(X list-panes -a -f '#{&&:#{==:#{@odle_owner},%0},#{@odle_result}}' -F '#{pane_id}')
seen(){ X capture-pane -p -J -t "$child" -S - | grep -cE "$1"; }
ok "it has only its own servers, and does not edit or start others" "$(seen 'found\s+b\s+nil\s+nil\s+nil\s+nil\s+false.*there is web')" 1
ok "its model is the one with that role" "$(grep -l 'z-ai/small' "$T"/home/sessions/*/*.jsonl | wc -l | tr -d ' ')" 1
say 'lua:local ask = [[lua:print("found", mcp.web.search_issues{text = "c"}.data.found[1])]] local a, b = scout(ask), scout(ask) print("both", tmux_wait(a).code, tmux_wait(b).code)'
until_is 5 working status >/dev/null; until_is 20 ready status >/dev/null
ok "scouts share a key, so its command runs once" "$(lines '^ +both +0 +0$')/$(grep -c x "$T/asked")" 1/1
say 'lua:scout("hello")'; until_is 5 working status >/dev/null
ok "a report that nobody waits for starts a turn" "$(until_is 10 1 shown 'The agent you started')" 1
until_is 10 ready status >/dev/null
say 'lua:local id = agent([==[lua:print("worker", agent, tmux_wait(scout("hello")).code)]==]) print("back", tmux_wait(id))'
until_is 5 working status >/dev/null; until_is 25 ready status >/dev/null
worker=$(jobs_ | tr ' ' '\n' | sort -t% -k2 -n | tail -1); its(){ X list-panes -a -f "#{==:#{@odle_owner},$worker}" -F '#{pane_id}' | wc -l | tr -d ' '; }
ok "an agent starts scouts, but no agents" "$(X capture-pane -p -J -t "$worker" -S - | grep -cE '^ *worker +nil +0$')/$(its)" 1/1
say "lua:bash('tmux kill-pane -t $worker') tmux_run('sleep 20')"; until_is 5 working status >/dev/null; until_is 10 ready status >/dev/null
ok "its scouts are closed with it" "$(until_is 5 0 its)/$(X list-panes -a -F '#{pane_id}' | grep -cx "$worker")" 0/0
until_is 5 ready status >/dev/null
say 'lua:agent([==[lua:tmux_wait(scout("slow one"))]==])'
ok "who works is shown below who started it" "$(until_is 10 1 lines '^└─ agent %[0-9]+ working · lua:tmux_wait')/$(until_is 10 1 lines '^   └─ scout %[0-9]+ working · slow one$')" 1/1
ok "until the work is done" "$(until_is 25 0 lines '^ *└─ ')" 0
;;
popups)
say "hello"; until_is 5 working status >/dev/null; until_is 5 ready status >/dev/null
say "/diff"; ok "/diff shows the changes" "$(until_is 5 1 popup '+changed')" 1; O send-keys q; sleep .4
ok "q closes it" "$(popup '+changed')" 0
say "/log"; O send-keys -t 0 ""; until_is 5 1 popup ' Session ' >/dev/null; O send-keys g; sleep .3
ok "/log shows the session from the start" "$(popup '› hello')" 1; O send-keys q; sleep .4
;;
separate)
say 'call:tmux_run {"command":"echo apart; exit 4"}'; until_is 5 working status >/dev/null; until_is 5 ready status >/dev/null; id=$(jobs_ | tr ' ' '\n' | sort -t% -k2 -n | tail -1)
say "call:tmux_wait {\"pane\":\"$id\"}"
ok "as separate tools" "$(until_is 5 1 shown '[exit code 4]')" 1
;;
esac
