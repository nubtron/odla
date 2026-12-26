#!/bin/bash
# Checks extensions and their settings in the interface, against a mock server.
# Usage: scripts/check-extensions.sh path/to/odle [section...]   (all: fire keep settings)
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); shift
# Each section has a home of its own, as they count what is in the sessions there.
if [ $# != 1 ]; then
  out=$(mktemp -d); trap 'rm -rf "$out"' EXIT; sections=${*:-fire keep settings}
  for section in $sections; do "$here/check-extensions.sh" "$B" "$section" > "$out/$section" 2>&1 & done; wait
  for section in $sections; do cat "$out/$section"; done; exit
fi
T=$(realpath "$(mktemp -d)"); mkdir "$T/work" "$T/home"; cd "$T/work" || exit
X(){ tmux -L "odleext-$$" -f /dev/null "$@"; }
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown; trap 'kill $mock; X kill-server 2>/dev/null; rm -rf "$T"' EXIT
until [ -s "$T/port" ]; do sleep .1; done; unset TMUX
export ODLE_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") ODLE_RELOAD_FROM=$T/none
echo '{default_model: openrouter/z-ai/glm-5.3-flash, roles: {flash: openrouter/z-ai/small}}' > "$T/home/models.yaml"
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; shot; fi; }
shot(){ X capture-pane -p -J -S -; }
n(){ shot | grep -cF -- "$1"; }
key(){ X send-keys "$@"; }
# until_ <seconds> <text>: how often the text is shown, once it is or the time is up
until_(){ local end=$((SECONDS+$1)); while [ "$(n "$2")" = 0 ] && [ $SECONDS -lt $end ]; do sleep .1; done; n "$2"; }
# left <seconds>: how many run that sleep so long, once there are none or after 5 s
left(){ local end=$((SECONDS+5)); while pgrep -f "sleep $1" > /dev/null && [ $SECONDS -lt $end ]; do sleep .1; done; pgrep -f "sleep $1" | wc -l | tr -d ' '; }
gone(){ local end=$((SECONDS+$1)); while [ "$(n "$2")" != 0 ] && [ $SECONDS -lt $end ]; do sleep .1; done; n "$2"; }
open(){ X kill-session -t s 2>/dev/null; X new-session -d -s s -x 150 -y 50 "$B" "$@"; until_ 5 'glm-5.3-flash · ' > /dev/null; }

quick(){ echo '{extensions: {triggers: {every: 1}}}' > "$T/home/config.yaml"; }
journal(){ cat "$T"/home/sessions/*/*.triggers | grep -c "$1"; }

fire(){
quick; open
key 'lua:print(trigger("ci", {wait_for = "echo look >> looks; test -e there && echo it is green || exit 1", prompt = "Merge it"}))' Enter
ok "it returns at once" "$(until_ 5 'The trigger `ci` is set.' > /dev/null; sleep .1; n 'The trigger `ci` is set.')" 2
ok "the status shows it" "$(until_ 3 ' · waiting for ci')" 1
until_ 3 LAST-LINE > /dev/null; key /triggers Enter; ok "/triggers lists it" "$(until_ 3 'ci · waits for `echo look')" 1
sleep 1.5; ok "it looks more than once" "$([ "$(wc -l < looks)" -gt 1 ] && echo yes)" yes; ok "without the model" "$(n LAST-LINE)" 1
key "/model flash" Enter; ok "a role is a model" "$(until_ 5 'small · ')" 1
sleep .3; ok "it goes on with another model" "$(n ' · waiting for ci')" 1
touch there; ok "the agent is woken" "$(until_ 5 'The trigger `ci` fired: it is there (exit code 0).')" 1
ok "with what to do and what was printed" "$(shot | grep -c '^Merge it')$(shot | grep -c '^it is green')" 11
ok "and the status is gone" "$(gone 3 ' · waiting for ci')" 0
sleep .5; ok "the model answers" "$(n LAST-LINE)" 2
ok "the session says who spoke" "$(cat "$T"/home/sessions/*/*.jsonl | grep -c '<from extension=')" 1
key 'lua:print(trigger("bad", {wait_for = "echo oops; exit 3"}))' Enter; ok "a script that fails is refused" "$(until_ 5 'the script failed (exit code 3): oops' > /dev/null; sleep .3; n 'the script failed (exit code 3): oops')/$(n 'The trigger `bad`')" 2/0
sleep .5; key 'lua:trigger("soon", {at = "+1s", prompt = "Stretch"})' Enter; ok "a time" "$(until_ 6 '^Stretch' > /dev/null; until_ 6 'The trigger `soon` fired: it is ')" 1
sleep .5; key 'lua:trigger("copy", {at = "+1s", run = "touch ran"})' Enter; for _ in $(seq 50); do [ -e ran ] && break; sleep .1; done; ok "a command" "$(ls ran)/$(n 'he trigger `copy` fired')" ran/0
sleep .5; key 'lua:trigger("long", {wait_for = "sleep 77.1'$$'; exit 1"})' Enter; until_ 9 ' · waiting for long' > /dev/null; sleep .5
key "/triggers delete lng" Enter; ok "a wrong name" "$(until_ 3 'There is no trigger `lng`; there is long')" 1
key "/triggers delete long" Enter; ok "one can be deleted" "$(gone 3 ' · waiting for long')" 0
ok "with its script" "$(left 77.1$$)" 0; ok "and the model is left alone" "$(n 'he trigger `long` fired')" 0
key "/triggers log" Enter; ok "the log" "$(until_ 3 ' long ended')" 1
}

keep(){
quick; echo a > list; open
key 'lua:print(trigger("list", {watch = "cat list"}))' Enter; ok "what is there is known" "$(until_ 5 'It prints 1 line now' > /dev/null; sleep .1; n 'It prints 1 line now')" 2; until_ 5 LAST-LINE > /dev/null; sleep .3
key 'lua:trigger("old", {wait_for = "sleep 77.2'$$'; exit 1"})' Enter; until_ 9 ' · waiting for list, old' > /dev/null
for _ in $(seq 100); do [ "$(n LAST-LINE)" = 2 ] && break; sleep .1; done; sleep .5; key /new Enter  # not while it still answers
ok "a new session leaves them" "$(gone 3 ' · waiting for')" 0; ok "and stops the scripts" "$(left 77.2$$)" 0
echo b >> list; sleep 1.5; ok "nothing fires there" "$(journal '"event":"due"')" 0
S=$(ls "$T"/home/sessions/*/*.jsonl); open --session "$S"
ok "they go on in their session" "$(until_ 5 'The trigger `list` fired: there is a new line.')" 1; until_ 5 ' · waiting for list, old' > /dev/null
X new-session -d -s two -x 150 -y 50 "'$B' --session '$S'; sleep 60"; for _ in $(seq 50); do X capture-pane -p -t two | grep -q 'Another odle has' && break; sleep .1; done
ok "but in one odle at a time" "$(X capture-pane -p -J -t two | grep -c 'Another odle has this session open')" 1; X kill-session -t two
key /reload Enter; sleep .5; echo c >> list; ok "and after a reload that fails" "$(until_ 8 'printed, which' > /dev/null; sleep 2; journal '"event":"started"')" 2
key "/triggers pause" Enter; ok "they can be paused" "$(until_ 3 ' · 2 paused')" 1; echo d >> list; sleep 1.5; ok "and are quiet then" "$(journal '"event":"started"')" 2
key "/triggers resume" Enter; for _ in $(seq 50); do [ "$(journal '"event":"started"')" = 3 ] && break; sleep .1; done; ok "until they go on" "$(journal '"event":"started"')" 3
sleep .5; key "/triggers delete old" Enter; key C-d; ok "the exit stops the scripts" "$(left 77.2$$)" 0
}

settings(){
quick; open; key 'lua:trigger("x", {at = "+0s", prompt = "Say it"})' Enter; until_ 5 'Say it' > /dev/null; until_ 5 'fired: it is' > /dev/null; sleep .5; key C-d; sleep .5
open --session "$(grep -l "fired: it is" "$T"/home/sessions/*/*.jsonl)"; ok "an old session shows who spoke" "$(until_ 3 'fired: it is')/$(n '<from')" 1/0
echo '{extensions: {triggers: {evry: 1}}}' > "$T/home/config.yaml"; open
ok "a mistake is shown" "$(until_ 3 'The extension triggers is off')" 1; key 'lua:print("is", trigger)' Enter; until_ 5 LAST-LINE > /dev/null; ok "and turns it off" "$(shot | grep -cE '^  is +nil')" 1
key "/trig"; sleep .3; ok "with its command" "$(n 'List the triggers')" 0
echo '{extensions: {monitor: false}}' > "$T/home/config.yaml"; open; ok "the old name says the new one" "$(until_ 3 'monitor is now part of triggers')" 1
echo '{extensions: {triggers: false}}' > "$T/home/config.yaml"; open; ok "off without a word" "$(n 'extension')" 0
rm "$T/home/config.yaml"; "$B" 'lua:print("is", trigger)' > "$T/out" 2>&1; ok "not where nobody can be woken" "$(cat "$(ls -t "$T"/home/sessions/*/*.jsonl | head -1)" | grep -c 'is\\tnil')" 1
}

"$1"
