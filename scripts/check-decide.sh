#!/bin/bash
# Checks `decide`, which asks a decision model, against a mock of one.
# Usage: scripts/check-decide.sh path/to/odla
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(mktemp -d); mkdir "$T/work"; cd "$T/work" || exit
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; disown; trap 'kill $mock; rm -rf "$T"' EXIT
until [ -s "$T/port" ]; do sleep .1; done; url=http://127.0.0.1:$(cat "$T/port")
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; fi; }
# settings <home>, from stdin
settings(){ mkdir "$T/$1"; { echo 'providers.gate = {vendor = "openrouter"} show_results = true'; cat; } > "$T/$1/init.lua"; }
decisions="decisions = {url = '$url/decisions', format = 'system_one'}"
settings on <<< "decision_model = 'openrouter/typesafe/jev-1.16' providers.openrouter = {api_key_command = 'echo the-key', $decisions}"
settings bad <<< "decision_model = 'openrouter/typesafe/jev-1.16' providers.openrouter = {api_key_command = 'echo other-key', $decisions}"
settings apart <<< "decision_model = 'box/typesafe/jev-1.16' providers.box = {api_key_command = 'echo the-key', $decisions} defaults.tools = 'separate'"
settings off < /dev/null
# say <home> <prompt>: what the last tool call returned. The chat model has a gateway of its own.
say(){ ODLA_HOME=$T/$1 GATE_API_KEY=x GATE_BASE_URL=$url "$B" -m gate/z-ai/glm-5.3-flash "$2" > "$T/out" 2>&1 || cat "$T/out"; python3 -c '
import glob,json,os,sys
last=max(glob.glob(sys.argv[1]+"/sessions/*/*.jsonl"),key=os.path.getmtime)
for line in open(last):
    for part in (json.loads(line).get("message") or {}).get("content") or []:
        if "tool_result" in json.dumps(part).lower() or part.get("type")=="toolresult": text="".join(x.get("text","") for x in part["content"])
print(text.strip())' "$T/$1"; }

ok "a yes or no question" "$(say on 'lua:local r = decide("yes", {a = "Is it?"}) print(r.a > 0.5, decide("nope", {a = "Is it?"}).a)')" "true	0.1"
ok "its cost counts" "$(say on 'lua:decide("yes", {a = "Is it?"}) decide("yes", {a = "Is it?"}) print(status().cost)')" 0.5
ok "options and levels" "$(say on 'lua:local r = decide({text = "x"}, {t = {ask = "Whose?", options = {web = "W", none = "N"}}, u = {ask = "How?", levels = {"low", "mid", "high"}}}) print(r.t.choice, r.t.probabilities.web, r.t.confidence, r.u.score, r.u.confidence, r.u.probabilities[1], r.u.probabilities[2])')" "none	0.5	0	1	1	0	1"
ok "structured questions" "$(say on 'lua:local r = decide({text = "x"}, {t = {ask = {question = "Whose?", focus = "owner"}, options = {web = {what = "The site", not_for = "Apps"}, none = "Nobody"}}}) print(r.t.choice, r.t.confidence)')" "none	0"
ok "each item, in order" "$(say on 'lua:local l = {} for i = 1, 60 do l[i] = i % 3 == 0 and "yes" or "nope" end local n = {} for i, r in ipairs(decide(l, {a = "Is it?"}, {each = true})) do if r.a > 0.5 then n[#n + 1] = i end end print(#n, n[1], n[20])')" "20	3	60"
ok "at the same time as others" "$(say on 'lua:local r = parallel({decide, "yes", {a = "b"}}, {bash, "echo hi"}) print(r[1].a, r[2].output)')" "0.9	hi"
ok "a busy server is asked again" "$(say on 'lua:print(decide("busy yes", {a = "b"}).a)')" "0.9"
ok "a wrong question is explained" "$(say on 'lua:print(select(2, pcall(decide, "x", {mine = {ask = "a", yes = "b"}})))' | grep -c 'question `mine`: say what both')" 1
ok "a refused key is explained" "$(say bad 'lua:print(select(2, pcall(decide, "x", {a = "b"})))')" "decide: asking openrouter/typesafe/jev-1.16: 401 Unauthorized: wrong key"
ok "as a separate tool" "$(say apart 'call:decide {"state":"yes","questions":{"a":"b"}}')" '{"a":0.9}'
ok "not there unless set" "$(say off 'lua:print(decide)')" nil
