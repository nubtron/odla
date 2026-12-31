# Shared helpers for the check scripts: source with . "$here/lib.sh" after `here`.
# A script may define diag, what `ok` shows under a FAIL (a pane dump, say);
# it is looked up when `ok` runs, so it may use probes defined later.
ok(){ if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: got '$2', want '$3'"; type diag >/dev/null 2>&1 && diag; fi; }
# until_is <seconds> <want> <command...>: what the command prints, once it is that or time is up.
# POLL is how often it runs the command, .1 s by default.
until_is(){ local end=$((SECONDS+$1)) want=$2 got; shift 2; while got=$("$@"); [ "$got" != "$want" ] && [ $SECONDS -lt $end ]; do sleep ${POLL:-.1}; done; echo "$got"; }
# wait_file <path>: until the file is there and not empty. The mock servers write their port there.
wait_file(){ until [ -s "$1" ]; do sleep .1; done; }
