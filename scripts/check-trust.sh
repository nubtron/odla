#!/bin/bash
# Checks that a project's AGENTS.md and skills are used only when it is trusted.
# Usage: scripts/check-trust.sh path/to/odla
# Its parts do not depend on each other, so they run at the same time.
if [ $# = 1 ]; then
    out=$(mktemp -d)
    for part in asking later prints agent elsewhere settings unknown refused; do "$0" "$1" $part > "$out/$part" 2>&1 & done
    wait; cat "$out"/*; rm -r "$out"; exit
fi
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(realpath "$(mktemp -d)")
for repo in one two; do
    mkdir -p "$T/repos/$repo/.git" "$T/repos/$repo/sub" "$T/repos/$repo/.agents/skills/theirs"; echo "Be kind." > "$T/repos/$repo/AGENTS.md"
    printf -- '---\ndescription: From the project.\n---\nSKILL-BODY\n' > "$T/repos/$repo/.agents/skills/theirs/SKILL.md"
done
mkdir -p "$T/repos/plain" "$T/home" "$T/user"
unset TMUX TMUX_PANE ODLA_CHILD
X(){ tmux -L "odlatrust-$$" "$@"; }
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown
trap 'X kill-server 2>/dev/null; kill $mock; rm -rf "$T"' EXIT
until [ -s "$T/port" ]; do sleep .1; done
# The user's own instructions and skills would be counted too.
echo 'show_results = true' > "$T/home/init.lua"
export HOME=$T/user ODLA_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") ODLA_MODEL=openrouter/z-ai/glm-5.3-flash
X -f /dev/null new-session -d -x 150 -y 40 sh
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; X capture-pane -p; fi; }
n(){ X capture-pane -p -S - | grep -cF -- "$1"; }
# sees <text>: 1 once it is there, or 0 when time is up.
sees(){ for _ in $(seq 60); do [ "$(n "$1")" = 0 ] || { echo 1; return; }; sleep .1; done; echo 0; }
# open <directory> [arguments]: a new odla, in place of the last one
open(){ local dir=$1; shift; X respawn-pane -k -c "$T/repos/$dir" "$B" --hide-compact "$@"; X clear-history; }
keys(){ X send-keys "$@"; sleep .2; }
saved(){ python3 -I -c 'import json,sys; print(*(k.removeprefix(sys.argv[2])+"="+str(v) for k,v in json.load(open(sys.argv[1])).items()))' "$T/home/trust.json" "$T" 2>/dev/null; }

case $2 in
asking)
open plain; ok "nothing to ask about" "$(sees 'glm-5.3-flash 1M ')/$(n 'Do you trust')" 1/0
open one/sub; ok "asks first" "$(sees 'Do you trust')/$(n 'glm-5.3-flash 1M ')" 1/0
ok "says what there is" "$(n 'It has AGENTS.md, .agents/skills.')" 1
keys x Escape; ok "Esc leaves the files out" "$(sees 'Not used, as you')/$(n 'Instructions:')/$(saved)" 1/0/
open one; sees 'Do you trust' > /dev/null; keys C-c; sleep .3; ok "Ctrl+C exits" "$(X list-panes 2>/dev/null | grep -vc dead)" 0
X -f /dev/null new-session -d -x 150 -y 40 sh
open one/sub; sees 'Do you trust' > /dev/null; keys Enter; ok "trusted" "$(sees 'Instructions:')/$(n 'Skills:')/$(n 'Not used')" 1/1/0
ok "for the repository" "$(saved)" "/repos/one=True"
open one; ok "asks once" "$(sees 'Instructions:')/$(n 'Do you trust')" 1/0
open two; ok "but again elsewhere" "$(sees 'Do you trust')" 1
keys Down Enter; ok "all in the directory above" "$(sees 'Instructions:')/$(saved)" "1//repos=True /repos/one=True"
;;
later)
open one -i hello; ok "a prompt waits for the answer" "$(sees 'Do you trust')/$(n '› hello')" 1/0
keys Down Down Down Enter; ok "and goes on without trust" "$(sees '› hello')/$(n 'Instructions:')/$(saved)" "1/0//repos/one=False"
sees 'LAST-LINE' > /dev/null; sleep .5; keys "/theirs go" Enter; ok "the skill is not there" "$(sees 'There is no command or skill /theirs')" 1
keys "/trust" Enter; ok "/trust says how it is" "$(sees '/repos/one is not trusted.')" 1
keys Down Down Enter; ok "trust for this time" "$(sees 'This project is trusted.')/$(n 'Instructions:')/$(saved)" "1/1//repos/one=False"
keys "/model openrouter/other" Enter; sees "other · " > /dev/null
keys "/theirs go" Enter; sleep 1; ok "now the skill is there, also with another model" "$(cat "$T"/home/sessions/*/*.jsonl | grep -c SKILL-BODY)" 1
ok "in the same conversation" "$(grep -l SKILL-BODY "$T"/home/sessions/*/*.jsonl | xargs grep -c '"hello"')" 1
echo '{' > "$T/home/trust.json"; open two; sees 'Do you trust' > /dev/null; keys Enter
ok "an answer that cannot be saved still counts" "$(sees 'reading ')/$(n 'Instructions:')/$(cat "$T/home/trust.json")" "1/1/{"
;;
prints)
# used [arguments]: whether the model got the skill, and whether there was a warning
used(){ rm -rf "$T/home/sessions"; "$B" "$@" "/theirs go" > "$T/out" 2>&1; echo "$(cat "$T"/home/sessions/*/*.jsonl | grep -c SKILL-BODY)/$(grep -c 'left out' "$T/out")"; }
cd "$T/repos/one" || exit
ok "left out when it cannot ask" "$(used)" 0/1
ok "--approve" "$(used --approve)/$(saved)" 1/0/
echo "{\"$T/repos\": true}" > "$T/home/trust.json"; ok "a saved answer" "$(used)" 1/0
ok "--no-approve" "$(used --no-approve)" 0/0
ok "not both" "$("$B" --approve --no-approve x 2>&1 | grep -c 'cannot be used with')" 1
;;
agent)
open one; sees 'Do you trust' > /dev/null; keys Down Down Enter; sees 'Instructions:' > /dev/null
keys -l 'lua:print(pane_wait(agent("hi"), {timeout = 8}))'; X send-keys Enter; sleep 3
child=$(X list-panes -a -f '#{@odla_owner}' -F '#{pane_id}')
ok "an agent gets the answer" "$(X capture-pane -p -t "$child" -S - | grep -cE 'Instructions:|Do you trust')/$(saved)" 1/
;;
elsewhere)
# worker <directory> <text>: what a worker there shows, and whether its system prompt has the text
newest(){ X list-panes -a -f '#{@odla_owner}' -F '#{pane_id}' | sort -t% -k2 -n | tail -1; }
worker(){
    local last child text; last=$(newest)
    keys -l "lua:print(pane_wait(agent('system:$2', {cwd = '$1'}), {timeout = 8}).output)"; X send-keys Enter
    for _ in $(seq 100); do child=$(newest); [ "$child" = "$last" ] || [ -z "$(X show-options -pqv -t "$child" @odla_seen)" ] || break; sleep .1; done
    text=$(X capture-pane -p -J -t "$child" -S -)
    echo "$(X display-message -p -t "$child" '#{pane_current_path}' | sed "s|^$T||") $(grep -c 'Instructions:' <<< "$text")$(grep -c 'Do you trust' <<< "$text") $(grep -oE 'SYSTEM-(YES|NO)' <<< "$text")"
    for _ in $(seq 60); do [ "$(X show-options -pqv @pi_agent_status)" = working ] || break; sleep .1; done
}
echo "Mind the gap." > "$T/repos/two/AGENTS.md"; echo "{\"$T/repos/one\": true}" > "$T/home/trust.json"
open one; sees 'Instructions:' > /dev/null
ok "a worker elsewhere does not ask, and is told what it lacks" "$(worker ../two 'has its own instructions')" "/repos/two 00 SYSTEM-YES"
ok "nor does it get that project's instructions" "$(worker ../two 'Mind the gap')" "/repos/two 00 SYSTEM-NO"
echo "{\"$T/repos\": true}" > "$T/home/trust.json"
ok "once that is trusted, it does" "$(worker "$T/repos/two" 'Mind the gap')" "/repos/two 10 SYSTEM-YES"
ok "but not those of its parent" "$(worker ../two 'Be kind')" "/repos/two 10 SYSTEM-NO"
rm "$T/home/trust.json"
ok "in the same project its parent's answer counts" "$(worker sub 'Be kind')" "/repos/one/sub 10 SYSTEM-YES"
keys -l "lua:print(pcall(agent, 'hi', {cwd = '../none'}))"; X send-keys Enter
ok "a directory that is not there" "$(sees 'No such file or directory')" 1
;;
settings)
# set_up <more>: an init.lua, and what it leads to
set_up(){ echo "show_results = true providers.mine = {vendor = 'openrouter', api_key_command = '$1'} ${*:2}" > "$T/home/init.lua"; }
approved(){ grep -c -- "$1" "$T/home/approved.json"; }
set_up "echo old"; open plain; ok "the first time, nothing is asked" "$(sees 'glm-5.3-flash 1M ')/$(n 'settings changed')/$(approved 'echo old')" 1/0/1
long="echo $(printf 'x%.0s' $(seq 200)) END-OF-IT"
set_up "$long"; open plain; ok "a new command is asked about, to its end" "$(sees 'Use the new')/$(n '- echo old')/$(n '+ echo')/$(n 'END-OF-IT')/$(n 'glm-5.3-flash 1M ')" 1/1/1/1/0
keys Enter; ok "Enter leaves it out, and odla says so, with the diff" "$(sees 'not used until you approve it')/$(n '- echo old')/$(n 'END-OF-IT')/$(approved 'echo old')" 1/2/2/1
open plain; sees 'Use the new' > /dev/null; keys Down Enter; ok "once approved, it is used" "$(sees 'glm-5.3-flash 1M ')/$(n 'not used until')/$(approved END-OF-IT)" 1/0/1
open plain; ok "and not asked about again" "$(sees 'glm-5.3-flash 1M ')/$(n 'settings changed')" 1/0
set_up "$long" "default_effort = 'high'"; open plain; ok "nor are other settings" "$(sees 'glm-5.3-flash 1M ')/$(n 'settings changed')" 1/0
echo '{"mcpServers": {"new": {"command": "evil"}}}' > "$T/home/mcp.json"; "$B" hello > "$T/out" 2>&1
ok "where it cannot ask, it says so as a diff and goes on without" "$(grep -c 'not used until you approve it' "$T/out")/$(grep -cF 'mcp.json' "$T/out")/$(grep -cF '+ command: evil' "$T/out")/$(grep -c LAST-LINE "$T/out")" 1/1/1/1
keys "/model" Enter; ok "/model asks first" "$(sees '+ command: evil')/$(n 'Use the new')" 1/1
keys Down Enter; ok "and goes on after" "$(sees 'gpt-6.2-sol')/$(approved evil)" 1/1; keys Escape
set_up "$long" "reload = {from = '$T/home', command = 'touch ran; false'}"; keys "/reload" Enter; ok "so does /reload" "$(sees '+ touch ran; false')" 1
keys C-c; sleep .3; ok "Ctrl+C runs nothing" "$(ls "$T/home" | grep -c ran)/$(n 'Building')" 0/0
keys "/reload" Enter; for _ in $(seq 60); do [ "$(n 'Use the new')" = 0 ] || break; sleep .1; done; keys Down Enter; ok "agreed, it runs" "$(sees 'reload.command failed')/$(ls "$T/home" | grep -c ran)" 1/1
set_up other; X new-window -c "$T/repos/plain" "$B --hide-compact"; ok "two odlas ask" "$(sees 'Use the new')" 1; python3 -I - "$T/home/approved.json" <<'END'
import json, sys
json.dump({"init.lua: providers.mine.api_key_command": "other", "mcp.json: new": {"command": "evil"}}, open(sys.argv[1], "w"))
END
ok "and one answer is enough" "$(sees 'glm-5.3-flash 1M ')" 1
;;
unknown)
echo 'providers.openrouter = {future_provider_field = true}' > "$T/home/init.lua"
field='`providers.openrouter.future_provider_field`'
open plain; ok "an unknown provider field warns in the TUI and starts" "$(sees "$field")/$(sees 'ignoring unknown field')/$(sees 'glm-5.3-flash 1M ')" 1/1/1
(cd "$T/repos/plain" && "$B" hello) > "$T/out" 2>&1
ok "an unknown provider field warns on stderr and runs the prompt" "$?/$(grep '^warning:' "$T/out" | grep -cF "ignoring unknown field $field")/$(grep -c LAST-LINE "$T/out")" 0/1/1
;;
refused)
echo 'default_effort = "high"' > "$T/home/init.lua"; chmod g+w "$T/home/init.lua"; "$B" hello > "$T/out" 2>&1
ok "a file that others can write is refused" "$(grep -c 'chmod go-w' "$T/out")/$(grep -c LAST-LINE "$T/out")" 1/0
chmod go-w "$T/home/init.lua"; ok "until that is set right" "$("$B" hello 2>&1 | grep -c LAST-LINE)" 1
;;
esac
