#!/bin/bash
# Checks messages between odlas, in its own tmux server and with a mock model.
# Usage: scripts/check-agents.sh path/to/odla
# Its parts do not depend on each other, so they run at the same time.
if [ $# = 1 ]; then
    out=$(mktemp -d)
    for part in messages waiting reload all child more off; do "$0" "$1" $part > "$out/$part" 2>&1 & done
    wait; cat "$out"/*; rm -r "$out"; exit
fi
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(realpath "$(mktemp -d)"); mkdir -p "$T/one" "$T/two" "$T/home" "$T/bin"
unset TMUX TMUX_PANE ODLA_CHILD
X(){ tmux -L "odlaagents-$$" -f /dev/null "$@"; }
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown
trap 'X kill-server 2>/dev/null; kill $mock; rm -rf "$T"' EXIT
until [ -s "$T/port" ]; do sleep .1; done
# Reloads into the same binary, without building.
printf '#!/bin/sh\necho "$@" >> "$ODLA_HOME/builds"\necho '"'"'{"reason":"compiler-artifact","target":{"name":"odla"},"executable":"%s"}'"'"'\n' "$B" > "$T/bin/cargo"; chmod +x "$T/bin/cargo"
export ODLA_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") ODLA_RELOAD_FROM=$T PATH=$T/bin:$PATH
echo 'default_model = "openrouter/z-ai/glm-5.3-flash" show_results = true' > "$T/home/init.lua"
[ "$2" != off ] || echo 'extensions.agents = false' >> "$T/home/init.lua"
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; for p in $(X list-panes -a -F '#{pane_id}'); do echo "--- $p"; X capture-pane -p -J -t "$p" -S -; done; fi; }
# until_is <seconds> <want> <command...>: what the command prints, once it is that or time is up.
until_is(){ local end=$((SECONDS+$1)) want=$2 got; shift 2; while got=$("$@"); [ "$got" != "$want" ] && [ $SECONDS -lt $end ]; do sleep .1; done; echo "$got"; }
shown(){ X capture-pane -p -J -t "$1" -S - | grep -cF -- "$2"; }
status(){ X show-options -pqv -t "$1" @pi_agent_status | sed 's/done-unseen/ready/'; }
say(){ X send-keys -t "$1" -l "$2"; X send-keys -t "$1" Enter; }
sockets(){ ls "$T/home/run" 2>/dev/null | wc -l | tr -d ' '; }
X new-session -d -x 180 -y 50 -c "$T/one" "$B --hide-compact"; until_is 5 ready status %0 > /dev/null

# The result of a call in a script is shown twice: for the call, and as printed.
case $2 in
messages)
X new-window -d -c "$T/two" "$B --hide-compact"; until_is 5 ready status %1 > /dev/null
ok "each listens" "$(until_is 5 2 sockets)" 2
ok "only for this user" "$(ls -ld "$T/home/run" | cut -c1-10)" drwx------
say %1 "hello there"; until_is 5 1 shown %1 LAST-LINE > /dev/null; until_is 5 ready status %1 > /dev/null
say %0 /agents; ok "/agents lists the other" "$(until_is 3 1 shown %0 "idle · $T/two · last asked: hello there")" 1
say %0 'lua:print(agent_send("%1", "ping from one"))'
ok "a message wakes it" "$(until_is 5 1 shown %1 'ping from one')/$(until_is 5 2 shown %1 LAST-LINE)" 1/2
ok "with who sent it" "$(shown %1 "not from the user (pane %0, session ")" 1
ok "the sender knows" "$(shown %0 '  Delivered.')" 2
until_is 5 ready status %0 > /dev/null; say %1 "slow one"; until_is 5 working status %1 > /dev/null
say %0 'lua:print(agent_send("%1", "for later"))'
ok "one that works gets it later" "$(until_is 5 2 shown %0 'Delivered. It is working')/$(shown %1 'for later')" 2/0
ok "when it is done" "$(until_is 20 1 shown %1 'for later')" 1
until_is 5 ready status %0 > /dev/null; until_is 5 ready status %1 > /dev/null; say %1 "slow two"; until_is 5 working status %1 > /dev/null
say %0 'lua:print(agent_send("%1", "after that", {delivery = "followUp"}))'
ok "or after its work" "$(until_is 5 2 shown %0 'gets it once that is done')/$(shown %1 'after that')" 2/0
ok "in a turn of its own" "$(until_is 20 1 shown %1 'after that')" 1
until_is 5 ready status %0 > /dev/null; say %0 'lua:print(pcall(agent_send, "%77", "x"))'
ok "a wrong address" "$(until_is 5 2 shown %0 'no open agent has the address `%77`')" 2
until_is 5 ready status %1 > /dev/null; X send-keys -t %1 C-d; ok "it is gone at the exit" "$(until_is 5 1 sockets)" 1
;;
waiting)
# The most recent listing for this pane, not a count of earlier listings in scrollback.
peer_status(){ X capture-pane -p -J -t %0 -S - | awk -F ' · ' -v pane="$1" '{p=$1; s=$3; sub(/ +$/, "", p); sub(/ +$/, "", s); if (p == pane) status = s} END {print status}'; }
echo 'Project instructions.' > "$T/two/AGENTS.md"
X new-window -d -c "$T/two" "$B --hide-compact"
until_is 5 1 shown %1 'Do you trust' > /dev/null
say %0 /agents; ok "startup trust is visible" "$(until_is 5 "waiting for a trust decision" peer_status %1)" "waiting for a trust decision"
say %0 'lua:print(pcall(agent_send, "%1", "not yet"))'
ok "cannot send to a starting peer" "$(until_is 5 2 shown %0 'it is starting and waiting for a trust decision')" 2
X send-keys -t %1 Escape; until_is 5 ready status %1 > /dev/null
# The pane can be ready just before the session listener replaces the startup listener.
ok "the session starts listening after trust" "$(until_is 5 2 sockets)" 2
say %0 /agents; ok "the peer becomes idle after startup trust" "$(until_is 5 idle peer_status %1)" idle
say %1 /trust; until_is 5 1 shown %1 'Do you trust' > /dev/null
say %0 /agents; ok "the trust command is visible too" "$(until_is 5 "waiting for a trust decision" peer_status %1)" "waiting for a trust decision"
X send-keys -t %1 C-c; until_is 5 0 shown %1 'Do you trust' > /dev/null
say %0 /agents; ok "interrupt clears the trust wait" "$(until_is 5 idle peer_status %1)" idle
say %1 'lua:print("askuser is " .. tostring(ask_user))'
ok "the agent talked to has no ask_user" "$(until_is 5 1 shown %1 'askuser is nil')" 1
# Adding a command after the first start asks for approval, but does not run it.
echo 'providers.mine = {vendor="openrouter", api_key_command="echo should-not-run"}' >> "$T/home/init.lua"
X new-window -d -c "$T/two" "$B --hide-compact --no-approve"
until_is 5 1 shown %2 'Use the new ones' > /dev/null
say %0 /agents; ok "startup approval is visible" "$(until_is 5 "waiting for approval" peer_status %2)" "waiting for approval"
X send-keys -t %2 Enter; until_is 5 ready status %2 > /dev/null
ok "the session starts listening after approval" "$(until_is 5 3 sockets)" 3
say %0 /agents; ok "startup approval clears" "$(until_is 5 idle peer_status %2)" idle
say %1 /model; until_is 5 1 shown %1 'Use the new ones' > /dev/null
say %0 /agents; ok "later settings approval is visible too" "$(until_is 5 "waiting for approval" peer_status %1)" "waiting for approval"
X send-keys -t %1 C-c; until_is 5 0 shown %1 'Use the new ones' > /dev/null
say %0 /agents; ok "interrupt clears the approval wait" "$(until_is 5 idle peer_status %1)" idle
# An agent that another one started does get ask_user, in its own pane.
say %0 'lua:print(agent("say hello"))'
until_is 10 1 shown %0 'The agent you started (pane %3' > /dev/null; until_is 5 ready status %3 > /dev/null
say %3 'lua:print(ask_user("Which color?"))'; ok "a started agent can ask a question" "$(until_is 5 1 shown %3 'Answer:')" 1
say %0 /agents; ok "the question is visible to peers as a status" "$(until_is 5 "waiting for an answer" peer_status %3)" "waiting for an answer"
# The dialog ignores keys that could have been meant for a prompt just sent.
sleep .7; say %3 tangerine
ok "the answer goes back to the model" "$(until_is 5 2 shown %3 tangerine)/$(until_is 5 2 shown %3 LAST-LINE)" 2/2
until_is 5 ready status %3 > /dev/null
say %0 /agents; ok "answering clears the wait" "$(until_is 5 idle peer_status %3)" idle
say %3 'lua:print(pcall(ask_user, "One last thing?"))'; until_is 5 1 shown %3 'Answer:' > /dev/null
sleep .7; X send-keys -t %3 Escape
ok "the model is told when a question is dismissed" "$(until_is 5 2 shown %3 'The user dismissed the question')" 2
;;
reload)
X new-window -d -c "$T/two" "$B --hide-compact"; until_is 5 2 sockets > /dev/null
before=$(ls "$T/home/run"); say %1 hello; until_is 5 1 shown %1 LAST-LINE > /dev/null; until_is 5 ready status %1 > /dev/null
say %1 /reload; say %0 'lua:for i = 1, 5 do print(agent_send("%1", "during " .. i)) bash("sleep 0.2") end'
until_is 10 1 shown %1 'Reloading this session' > /dev/null; until_is 10 ready status %0 > /dev/null
say %0 'lua:print(agent_send("%1", "after it"))'; ok "it is reached after a reload" "$(until_is 10 1 shown %1 'after it')" 1
ok "at the same address" "$(ls "$T/home/run")" "$before"
;;
all)
for p in 1 2 3 4 5; do X new-window -d -c "$T/two" "$B --hide-compact"; done; until_is 5 6 sockets > /dev/null
for p in 1 2 3 4 5; do until_is 5 ready status %$p > /dev/null; done
# Only a reload passes the model as an argument.
again(){ for p in 0 1 2 3 4 5; do ps -o args= -p "$(X display -p -t %$p '#{pane_pid}')" | grep -c -- --effort; done | tr -d '\n'; }
say %1 hello; until_is 5 1 shown %1 LAST-LINE > /dev/null
say %3 'lua:trigger("go", {wait_for = "test -e go || exit 1", fail_for = "never: a peer creates the file", every = 1})'; until_is 5 1 shown %3 LAST-LINE > /dev/null; until_is 5 ready status %3 > /dev/null
X send-keys -t %2 -l "a draft"; say %4 "slow one"; until_is 5 working status %4 > /dev/null
X send-keys -t %5 -l "stashed one"; X send-keys -t %5 C-s; until_is 5 1 shown %5 "prompt stashed" > /dev/null
say %0 "/reload-quick all"; ok "the free ones reload at once" "$(until_is 8 110101 again)" 110101
ok "in the same session" "$(ps -o args= -p "$(X display -p -t %1 '#{pane_pid}')" | grep -c -- "--session $T/home/")" 1
ok "the others say so" "$(shown %2 'once it is free')$(shown %4 'once it is free')" 11
ok "a stashed prompt goes along" "$(until_is 5 1 shown %5 "› stashed one")" 1
sleep 2; ok "and wait" "$(again)" 110101; ok "with the draft" "$(shown %2 '› a draft')" 1
X send-keys -t %2 C-c; ok "until the draft is gone" "$(until_is 5 111101 again)" 111101
touch "$T/two/go"; ok "a trigger goes on after it" "$(until_is 8 1 shown %3 'The trigger `go` fired')" 1
ok "and the work is done" "$(until_is 15 111111 again)" 111111; ok "to its end" "$(cat "$T"/home/sessions/*/*.jsonl | grep -c 'word199')" 1
ok "one quick build for all" "$(grep -c -- "--profile quick" "$T/home/builds")/$(wc -l < "$T/home/builds" | tr -d ' ')" 1/1
say %0 "/reload all"; ok "or a full one" "$(until_is 5 1 grep -c -- "--profile release" "$T/home/builds")" 1
;;
child)
say %0 'lua:print(agent("say hello"))'
ok "a child's reply wakes its parent" "$(until_is 10 1 shown %0 'The agent you started (pane %1, session ')/$(until_is 5 3 shown %0 LAST-LINE)" 1/3
ok "and counts as collected" "$(X show-options -pqv -t %1 @odla_seen | grep -c .)" 1
until_is 5 ready status %0 > /dev/null; result=$(X show-options -pqv -t %1 @odla_result); say %1 /reload; until_is 10 2 shown %1 '› say hello' > /dev/null  # shown again by the new process
ok "a reload leaves its result" "$(X show-options -pqv -t %1 @odla_result)" "${result:-a result}"
say %1 'lua:print(agent_send("parent", "a question"))'
ok "a child can ask" "$(until_is 5 1 shown %0 'a question')" 1
until_is 8 2 shown %0 'The agent you started (pane %1' > /dev/null; sleep .5; until_is 5 ready status %0 > /dev/null
;;
more)
panes(){ X list-panes -a -f '#{@odla_owner}' -F '#{pane_id}' | sort -t% -k2 -n | tr '\n' ' '; }
count(){ panes | wc -w | tr -d ' '; }
say %0 'lua:agent("say hello")'; until_is 10 1 shown %0 'The agent you started (pane %1' > /dev/null
say %0 'lua:agent_send("%1", "a follow-up")'
ok "the answer to a follow-up comes the same way" "$(until_is 10 2 shown %0 'The agent you started (pane %1')/$(shown %0 'MOCK-ANSWER')" 2/1
ok "which goes back by itself" "$(shown %1 'Your last reply goes to it by itself')" 1
until_is 5 ready status %0 > /dev/null
id=$(X capture-pane -p -J -t %0 -S - | sed -n 's/.*(pane %1, session \([0-9a-f-]*\),.*/\1/p' | head -1); X kill-pane -t %1
say %0 "lua:parallel({agent_send, \"$id\", \"are you back\"}, {agent_send, \"$id\", \"and still there\"})"
ok "one that was closed is opened again, once" "$(until_is 15 "%2 " panes)/$(until_is 10 1 shown %2 'are you back')" "%2 /1"
ok "with all it knew" "$(until_is 5 1 shown %2 '› say hello')/$(shown %2 'a follow-up')" 1/1
# One is from before.
ok "for the one that started it" "$(until_is 5 3 shown %2 'A message from the agent that started you')" 3
back(){ [ "$(shown %0 "The agent you started (pane %2, session $id")" -gt 0 ] && echo yes; }
ok "which gets its reply" "$(until_is 10 yes back)" yes
until_is 5 ready status %2 > /dev/null; until_is 5 ready status %0 > /dev/null
say %0 "lua:print(pcall(agent_send, \"%1\", \"x\"))"; ok "its old pane is no address" "$(until_is 5 2 shown %0 'Use the session ID')" 2
until_is 5 ready status %0 > /dev/null; before=$(shown %0 'The agent you started')
say %0 'lua:for i = 1, 5 do agent("say hello") end'; ok "several report" "$(until_is 25 $((before + 5)) shown %0 'The agent you started')" $((before + 5))
ok "they all stay open" "$(until_is 5 6 count)" 6; until_is 5 ready status %0 > /dev/null
mine=$(panes | cut -d' ' -f3); say "$mine" "hello from the user"; until_is 5 1 shown %0 "pane $mine" > /dev/null; sleep 1
until_is 8 ready status "$mine" > /dev/null; until_is 8 ready status %0 > /dev/null
say %0 "lua:agent_send(\"$mine\", \"one more\")"; until_is 5 1 shown "$mine" "one more" > /dev/null; sleep 1
until_is 8 ready status "$mine" > /dev/null; until_is 8 ready status %0 > /dev/null
all=$(panes); X send-keys -t %0 C-c; X send-keys -t %0 C-c
ok "and when odla quits, they stay open" "$(until_is 5 "$all" panes)" "$all"
;;
off)
say %0 'lua:print("is", agents, agent_send)'; until_is 5 1 shown %0 LAST-LINE > /dev/null
ok "it can be turned off" "$(X capture-pane -p -t %0 -S - | grep -cE '^ *is\s+nil\s+nil')/$(sockets)" 1/0
;;
esac
