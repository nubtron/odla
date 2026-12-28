#!/bin/bash
# Checks the tools about the session itself, `history`, `status`, `ask` and `compact`, against a mock server.
# Usage: scripts/check-session.sh path/to/odla
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(mktemp -d); mkdir "$T/work"; cd "$T/work" || exit
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown; trap 'kill $mock; rm -rf "$T"' EXIT
until [ -s "$T/port" ]; do sleep .1; done; url=http://127.0.0.1:$(cat "$T/port")
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; fi; }
for home in on apart; do mkdir "$T/$home"; done
rest="default_model = 'gate/z-ai/glm-5.3-flash' roles.flash = 'gate/odla-ask-test'"
echo "$rest show_results = true providers.gate = {vendor = 'openrouter', models = {['z-ai/glm-5.3-flash'] = {context_window = 60000}}}" > "$T/on/init.lua"
echo "$rest show_results = true providers.gate = {vendor = 'openrouter'} defaults.tools = 'separate'" > "$T/apart/init.lua"
# say <home> <prompts, a line for each>: what the last tool call returned
say(){ ODLA_HOME=$T/$1 GATE_API_KEY=x GATE_BASE_URL=$url "$B" <<< "$2" > "$T/out" 2>&1 || cat "$T/out"; python3 -c '
import glob,json,os,sys
last=max(glob.glob(sys.argv[1]+"/sessions/*/*.jsonl"),key=os.path.getmtime)
text=""
for line in open(last):
    for part in (json.loads(line).get("message") or {}).get("content") or []:
        if "tool_result" in json.dumps(part).lower() or part.get("type")=="toolresult": text="".join(x.get("text","") for x in part["content"])
print(text.strip())' "$T/$1"; }

long=$(printf "word %.0s" {1..12000})   # the mock counts no tokens for calls, so it takes real ones
ok "history finds a prompt" "$(say on $'the NEEDLE is here\nlua:local all = history("nee" .. "dle") print(#all, all[1].who, history(all[1].entry))')" "1	user	the NEEDLE is here"
ok "history has no such words" "$(say on 'lua:print(#history("some" .. "where else"))')" 0
ok "history as a separate tool" "$(say apart $'hello\ncall:history {"what":2}')" hello
ok "status" "$(say on "$long"$'\nlua:local s = status() print(s.model, s.effort, s.context > 11000, s.limit, s.session:match("jsonl"))')" "gate/z-ai/glm-5.3-flash	medium	true	43616	jsonl"
ok "ask" "$(say on 'lua:print(ask("Say it", "one"))')" "ASKED one"
ok "ask about each, with one that fails" "$(say on 'lua:local r = ask("Say it", {"a", "bad", {b = 1}}, {each = true}) print(r[1], r[2].error ~= nil, r[3])')" 'ASKED a	true	ASKED {"b":1}'
ok "ask at the same time as others" "$(say on 'lua:local r = parallel({ask, "Say it", "x"}, {bash, "echo hi"}) print(r[1], r[2].output)')" "ASKED x	hi"
ok "ask has a limit" "$(say on 'lua:local l = {} for i = 1, 2001 do l[i] = "x" end print(select(2, pcall(ask, "Say it", l, {each = true})))')" "ask: this takes 2001, but there are 2000 of 2000 replies left until the user's next prompt"
ok "ask as a separate tool" "$(say apart 'call:ask {"prompt":"Say it","text":"one"}')" "ASKED one"
ok "compact is refused early" "$(say on 'lua:print(select(2, pcall(compact)))' | grep -c 'Not worth it yet')" 1
ok "compact" "$(say on "$long"$'\nlua:print(compact())')" "Older messages are summed up after this."
ok "compact sums up" "$(cat "$T"/on/sessions/*/*.jsonl | grep -c '"type":"compaction"')" 1

# The loop ends by itself after 20 s, should a check fail to stop it.
server='(for i in {1..200}; do sleep .1; echo tick; echo tick >> ticks; done) & echo $! > server;'
grows(){ local n; n=$(wc -l < ticks); sleep 1; [ "$(wc -l < ticks)" -gt "$n" ] && echo yes; kill "$(cat server)"; rm -f ticks; }
say on "lua:bash([==[$server]==])" > /dev/null; ok "a server goes on after odla exits" "$(grows)" yes
# Started with &, odla itself gets SIGINT ignored.
say on "lua:print(bash([==[$server sleep 9]==], {timeout = 1}).output)" > "$T/said" & wait $!
ok "a timeout says what goes on" "$(grep -c "go on in the background: .*$(cat server)" "$T/said")/$(grows)" 1/yes
