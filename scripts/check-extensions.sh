#!/bin/bash
# Checks extensions and their settings in the interface, against a mock server.
# Usage: scripts/check-extensions.sh path/to/odla [section...]   (all: fire keep allow judge panels continuations lua settings guard recap ui leave)
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); shift
# Each section has a home of its own, as they count what is in the sessions there.
if [ $# != 1 ]; then
  out=$(mktemp -d); trap 'rm -rf "$out"' EXIT; sections=${*:-fire keep allow judge panels continuations lua settings guard recap ui leave}
  for section in $sections; do "$here/check-extensions.sh" "$B" "$section" > "$out/$section" 2>&1 & done; wait
  for section in $sections; do cat "$out/$section"; done; exit
fi
T=$(realpath "$(mktemp -d)"); mkdir "$T/work" "$T/home"; cd "$T/work" || exit
X(){ tmux -L "odlaext-$$" -f /dev/null "$@"; }
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown; trap 'kill $mock; X kill-server 2>/dev/null; rm -rf "$T"' EXIT
. "$here/lib.sh"; wait_file "$T/port"; unset TMUX
export ODLA_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") ODLA_RELOAD_FROM=$T/none
# set_up <what to set besides the models>
set_up(){ echo "default_model = 'openrouter/z-ai/glm-5.3-flash' roles.flash = 'openrouter/z-ai/small' show_results = true $1" > "$T/home/init.lua"; rm -f "$T/home/approved.json"; }; set_up
diag(){ shot; }
shot(){ X capture-pane -p -J -S -; }
n(){ shot | grep -cF -- "$1"; }
nre(){ shot | grep -cE -- "$1"; }
key(){ X send-keys "$@"; }
# until_ <seconds> <text>: how often the text is shown, once it is or the time is up
until_(){ local end=$((SECONDS+$1)); while [ "$(n "$2")" = 0 ] && [ $SECONDS -lt $end ]; do sleep .1; done; n "$2"; }
# left <seconds>: how many run that sleep so long, once there are none or after 5 s
left(){ local end=$((SECONDS+5)); while pgrep -f "sleep $1" > /dev/null && [ $SECONDS -lt $end ]; do sleep .1; done; pgrep -f "sleep $1" | wc -l | tr -d ' '; }
gone(){ local end=$((SECONDS+$1)); while [ "$(n "$2")" != 0 ] && [ $SECONDS -lt $end ]; do sleep .1; done; n "$2"; }
# The server stays when its last session ends: a new one could reach it while it exits.
open(){ X kill-session -t s 2>/dev/null; X new-session -d -s s -x 150 -y 50 "$B" --hide-compact "$@" \; set -g exit-empty off; until_ 5 'glm-5.3-flash 1M ' > /dev/null; }

quick(){ set_up 'extensions.triggers = {every = 1}'; }
journal(){ cat "$T"/home/sessions/*/*.triggers | grep -c "$1"; }

ui(){
cat > review.lua <<'LUA'
local ui, said = dialog("Review findings"), {}
for i, name in ipairs{"alpha", "beta"} do
  ui.show{{fields = {{"Finding", name}}, title = "No " .. i}, {chart = "line", height = 8, y = "MB", series = {{"release", {8, 9, 7}}}}, {text = "a accept, q quit", style = "dim"}}
  said[i] = ui.next()
end
said[3] = ui.choose("How sure?", {"low", "high"})
said[4] = ui.input("Why?", {label = "Because: "})
ui.close()
panel("build", {chart = "bar", series = {{"done", 3}, {"left", 1}}})
bash("until [ -e go ]; do sleep .1; done")
print("SAID " .. table.concat(said, "-"))
LUA
open; key 'lua:dofile("review.lua")' Enter
ok "a script opens a dialog" "$(until_ 5 "Review findings · from the agent's script")" 1
ok "with fields" "$(until_ 3 'Finding alpha')" 1; ok "a chart" "$(n '● release  ↑ MB')" 1; ok "and its keys" "$(n 'a accept, q quit')" 1
sleep .7; key a; ok "a key goes to the script" "$(until_ 3 'Finding beta')" 1  # the dialog takes keys only once it is up, a little after its text
key s; ok "a list" "$(until_ 3 'How sure?')" 1; key Down Enter
ok "a text field" "$(until_ 3 'Because:')" 1; key "it is" Enter
ok "a panel while it works" "$(until_ 5 'done ██')" 1; ok "after the dialog" "$(n 'Because:')" 0
touch go; ok "the model gets the answers" "$(until_ 5 'SAID a-s-2-it is')" 1; ok "and the panel is gone" "$(gone 3 'done ██')" 0
key 'lua:dialog("Loop"):next() dialog("Again")' Enter; until_ 5 'Loop · from' > /dev/null; key C-c
ok "Ctrl+C closes it for good" "$(until_ 5 'already. Close it first\|user closed the dialog' > /dev/null; gone 3 'Loop · from')$(n 'Again · from')" 00
cat > draw.lua <<'LUA'
local ui = dialog("Draw")
ui.show{{draw = {
  {box = {x = 1, y = 1, w = 7, h = 3, style = "accent"}},
  {text = {x = 9, y = 2, text = "hé", style = "#ff8800"}},
  {rect = {x = 9, y = 3, w = 2, h = 1, char = "█", back = "#00ff00"}},
  {button = {x = 2, y = 5, label = "go", style = "good"}},
}}}
local key = ui.next()
ui.close()
print("SAID drawn " .. tostring(key))
LUA
key 'lua:dofile("draw.lua")' Enter; ok "a draw is drawn" "$(until_ 5 '┌─────┐')$(until_ 5 'hé')" 11
sleep .7; key Enter; ok "a draw answers a key" "$(until_ 5 'SAID drawn enter')" 1
}

fire(){
quick; open
key 'lua:print(trigger("ci", {wait_for = "echo look >> looks; test -e there && echo it is green || exit 1", fail_for = "never: a file appears or not", prompt = "Merge it"}))' Enter
ok "it returns at once" "$(until_is 5 2 n 'The trigger `ci` is set.')" 2
ok "a panel shows it" "$(until_ 3 '• ci  waiting')" 1
until_ 3 LAST-LINE > /dev/null; key /triggers Enter; ok "/triggers lists it" "$(until_ 3 'ci · waits for `echo look')" 1
looks2(){ [ "$(wc -l < looks)" -gt 1 ] && echo yes; }
ok "it looks more than once" "$(until_is 8 yes looks2)" yes; ok "without the model" "$(until_is 5 1 n LAST-LINE)" 1
key "/model flash" Enter; ok "a role is a model" "$(until_ 5 'small 1M ')" 1
ok "it goes on with another model" "$(until_is 5 1 n '• ci  waiting')" 1
touch there; ok "the agent is woken" "$(until_ 5 'The trigger `ci` fired: it is there (exit code 0).')" 1
ok "with what to do and what was printed" "$(shot | grep -c '^Merge it')$(shot | grep -c '^it is green')" 11
ok "and the panel is gone" "$(gone 3 '• ci  waiting')" 0
ok "the model answers" "$(until_is 8 2 n LAST-LINE)" 2
ok "the session says who spoke" "$(cat "$T"/home/sessions/*/*.jsonl | grep -c '<from extension=')" 1
key 'lua:print(trigger("broken", {wait_for = "test -e green2 && echo green || exit 1", fail_for = "test -e failed && echo it has failed || exit 1", prompt = "Look into it"}))' Enter; ok "a wait can have a failure check" "$(until_is 5 2 n 'The trigger `broken` is set.')" 2
touch failed; ok "its failure wakes the agent" "$(until_is 5 1 nre '^it has failed')" 1; ok "and ends the wait" "$(gone 3 '• broken  waiting')" 0
key 'lua:print(trigger("bad", {wait_for = "echo oops; exit 3", fail_for = "never: the check itself fails loudly"}))' Enter; ok "a script that fails is refused" "$(until_is 5 2 n 'the script failed (exit code 3): oops')/$(n 'The trigger `bad`')" 2/0
key 'lua:trigger("soon", {at = "+1s", prompt = "Stretch"})' Enter; ok "a time" "$(until_ 6 '^Stretch' > /dev/null; until_ 6 'The trigger `soon` fired: it is ')" 1
key 'lua:trigger("copy", {at = "+1s", run = "touch ran"})' Enter; for _ in $(seq 50); do [ -e ran ] && break; sleep .1; done; ok "a command" "$(ls ran)/$(n 'he trigger `copy` fired')" ran/0
key 'lua:trigger("long", {wait_for = "sleep 77.1'$$'; exit 1", fail_for = "never: it is only a sleep"})' Enter; until_ 9 '• long  waiting' > /dev/null
key "/triggers delete lng" Enter; ok "a wrong name" "$(until_ 3 'There is no trigger `lng`; there is long')" 1
key "/triggers delete long" Enter; ok "one can be deleted" "$(gone 3 '• long  waiting')" 0
ok "with its script" "$(left 77.1$$)" 0; ok "and the model is left alone" "$(n 'he trigger `long` fired')" 0
key "/triggers log" Enter; ok "the log" "$(until_ 3 ' long ended')" 1
}

keep(){
quick; echo a > list; open
key 'lua:print(trigger("list", {watch = "cat list"}))' Enter; ok "what is there is known" "$(until_is 5 2 n 'It prints 1 line now')" 2; until_ 5 LAST-LINE > /dev/null
key 'lua:trigger("old", {wait_for = "sleep 77.2'$$'; exit 1", fail_for = "never: it is only a sleep"})' Enter; until_ 9 '• old  waiting' > /dev/null
until_is 8 2 n LAST-LINE > /dev/null; key /new Enter  # not while it still answers
ok "a new session leaves them" "$(gone 3 '• list  watching')$(n '• old  waiting')" 00; ok "and stops the scripts" "$(left 77.2$$)" 0
echo b >> list; sleep 1.5; ok "nothing fires there" "$(journal '"event":"due"')" 0
S=$(ls "$T"/home/sessions/*/*.jsonl); open --session "$S"
ok "they go on in their session" "$(until_ 5 'The trigger `list` fired: there is a new line.')" 1; until_ 5 '• old  waiting' > /dev/null
X new-session -d -s two -x 150 -y 50 "'$B' --session '$S' --hide-compact; sleep 60"; for _ in $(seq 50); do X capture-pane -p -t two | grep -q 'Another odla has' && break; sleep .1; done
ok "but in one odla at a time" "$(X capture-pane -p -J -t two | grep -c 'Another odla has this session open')" 1; X kill-session -t two
key /reload Enter; sleep .5; echo c >> list; ok "and after a reload that fails" "$(until_ 8 'printed, which' > /dev/null; until_is 8 2 journal '"event":"started"')" 2
until_ 8 '• list  watching' > /dev/null; key "/triggers pause" Enter; ok "they can be paused" "$(until_ 3 '• old  paused')$(n '• list  paused')" 11; echo d >> list; sleep 1.5; ok "and are quiet then" "$(journal '"event":"started"')" 2
key "/triggers resume" Enter; for _ in $(seq 50); do [ "$(journal '"event":"started"')" = 3 ] && break; sleep .1; done; ok "until they go on" "$(journal '"event":"started"')" 3
key "/triggers delete old" Enter; key C-d; ok "the exit stops the scripts" "$(left 77.2$$)" 0
}

# A watch in Lua, with a mock of an MCP server.
lua(){
set_up 'extensions.triggers = {every = 1} extensions["pr-guard"] = {allowed = {"me/mine"}}'
cp "$here/mock-mcp.py" "$T/mock-mcp.py"; echo "{\"mcpServers\": {\"tracker\": {\"command\": \"python3\", \"args\": [\"-I\", \"$T/mock-mcp.py\", \"stdio\"]}}}" > "$T/home/mcp.json"
servers(){ pgrep -f "$T/mock-mcp.py stdio" | wc -l | tr -d ' '; }
echo first > word; open
key 'lua:trigger("issues", {lua = true, prompt = "Handle it", watch = "print(mcp.tracker.search_issues{text = io.open([[word]]):read()}.data.found[1])"})' Enter
ok "a script can use an MCP server" "$(until_ 9 '• issues  watching')" 1; until_ 5 LAST-LINE > /dev/null
# Three looks at every 1 s without a wake: the wait itself is what is checked here.
sleep 2.5; ok "it looks without the model, and without a server for each look" "$(until_is 5 1 n LAST-LINE)/$(servers)" 1/1
echo second > word; ok "what is new wakes the agent" "$(until_ 5 'The trigger `issues` fired: there is a new line.')$(shot | grep -c '^second')" 11
key 'lua:print(pcall(trigger, "bad", {lua = true, watch = "mcp.tracker.create_repository{}"}))' Enter
ok "extensions can block its calls" "$(until_is 5 1 n 'mcp: The user does not allow new repositories' > /dev/null; n '• bad ')/$([ "$(n 'mcp: The user does not allow new repositories')" -gt 0 ] && echo yes)" 0/yes
key C-d; for _ in $(seq 30); do [ "$(servers)" = 0 ] && break; sleep .1; done; ok "the server ends with odla" "$(servers)" 0
}

# Who may reach the agent, and that the user is asked before that changes.
allow(){
quick; touch list; open
key 'lua:trigger("ops", {lua = true, watch = "for line in io.lines([[list]]) do local user, text = line:match([[(%S+) (.*)]]) print(json.encode{user = user, text = text}) end", allow = "return event.user == [[me]]", prompt = "Do it"})' Enter; until_ 5 '• ops  watching' > /dev/null; until_ 5 LAST-LINE > /dev/null
echo "you hidden words" >> list; ok "what others say is refused, and counted" "$(until_ 5 '• ops  watching · 1 refused')/$(n 'fired')" 1/0
echo "me open sesame" >> list; ok "what the user says wakes the agent" "$(until_ 5 'The trigger `ops` fired: there is a new line.')/$([ "$(n 'open sesame')" -gt 0 ] && echo yes)/$(n 'hidden words')" 1/yes/0
ok "the journal does not have the rest" "$(journal '"event":"refused"')/$(journal 'hidden words')" 1/0
key 'lua:print(pcall(trigger, "ops", {watch = "cat list", prompt = "Do it"}))' Enter; ok "the user is asked before it changes" "$(until_ 5 'The model wants to change who can reach it')$(n 'Everything')" 11
sleep 1.2 # keys right after a dialog opens are not for it
key n; ok "and can say no" "$([ "$(until_ 5 'did not agree to this')" -gt 0 ] && echo yes)" yes
}
# With a mock of the decision model, which says yes to what has "yes" in it.
judge(){
quick; touch list; open
key 'lua:print(pcall(trigger, "x", {watch = "cat list", only_if = "Is it?"}))' Enter; ok "without a decision model it is refused" "$(until_is 5 1 n 'needs a decision model: no `decision_model` is set' > /dev/null; n '• x ')" 0
ok "and says so" "$([ "$(n 'needs a decision model: no `decision_model` is set')" -gt 0 ] && echo yes)" yes
set_up "extensions.triggers = {every = 1, sure_no = 0.2, judging = 5, judged = 4} decision_model = 'jev/typesafe/jev-1.16' providers.jev = {api_key_command = 'echo the-key', decisions = {url = '$OPENROUTER_BASE_URL/decisions', format = 'system_one'}}"; open
key 'lua:print(pcall(trigger, "x", {watch = "cat list"}))' Enter; ok "with one a question is asked for" "$(until_is 5 1 n 'add `only_if`, a question' > /dev/null; n '• x ')/$([ "$(n 'add `only_if`, a question')" -gt 0 ] && echo yes)" 0/yes; until_ 5 LAST-LINE > /dev/null
key 'lua:trigger("list", {watch = "cat list", only_if = "Is it?", prompt = "Do it"})' Enter; until_ 5 '• list  watching' > /dev/null; until_ 5 LAST-LINE > /dev/null
echo "nope 1" >> list; ok "a sure no is left out, and counted" "$(until_ 5 '• list  watching · 1 left out')/$(n 'fired')" 1/0
echo "yes 2" >> list; ok "another wakes the agent" "$(until_ 5 'The trigger `list` fired: there is a new line.')" 1
ok "with what was left out before" "$(until_ 3 '[1 event was left out')/$(shot | grep -c '^nope 1')" 1/0
ok "the journal has both answers" "$(journal '"event":"judged"')" 2
ok "the configured cutoff is recorded" "$(journal '"sure_no":0\.2[,]')" 2
key '/triggers delete list' Enter; gone 5 '• list  watching' > /dev/null
key 'lua:trigger("review", {watch = "cat list", judging = 2, judged = 3, only_if = {questions = {change = {ask = "Does it request exact details?", yes = "A request", no = "An update"}, failure = "Does it report a failure?"}, keep = "return scores.change >= 0.45 or scores.failure >= 0.25"}})' Enter
ok "an agent can set an inline condition" "$(until_ 5 '• review  watching')" 1
key /triggers Enter; ok "per-trigger limits are shown" "$(until_ 5 'filters up to 3 in 2 s')" 1
echo 'nope 3' >> list; ok "the inline condition can drop an event" "$(until_ 5 '• review  watching · 1 left out')" 1
echo 'yes 4' >> list; ok "it can keep an event" "$(until_ 5 'The trigger `review` fired: there is a new line.')" 1
ok "the journal has the named scores" "$(journal '"scores":{"change":0\.1,"failure":0\.9}')" 1
}

continuations(){
set_up "decision_model = 'jev/typesafe/jev-1.16' providers.jev = {api_key_command = 'echo the-key', decisions = {url = '$OPENROUTER_BASE_URL/decisions', format = 'system_one'}}"; open
key 'lua:print("MOCK-CI-PENDING")' Enter
ok "a pending CI run gets a suggestion" "$(until_ 5 'use a bounded, one-shot')" 1
ok "the agent gets one more reply" "$(until_ 5 LAST-LINE)/$(n 'Before finishing, check')" 1/1
ok "without a trigger unless the agent asks for one" "$(find "$T/home/sessions" -name '*.triggers' | grep -c .)" 0
}

# With a `gh` that only notes what it is asked.
guard(){
mkdir "$T/bin"; printf '#!/bin/sh\necho "$@" >> "%s/asked"\necho https://github.test/pull/1\n' "$T" > "$T/bin/gh"; chmod +x "$T/bin/gh"; export PATH="$T/bin:$PATH"
asked(){ cat "$T/asked" 2>/dev/null | grep -c -- "--repo=$1"; }
pr(){ key "lua:print(pcall(create_pull_request, {repository='$1', base='main', head='feat/x', title='Add x', body='line one\\nline two'}))" Enter; }
said(){ cat "$T"/home/sessions/*/*.jsonl | grep -cF -- "$1"; }
# answered <n>: wait for that many replies
answered(){ local end=$((SECONDS+8)); while [ "$(cat "$T"/home/sessions/*/*.jsonl 2>/dev/null | grep -c LAST-LINE)" -lt $1 ] && [ $SECONDS -lt $end ]; do sleep .1; done; }
guarded(){ set_up "extensions['pr-guard'] = $1"; }; guarded "{allowed = {'me/mine'}}"; open
pr me/mine; answered 1; ok "an allowed repository is not asked about" "$(asked me/mine)/$(n 'not in your list')" 1/0
key "lua:print(pcall(bash, 'gh pr create --fill'))" Enter; answered 2; ok "a command is refused" "$(grep -cE "^(pr|repo) " "$T/asked")/$(said 'opened only with the tool')" 1/1
key "lua:print(os.execute('gh repo create me/new'))" Enter; answered 3; ok "also in a script, and a repository" "$(grep -cE "^(pr|repo) " "$T/asked")/$(said 'does not allow new repositories')" 1/1
pr you/yours; ok "another one is asked about" "$(until_ 5 'not in your list')$(n '│ you/yours')$(n '─▶')" 111
ok "with its text" "$(shot | grep -c '^Add x$')/$(shot | grep -c '^line two')" 1/1; X resize-window -x 29 -y 30
ok "it is drawn for the width there is" "$(until_is 5 0 n '─▶')/$(until_is 5 1 nre 'feat/x ▶ you/yours')" 0/1; X resize-window -x 150 -y 50; until_ 5 '─▶' > /dev/null; sleep .7  # resizing redraws the dialog; a key sent during it is lost
key Enter; answered 4; ok "Enter denies" "$(asked you/yours)/$(said 'The user refused this pull request to you/yours. Do')" 0/1
pr you/yours; until_ 5 'not in your list' > /dev/null; sleep .7; key w; until_ 2 'Why not?' > /dev/null; key 'Wrong one' Enter; answered 5  # .7: the dialog takes keys only once it is up
ok "the model is told why" "$(asked you/yours)/$(said 'to you/yours: Wrong one')" 0/1
pr you/yours; until_ 5 'not in your list' > /dev/null; key C-c; answered 6; ok "Ctrl+C denies" "$(asked you/yours)/$(n 'not in your list')" 0/0
key 'lua:bash("sleep 2") create_pull_request({repository="you/yours", base="main", head="x", title="t", body="b"})' Enter; for _ in $(seq 60); do [ "$(n 'not in your list')" = 1 ] && break; key y; sleep .05; done; key y Enter; until_ 5 'not in your list' > /dev/null  # the Enter must have had its chance to answer wrongly
ok "what is typed when it opens does not answer" "$(n 'not in your list')/$(asked you/yours)" 1/0; sleep .7  # the Enter above settles first; then y answers
key y; answered 7; ok "y allows it once" "$(asked you/yours)" 1; ok "and the draft is still there" "$(shot | grep -c '^› y')" 1; key C-c
pr you/yours; ok "the next one is asked about again" "$(until_ 5 'not in your list')" 1; key C-c
"$B" "lua:print(pcall(create_pull_request, {repository='you/yours', base='main', head='x', title='t', body='b'}))" > /dev/null 2>&1; ok "where nobody is there it is refused" "$(asked you/yours)/$(said 'is not there to ask')" 1/1
try_mine(){ "$B" "lua:print(pcall(create_pull_request, {repository='me/mine', base='main', head='x', title='t', body='b'}))" > "$T/out" 2>&1; }
guarded "{alowed = {'me/mine'}}"; try_mine; ok "with settings that are wrong, all are refused" "$(asked me/mine)/$(said 'init.lua is wrong')" 1/1
set_up "= = 1"; try_mine; ok "with a file that is wrong, odla does not even start" "$(asked me/mine)/$(grep -c "unexpected symbol" "$T/out")" 1/1
guarded "{allowed = {}}"; try_mine; ok "with an empty list, all are asked about" "$(asked me/mine)/$(said 'allows no pull requests to me/mine')" 1/1
set_up; "$B" 'lua:print("is", create_pull_request)' > /dev/null 2>&1; ok "without settings there is no guard" "$(said 'is\tnil')" 1
}

panels(){
cat > ci.lua <<'LUA'
trigger("ci", {wait_for = "cat checks; ! grep -qE 'pending|fail' checks", fail_for = "grep fail checks", prompt = "Say it", panel = [[
  if phase == "there" then return {banner = "good", title = "CI passed", text = "all of them"} end
  if phase == "failed" then return {banner = "bad", title = "CI failed", text = output} end
  local parts = {}
  for bucket, check in output:gmatch("(%S+) ([^\n]+)") do parts[#parts + 1] = {line = {{text = "● ", style = bucket == "pass" and "good" or "warn"}, check}} end
  return parts
]]})
LUA
printf 'pending lint\npending unit\n' > checks
quick; open; key 'lua:dofile("ci.lua")' Enter; ok "a trigger has a panel" "$(until_ 5 '● unit')$(n '● lint')" 11
until_ 5 LAST-LINE > /dev/null; printf 'pass lint\npending unit\npending slow\n' > checks; ok "that follows each look" "$(until_ 5 '● slow')" 1
printf 'pass lint\nfail unit\n' > checks; ok "a failure is big" "$(until_ 5 '██     CI failed')$(n '     fail unit')" 11; until_ 5 'The trigger `ci` fired\|About the trigger' > /dev/null
ok "and stays after the turn" "$(until_ 8 '• ci  ended')$(n 'CI failed')" 11
key C-d; open --session "$(ls -t "$T"/home/sessions/*/*.jsonl | head -1)"; ok "also in the session opened again" "$(until_ 5 'CI failed')" 1
printf 'pending lint\n' > checks; key 'lua:dofile("ci.lua")' Enter; ok "until the user goes on" "$(until_ 5 '● lint')$(n '██     CI failed')" 10
until_ 5 LAST-LINE > /dev/null; printf 'pass lint\n' > checks; ok "all is well" "$(until_ 5 'CI passed')" 1

cat > tools.lua <<'LUA'
trigger("tools", {wait_for = "exit 1", fail_for = "never: a test", prompt = "Say it", panel = [[
  local text = read("note"):gsub("\n", "")
  local out = bash("printf hi").output
  return {fields = {{"note", text .. out}}}
]]})
LUA
printf look > note
key 'lua:dofile("tools.lua")' Enter
ok "a panel runs as a script with the session's tools" "$(until_ 8 '● tools' > /dev/null; until_ 8 'note lookhi' > /dev/null; n 'note lookhi')" 1
key "/triggers delete tools" Enter
}

settings(){
quick; open; key 'lua:trigger("x", {at = "+0s", prompt = "Say it"})' Enter; until_ 5 'Say it' > /dev/null; until_ 5 'fired: it is' > /dev/null; key C-d
open --session "$(grep -l "fired: it is" "$T"/home/sessions/*/*.jsonl)"; ok "an old session shows who spoke" "$(until_ 3 'fired: it is')/$(n '<from')" 1/0
echo 'waiting for checks' > status
key 'lua:print(trigger("ci", {wait_for = "cat status; exit 1", fail_for = "never: a status file cannot fail"}))' Enter
ok "the first look reports what the script printed" "$(until_ 5 'If this shows a mistake, set it again' > /dev/null; shot | grep -Eq '^│ waiting for checks *$' && echo yes)" yes
echo 'waiting for review' > status
ok "the last look updates on its own" "$(until_ 5 '• ci  waiting · waiting for review')" 1
key /triggers Enter
ok "the list shows when it last looked and what it found" "$(until_ 3 'ci · waits for `cat status; exit 1` every 1 s · cannot fail: a status file cannot fail · looked' > /dev/null; shot | grep -c 'looked .*: waiting for review')" 1
set_up 'extensions.triggers = {evry = 1}'; open
ok "a mistake is shown" "$(until_ 3 'The extension triggers is off')" 1; key 'lua:print("is", trigger)' Enter; until_ 5 LAST-LINE > /dev/null; ok "and turns it off" "$(shot | grep -cE '^│ is +nil')" 1
key "/trig"; until_is 5 1 n '/trig' > /dev/null; ok "with its command" "$(n 'List the triggers')" 0
set_up 'extensions.monitor = false'; open; ok "the old name says the new one" "$(until_ 3 'monitor is now part of triggers')" 1
set_up 'extensions.triggers = false'; open; ok "off without a word" "$(n 'extension')" 0
set_up; "$B" 'lua:print("is", trigger)' > "$T/out" 2>&1; ok "not where nobody can be woken" "$(cat "$(ls -t "$T"/home/sessions/*/*.jsonl | head -1)" | grep -c 'is\\tnil')" 1
}

recap(){
set_up 'extensions.recap = {after = 2}'; open
key 'lua:print("hello recap")' Enter; until_ 5 LAST-LINE > /dev/null
ok "a recap appears below the prompt by itself, rendered as markdown" "$(until_ 8 '• first item that is also long')" 1
ok "with its next line" "$(n '• second')" 1
key /recap Enter
until_is 10 0 n '• first item that is also long' > /dev/null
until_ 10 '• first item that is also long' > /dev/null
ok "typed again it stays one panel" "$(n 'Recap')" 1
key 'lua:bash("sleep 3")' Enter
ok "hidden while the agent works" "$(until_is 10 0 n 'Recap')" 0
ok "back when it idles" "$(until_ 10 '• first item that is also long')" 1
key '/recap off' Enter
ok "off takes it away" "$(gone 3 'Recap')" 0
set_up 'extensions.recap = false'; open
key /recap Enter
ok "off means no command" "$(until_ 3 'There is no command or skill /recap.')" 1
}

leave(){
set_up; open
key 'lua:print(exit())' Enter
local end=$((SECONDS+5)); while X has-session -t s 2>/dev/null && [ $SECONDS -lt $end ]; do sleep .1; done
ok "the exit tool closes odla" "$(X has-session -t s 2>/dev/null && echo yes || echo gone)" gone
ok "its result is in the session" "$(grep -c 'Odla exits after the calls' "$T"/home/sessions/*/*.jsonl)" 1
open --session "$(grep -l 'Odla exits after the calls' "$T"/home/sessions/*/*.jsonl)"
ok "the session opens again, the exit call in it" "$(until_ 5 'print(exit())')/$(n 'ended while')" 2/0
set_up 'extensions.exit = false'; open
key 'lua:print("is", exit)' Enter; until_ 5 LAST-LINE > /dev/null
ok "and turned off has no exit tool" "$(shot | grep -cE 'is +nil')" 1
}

"$1"
