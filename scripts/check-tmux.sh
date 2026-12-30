#!/bin/bash
# Checks what odla does with tmux: the pane's status, work in panes, popups.
# It uses its own tmux server with a client attached, and a mock model.
# Usage: scripts/check-tmux.sh path/to/odla
# Its parts do not depend on each other, so they run at the same time.
if [ $# = 1 ]; then
    out=$(mktemp -d)
    for part in status jobs agent fork fork-pane scout progress types popups separate resurrect disabled no-workspace policy fork-cancel manage; do "$0" "$1" $part > "$out/$part" 2>&1 & done
    wait; cat "$out"/*; rm -r "$out"; exit
fi
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(realpath "$(mktemp -d)"); mkdir -p "$T/work" "$T/home"
git -C "$T/work" init -q; echo old > "$T/work/file"; git -C "$T/work" add .
git -C "$T/work" -c user.name=x -c user.email=x@x -c commit.gpgsign=false commit -qm one; echo changed > "$T/work/file"
unset TMUX TMUX_PANE ODLA_CHILD
X(){ tmux -L "odlatmux-$$" "$@"; }
O(){ tmux -L "odlaouter-$$" "$@"; }
MOCK_REQUESTS=$T/requests python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown
trap '{ O kill-server; X kill-server; } 2>/dev/null; kill $mock; rm -rf "$T"; :' EXIT
until [ -s "$T/port" ]; do sleep .1; done
run="ODLA_HOME=$T/home OPENROUTER_API_KEY=x ONLY_HERE=\"it's here\" OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") $B -m openrouter/z-ai/glm-5.3-flash --hide-compact"
X -f /dev/null new-session -d -x 120 -y 40 -c "$T/work" -n main sh; X new-window -d -n other sh
O -f /dev/null new-session -d -x 122 -y 42 "TMUX= tmux -L odlatmux-$$ attach"
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; X capture-pane -p -t %0 -S -30; X list-panes -a; fi; }
# until_is <seconds> <want> <command...>: what the command prints, once it is that or time is up.
until_is(){ local end=$((SECONDS+$1)) want=$2 got; shift 2; while got=$("$@"); [ "$got" != "$want" ] && [ $SECONDS -lt $end ]; do sleep .1; done; echo "$got"; }
opt(){ X show-options -pqv -t "$1" "$2"; }
status(){ opt %0 @pi_agent_status; }
say(){ X send-keys -t %0 -l "$1"; X send-keys -t %0 Enter; }
shown(){ X capture-pane -p -J -t %0 -S - | grep -cF -- "$1"; }
jobs_(){ X list-panes -a -f '#{==:#{@odla_owner},%0}' -F '#{pane_id}' | tr '\n' ' '; }
# How often a text is in the sessions, in JSON.
logged(){ cat "$T"/home/sessions/*/*.jsonl 2>/dev/null | grep -cF -- "$1"; }
# once <prompt>: what `odla "..."` does, in another pane.
once(){ rm -f "$T/over"; printf %s "$1" > "$T/ask"; X send-keys -t other "$run \"\$(cat $T/ask)\" > $T/out 2>&1; touch $T/over" Enter; until_is 20 yes over > /dev/null; }
over(){ [ -e "$T/over" ] && echo yes; }
# What is kept until it is told.
records(){ ls "$T/home/jobs" | wc -l | tr -d ' '; }
popup(){ O capture-pane -p | grep -cF -- "$1"; }

echo 'show_results = true' > "$T/home/init.lua"
[ "$2" != separate ] || echo 'defaults.tools = "separate"' >> "$T/home/init.lua"
[ "$2" != policy ] || echo 'extensions["pr-guard"] = {allowed = {}}' >> "$T/home/init.lua"
# No agents.scout and no MCP server here: the built-in scout must be offered as it is.
[ "$2" != progress ] || echo 'roles.scout = "openrouter/z-ai/small"' >> "$T/home/init.lua"
if [ "$2" = types ]; then
    server="\"command\": \"python3\", \"args\": [\"-I\", \"$here/mock-mcp.py\", \"stdio\"]"
    echo "{\"mcpServers\": {\"open\": {$server}, \"private\": {$server, \"excludeAgents\": [\"reviewer\"]}, \"typo\": {$server, \"excludeAgents\": [\"reviwer\"]}}}" > "$T/home/mcp.json"
    echo 'agents.reviewer = {about = "Reviews a change.", model = "openrouter/z-ai/small", prompt = "You review.", exclude_tools = {"write", "edit", "bash"}} show_results = true' > "$T/home/init.lua"
fi
if [ "$2" = scout ]; then
    server="\"command\": \"python3\", \"args\": [\"-I\", \"$here/mock-mcp.py\", \"stdio\"]"
    echo "{\"mcpServers\": {\"web\": {$server, \"excludeAgents\": [\"main\"], \"description\": \"Finds pages\", \"env\": {\"KEY\": \"!echo x >> $T/asked; echo k\"}}, \"own\": {$server, \"excludeAgents\": [\"scout\"]}}}" > "$T/home/mcp.json"
    echo 'roles.scout = "openrouter/z-ai/small" show_results = true' > "$T/home/init.lua"
    # The model of a scout is not that of the environment.
    run="ODLA_MODEL=openrouter/z-ai/glm-5.3-flash $run"
    # Notes what each pane says of itself, in order.
    mkdir "$T/bin"; printf '#!/bin/sh\necho "$TMUX_PANE $*" >> %s\nexec %s "$@"\n' "$T/calls" "$(command -v tmux)" > "$T/bin/tmux"; chmod +x "$T/bin/tmux"
    run="PATH=$T/bin:\$PATH $run"
fi
if [ "$2" = manage ]; then
    echo 'roles.scout = "openrouter/z-ai/small"' >> "$T/home/init.lua"
fi
if [ "$2" = disabled ] || [ "$2" = no-workspace ]; then
    if [ "$2" = no-workspace ]; then
        echo 'terminal_workspace = os.getenv("ODLA_TERMINAL_WORKSPACE") or "tmux"' >> "$T/home/init.lua"
        run_with_default=$run
        run="ODLA_TERMINAL_WORKSPACE=none $run"
    else
        echo 'extensions.tmux = false' >> "$T/home/init.lua"
    fi
    mkdir "$T/bin"
    printf '#!/bin/sh\ntouch %s\nexit 1\n' "$T/tmux-called" > "$T/bin/tmux"
    chmod +x "$T/bin/tmux"
    run="PATH=$T/bin:\$PATH $run"
    X set -p -t %0 @odla_session_resurrect_v1 previous
fi
if [ "$2" = fork-cancel ]; then
    mkdir "$T/bin"
    cat > "$T/bin/tmux" <<EOF
#!/bin/bash
if [[ \$1 == display-message && \${!#} == *pane_width* ]]; then
    touch '$T/copy-made'
    for attempt in {1..50}; do
        [ ! -e '$T/continue' ] || break
        sleep .1
    done
fi
exec "$(command -v tmux)" "\$@"
EOF
    chmod +x "$T/bin/tmux"
    run="PATH=$T/bin:\$PATH $run"
fi
X send-keys -t %0 "clear; $run" Enter
[[ "$2" = disabled || "$2" = no-workspace ]] || until_is 5 ready status >/dev/null

case $2 in
disabled|no-workspace)
until_is 10 1 shown 'glm-5.3-flash 1M ' >/dev/null
say 'lua:print((not pane_run and not pane_wait and not agent and agents) and bash("echo plain-tools-work").output)'
plain_result(){ X capture-pane -p -J -t %0 -S - | grep -c '^│ plain-tools-work *$'; }
ok "inside tmux without panes, Lua, bash and agent messaging are available" "$(until_is 5 2 plain_result)" 2
say /help; until_is 5 1 shown 'completes a name after /' >/dev/null
ok "pane commands are absent from help" "$(shown '/fork-pane')" 0
X send-keys -t %0 C-d; until_is 5 1 shown 'odla --session' >/dev/null
ok "the extension does not run tmux or alter a pane marker" "$([ ! -e "$T/tmux-called" ] && opt %0 @odla_session_resurrect_v1)" previous
if [ "$2" = no-workspace ]; then
    X send-keys -t %0 "unset ODLA_TERMINAL_WORKSPACE; $run_with_default" Enter
    ok "without the override, the configured tmux workspace is active" "$(until_is 5 ready status)" ready
fi
;;
policy)
say 'lua:print(pcall(pane_run, "echo gh pr create"))'
ok "pr-guard checks the shell arguments of pane jobs" "$(until_is 5 2 shown 'Pull requests are opened only with the tool create_pull_request')" 2
;;
status)
ok "ready at the start" "$(until_is 5 ready status)" ready
X select-window -t other; say "hello"; ok "done out of view" "$(until_is 5 done-unseen status)" done-unseen
ok "the result names the session" "$(opt %0 @odla_result)" "done $(ls "$T"/home/sessions/*/*.jsonl)"
marker=$(opt %0 @odla_session_resurrect_v1 | python3 -c 'import base64,json,sys; t=sys.stdin.read().strip(); m=json.loads(base64.urlsafe_b64decode(t+"="*(-len(t)%4))); h=json.loads(open(m["sessionFile"]).readline()); print(m["version"], m["sessionId"]==h["id"], m["cwd"]==h["cwd"])')
ok "the marker matches the session" "$marker" "1 True True"
X select-window -t main

say "slow one"; ok "working" "$(until_is 5 working status)" working
X send-keys -t %0 Escape; ok "ready after a stop" "$(until_is 5 ready status)" ready
ok "a stop is no result" "$(opt %0 @odla_result)" ""
X send-keys -t %0 C-c; X send-keys -t %0 C-c; sleep .5
ok "the pane is cleared at the end" "$(X show-options -p -t %0 | grep -cE 'odl[ae]|agent')" 0
;;
resurrect)
say "hello"; until_is 5 1 shown LAST-LINE >/dev/null; until_is 5 ready status >/dev/null
one=$(ls "$T"/home/sessions/*/*.jsonl | wc -l | tr -d ' ')
tty=$(X display -p -t %0 '#{pane_tty}' | sed 's#/dev/##')
raw(){ stty -a < /dev/$tty 2>/dev/null | grep -c -- -icanon; }
files(){ ls "$T"/home/sessions/*/*.jsonl 2>/dev/null | wc -l | tr -d ' '; }
shell=$(X display -p -t %0 '#{pane_pid}'); kill -9 "$(pgrep -P "$shell")"
for _ in $(seq 50); do pgrep -P "$shell" >/dev/null || break; sleep .1; done
# SIGKILL leaves the terminal in raw mode. Reset it for the shell that relaunches odla.
stty sane < "/dev/$tty"
X clear-history -t %0; X send-keys -t %0 "$run" Enter
for _ in $(seq 100); do [ "$(raw)" = 1 ] && break; sleep .1; done
say "again"; until_is 8 1 logged '"again"' >/dev/null; until_is 8 ready status >/dev/null
ok "a killed odla's pane goes on in its session" "$(ls "$T"/home/sessions/*/*.jsonl | wc -l | tr -d ' ')/$(logged '"hello"')/$(logged '"again"')" "$one/1/1"
X send-keys -t %0 C-c; X send-keys -t %0 C-c
until_is 8 "" opt %0 @odla_session_resurrect_v1 >/dev/null
ok "an exited odla clears the marker" "$(opt %0 @odla_session_resurrect_v1)" ""
X clear-history -t %0; X send-keys -t %0 "$run" Enter
for _ in $(seq 100); do [ "$(raw)" = 1 ] && break; sleep .1; done
say "hello"; until_is 8 $((one + 1)) files >/dev/null
ok "but an exited one's does not" "$(files)" "$((one + 1))"
;;
jobs)
say 'lua:print("opened " .. pane_run([[echo "$ONLY_HERE"; pwd; sleep 1; exit 3]]), pane_wait)'
windows(){ X list-windows -F '#{window_name}' | tr '\n' ' '; }
ok "it is in a window of its own" "$(until_is 8 "main main/jobs other " windows)" "main main/jobs other "
told='ended with exit code 3. Its output:\n\n'"it's here\n$T/work"
ok "a command's end, output, environment and directory are told" "$(until_is 8 1 logged "$told")" 1
ok "in one line for the user, with its output under it" "$(until_is 5 1 shown ') ended with exit code 3.')/$(shown "  $T/work")" 1/1
ok "there is nothing to wait with" "$(logged 'opened %')/$(logged '\tnil')" 1/1
until_is 5 ready status >/dev/null; sleep 1; ok "and it is told once" "$(logged "$told")" 1
ok "its pane closed, with the window" "$(until_is 5 "main other " windows)" "main other "
ok "and nothing is left of it" "$(records)" 0
cat > "$T/loud" <<'END'
[ -t 1 ] && printf '\033[31mfrom the start\033[0m\n'; seq 5000; printf '1%%\r2%%\r3%%\n'; kill -9 $$
END
say "lua:pane_run('. ../loud')"
until_is 8 1 shown 'ended with exit code 137.' >/dev/null; until_is 5 ready status >/dev/null
ok "all it printed is told, as text, however it ended" "$(logged 'Its output:\n\nfrom the start\n1\n2\n')/$(logged '\n4999\n5000\n3%\n<')" 1/1
echo 'trap "echo caught; exit 7" INT; echo waits; while :; do sleep .1; done' > "$T/patient"
say "lua:pane_run('. ../patient')"; one(){ jobs_ | wc -w | tr -d ' '; }
until_is 5 1 one >/dev/null; child=$(jobs_ | tr -d ' '); its(){ X capture-pane -p -t "$child" | grep -c waits; }; until_is 5 1 its >/dev/null; X send-keys -t "$child" C-c
ok "a Ctrl-C in its pane is for the command" "$(until_is 8 1 shown 'ended with exit code 7.')/$(logged 'waits\n^Ccaught')" 1/1; until_is 5 ready status >/dev/null
X set -g remain-on-exit on; say 'lua:pane_run("echo kept")'
ok "it is told too when the user has tmux keep the panes" "$(until_is 8 1 logged 'Its output:\n\nkept')" 1; until_is 5 ready status >/dev/null
X set -g remain-on-exit off; X kill-pane -t "$(jobs_ | tr -d ' ')"
say 'lua:pane_run("echo gone; sleep 30")'; until_is 5 1 one >/dev/null; until_is 5 ready status >/dev/null; sleep .5; X kill-pane -t "$(jobs_ | tr -d ' ')"
ok "nothing is told of a pane that the user closed" "$(until_is 12 0 records)/$(logged 'Its output:\n\ngone')" 0/0

say 'lua:pane_run("sleep 20") bash("sleep 20")'; until_is 5 1 shown '├ bash  sleep 20' >/dev/null; sleep .5; X send-keys -t %0 Escape
ok "a stop ends the call" "$(until_is 5 ready status)" ready
ok "but not the command" "$(X list-panes -a -f '#{==:#{@odla_owner},%0}' -F '#{pane_dead}' | tr '\n' ' ')" "0 "

once 'lua:local a, b = table.unpack(parallel({pane_run, "sleep 30"}, {pane_run, "echo second"})) print("two", pane_wait(b).output) print(pcall(pane_wait, a, {timeout = 1})) bash("tmux kill-pane -t " .. a) print(pcall(pane_wait, a))'
ok "without a session that goes on, one waits" "$(logged 'two\tsecond')" 1
ok "for as long as one says" "$(logged '[Still running in %')" 1
ok "and hears of a pane that is closed" "$(logged 'was closed')" 1
ok "no scripts are left" "$(grep -ls "$T" "${TMPDIR:-/tmp}"/odla-pane-* | wc -l | tr -d ' ')" 0

side=$(X split-window -d -h -f -l 20 -P -F '#{pane_id}' -t "$(jobs_ | tr -d ' ')" 'sleep 60')
place(){ X display-message -p -t "$side" '#{pane_left} #{pane_top} #{pane_width} #{pane_height}'; }
before=$(place); windows=$(X list-windows | wc -l | tr -d ' '); say 'lua:pane_run("sleep 21") pane_run("sleep 22")'
three(){ jobs_ | wc -w | tr -d ' '; }
ok "more commands open next to a pane of the user" "$(until_is 8 3 three)/$(X list-windows | wc -l | tr -d ' ')" "3/$windows"
until_is 5 ready status >/dev/null
ok "which keeps its place" "$(place)" "$before"
until_is 5 ready status >/dev/null; say 'lua:pane_run("sleep 3; echo late")'; until_is 5 1 shown '├ pane_run sleep 3' >/dev/null; until_is 5 ready status >/dev/null
X send-keys -t %0 C-c C-c; until_is 5 "" status >/dev/null; sleep 3.5
ok "nobody was there when it ended" "$(logged 'Its output:\n\nlate')/$(X list-panes -a -f '#{pane_dead}' | wc -l | tr -d ' ')" 0/0
X send-keys -t %0 "clear; $run -c" Enter
ok "it is told once the session is open again" "$(until_is 8 1 logged 'Its output:\n\nlate')" 1
;;
agent)
say 'lua:agent("it'"'"'s your turn")'
ok "an agent replies" "$(until_is 10 1 shown 'The agent you started')" 1
ok "with its last message" "$(logged 'is done. Its reply:\n\n# Plan')" 1
child=$(X list-panes -a -f '#{&&:#{==:#{@odla_owner},%0},#{@odla_result}}' -F '#{pane_id}')
first=$child
ok "its reply was collected" "$(opt "$child" @odla_seen | grep -c .)" 1
ok "it stays open, with its task" "$(X capture-pane -p -t "$child" -S - | grep -c "it's your turn")" 1
X send-keys -t "$child" -l 'lua:print("no", agent, pane_run ~= nil)'; X send-keys -t "$child" Enter; sleep 1
ok "new work makes it unseen again" "$(opt "$child" @odla_seen)" ""
ok "an agent starts no others" "$(X capture-pane -p -t "$child" -S - | grep -cE 'no\s+nil\s+true')" 1
until_is 5 ready status >/dev/null; say 'lua:agent("slow one")'; until_is 5 1 shown '├ agent slow one' >/dev/null; sleep 1.5
child=$(X list-panes -a -f '#{m:agent slow*,#{@odla_agent}}' -F '#{pane_id}'); kill "$(X display -p -t "$child" '#{pane_pid}')"
ok "one that is quit is told too" "$(until_is 10 1 shown "The agent in the pane $child (slow one) was quit before it had a reply")" 1
until_is 5 ready status >/dev/null; say 'lua:agent("hello again")'; known(){ X list-panes -a -f '#{&&:#{==:#{@odla_agent},agent hello again},#{@odla_seen}}' -F '#{pane_id}'; }; seen(){ known | grep -c .; }
until_is 10 1 seen >/dev/null; until_is 5 ready status >/dev/null; X kill-pane -t "$(known)"; say 'lua:pane_run("sleep 1; echo then")'
# The first one is still open.
recorded(){ grep -lF "\"pane\":\"$1\"" "$T"/home/jobs/*/pane.json 2>/dev/null | wc -l | tr -d ' '; }
ok "but not one that had" "$(until_is 8 1 logged 'Its output:\n\nthen')/$(shown 'was quit before')/$(until_is 5 1 records)$(recorded "$first")" 1/1/11
once 'lua:print("reply", pane_wait(agent("hello")).output)'
ok "without a session that goes on, one waits for it" "$(logged '"reply\t# Plan')" 1
;;
fork)
say "remember the marmot"; until_is 5 1 shown LAST-LINE >/dev/null; until_is 5 ready status >/dev/null
say 'lua:print(agent("look again", {fork = true}))'
ok "an agent with the conversation replies" "$(until_is 10 1 shown 'The agent you started')" 1; until_is 5 ready status >/dev/null
child=$(X list-panes -a -f '#{==:#{@odla_owner},%0}' -F '#{pane_id}')
its(){ X capture-pane -p -J -t "$child" -S - | grep -cF -- "$1"; }
ok "it shows that, who it is and its task" "$(its '│ remember the marmot')/$(its 'You are another agent now')/$(its '│ look again')" 1/1/1
# Its first request against the one before in which the parent asked for it.
same=$(python3 -I - "$T/requests" <<'END'
import json,sys
all=[json.loads(line) for line in open(sys.argv[1])]
at=next(i for i,q in enumerate(all) if '│ look again' in str(q['messages'][-1]) and 'another agent now' in str(q['messages']))
fork=all[at]; parent=next(q for q in all if 'lua:print(agent(' in str(q['messages'][-1]))
# The last one has the note and the task too, as prompts in a row are one message.
*start,last=parent['messages']; *same,joined=fork['messages']
print(fork['tools']==parent['tools'], same==start, joined['content'][0]['text'].startswith(last['content']), fork.get('session_id')==parent.get('session_id')!=None)
END
)
ok "its request starts like its parent's, for the cache" "$same" "True True True True"
X send-keys -t "$child" -l 'lua:pcall(agent, "more")'; X send-keys -t "$child" Enter
ok "it starts no others" "$(until_is 5 1 its 'you cannot start agents. Do the work')" 1
until_is 5 ready opt "$child" @pi_agent_status >/dev/null
X send-keys -t "$child" -l 'lua:pane_run("echo fork=${ODLA_FORK-none}; sleep 20")'; X send-keys -t "$child" Enter
all(){ for p in $(X list-panes -a -F '#{pane_id}'); do X capture-pane -p -t "$p"; done | grep -c '^fork=none'; }
ok "what it starts is not taken for one" "$(until_is 5 1 all)" 1
until_is 5 ready opt "$child" @pi_agent_status >/dev/null; until_is 5 ready status >/dev/null
id=$(X capture-pane -p -J -t %0 -S - | sed -n "s/.*(pane $child, session \([0-9a-f-]*\),.*/\1/p" | head -1); X kill-pane -t "$child"
say "lua:agent_send('$id', 'back again')"; reopened(){ X list-panes -a -f '#{==:#{@odla_agent},agent back again}' -F '#{pane_id}' | grep -c .; }
until_is 10 1 reopened >/dev/null; child=$(X list-panes -a -f '#{==:#{@odla_agent},agent back again}' -F '#{pane_id}')
until_is 10 1 its 'back again' >/dev/null; until_is 5 ready opt "$child" @pi_agent_status >/dev/null
before=$(its 'you cannot start agents. Do the work')
X send-keys -t "$child" -l 'lua:pcall(agent, "more")'; X send-keys -t "$child" Enter
ok "closed and opened again, it is still one" "$(until_is 5 $((before + 1)) its 'you cannot start agents. Do the work')" $((before + 1))
;;
scout)
lines(){ X capture-pane -p -J -t %0 -S - | grep -cE "$1"; }
say 'lua:print("mine", pcall(mcp.web.fail)) print("own", mcp.own.search_issues{text = "a"}.data.found[1])'
ok "scouts and others have the servers that do not exclude them" "$(until_is 8 1 lines '^ +mine +false.*there is own$')/$(until_is 5 1 lines '^ +own +a$')" 1/1
until_is 5 ready status >/dev/null
say 'lua:scout([[lua:print("found", mcp.web.search_issues{text = "b"}.data.found[1], write, edit, pane_run, scout, pcall(mcp.own.fail))]])'
ok "a scout reports" "$(until_is 15 1 shown 'The agent you started')" 1; until_is 5 ready status >/dev/null
child=$(X list-panes -a -f '#{&&:#{==:#{@odla_owner},%0},#{@odla_result}}' -F '#{pane_id}')
seen(){ X capture-pane -p -J -t "$child" -S - | grep -cE "$1"; }
ok "it has only its own servers, and does not edit or start others" "$(seen 'found\s+b\s+nil\s+nil\s+nil\s+nil\s+false.*there is web')" 1
# Its parent would take one that is ready, without a reply, to have nothing to do.
ok "it works from its start" "$(grep "^$child " "$T/calls" | grep -oE '@pi_agent_status [a-z]+' | head -1)" "@pi_agent_status working"
ok "its model is the one with that role" "$(grep -l 'z-ai/small' "$T"/home/sessions/*/*.jsonl | wc -l | tr -d ' ')" 1
until_is 5 ready status >/dev/null; id=$(basename "$(opt "$child" @odla_result | cut -d' ' -f2)" .jsonl); X kill-pane -t "$child"
say "lua:agent_send('$id', 'back again')"
told(){ X capture-pane -p -J -t %0 -S - | grep -c "The agent you started .*$id"; }
ok "one that was closed reports again" "$(until_is 15 2 told)" 2; until_is 5 ready status >/dev/null
child=$(X list-panes -a -f '#{&&:#{==:#{@odla_owner},%0},#{@odla_result}}' -F '#{pane_id}')
ok "with its model" "$(X capture-pane -p -t "$child" | grep -c '^small ')" 1
X send-keys -t "$child" -l 'lua:print("again", mcp.web.search_issues{text = "d"}.data.found[1], write)'; X send-keys -t "$child" Enter
ok "as a scout" "$(until_is 8 1 seen '^ *again\s+d\s+nil')" 1
until_is 10 3 told >/dev/null; until_is 5 ready status >/dev/null
before=$(shown 'The agent you started'); say 'lua:local ask = [[lua:print("found", mcp.web.search_issues{text = "c"}.data.found[1])]] scout(ask) scout(ask)'
ok "scouts share a key, so its command runs once" "$(until_is 20 $((before + 2)) shown 'The agent you started')/$(grep -c x "$T/asked")" $((before + 2))/1
until_is 10 ready status >/dev/null
say 'lua:agent([==[lua:print("worker", agent, scout([[lua:bash("sleep 3")]]))]==])'
ok "an agent goes on after its scouts, and only then reports" "$(until_is 25 $((before + 3)) shown 'The agent you started')" $((before + 3))
until_is 5 ready status >/dev/null
worker=$(jobs_ | tr ' ' '\n' | sort -t% -k2 -n | tail -1); its(){ X list-panes -a -f "#{==:#{@odla_owner},$worker}" -F '#{pane_id}' | wc -l | tr -d ' '; }
ok "it had their report" "$(X capture-pane -p -J -t "$worker" -S - | grep -c 'The agent you started')" 1
ok "an agent starts scouts, but no agents" "$(X capture-pane -p -J -t "$worker" -S - | grep -cE '^ *worker +nil +%')/$(its)" 1/1
say "lua:bash('tmux kill-pane -t $worker') pane_run('sleep 20')"; until_is 5 working status >/dev/null; until_is 10 ready status >/dev/null
ok "its scouts are closed with it" "$(until_is 5 0 its)/$(X list-panes -a -F '#{pane_id}' | grep -cx "$worker")" 0/0
until_is 5 ready status >/dev/null
say 'lua:agent([==[lua:scout("slow one")]==])'
ok "who works is shown below who started it" "$(until_is 10 1 lines '^└─ agent %[0-9]+ [a-z]+( for [0-9]+[a-z]+( [0-9]+[a-z]+)?)?( \([^)]+\))? · lua:scout')/$(until_is 10 1 lines '^   └─ scout %[0-9]+ working( for [0-9]+[a-z]+( [0-9]+[a-z]+)?)?( \([^)]+\))? · slow one$')" 1/1
ok "until the work is done" "$(until_is 25 0 lines '^ *└─ ')" 0
;;
manage)
owned(){ X list-panes -a -f '#{==:#{@odla_owner},%0}' -F '#{pane_id}' | grep -c .; }
say 'lua:local id = scout([[lua:bash("sleep 30")]]) print("started", id) print(agent_stop(id))'
ok "an agent can be stopped" "$(until_is 20 2 shown 'Stopped the agent in pane')/$(until_is 5 0 owned)" 2/0
wakes(){ X capture-pane -p -J -t %0 -S - | grep -cE '^● WAKE ME NOW$'; }
say 'lua:local id = scout([[lua:print("later")]]) print(when_done(id, "WAKE ME NOW"))'
ok "when_done wakes with its prompt" "$(until_is 25 1 wakes)" 1; until_is 5 ready status >/dev/null
before=$(shown 'The agent you started'); say 'lua:scout([[lua:print("bye")]])'; until_is 20 $((before + 1)) shown 'The agent you started' >/dev/null
say '/close-agents'; ok "close-agents closes reported panes" "$(until_is 10 0 owned)/$(until_is 5 1 shown 'Closed ')" 0/1
say 'lua:local id = scout([[lua:bash("sleep 30")]]) print("focused", id)'
fid=''; for _ in $(seq 150); do fid=$(X capture-pane -p -J -t %0 -S - | grep -oE 'focused +%[0-9]+' | tail -1 | grep -oE '%[0-9]+$'); [ -n "$fid" ] && break; sleep .1; done
say "/focus-agent $fid"; active(){ X list-panes -a -F '#{pane_active} #{pane_id}' | grep -c "^1 $fid$"; }
ok "focus-agent focuses the pane" "$(until_is 10 1 active)" 1
say "lua:print(agent_stop('$fid'))"; until_is 10 0 active >/dev/null
;;
progress)
say 'lua:scout([[lua:bash("tmux wait-for first")]]) scout([[lua:bash("tmux wait-for second")]])'
phase(){ X capture-pane -p -J -t %0 | grep -cE '^.─ scout %[0-9]+ working( for [0-9]+[a-z]+( [0-9]+[a-z]+)?)? \(running a command'; }
report(){ shown 'The agent you started'; }
ok "both scouts show activity in the parent" "$(until_is 10 2 phase)" 2
ok "activity does not wake the parent" "$(report)/$(status)" 0/ready
X wait-for -S first
ok "only the other scout still shows activity" "$(until_is 10 1 report)/$(until_is 5 1 phase)" 1/1
X wait-for -S second
ok "both final reports arrive and the activity clears" "$(until_is 10 2 report)/$(until_is 5 0 phase)" 2/0
ok "activity is not in the model transcript" "$(logged 'running a command')" 0
;;
types)
ok "a server that excludes an unknown type is for nobody" "$(until_is 5 1 shown 'there is no type of agent `reviwer`')" 1
say 'lua:print("kinds", scout, type(reviewer)) reviewer("hello")'
ok "an agent of the user's own type reports" "$(until_is 15 1 shown 'The agent you started')" 1; until_is 5 ready status >/dev/null
ok "the built-in scout is there without a server for it" "$(X capture-pane -p -J -t %0 -S - | grep -cE '^ *kinds +function: 0x[0-9a-f]+ +function$')" 1
python3 -I - "$T/requests" > "$T/seen" <<'END'
import json,sys
all=[json.loads(line) for line in open(sys.argv[1])]
own=next(q for q in all if 'You review.' in json.dumps(q)); names={t['function']['name'] for t in own['tools']}
print(own['model'], sorted(names & {'write','edit','bash','lua','pane_run','trigger','agent','reviewer','read','mcp'}), 'private' in json.dumps(own['tools']), 'open' in json.dumps(own['tools']))
END
ok "with its model, prompt, tools and servers" "$(cat "$T/seen")" "z-ai/small ['mcp', 'read'] False True"
mkdir "$T/elsewhere"; before=$(shown 'The agent you started'); say 'lua:reviewer("look there", {cwd = "../elsewhere"})'
ok "it can work in another directory" "$(until_is 15 $((before + 1)) shown 'The agent you started')/$(grep -l 'look there' "$T"/home/sessions/*/*.jsonl | xargs grep -lF "\"cwd\":\"$T/elsewhere\"" | wc -l | tr -d ' ')" $((before + 1))/1
until_is 5 ready status >/dev/null
once 'hello'; X send-keys -t other "clear; $run --exclude-tools bsh hi; $run --agent nobody hi" Enter
said(){ X capture-pane -p -J -t other | grep -cF -- "$1"; }
ok "an unknown tool or type is an error" "$(until_is 8 1 said 'there is no tool `bsh`')/$(until_is 8 1 said 'there is no type of agent `nobody`')" 1/1
;;
fork-pane)
say "/fork-pane"; ok "an empty session is not forked" "$(until_is 5 1 shown 'There is nothing in this session yet.')" 1
say "remember the marmot"; until_is 5 1 shown LAST-LINE >/dev/null; until_is 5 ready status >/dev/null
say "/effort high"; X send-keys -t %0 C-o C-t C-e
say "slow one"; until_is 5 working status >/dev/null; say "/fork-pane"
panes(){ X list-panes -t main -F x | wc -l | tr -d ' '; }
ok "a pane opens in the same window" "$(until_is 5 2 panes)" 2
new=$(X display -p -t main '#{pane_id}'); its(){ X capture-pane -p -J -t "$new" -S - | grep -cF -- "$1"; }
ok "with the conversation" "$(until_is 5 1 its 'This session is a copy of')/$(its '│ remember the marmot')" 1/1
args(){ ps -p "$(X display -p -t "$new" '#{pane_pid}')" -o args=; }
ok "with the current effort and display settings" "$(args | grep -cE -- '--effort high .*--hide-results --show-thinking --compact( |$)')" 1
ok "and the keys go there" "$([ "$new" != %0 ] && echo yes)" yes
ok "the work goes on here" "$(status)" working
ok "it is no agent of this one" "$(jobs_)$(opt "$new" @odla_agent)" ""
X send-keys -t "$new" -l "in the copy"; X send-keys -t "$new" Enter
ok "it answers" "$(until_is 5 working opt "$new" @pi_agent_status)" working; X send-keys -t "$new" Escape
ok "in a session of its own" "$(grep -lF 'in the copy' "$T"/home/sessions/*/*.jsonl | wc -l | tr -d ' ')/$(ls "$T"/home/sessions/*/*.jsonl | wc -l | tr -d ' ')/$(shown 'in the copy')" 1/2/0
until_is 5 ready opt "$new" @pi_agent_status >/dev/null; X send-keys -t "$new" C-d
ok "the pane closes when it is quit" "$(until_is 5 1 panes)" 1
;;
fork-cancel)
say "hello"; until_is 5 1 shown LAST-LINE >/dev/null; until_is 5 ready status >/dev/null
say /fork-pane
copy_made(){ [ ! -e "$T/copy-made" ] || echo yes; }
ok "the fork reached tmux before the session changed" "$(until_is 5 yes copy_made)" yes
say /new; until_is 5 1 shown 'New session.' >/dev/null; touch "$T/continue"
files(){ find "$T/home/sessions" -name '*.jsonl' | wc -l | tr -d ' '; }
ok "leaving the session removes its unfinished fork" "$(until_is 5 1 files)/$(X list-panes -t main -F x | wc -l | tr -d ' ')" 1/1
;;
popups)
say "hello"; until_is 5 working status >/dev/null; until_is 5 ready status >/dev/null
say "/diff"; ok "/diff shows the changes" "$(until_is 5 1 popup '+changed')" 1; O send-keys q; sleep .4
ok "q closes it" "$(popup '+changed')" 0
say "/log"; O send-keys -t 0 ""; until_is 5 1 popup ' Session ' >/dev/null; O send-keys g; sleep .3
ok "/log shows the session from the start" "$(popup '│› hello')" 1; O send-keys q; sleep .4
;;
separate)
say 'call:pane_run {"command":"echo apart; exit 4"}'
ok "as separate tools" "$(until_is 5 1 shown '(echo apart; exit 4) ended with exit code 4')" 1
;;
esac
