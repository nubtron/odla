#!/bin/bash
# Drives the interface in tmux against a mock server, resizing as it works.
# Usage: scripts/check-tui.sh path/to/odla [separate] [section...]
# Sections: basics shell jobs images stash keymap reply models compaction reload reload-tool reload-late retry stream tree fork. All run unless some are named,
# side by side, each with its own tmux, home and mock server.
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1") || exit 1; shift
mode=; [ "$1" != separate ] || { mode=separate; shift; }
sections=${*:-basics results thinking compact shell jobs images stash keymap reply models compaction reload reload-tool reload-late retry stream tree fork}
for s in $sections; do case $s in basics|results|thinking|compact|shell|jobs|images|stash|keymap|reply|models|compaction|reload|reload-tool|reload-late|retry|stream|tree|fork) ;; *) echo "FAIL no section $s"; exit 1;; esac; done
unset ODLA_RELOAD_FROM
reload=/reload-quick; [[ $B != */release/* ]] || reload=/reload

all(){ $X capture-pane -p -S - -J; }
# How many lines have each text, as 1/0/2, all from one look at the screen.
n(){ local screen out= text; screen=$(all); for text; do out=$out/$(grep -cF -- "$text" <<<"$screen"); done; echo "${out#/}"; }
# How many lines show work going on: the spinner and the seconds it has run.
spin(){ all | grep -cE '^[◐◓◑◒]+ [0-9]+s'; }
keys(){ $X send-keys "$@"; }
# Run an expression until it gives what is wanted, for LIMIT seconds (10). What
# is already so before a key takes effect proves nothing: wait for a change first.
poll(){ local end=$((SECONDS + ${LIMIT:-10})); while got=$(eval "$1"); [ "$got" != "$2" ]; do [ $SECONDS -lt $end ] || return 1; sleep .05; done; }
fail(){ echo "FAIL $1: got '$got', want '$2'"; $X capture-pane -p -S -; }
ok(){ if poll "$2" "$3"; then echo "PASS $1"; else fail "$1" "$3"; fi; }
await(){ poll "$1" "$2" || fail "waiting for $1" "$2"; }
# Redrawing after a resize has no sign to wait for.
resize(){ $X resize-window -x $1 -y $2; sleep .4; }
log(){ cat "$T"/home/sessions/*/*.jsonl 2>/dev/null; }
logged(){ log | grep -cF -- "$1"; }
# Wait until this many replies are complete and nothing runs.
# How many replies there are, not counting those quoted in a summary
replies(){ log | grep -vF '"type":"compaction"' | grep -cF LAST-LINE; }
idle(){ await replies $1; await spin 0; }
pid(){ ps -ww -t "$tty" -o pid=,command= | awk -v bin="$B" '$2 == bin {print $1; exit}'; }
resumed(){ ps -ww -p "${before:-0}" -o command= | grep -cF -- "$1"; }
raw(){ stty -a < /dev/$tty | grep -c -- -icanon; }
start(){ keys "clear; $1$run $2" Enter; await 'n "glm-5.3-flash 1M "' 1; await raw 1; }
# As if the settings there are now were approved before.
agree(){ rm -f "$T/home/approved.json"; }
leave(){ before=$(pid); keys C-c C-c; ok "exits" 'ps -p ${before:-0} -o pid= | wc -l | tr -d " "' 0; }
installed(){ cksum < "$T/install/bin/odla"; }

setup(){
    T=$(mktemp -d); X="tmux -L odlatest-$$-$1 -f /dev/null"
    trap '$X kill-server 2>/dev/null; kill $mock; rm -rf "$T"' EXIT; trap 'exit 1' INT TERM HUP
    mkdir -p $T/work/.agents/skills/try-{me,too} $T/home $T/install/bin $T/bin
    printf -- '---\ndescription: Tries it.\n---\nSKILL-BODY\n' > $T/work/.agents/skills/try-me/SKILL.md
    printf -- '---\ndescription: Another.\n---\n' > $T/work/.agents/skills/try-too/SKILL.md
    echo '{"/": true}' > $T/home/trust.json
    printf 'not yet installed\n' > "$T/install/bin/odla"
    echo 'show_results = true' > $T/home/init.lua
    [ -z "$mode" ] || echo 'defaults.tools = "separate"' >> $T/home/init.lua
    # Only a quick or release build reloads through Cargo itself, with its own
    # profile. For others a stand-in installs the given binary; Cargo itself
    # still answers for a bad checkout.
    build=120; if [[ $B != */release/* && $B != */quick/* ]]; then build=10
        cat > $T/bin/cargo <<EOF
#!/bin/sh
[ -f crates/odla-cli/Cargo.toml ] || exec "$(command -v cargo)" "\$@"
[ ! -f "$T/hold-build" ] || exec sleep 15
[ ! -f "$T/slow-build" ] || sleep 4
install -m 755 "$B" "$T/install/bin/odla"
echo '{"reason":"compiler-artifact","target":{"name":"odla"},"executable":"$B"}'
EOF
        chmod +x $T/bin/cargo
    fi
    python3 -I "$here/mock-server.py" $T/port & mock=$!; while [ ! -s $T/port ]; do sleep .05; done
    run="cd $T/work; TMPDIR=$T PATH=$T/bin:\$PATH CARGO_INSTALL_ROOT=$T/install CARGO_NET_OFFLINE=true ODLA_HOME=$T/home OPENROUTER_API_KEY=x OPENROUTER_BASE_URL=http://127.0.0.1:$(cat $T/port) $B -m openrouter/z-ai/glm-5.3-flash --hide-compact"
    $X new-session -d -x 80 -y 24 "sh"; $X set -s extended-keys on; $X set -s extended-keys-format csi-u
    tty=$($X display-message -p '#{pane_tty}' | sed 's#/dev/##')
    start
}

configure(){
    cat > "$T/home/init.lua" <<'EOF'
show_results = true
compaction_model = "openrouter/odla-compaction-test"
selectable_models = {
  "openrouter/z-ai/glm-5.3-flash",
  "openrouter/picker-alpha",
  "openrouter/picker-beta",
  "odla-picker-unconfigured/unknown",
}
providers.openrouter = {models = {["picker-alpha"] = {context_window = 257000}, ["picker-beta"] = {default_effort = "high"}}}
EOF
    [ -z "$mode" ] || echo 'defaults.tools = "separate"' >> "$T/home/init.lua"
}

basics(){
    ok "one status at start" 'n "glm-5.3-flash 1M "' 1
    ok "the prompt has no rules around it" 'all | grep -cE "^─+$"' 0
    ok "a new session shows the peaks and the name" 'n "╱╲╱╲╱" "╭───╮ ╭───┤"' 1/1
    ok "the wide logo has a sky and the prompt has a hint" 'n "✦" "Ask odla…" "Recent sessions"' 1/1/1
    keys "hello"; ok "typing keeps the welcome screen" 'n "› hello" "Recent sessions"' 1/1
    keys Enter; idle 1; keys "usetool" Enter; idle 2
    ok "the timeline replaces the shortcuts" 'n "◆ You" "● Odla" "╰ Plan" "Recent sessions"' 2/2/2/0
    ok "the status has the context and the cost" 'all | grep -cE "^glm-5.3-flash 1M M · .*1% \\\$0.50 *$"' 1
    keys "/stats" Enter; ok "/stats shows the speed, the tokens and the cache" 'n "20.1k tokens" "cache 75%" "tok/s"' 1/1/1
    resize 38 24
    ok "the narrow mark drops only the landscape" 'n "✦" "╱╲╱╲╱" "╭───╮ ╭───┤"' 0/1/1
    resize 30 24; resize 100 24
    # Without joining rows: these are wrapped by odla, not by tmux.
    ok "text is wrapped again for the new width" '$X capture-pane -p -S - | grep -cF "wrap when the pane is narrow, with code in it."' 2
    resize 38 24
    ok "at words in a narrow pane" '$X capture-pane -p -S - | grep -c "^  .*narrow pane *$"' 2
    ok "the scrollback has no old copy" 'n "├ bash  printf" "│ hello"' 1/1
    resize 100 24
    ok "one status after resizes" 'n "glm-5.3-flash 1M "' 1
    ok "replies" 'n LAST-LINE' 2; ok "the command is shown" 'n "├ bash  printf"' 1
    [ -n "$mode" ] || ok "and the script" 'n "├ lua   print"' 1
    ok "prompt once" 'n "│ hello"' 1
    keys "/try"; ok "the menu shows what matches" 'n "/try-me " "/try-too "' 1/1
    keys Down Enter; ok "an arrow and Enter complete" 'n "› /try-too" Another.' 1/0
    keys C-c; await 'n "› /try"' 0; keys "/try"; await 'n Another.' 1
    keys Escape; ok "Esc closes the menu" 'n "› /try" Another.' 1/0; keys C-c; await 'n "› /try"' 0
    keys "/he" Tab; ok "/help is offered in the menu" 'n "› /help"' 1; keys C-c; await 'n "› /help"' 0
    keys "/skills" Enter; ok "skills are listed" 'n "/try-me  Tries it."' 1
    keys "/ry-m" Tab "now" Enter; idle 3; ok "a skill is sent as typed" 'n "│ /try-me now" SKILL-BODY' 1/0
    ok "the skill's text is in the session" 'logged SKILL-BODY' 1
    keys "slow one" Enter; await 'n "word0 "' 1; keys "queued next" M-Enter "steer now" Enter
    ok "follow-up and steering are pending" 'n "⏳ queued next" "⎈ steer now"' 1/1
    keys M-Up; ok "Alt+Up recalls only steering" 'n "› steer now" "⎈ steer now" "⏳ queued next"' 1/0/1
    keys C-c S-Tab; ok "Shift+Tab changes thinking while working" 'n "glm-5.3-flash 1M H ·"' 1
    keys S-Tab S-Tab; ok "and reaches the highest level" 'n "glm-5.3-flash 1M Max ·"' 1
    keys S-Tab S-Tab; ok "thinking wraps around" 'n "glm-5.3-flash 1M L ·"' 1
    resize 50 20; resize 90 20
    ok "streamed text once" 'n "word0 "' 1; ok "one spinner" spin 1
    ok "with the speed next to it" 'all | grep -cE "^[◐◓◑◒] [0-9]+s · [0-9]+ tok/s"' 1
    keys Escape; ok "stopped" 'n Stopped.' 1; ok "queued prompt is back in the editor" 'n "› queued next"' 1
    keys C-c; keys "line one" S-Enter "line two" C-j "line three"
    ok "Shift+Enter and Ctrl+J insert newlines" 'n "  line two" "  line three"' 1/1
    resize 90 8; ok "a short pane sheds the descriptive status" 'all | grep -cE "^glm-5.3-flash L .*% *$"' 1
    resize 90 5; resize 90 30
    ok "one status after a very short pane" 'n "glm-5.3-flash 1M "' 1
    keys C-c; await 'n "  line two"' 0; keys "/resume" Enter; ok picker 'n "now  hello"' 1
    keys Escape; await 'n "now  hello"' 0; keys "/nope" Enter; ok "unknown command" 'n "There is no command or skill /nope"' 1
    leave; ok "the prompt line is clean" 'n "glm-5.3-flash 1M "' 0
    keys "clear" Enter; sleep .3; $X clear-history; start "" -c
    ok "continue shows history once" 'n "│ usetool"' 1; ok "and the skill as typed" 'n "│ /try-me now" SKILL-BODY' 1/0
    ok "without a logo" 'n "╭───╮ ╭───┤"' 0
    leave; ok "exiting says how to resume" 'n "To resume this session:"' 1
    local id=$(all | sed -n 's/^odla --session //p'); keys "clear" Enter; sleep .3; $X clear-history; start "" "--session $id"
    ok "and that does" 'n "│ usetool"' 1
    leave; keys "clear" Enter; sleep .3; $X clear-history; start
    keys "/new" Enter; ok "the next start and /new show the same logo" 'n "╱╲╱╲╱" "╭───╮ ╭───┤"' 2/2
    leave; echo 'logo = "small"' >> "$T/home/init.lua"; agree
    keys "clear" Enter; sleep .3; $X clear-history; start
    ok "the last session is on the welcome screen" 'n "╰─ hello" "Shortcuts"' 1/1
    ok "small stays transparent even in a wide pane" 'n "▀" "╭───╮ ╭───┤"' 0/1
    leave
}

jobs(){
    # The status is cut off in a narrow pane.
    resize 120 40
    call(){ if [ -n "$mode" ]; then keys -l "call:bash {\"command\":\"$1\"}"; else keys -l "lua:print(bash([[$1]]).output)"; fi; keys Enter; }
    call "until [ -e go ]; do sleep .1; done; echo job-is-over"; await 'n "├ bash  until"' 1
    keys "look at this" Enter; ok "a message does not wait for a call" 'logged "goes on in the background as job 1, as a message came in"' 1
    idle 1; ok "which goes on, as the status says" 'n "/work · " " · 1 job"' 1/1
    ok "and the wait is shown while it goes on" 'n "Waiting for job 1 ·"' 1
    keys "/jobs" Enter; ok "jobs are listed" 'n "Job 1 ("' 1; ok "with what they printed" 'n "  printed nothing so far"' 1
    touch $T/work/go; idle 2; ok "its result starts a turn" 'logged "Job 1 ("' 1
    # Once in the report that wakes it, and in Lua once more for the script that made the call.
    ok "and is shown" 'all | grep -cE "^(│ |  )?job-is-over *$"' $([ -n "$mode" ] && echo 2 || echo 3); ok "and the status has no job" 'n " · 1 job"' 0
    rm $T/work/go; call "until [ -e go ]; do sleep .1; done"; await spin 1; keys "and this" Enter; idle 3
    keys "/reload" Enter; ok "a reload waits for jobs" 'n "Reloads when this session is free"' 1; keys Escape; await 'n "Reloads when"' 0
    keys "/jobs" Space; ok "a space after /jobs offers stop" 'n "/jobs stop" "Stop a background job"' 1/1
    keys Tab "2" Enter; idle 4; ok "a job can be stopped" 'logged "failed after"' 1
    if [ -z "$mode" ]; then
        keys -l 'lua:local wait = "until [ -e both ]; do sleep .1; done" parallel({bash, wait}, {bash, wait}, {bash, wait})'; keys Enter
        ok "a spinner for each call that runs" 'all | grep -cE "^[◐◓◑◒]{3} [0-9]+s"' 1
        touch $T/work/both; idle 5
    fi
}

results(){
    # With scripts, the mock calls a tool in two ways for each prompt.
    local each=4; [ -z "$mode" ] || each=2
    keys "usetool" Enter; idle 1; keys '!echo of-the-user' Enter; await 'n "│ of-the-user"' 1
    ok "results are shown" 'all | grep -cE "^│ [89]$"' $each
    keys "a draft" C-o; ok "Ctrl+O hides them" 'all | grep -cE "^  ([0-9]|… .*)$"' 0
    ok "but not the call, the reply, the draft or the user's own command" 'n "├ bash  printf" LAST-LINE "› a draft" "│ of-the-user"' 1/1/1/1
    keys C-c; await 'n "› a draft"' 0; keys "usetool" Enter; idle 2; ok "nor are new ones shown" 'n "├ bash  printf" "│ 9" "earlier lines"' 2/0/0
    keys C-o; ok "Ctrl+O shows all of them" 'all | grep -cE "^│ [89]$"' $((2 * each)); ok "once" 'n "├ bash  printf" "│ usetool"' 2/2
    keys "slow one" Enter; await 'n "word0 "' 1; keys C-o; ok "also while the agent works" 'n "│ 9" "word0 "' 0/1
    keys Escape; await 'n Stopped.' 1; keys "$reload" Enter
    LIMIT=$build ok "after a reload" 'n "Reloaded Odla."' 1
    keys "usetool" Enter; idle 3; ok "for new results, too" 'n "│ 9"' 0
}

thinking(){
    keys "ponder" Enter; idle 1; ok "thinking is not shown" 'n MOCK-PONDERED "First thought" "Second thought"' 1/0/0
    keys "a draft" C-t; ok "Ctrl+T shows that of before" 'n "First thought" "Second thought" "› a draft" " · thinking shown"' 1/1/1/1
    ok "above the reply" 'all | grep -E "thought|PONDERED" | xargs' "│ First thought │ Second thought ╰ MOCK-PONDERED"
    keys C-c; await 'n "› a draft"' 0; keys "ponder" Enter; idle 2; ok "and new thinking, once" 'n "First thought" "Second thought"' 2/2
    keys "ponder on" Enter; await 'n "more3 "' 1; ok "as it comes, and not twice" 'n "First thought" "Second thought more0"' 3/1
    keys C-t; ok "Ctrl+T hides it" 'n "First thought" "│ ponder" "thinking shown"' 0/3/0
    ok "but for the last line, next to the spinner" 'all | grep -cE "^[◐◓◑◒] .* · Second thought"' 1
    keys Escape; await 'n Stopped.' 1; keys C-t; ok "what was stopped is shown, too" 'n "First thought" "Second thought more0"' 3/1
    keys "$reload" Enter; LIMIT=$build ok "it stays after a reload" 'n "Reloaded Odla." "thinking shown"' 1/1
    keys C-l; await 'n "Enter select"' 1; keys Escape; await 'n "Enter select"' 0
    keys C-t; ok "off again" 'n "thinking shown" "First thought"' 0/0; keys C-t; ok "that of before the reload comes back" 'n "thinking shown" "First thought"' 1/2
}

compact(){
    # Compact is the default view; the harness starts odla with --hide-compact.
    local run0=$run; run=${run0/--hide-compact/}; leave; $X clear-history; start ""
    keys "usetool" Enter; idle 1
    LIMIT=15 ok "compact is the default" 'n LAST-LINE "├ bash  printf"' 1/0
    keys C-e; ok "and Ctrl+E turns it off" 'n "├ bash  printf" LAST-LINE' 1/1
    run=$run0
    keys "usetool" Enter; idle 2; keys '!echo of-the-user' Enter; await 'n "│ of-the-user"' 1
    ok "there is a history to hide" 'n "│ usetool" "├ bash  printf" LAST-LINE "│ of-the-user"' 2/2/2/1
    # A call that runs until a file appears, as in jobs.
    if [ -n "$mode" ]; then keys -l 'call:bash {"command":"until [ -e go ]; do sleep .1; done; echo compact-over"}'; else keys -l 'lua:print(bash([[until [ -e go ]; do sleep .1; done; echo compact-over]]).output)'; fi
    keys Enter; await 'n "├ bash  until"' 1
    keys "a draft" C-e
    ok "Ctrl+E shows the chat, the running call and the user's own command" 'n "├ bash  until" "› a draft" "├ bash  printf" "│ usetool" LAST-LINE "● ! echo of-the-user" "│ of-the-user"' 1/1/0/2/2/1/1
    # Record the output rather than polling for a frame that only lasts 150 ms.
    $X pipe-pane "cat > '$T/compact-frames'"
    touch "$T/work/go"; idle 3
    ok "the chat stays and what tools gave is hidden" 'n LAST-LINE "› a draft"; all | grep -cE "^│ compact-over *$"' $'3/1\n0'
    ok "the finished call stays for a while" 'all | grep -cE "^├ (bash  until|lua   print)"' 1
    LIMIT=15 ok "then it goes" 'all | grep -cE "^├ (bash  until|lua   print)"' 0
    local faint=$'\033[2;90m├ '
    ok "the finished call dims before it goes" 'grep -Fq -- "$faint" "$T/compact-frames" && echo yes' yes
    $X pipe-pane
    # A user's own !! command stays in compact view, with what it gave, as ! does.
    keys C-c; await 'n "› a draft"' 0
    keys '!!echo compact-ok' Enter; await 'n "│ compact-ok"' 1
    ok "a user's !! command stays in compact view, with what it gave" 'n "● !! echo compact-ok" "│ compact-ok"' 1/1
    # Errors are not hidden in compact view: a failed command stays, with what it gave.
    keys '!!echo compact-error; exit 3' Enter; await 'n "│ compact-error" "exit status: 3"' 1/1
    ok "a failed call stays in compact view, with what it gave" 'n "● !! echo compact-error"' 1
    keys "a draft"
    keys C-e
    ok "Ctrl+E off shows all of it again" 'n "├ bash  printf" "│ usetool" LAST-LINE "› a draft"' 2/2/3/1
    ok "and the call that finished under it" 'all | grep -cE "^│ compact-over *$"' $([ -n "$mode" ] && echo 1 || echo 2)
    keys C-e C-c; await 'n "› a draft"' 0; before=$(pid); keys "$reload" Enter
    LIMIT=$build ok "it stays after a reload" 'resumed "--session $T/home/"' 1
    resize 90 24; resize 80 24
    # Checked at once, not with ok(): polling would wait out the grey's ten
    # seconds and prove nothing. After a reload the last call of the history
    # must not show again, grey, as a recent one.
    # Wait for the new odla's first frame, not the old one's: the failed !!
    # call is in the old frame and not in the new one.
    for i in $(seq 1 100); do screen=$($X capture-pane -p -J); case "$screen" in *"● !! echo compact-error"*) sleep .1;; *"glm-5.3-flash 1M"*) break;; *) sleep .1;; esac; done
    got=$($X capture-pane -p -J | grep -cE '^├ (bash  until|lua   print)'); if [ "$got" = 0 ]; then echo "PASS no finished call shows again, grey, after a reload"; else echo "FAIL no finished call shows again, grey, after a reload: got '$got', want '0'"; $X capture-pane -p -S -; fi
    ok "the chat is there once and the calls are not" 'n LAST-LINE "├ bash  printf"' 3/0
    keys C-e; ok "and off again, with the history" 'n LAST-LINE' 3
    keys C-e '/clear' Enter; ok "/clear leaves a separator, also in compact view" 'n "New session. ─"' 1
    before=$(replies); keys "usetool" Enter; idle $((before + 1))
    keys "/effort off" Enter; ok "a note stays in compact view, whatever its colour" 'n "Use /effort minimal"' 1
    # Settings to approve stay, whole, in compact view: the choices under them
    # name the diff. Ctrl+E toggles compact while they wait, too.
    echo 'providers.openrouter = {api_key_command = "echo compact-key"}' >> "$T/home/init.lua"
    keys '/model openrouter/z-ai/glm-5.3-flash' Enter; await 'n "Use the new ones"' 1
    ok "settings to approve stay, whole, in compact view" 'n "Some settings changed since you approved them" "+ echo compact-key"' 1/1
    keys C-e Down Enter; await 'n "glm-5.3-flash 1M "' 1
    ok "Ctrl+E toggles while settings wait to be approved" '[ $(all | grep -cE "^│ [89] *$") -ge 1 ] && echo yes' yes
    keys C-e; ok "and again once they are answered" '[ $(all | grep -cE "^│ [89] *$") -eq 0 ] && echo yes' yes
}
shell(){
    keys '!echo to-the-model; exit 3' Enter; ok "! runs a command" 'n "● ! echo to-the-model" "│ to-the-model" "exit status: 3" "  Running"' 1/1/1/0
    ok "and tells the model" 'logged "<command-run-by-user>"' 1
    keys '!!echo not-to-the-model' Enter; ok "!! runs one too" 'n "● !! echo not-to-the-model" "│ not-to-the-model"' 1/1
    ok "without telling the model" 'logged not-to-the-model' 0
    keys '!!echo sparing-$(env | grep -c MallocSpace)' Enter; ok "the setting for malloc is only ours" 'n "│ sparing-0"' 1
    keys '!sleep 61' Enter; await 'n "  Running"' 1; keys '!other' Enter
    ok "one runs at a time" 'n "Another command is running" "› !other"' 1/1; keys C-c '/new' Enter; ok "it is not left behind" 'n "Stop the work first"' 1
    keys 'hello' Enter; ok "a prompt waits for it" 'n "⎈ hello"' 1
    keys Escape; ok "Esc stops the command only" 'n "[Cancelled]"' 1; idle 1; ok "and the prompt goes on" 'n "│ hello" "⎈ hello"' 1/0
    keys 'slow one' Enter; await 'n "word0 "' 1; keys '!echo meanwhile' Enter; ok "it runs while the agent works" 'n "│ meanwhile"' 1
    ok "which goes on" spin 1; keys Escape; ok "until stopped" 'n Stopped.' 1
    leave; $X clear-history; start "" -c; ok "it is shown again" 'n "● ! echo to-the-model" "│ to-the-model" "command-run"' 1/1/0
    keys '/tree' Enter; ok "and in the tree" 'n "● !echo meanwhile"' 1
}

# png <file> <width> <height>
png(){ python3 -I -c 'import struct,sys,zlib
f,w,h=sys.argv[1],int(sys.argv[2]),int(sys.argv[3]); c=lambda t,d: struct.pack(">I",len(d))+t+d+struct.pack(">I",zlib.crc32(t+d))
open(f,"wb").write(b"\x89PNG\r\n\x1a\n"+c(b"IHDR",struct.pack(">IIBBBBB",w,h,8,2,0,0,0))+c(b"IDAT",zlib.compress((b"\0"+b"\x40\x80\xff"*w)*h))+c(b"IEND",b""))' "$@"; }
look(){ if [ -n "$mode" ]; then keys -l "call:read {\"path\":\"$1\"}"; else keys -l "lua:inspect(read('$1'))"; fi; keys Enter; }

images(){
    png $T/work/small.png 30 20; png $T/work/large.png 3000 1500; png "$T/work/Screenshot at 1.02.03"$'\xe2\x80\xaf'"PM.png" 40 40
    look small.png; idle 1; ok "the model is shown an image" 'n "SAW 30x20"' 1
    ok "the session has only its name" 'log | grep -c "odla:[0-9a-f-]*.png"; logged iVBOR' $'1\n0'
    look small.png; idle 2; ok "and one copy is kept" 'ls $T/home/images | wc -l | tr -d " "' 1
    look 'Screenshot at 1.02.03 PM.png'; idle 3; ok "a screenshot is found by its plain name" 'n "SAW 40x40"' 1
    if command -v sips magick convert > /dev/null; then look large.png; idle 4; ok "a large one is made smaller" 'n "SAW 2000x1000"' 1; else look small.png; idle 4; fi
    if [ -z "$mode" ]; then
        # Without sips or ImageMagick, reading the large image fails before inspect runs.
        script='local all = parallel({read, "small.png"}, {read, "Screenshot at 1.02.03 PM.png"}) inspect("two", {all[1], all[2]})'; saw=5
        if command -v sips magick convert > /dev/null; then script='local all = parallel({read, "large.png"}, {read, "small.png"}, {read, "Screenshot at 1.02.03 PM.png"}) inspect("two", {all[2], all[3]})'; saw=4; fi
        keys -l "lua:$script"; keys Enter; idle 5
        ok "a script chooses which to show" 'n "SAW 30x20 40x40"' 1
        keys -l 'lua:inspect(read("small.png")) error("oh no")'; keys Enter; idle 6; ok "also when it fails" 'n "oh no]" "SAW 30x20"' "1/$saw"
    fi
    printf '#!/bin/sh\n[ ! -e "%s/work/copied" ] || cp "%s/work/small.png" "$2"\n' "$T" "$T" > $T/bin/osascript; chmod +x $T/bin/osascript
    keys C-v; ok "there may be none to paste" 'n "There is no image in the clipboard"' 1
    touch $T/work/copied; keys "see " C-v; ok "Ctrl+V pastes one as a file" 'all | tr -d "\n " | grep -c "›see/.*odla-paste-.*\.png"' 1
    keys C-c; await 'n "› see"' 0; leave
    echo "show_results = true defaults = {images = false${mode:+, tools = 'separate'}}" > $T/home/init.lua; $X clear-history; start "" -c; look small.png
    ok "a model without eyes gets a note" 'n "SAW NOTHING"' 1
}

reply(){
    keys "/reply" Enter; ok "nothing to reply to" 'n "There is no reply to answer yet"' 1
    keys "hello" Enter; idle 1; keys "my draft" C-s; await 'n "prompt stashed"' 1
    keys "/reply" Enter; ok "/reply marks the first part" 'n "▌ Plan" "▌ This is" "Enter sends all"' 1/0/1
    keys Down "why so long" Down Down "not this" S-Enter "one"; ok "answers are below their parts" 'n "  › why so long" "▌ • second" "▌ › not this" "▌   one"' 1/1/1/1
    resize 60 12; ok "the marked part shows in a small pane" 'n "▌ • second" "▌   one"' 1/1; resize 80 24
    keys Escape; ok "Esc moves them to the prompt" 'n "Enter sends all" "why so long" "  > - second"' 0/1/1
    keys C-c C-s; ok "the stashed prompt waited" 'n "› my draft"' 1; keys C-c
    keys "/reply" Enter; await 'n "▌ Plan"' 1; keys "dropped" C-c; ok "Ctrl+C drops them" 'n "▌ Plan" dropped' 0/0
    keys "/reply" Enter; await 'n "▌ Plan"' 1; keys Tab Tab "first answer" Tab "second answer" Enter
    ok "Enter sends them below quotes" 'n "│ > - first item" "│ first answer" "│ > - second" "│ second answer" "Enter sends all"' 1/1/1/1/0
    ok "in one prompt" 'logged "narrow pane\\n\\nfirst answer\\n\\n> - second\\n\\nsecond answer"' 1; idle 2
    keys "slow one" Enter; await 'n "word0 "' 1; keys "/reply" Enter; await 'n "▌ Plan"' 1; keys "meanwhile" M-Enter
    ok "it works during a turn" 'n "⏳ > # Plan" "meanwhile"' 1/1; keys Escape; await 'n Stopped.' 1
    keys C-c "preview reply" Enter
    ok "paragraphs show while the reply is still a preview" 'n PREVIEW-FIRST PREVIEW-SECOND' 1/1
    ok "the preview is not yet a saved reply" 'logged PREVIEW-FIRST' 0
    touch "$T/finish-reply"; idle 3
    ok "the completed reply replaces the preview" 'n PREVIEW-FIRST PREVIEW-SECOND' 1/1
    leave; $X new-window "sh"
    tty=$($X display-message -p '#{pane_tty}' | sed 's#/dev/##')
    start "" -c
    ok "the same reply is shown on resume" 'n PREVIEW-FIRST PREVIEW-SECOND' 1/1
}

stash(){
    keys C-s; ok "nothing to stash" 'n "There is no prompt to stash"' 1
    keys "my draft" S-Enter "- line two" C-s; ok "Ctrl+S stashes" 'n "› my draft" "1M M ·" "work · prompt stashed"' 0/1/1
    keys C-s; ok "Ctrl+S in an empty editor brings it back" 'n "› my draft" "  - line two" "prompt stashed"' 1/1/0
    keys C-s; await 'n "prompt stashed"' 1; keys "other" C-s
    ok "a second stash keeps both" 'n "already stashed" "› other" "prompt stashed"' 1/1/1
    keys C-c "/effort low" Enter; ok "it comes back after a command" 'n "flash 1M L ·" "› my draft" "prompt stashed"' 1/1/0
    keys C-s "hello" Enter; ok "and after a prompt" 'n "│ hello" "› my draft" "prompt stashed"' 1/1/0; idle 1
    keys C-s; await 'n "prompt stashed"' 1; keys "/tree" Enter; ok "it waits for the picker" 'n "Session tree" "prompt stashed"' 1/0
    keys Up Enter; ok "a prompt from the tree is not replaced" 'n "Continuing from the session tree" "› my draft" "prompt stashed"' 1/0/1
    keys C-c "/unstash" Enter; ok "/unstash brings it back" 'n "› my draft" "prompt stashed"' 1/0
    keys C-s "/unstash" Enter; await 'n "› my draft"' 1; keys C-c "/unstash" Enter
    ok "/unstash without a stash" 'n "There is no stashed prompt"' 1
    keys -- "- my draft" S-Enter "line two" C-s; await 'n "prompt stashed"' 1; before=$(pid); keys "$reload" Enter
    LIMIT=$build ok "a stashed prompt survives $reload" 'resumed "--draft-fd="' 1; await raw 1
    ok "without its text in the command line" 'resumed "- my draft"' 0
    ok "and is in the editor" 'n "› - my draft" "  line two"' 1/1
}

models(){
    keys "usetool" Enter; idle 1; keys "/effort" Space; ok "a space after /effort offers the model's levels" 'n "/effort minimal" "/effort low" "/effort high" "the level in use"' 1/1/1/1
    keys Tab; ok "Tab completes the first level" 'n "› /effort minimal"' 1
    keys C-u "/effort" Space Down Tab Enter; await 'n "glm-5.3-flash 1M L ·"' 1
    keys "/effort off" Enter; ok "/effort says what the model takes" 'n "Use /effort minimal, low, medium, high, xhigh or max."' 1
    keys "/effort low" Enter; await 'n "glm-5.3-flash 1M L ·"' 1
    keys "/model" Enter
    ok "built-in picker shows one model per Codex family" 'n codex/gpt-6.2-sol codex/gpt-6.3-astra codex/gpt-6.1-terra codex/gpt-6-luna codex/gpt-6.1-sol codex/gpt-6.2-astra' 1/1/1/1/0/0
    keys Escape; await 'n codex/gpt-6.2-sol' 0; configure; keys "/model" Enter
    ok "model picker rereads the configured list" 'n openrouter/picker-alpha openrouter/picker-beta codex/gpt-6.2-sol' 1/1/0
    ok "with the context windows, from init.lua or the catalog" 'n "openrouter/picker-alpha 257k" "openrouter/picker-beta 1M" "z-ai/glm-5.3-flash 1M"' 1/1/1
    keys 'DOES-NOT-MATCH' Enter; ok "model picker handles no match" 'n "No matching models"' 1
    keys Escape; await 'n "No matching models"' 0
    ok "cancelling picker keeps model and effort" 'n "glm-5.3-flash 1M L ·"' 1
    keys '/m' Tab Down
    ok "Tab on /m opens the picker ready for arrows" 'n "✓ openrouter/z-ai/glm" "→   openrouter/picker-alpha"' 1/1
    keys Up 'pkrbt'
    ok "typing filters models by nonconsecutive letters" 'n "→   openrouter/picker-beta" "picker-alpha"' 1/0
    keys Escape; await 'n "picker-beta"' 0
    keys '/m' Enter 'pkrbt'; ok "so does Enter, ready for typing" 'n "→   openrouter/picker-beta" "picker-alpha"' 1/0
    keys Escape; await 'n "picker-beta"' 0
    keys '/model pkrbt' Enter; ok "/model searches for what is no ID or role" 'n "› pkrbt" "→   openrouter/picker-beta" "picker-alpha"' 1/1/0
    keys Escape; await 'n "picker-beta"' 0
    keys '/mc' Tab; ok "Tab on /mc lists the servers" 'n "There are no MCP servers in" "› /mcp"' 1/0
    keys 'unsent draft' C-l 'PICKER-' Down Enter
    ok "Ctrl+L filters and selects with the configured effort" 'n "picker-beta 1M H ·" "› unsent draft"' 1/1
    keys C-c 'after model switch' Enter; idle 2
    ok "model switch keeps the conversation" 'grep -l "after model switch" "$T"/home/sessions/*/*.jsonl | xargs grep -l usetool | wc -l | tr -d " "' 1
    keys '/model openrouter/not-in-picker' Enter; ok "explicit model can be outside the picker" 'n "not-in-picker 1M M ·"' 1
    keys C-l 'unconfigured' Enter
    ok "an unusable model leaves the active model unchanged" 'n "set ODLA_PICKER_UNCONFIGURED_API_KEY" "not-in-picker 1M M ·"' 1/1
    keys '/effort low' Enter 'with another model' Enter; idle 3; leave
    keys "clear; ${run% -m *} -c --hide-compact" Enter; ok "a session goes on with its model and effort" 'n "not-in-picker 1M L ·"' 1; await raw 1
    ok "and its context and cost" 'all | grep -cE "^not-in-picker 1M L · .*work .*2% \\\$0.75 *$"' 1
    keys '/model openrouter/picker-beta' Enter; await 'n "picker-beta 1M H ·"' 1; keys '/new' Enter; await 'n "New session."' 1
    keys '/resume' Enter; await 'n "Resume a session"' 1; keys Enter; ok "also after /resume" 'n "not-in-picker 1M L ·"' 1; leave
    start "" "-e max -c"; ok "what is asked for comes first" 'n "glm-5.3-flash 1M Max ·"' 1; leave
    keys "clear; ${run% -m *} -m openrouter/picker-alpha -r --hide-compact" Enter; await 'n "Resume a session"' 1; keys Enter
    ok "also for a session that is picked" 'n "picker-alpha 257k M ·"' 1; leave
    sed -i.bak 's/not-in-picker/x/; s#"openrouter/x"#"odla-picker-unconfigured/x"#' "$T"/home/sessions/*/*.jsonl; echo 'default_model = "openrouter/picker-beta"' >> "$T/home/init.lua"
    keys "clear; ${run% -m *} -c --hide-compact" Enter; ok "without its key, the default is used" 'n "Could not go on with odla-picker-unconfigured/x" "picker-beta 1M H ·"' 1/1
}

keymap(){
    leave; agree; cat >> $T/home/init.lua <<'EOF'
keys["f2"] = "/effort low"
keys["alt+g"] = "!echo from-a-key"
keys["alt+t"] = "/try-me now"
keys["ctrl+s"] = false
keys["enter"] = "newline"
keys["ctrl+o"] = "submit"
keys["ctrl+x"] = "sumbit"
EOF
    $X clear-history; start; ok "a mistake in a key is named" 'n "keys[\"ctrl+x\"]: there is no \`sumbit\`"' 1
    keys "one" Enter "two"; ok "Enter can insert a newline" 'n "› one" "  two"' 1/1
    keys F2; ok "a key runs a command and keeps the draft" 'n "flash 1M L ·" "› one"' 1/1
    keys C-s; keys M-g; ok "and one for the shell" 'n "│ from-a-key" "› one" "prompt stashed"' 1/1/0
    keys C-o; ok "another key sends" 'logged "one\\ntwo"' 1; idle 1
    keys M-t; ok "a key uses a skill" 'logged "SKILL-BODY"' 1; idle 2
    keys "/help" C-o; ok "/help has the keys as they are" 'all | tr -s "\n " " " | grep -cF "Ctrl+O sends or steers"' 1
    keys "/reply" C-o; ok "/reply has them, too" 'n "Ctrl+O sends all"' 1
    keys "an answer" C-o; ok "and sends with them" 'n "│ an answer" "sends all"' 1/0; idle 3
    keys C-l; ok "the others stay" 'n "Enter select"' 1
}

compaction(){
    leave; $X clear-history; set_up(){ agree; cat > $T/home/init.lua <<EOF
compaction_model = "openrouter/odla-compaction-test"
decision_model = "my-box/typesafe/jev-1.16"
$1
providers["my-box"] = {
  decisions = {url = "http://127.0.0.1:$(cat $T/port)/decisions", format = "system_one"},
  api_key_command = "echo the-key",
}
defaults = {compact_at = 40000$2${mode:+, tools = "separate"}}
EOF
    }
    written(){ grep -c '"characters":' $T/home/compactions.jsonl; }
    judged(){ grep -c '"event":"judged"' $T/home/compactions.jsonl; }
    set_up; start; keys "hello" Enter; idle 1; keys "usetool" Enter; idle 2; keys "bigtool yes" Enter; idle 3
    ok "a summary is written when a task is done" written 1; ok "and not yet used" 'n "Summed up"' 0
    keys "now something else" Enter; idle 4; ok "a new task starts from it" 'n "Summed up the conversation for a new task: 20k → "' 1
    ok "the session has it" 'logged MOCK-COMPACTION-SUMMARY' 1
    leave; local asked=$(judged); $X clear-history; set_up "compact_at_checkpoints = false" ", cache_minutes = 0.05"; start
    keys "hello" Enter; idle 5; keys "usetool" Enter; idle 6; keys "bigtool yes" Enter; idle 7
    ok "one is written before the provider forgets" written 2; sleep 1; keys "back again" Enter; idle 8
    ok "and used after that" 'n "Summed up the conversation after a long break: 20k → "' 1
    ok "the log is private and has no text" 'ls -l $T/home/compactions.jsonl | cut -c1-10; grep -c bigtool $T/home/compactions.jsonl' $'-rw-------\n0'
    ok "without compaction questions when they are turned off" judged $asked
    leave; $X clear-history; set_up "compact_at_checkpoints = false; summarize_after = 0.03; summarize_after_unknown_cache_only = true"; start
    keys "hello" Enter; idle 9; keys "usetool" Enter; idle 10; keys "bigtool yes" Enter; idle 11
    ok "one is written after summarize_after" 'grep -c "\"on\":\"timer\"" $T/home/compactions.jsonl' 1; ok "all of it" written 3
}

reload(){
    configure; keys "hello" Enter; idle 1; keys "usetool" Enter; idle 2
    keys "$reload" Space; ok "a space after reload offers all and force" 'n "$reload all" "every open session" "$reload force" "at once"' 1/1/1/1
    keys Tab; ok "Tab completes all" 'n "› $reload all"' 1
    keys C-u "$reload" Space Down Tab; ok "Down and Tab complete force" 'n "› $reload force"' 1
    keys C-u
    if [ -x "$T/bin/cargo" ]; then
        touch "$T/hold-build"; keys "$reload" Enter
        ok "reload shows elapsed time" 'n "Reloading Odla · 1s"' 1
        keys Escape; ok "cancel clears the indicator" 'n "Reload cancelled." "Reloading Odla ·"' 1/0
        rm "$T/hold-build"
    fi
    if [ -x "$T/bin/cargo" ]; then
        keys '!sleep 30' Enter; await 'n "  Running"' 1; keys "$reload" Enter
        ok "reload waits for the work" 'n "Reloads when this session is free" "Reloading Odla ·"' 1/0
        keys Escape; ok "Esc cancels the wait and not the work" 'n "Reload cancelled." "Reloads when" "  Running"' 2/0/1
        touch "$T/hold-build"; keys "$reload force" Enter
        ok "a forced reload stops the work" 'n "Reloading Odla ·" "  Running"' 1/0
        keys Escape; await 'n "Reload cancelled."' 3; rm "$T/hold-build"
        before=$(pid); keys '!sleep 2' Enter; await 'n "  Running"' 1; keys "$reload" Enter
        await 'n "Reloads when this session is free"' 1
        LIMIT=$build ok "a reload that waited happens after the work" 'resumed "--session $T/home/"' 1; await raw 1
        await 'all | grep -cF "Reloaded Odla."' 1
    fi
    said=$(all | grep -cF "Reloaded Odla."); before=$(pid); keys S-Tab "$reload" Enter
    LIMIT=$build ok "reload finds its checkout and resumes the exact session" 'resumed "--session $T/home/"' 1
    ok "with its context and cost" 'all | grep -cE "^glm-5.3-flash 1M . · .*work .*1% \\\$0.50 *$"' 1
    ok "reload replaces the installed Odla" '"$T/install/bin/odla" --version' "$("$B" --version)"
    local was=$(installed); await raw 1
    ok "the new Odla says it reloaded" 'all | grep -cF "Reloaded Odla."' $((said + 1))
    ok "and does not print the history again" 'n "│ hello"' 1
    keys "after reload" Enter; idle 3
    ok "reloaded Odla accepts prompts in the same session" 'grep -l "after reload" "$T"/home/sessions/*/*.jsonl | xargs grep -l usetool | wc -l | tr -d " "' 1
    ok "reload preserves thinking effort" '$X capture-pane -p | grep -cF "glm-5.3-flash 1M H ·"' 1
    leave; $X clear-history; start "export ODLA_RELOAD_FROM='$T/work'; " -c
    keys "/reload" Enter; ok "failed reload shows diagnostics" 'n "Cargo install failed"' 1
    ok "failed reload leaves installed Odla unchanged" installed "$was"
    keys "/help" Enter; ok "failed reload leaves Odla usable" 'n "Enter  sends or steers"' 1
    keys "/compact" Enter
    ok "/compact uses the configured model and sends it the older history" 'logged MOCK-COMPACTION-SUMMARY' 1
    ok "/compact keeps the active model and effort" 'n "glm-5.3-flash 1M H ·"' 1
    keys 'please reload Odla' Enter; ok "the reload tool uses the same Cargo error path" 'n "Cargo install failed"' 2
    ok "a failed tool-triggered reload leaves the installed Odla unchanged" installed "$was"
    keys 'please reload Odla without quick' Enter; ok "the reload tool without quick uses the same Cargo error path" 'n "Cargo install failed"' 3
    ok "a failed tool-triggered reload without quick leaves the installed Odla unchanged" installed "$was"
    # The settings are read at each reload.
    leave; $X clear-history; start "unset ODLA_RELOAD_FROM; " -c
    set_reload(){ configure; printf 'reload = {from = "%s", command = [[%s]]}\n' "$T/install" "$1" >> "$T/home/init.lua"; }
    set_reload 'echo MY-BUILD broke >&2; exit 3'; agree; keys "/reload" Enter
    ok "a failed reload.command shows what it said" 'n "reload.command failed" "MY-BUILD broke"' 1/1
    set_reload 'echo nothing-here'; agree; keys "/reload" Enter
    ok "and so does one without a new odla" 'n "reload.command has to print the path"' 1
    set_reload '(sleep 4; touch late) & wait'; agree; keys "/reload" Enter; await 'n "Reloading Odla ·"' 1; keys Escape
    ok "Esc stops all of it" 'n "Reload cancelled."; sleep 5; ls "$T/install" | grep -c late' $'1\n0'
    set_reload "pwd > '$T/ran'; echo \$ODLA_RELOAD >> '$T/ran'; ln -sf '$B' bin/mine; echo bin/mine"; agree
    before=$(pid); keys "/reload-quick" Enter
    LIMIT=20 ok "reload.command says which odla to go on with" 'resumed "$T/install/bin/mine "' 1
    ok "it ran in reload.from and knows which build" 'tail -1 "$T/ran"; head -1 "$T/ran" | grep -c "/install$"' $'quick\n1'
}

reload-tool(){
    before=$(pid); keys 'please reload Odla' Enter; await spin 1; keys 'unsent reload draft'
    ok "the reload tool does not discard an unsent draft" 'n "› unsent reload draft" "Reload skipped to keep your draft"' 1/1
    ok "the tool did not restart with a draft" 'resumed --session' 0
    keys C-c S-Tab 'please reload Odla' Enter; await spin 1; keys 'queued before tool reload' M-Enter
    session=$(find "$T/home/sessions" -name '*.jsonl')
    LIMIT=$build ok "the tool-triggered reload execs in place with the exact session and effort" 'resumed "--effort high --session $session"' 1
    ok "the model finishes its reply before tool-triggered reload" 'logged MOCK-RELOAD-FINAL' 2
    ok "queued work completes before tool-triggered reload" 'log | grep -A 1 -F "queued before tool reload" | grep -cF LAST-LINE' 1
}

# Its trigger is set in a script, and its build is that of the stand-in.
reload-late(){
    [ -z "$mode" ] && [ -x "$T/bin/cargo" ] || return 0
    # In two parts, as the mock server is slow for who says the whole word.
    keys 'lua:trigger("mid", {at = "+3s", prompt = "sl" .. "ow one"})' Enter; idle 1
    touch "$T/slow-build"; before=$(pid); keys "$reload" Enter; await 'n "Reloading Odla ·"' 1
    ok "a turn that starts during the build is not cut off" 'n "New Odla installed · reloads when"; spin; resumed --session' $'1\n1\n0'
    LIMIT=20 ok "and the reload follows it" 'resumed "--session $T/home/"; logged word199' $'1\n1'
}

fork(){
    keys "hello" Enter; idle 1; leave
    local id=$(all | sed -n 's/^odla --session //p') held='$X capture-pane -p -t other | grep -c "glm-5.3-flash 1M "'
    # Another odla, which has the session open.
    $X new-window -d -n other "$run --session $id"; await "$held" 1
    keys "clear; $run --session $id" Enter; ok "a session is open in one odla at a time" 'n "With --fork, you go on in a copy."' 1
    keys "clear" Enter; sleep .3; $X clear-history; keys "$run --resume" Enter; await 'n "Resume a session"' 1; keys Enter
    ok "/resume offers a fork of it" 'n "Another odla has this session open" "Fork it"' 1/1
    keys Enter; ok "Enter leaves it alone" 'n "Fork it" "│ hello"' 0/0
    keys "/resume" Enter; await 'n "Resume a session"' 1; keys Enter; await 'n "Fork it"' 1; keys Down Enter
    ok "the fork has the conversation" 'n "│ hello" "This session is a copy of $id"' 1/1
    keys "in the fork" Enter; ok "and goes on in its own file" 'log | grep -cF "in the fork"; grep -cF "in the fork" "$T"/home/sessions/*/$id.jsonl' $'1\n0'
    # The fork has the first reply too.
    idle 3; leave; keys "clear" Enter; sleep .3; $X clear-history; start "" "--session $id --fork"
    ok "--fork does so at once" 'n "│ hello" "This session is a copy of $id" "in the fork"' 1/1/0
}

retry(){
    keys "/retry" Enter; ok "nothing to retry at the start" 'n "There is nothing to retry."' 1
    keys "failonce please" Enter; ok "a reply the provider refuses is shown" 'n "MOCK-FORBIDDEN"' 1
    await spin 0
    ok "the prompt is there once" 'n "│ failonce please"' 1
    keys "/retry" Enter; idle 1
    ok "retrying asks again and adds no prompt" 'n "│ failonce please" "› retry" LAST-LINE' 1/0/1
    ok "the session has the prompt once" 'logged "failonce please"' 1
    keys "/retry" Enter; ok "then there is nothing to retry" 'n "There is nothing to retry."' 2
    keys "/retry now" Enter; ok "retry takes no argument" 'n "Use /retry alone."' 1
    keys "busytwice please" Enter; idle 2
    ok "retries of one failure are shown once, without the JSON" 'n "429 Too Many Requests: MOCK-BUSY" "(and 1 more)" "{\"error\"}"' 1/1/0
}
stream(){
    local tool=run_parallel; [ -z "$mode" ] || tool=bash
    keys 'runaway tool input' Enter
    ok "the tool is named while the model writes its input" 'n "Tool input: $tool"' 1
    touch "$T/continue-tool-input"
    ok "runaway input is stopped" 'n "more than 256 KiB of tool arguments"' 1
    ok "no pending tool or tool result remains" 'n "Tool input: $tool" "├ " LAST-LINE' 0/0/0
    await spin 0
    keys /retry Enter; idle 1
    ok "a manual retry can continue" 'n LAST-LINE' 1
}

tree(){
    keys "hello" Enter; idle 1
    keys '/clear' Enter; ok "/clear starts a new session" 'n "New session."' 1
    keys '/new' Enter 'first path' Enter; idle 2
    keys Escape; sleep .12; keys Escape
    ok "double Esc opens the session tree" 'n "Session tree" "● Odla:"' 1/1
    keys Up Enter; ok "tree restores the prompt to edit" 'n "› first path"' 1
    keys C-c 'other path' Enter; idle 3
    keys '/tree' Enter; ok "tree keeps both branches" 'n "├─ You: first path" "└─ You: other path"' 1/1
    keys 'FIRST PATH' Enter
    ok "filter finds the original prompt" 'all | grep "^› " | tail -1 | sed "s/ *$//"' '› first path'
    keys C-c 'third path' Enter; idle 4
    keys '/tree' Enter; await 'n "Session tree"' 1; keys 'other path' M-Enter
    ok "Alt+Enter also sums up the branch that is left" 'n "The branch you left was summed up."; logged "[Summary of a branch"' $'1\n1'
    ok "and restores the prompt to edit" 'all | grep "^› " | tail -1 | sed "s/ *$//"' '› other path'
    keys C-c '/tree' Enter; ok "the tree shows the summary" 'n "● └─ Summary of a branch: # Plan"' 1; keys Escape
}

out=$(mktemp -d)
for s in $sections; do (setup $s; $s) > $out/$s 2>&1 & done
wait
for s in $sections; do echo "--- $s"; cat $out/$s; done
rm -r $out