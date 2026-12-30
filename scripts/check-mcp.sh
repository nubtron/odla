#!/bin/bash
# Checks MCP servers, local and remote, and signing in to them, against mocks.
# Usage: scripts/check-mcp.sh path/to/odla
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1"); T=$(realpath "$(mktemp -d)"); mkdir "$T/work" "$T/home" "$T/apart" "$T/tools" "$T/many" "$T/brief" "$T/strict"; cd "$T/work" || exit
# Keeps odla from opening the browser.
export SSH_CONNECTION=test ODLA_HOME=$T/home; unset TMUX
python3 -I "$here/mock-server.py" "$T/port" & model=$!; python3 -I "$here/mock-mcp.py" http "$T/mcp" & mcp=$!; disown -a
X="tmux -L odlamcp-$$ -f /dev/null"; trap 'kill $model $mcp; $X kill-server 2>/dev/null; rm -rf "$T"' EXIT
. "$here/lib.sh"; wait_file "$T/port"; wait_file "$T/mcp"; url=http://127.0.0.1:$(cat "$T/mcp"); : > "$T/mcp.log"
export OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat "$T/port") ODLA_MODEL=openrouter/z-ai/glm-5.3-flash
# Stands in for the keychain, which has to keep the user's own. It gives up while $T/locked is there.
mkdir "$T/bin"; cat > "$T/bin/security" <<END
#!/bin/bash
[ -e "$T/locked" ] && { echo "it is locked" >&2; exit 36; }
case \$1 in
  -i) read -r line; [ -e "$T/key" ] && exit 45; echo "\${line##* }" > "$T/key";;
  store) cat > "$T/key";;
  lookup) cat "$T/key" 2>/dev/null;;
  *) cat "$T/key" 2>/dev/null || exit 44;;
esac
END
chmod +x "$T/bin/security"; cp "$T/bin/security" "$T/bin/secret-tool"; export PATH=$T/bin:$PATH
# Each part has a copy of the mock, to tell their processes apart.
cp "$here/mock-mcp.py" "$T/home"; cp "$here/mock-mcp.py" "$T/tools"
local_server="\"command\": \"python3\", \"args\": [\"-I\", \"$T/home/mock-mcp.py\", \"stdio\"]"
cat > "$T/home/mcp.json" <<END
{"mcpServers": {
  "my-jira": {$local_server, "description": "Issues of the team", "toolExposure": {"delete_*": "hidden"}},
  "broken": {"command": "python3", "args": ["-I", "$T/home/mock-mcp.py", "stdio", "crash"]},
  "impatient": {$local_server, "timeout": 0},
  "open": {"url": "$url/open/mcp"},
  "keyed": {$local_server, "env": {"KEY": "!cat $T/token"}},
  "expiring": {"url": "$url/dcr/mcp", "headers": {"Authorization": "!cat $T/token"}},
  "fixed": {"url": "$url/dcr/mcp", "headers": {"Authorization": "!echo Bearer fixed"}},
  "atlassian": {"url": "$url/dcr/mcp"},
  "far": {"url": "$url/far/mcp"},
  "slack": {"url": "$url/own/mcp", "oauth": {"clientId": "app", "clientSecret": "!echo s3cret", "scope": "read"}},
  "stale": {"url": "$url/stale/mcp", "oauth": {"clientId": "app", "clientSecret": "!echo s3cret", "scope": "read"}},
  "rescued": {"url": "$url/own/mcp", "oauth": {"clientId": "app", "clientSecret": "!echo s3cret", "scope": "read"}},
  "noapp": {"url": "$url/own/mcp"},
  "looker": {$local_server, "excludeAgents": ["main"], "description": "Looks things up"}
}}
END
sed "s#$T/home/#$T/tools/#" "$T/home/mcp.json" | tee "$T/tools/mcp.json" > "$T/apart/mcp.json"; echo 'defaults.tools = "separate"' > "$T/apart/init.lua"
many="\"command\": \"python3\", \"args\": [\"-I\", \"$T/tools/mock-mcp.py\", \"stdio\", \"many\"]"
echo "{\"mcpServers\": {\"many\": {$many}}}" > "$T/many/mcp.json"
decisions(){ echo "decision_model = 'box/typesafe/jev-1.16' providers.box = {api_key_command = 'echo $1', decisions = {url = 'http://127.0.0.1:$(cat "$T/port")/decisions', format = 'system_one'}}" > "$T/many/init.lua"; }
# say <prompt>: what the last tool call returned
say(){ local d; d=$(mktemp -d "$T/run.XXXX"); cd "$d" || return; "$B" "$1" > out 2>&1 || cat out; python3 -I -c '
import glob,json,os,sys
for path in glob.glob(sys.argv[1]+"/sessions/*/*.jsonl"):
    lines=open(path).read()
    if os.path.basename(sys.argv[2]) not in lines: continue
    for line in lines.splitlines():
        for part in (json.loads(line).get("message") or {}).get("content") or []:
            if isinstance(part.get("content"),list): text="".join(x.get("text","") for x in part["content"])
print(text.strip())' "$ODLA_HOME" "$d"; }

calling(){ export ODLA_HOME=$T/tools
ok "a word finds tools" "$(say 'lua:print(mcp.help("my-jira", "issues"))')" "search-issues{text=, [fields=], [limit=]}: Search issues by text."
ok "all about one tool" "$(say 'lua:print(mcp.help("my_jira", "search_issues"))' | grep -cE '^(More about it.|Arguments: .*"limit")')" 2
ok "a hidden tool is not there" "$(say 'lua:print(mcp.help("my-jira"):find("delete"), pcall(mcp.my_jira.delete_all))' | head -1)" "nil	false	mcp: \`my-jira\` has no tool \`delete_all\`. It has:"
ok "text and data" "$(say 'lua:local r = mcp.my_jira.search_issues{text = "a", limit = 2, fields = {}} print(#r.data.found, r.data.given.fields, r)')" '2	{}	{"found": ["a", "a"], "given": {"fields": {}, "limit": 2, "text": "a"}}'
ok "calls at the same time" "$(say 'lua:local t = os.time() local l = {} for i = 1, 8 do l[i] = {mcp.open.slow} end l[9] = {bash, "echo hi"} local r = parallel(l) print(r[8].text, r[9].output, os.time() - t < 4)' | tr -d '\n')" "done	hi	true"
ok "arguments named in a job" "$(say 'lua:local r = parallel({mcp.my_jira.search_issues, text = "a", limit = 2}) print(r[1].data.given.text, r[1].data.given.limit)')" "a	2"
ok "a tool that fails" "$(say 'lua:print(pcall(mcp.open.fail))')" "false	mcp: it broke"
ok "a picture is saved" "$(say 'lua:local p = mcp.open.picture().text:match("saved to (.*)%]") print(io.open(p):read("a")) os.remove(p)')" "png!"
ok "a program's complaint is shown" "$(say 'lua:print(pcall(mcp.broken.x))' | grep -c 'the database is missing')" 1
ok "a call that takes too long" "$(say 'lua:print(pcall(mcp.impatient.slow))')" "false	mcp: no answer within 0 s; it may still have been done"
ok "a key in a header" "$(say 'lua:print(mcp.fixed.search_issues{text = "b"}.data.found[1])')" "b"
echo Bearer old > "$T/token"
ok "a key that expired is read again" "$(say "lua:mcp.keyed.search_issues{text = 'a'} bash('echo Bearer fixed > $T/token') print(mcp.expiring.search_issues{text = 'b'}.data.found[1])")" "b"
ok "an unknown server" "$(say 'lua:print(pcall(mcp.nope.x))' | grep -c 'no MCP server `nope`; there is atlassian, broken')" 1
ok "as a separate tool" "$(ODLA_HOME=$T/apart say 'call:mcp {"server":"open","tool":"search-issues","arguments":{"text":"c"}}')" '{"found": ["c"], "given": {"text": "c"}}'
ok "a big error is cut in a script" "$(say 'lua:mcp.open.fail{big=true}' | grep -c 'were cut here')" 1
ok "a big error is cut as a separate tool" "$(ODLA_HOME=$T/apart say 'call:mcp {"server":"my-jira","tool":"fail","arguments":{"big":true}}' | grep -c 'were cut here')" 1
cp "$here/mock-mcp.py" "$T/brief"
echo "{\"mcpServers\": {\"brief\": {\"command\": \"python3\", \"args\": [\"-I\", \"$T/brief/mock-mcp.py\", \"stdio\", \"brief\"], \"idleMinutes\": 0.02}}}" > "$T/brief/mcp.json"
ok "a server idle for its idleMinutes stops and starts again" "$(ODLA_HOME=$T/brief say 'lua:mcp.brief.search_issues{text = "a"} local n = function() return tonumber(bash("pgrep -f \"stdio brie[f]\" | wc -l").output) end local running = n() bash("sleep 3") local stopped = n() print(mcp.brief.search_issues{text = "a"}.data.found[1], running, stopped, n())')" $'a\t1\t0\t1'
cp "$here/mock-mcp.py" "$T/strict"
echo "{\"mcpServers\": {\"strict\": {\"command\": \"python3\", \"args\": [\"-I\", \"$T/strict/mock-mcp.py\", \"stdio\", \"strict\"]}}}" > "$T/strict/mcp.json"
ok "a server that rejects unknown protocol versions" "$(ODLA_HOME=$T/strict say 'lua:print(mcp.strict.search_issues{text = "s"}.data.found[1])')" "s"
export ODLA_HOME=$T/many; decisions the-key; slow='"why is it slow, looking at the page"'
ok "many tools are not all listed" "$(say 'lua:print(mcp.help("many"))' | tail -1 | sed 's/ Ask.*each:/ .../')" "It has 50 tools. ... logs (3)"
ok "a word finds some of many" "$(say 'lua:print(mcp.help("many", "logs"))' | cut -d'{' -f1 | tr '\n' ' ')" "list_logs search_logs clear_logs "
ok "a decision model finds those for a task" "$(say "lua:print(mcp.help('many', $slow))" | sed -n '1p;2p;$=' | tr '\n' ' ')" "Those that fit best, of 50: start_trace{}: Records what the page does 11 "
ok "a wrong name of many" "$(say 'lua:print(pcall(mcp.many.serch_log))' | sed -n '1p;2p' | tr '\n' ' ')" "false	mcp: \`many\` has no tool \`serch_log\`. The closest are: search_logs{}: Searches log lines "
decisions wrong; ok "by words when the decision model fails" "$(say "lua:print(mcp.help('many', $slow))" | head -3 | cut -c1-75 | tr '\n' '|')" "[Searched by words only: asking box/typesafe/jev-1.16: 401 Unauthorized: wr|Those with the most of these words, of 50:|start_trace{}: Records what the page does|"
toolprocs(){ pgrep -f "$T/tools/mock-mcp.py stdio" | wc -l | tr -d ' '; }
ok "local servers end with odla" "$(until_is 5 0 toolprocs)" 0

}

signing_in(){
ok "told to sign in" "$(say 'lua:print(pcall(mcp.atlassian.fail))')" "false	mcp: connecting to \`atlassian\`: the user has to sign in first: ask them to run /mcp login atlassian"
# browser <server> [curl options]: sign in as a browser on this computer would.
browser(){ local s=$1; shift; "$B" mcp login "$s" < /dev/null > "$T/$s.out" 2>&1 & local p=$!; for _ in $(seq 50); do grep -q '^http' "$T/$s.out" && break; kill -0 $p 2>/dev/null || break; sleep .1; done
  page=$(grep '^http' "$T/$s.out") && curl -sL "$@" "$page" > "$T/$s.page"; wait $p; tail -1 "$T/$s.out"; }
ok "a sign-in that is refused" "$(browser atlassian -A deny)" "Error: The user said no"
ok "an app is registered" "$(browser atlassian)" "Signed in."
ok "the browser gets a page" "$(cat "$T/atlassian.page")" "You can close this page and go back to odla."
ok "one's own app" "$(browser slack)" "Signed in."
ok "a server that wants one's own app" "$(browser noapp > /dev/null; grep -c 'takes only apps that it knows.*clientId' "$T/noapp.out")" 1
ok "only the user can read it" "$(stat -f %Lp "$T/home/mcp-auth" "$T/home/mcp-auth/slack.json" 2>/dev/null | tr '\n' ' ' || stat -c %a "$T/home/mcp-auth" "$T/home/mcp-auth/slack.json" | tr '\n' ' ')" "700 600 "
ok "sign-ins are not in plain text" "$(cd "$T/home/mcp-auth"; grep -lE '"secret":"sealed:' *.json | tr '\n' ' '; grep -lE 'access_token|refresh|s3cret' *.json)" "atlassian.json slack.json "
ok "a registered app whose sign-in page is elsewhere" "$(browser far)" "Signed in."
# The mock's sign-ins go stale after 2 s: these three waits are for its clock, not for output.
sleep 2.1; renewing=
for s in atlassian slack; do for i in 1 2 3; do say "lua:print(mcp.$s.search_issues{text = \"$i\"}.data.found[1])" > "$T/$s.$i" & renewing+=" $!"; done; done; wait $renewing
ok "access is renewed, by one odla at a time" "$(cat "$T"/{atlassian,slack}.[123] | tr '\n' ' ')$(grep -vc renewed "$T/mcp.log")" "1 2 3 1 2 3 0"
sed "s#$url/own#$url/dcr#" "$T/home/mcp.json" > "$T/m"; cp "$T/home/mcp.json" "$T/keep"; cp "$T/m" "$T/home/mcp.json"
ok "a sign-in is not sent to another address" "$(say 'lua:print(pcall(mcp.slack.fail))' | grep -c 'sign in first')" 1; cp "$T/keep" "$T/home/mcp.json"
ok "all servers in a list" "$("$B" mcp | grep -cE '^(my-jira: 4|open: 5|fixed: 5|atlassian: 5|slack: 5) tools$')" 5
sleep 2.1; touch "$T/locked"; ok "a keychain that is locked" "$(say 'lua:print(pcall(mcp.slack.fail))' | grep -c 'it is locked.*secrets = .*plain')" 1; rm "$T/locked"
mv "$T/key" "$T/kept"; ok "a key that is gone" "$(say 'lua:print(pcall(mcp.slack.fail))' | grep -c 'sign in first')" 1; mv "$T/kept" "$T/key"
echo 'secrets = "plain"' > "$T/home/init.lua"
ok "plain text, if asked for" "$(browser slack)$(grep -c access_token "$T/home/mcp-auth/slack.json")" "Signed in.1"; rm "$T/home/init.lua"
ok "which is not used otherwise" "$(say 'lua:print(pcall(mcp.slack.fail))' | grep -c 'sign in first')" 1
ok "but replaced" "$(browser slack)$(grep -c access_token "$T/home/mcp-auth/slack.json")" "Signed in.0"
ok "sign out" "$("$B" mcp logout atlassian; "$B" mcp logout atlassian)" "Signed out.
There was no sign-in."
ok "a sign-in that goes stale" "$(browser stale)" "Signed in."
sleep 2.1
ok "a stale sign-in is forgotten when it is used" "$(say 'lua:print(pcall(mcp.stale.search_issues{text = "x"}))' | grep -c 'sign in first')$(test -e "$T/home/mcp-auth/stale.json"; echo $?)" "11"

$X new-session -d -x 200 -y 40 -e ODLA_TEST_SIGN_IN_SOCKET=$T/signin.sock "$B --hide-compact"
shot(){ $X capture-pane -p -S - ; }
has(){ shot | grep -cE -- "$1"; }
hasf(){ shot | grep -cF -- "$1"; }
started(){ $X capture-pane -p -t "$1" | grep -cF 'glm-5.3-flash 1M '; }
scoutlooker(){ $X capture-pane -p -t scout | grep -cE '^(→ |  )(●|○) looker .*stdio$'; }
onlylooker(){ $X capture-pane -p -t only | grep -cE '^(→ |  )(●|○) looker  x · not for main$'; }
lastline(){ shot | grep -c LAST-LINE; }
homeprocs(){ pgrep -f "$T/home/mock-mcp.py stdio" | wc -l | tr -d ' '; }
until_is 10 1 hasf 'glm-5.3-flash 1M ' >/dev/null
ok "server count at the start" "$(shot | grep -c 'MCP: [1-9]')" 1
$X send-keys /context Enter
ok "/context names the servers" "$(until_is 5 1 hasf 'atlassian, broken')" 1
$X send-keys "/mcp" Enter; found=$(until_is 5 1 has '^(→ |  )(●|○) atlassian .*dcr/mcp · needs sign-in$')
$X send-keys "slack"; sleep .4; found="$found$(until_is 5 1 has '^(→ |  )(●|○) slack .*own/mcp · signed in$')"; ok "/mcp" "$found" 11  # .4: the filter settles before End below scrolls the list, not the filter
$X send-keys End; sleep .4; for i in $(seq 20); do shot | grep -qE '^(→ |  )(●|○) looker .*stdio · not for main$' && break; $X send-keys End; sleep .2; done; ok "/mcp shows those for other agents" "$(shot | grep -cE '^(→ |  )(●|○) looker .*stdio · not for main$')" 1
ok "a scout has them as its own" "$($X new-session -d -x 200 -y 40 -s scout "$B --agent scout --model $ODLA_MODEL --hide-compact"; until_is 10 1 started scout >/dev/null; $X send-keys -t scout /mcp Enter; until_is 5 1 scoutlooker >/dev/null; scoutlooker; $X kill-session -t scout)" 1
mkdir "$T/only"; echo '{"mcpServers": {"looker": {"command": "x", "scout": true}}}' > "$T/only/mcp.json"
ok "a server only for other agents is not none" "$($X new-session -d -x 200 -y 40 -s only "ODLA_HOME=$T/only $B --hide-compact"; until_is 10 1 started only >/dev/null; $X send-keys -t only /mcp Enter; until_is 5 1 onlylooker >/dev/null; onlylooker; $X kill-session -t only)" 1
$X send-keys Escape; $X send-keys "/mcp" Enter; $X send-keys "jira"; ok "/mcp searches what servers are for" "$(until_is 5 2 has 'MCP servers  › jira|Issues of the team')" 2
$X send-keys Escape; $X send-keys "/mcp" Enter Enter; ok "Enter on a server opens what can be done with it" "$(until_is 5 1 hasf '→ Sign in')" 1
$X send-keys Escape; $X send-keys "/mcp slack" Enter; ok "/mcp <server> opens it" "$(until_is 5 1 hasf '→ Sign out')" 1
$X send-keys Escape; $X send-keys "/mcp stale" Enter; ok "/mcp offers Sign in for a forgotten sign-in" "$(until_is 5 1 hasf '→ Sign in')" 1
python3 "$here/mock-signin-helper.py" "$T/signin.sock" "$T/helper.log" & for i in $(seq 20); do test -S "$T/signin.sock" && break; sleep .2; done
$X send-keys Escape; $X send-keys "/mcp login rescued" Enter; for i in $(seq 20); do shot | grep -q 'Signed in to rescued' && break; sleep .5; done; ok "an extension can answer a sign-in" "$(shot | grep -c 'Signed in to rescued')$(grep -c forwarded "$T/helper.log")" "11"
$X send-keys Escape
$X send-keys "/mcp login atlassian" Enter; ok "the page to sign in at" "$(until_is 5 1 hasf 'dcr/authorize')" 1
$X send-keys Escape; ok "Esc cancels" "$(until_is 5 1 hasf 'Not signed in.')" 1
$X send-keys "/mcp login atlassian" Enter; until_is 5 1 hasf 'dcr/authorize' >/dev/null
page=$(shot | tr -d '\n ' | sed "s#.*\($url/dcr/authorize.*\)Ifthebrowser.*#\1#"); to=$(curl -s -o /dev/null -w '%{redirect_url}' "$page")
$X set-buffer "$to"; $X paste-buffer -p; ok "the address can be pasted" "$(until_is 5 1 hasf 'Signed in to atlassian.')" 1
before=$(shot | grep -c LAST-LINE); $X send-keys "lua:print(mcp.atlassian.slow().text, mcp.my_jira.slow().text)" Enter; for i in $(seq 40); do test "$(shot | grep -c LAST-LINE)" -gt "$before" && break; sleep .5; done; $X send-keys "/mcp" Enter; for i in $(seq 20); do test "$(shot | grep -c 'running, [45] tools')" -ge 2 && break; sleep .5; done
ok "they stay running" "$(shot | grep -c 'running, [45] tools')" 2
ok "running servers have a filled dot at the left" "$(shot | grep -cE '● (atlassian|my-jira) .*running, [0-9]+ tools')" 2
$X send-keys Escape; before2=$(lastline); $X send-keys "lua:print(pcall(mcp.broken.x))" Enter; until_is 10 $((before2 + 1)) lastline >/dev/null; $X send-keys "/mcp" Enter
ok "a server whose last start failed has a filled dot at the left" "$(until_is 8 1 has '● broken .*last try failed')" 1
ok "calls are shown" "$(shot | grep -c 'mcp atlassian.slow')" 1
$X send-keys Escape; $X send-keys C-d; ok "and end with the interface" "$(until_is 8 0 homeprocs)" 0
}
calling > "$T/calling" & part=$!; signing_in; wait $part; cat "$T/calling"
