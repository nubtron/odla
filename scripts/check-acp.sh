#!/bin/bash
# Drives `odla acp` with a small ACP client, against the mock server.
# Usage: scripts/check-acp.sh path/to/odla
# Covers: initialize, session/new, a streamed reply with a tool call, a busy
# session and cancel during a long reply, session/set_model, and session/load
# (with replay) in a fresh process, as a client restoring a thread would.
here=$(cd "$(dirname "$0")" && pwd); B=$(realpath "$1") || exit 1
T=$(mktemp -d); trap 'kill $mock 2>/dev/null; wait $mock 2>/dev/null; rm -rf "$T"' EXIT
mkdir -p "$T/work" "$T/home"
echo '{"/": true}' > "$T/home/trust.json"
python3 -I "$here/mock-server.py" "$T/port" & mock=$!; while [ ! -s "$T/port" ]; do sleep .05; done
port=$(cat "$T/port")

cat > "$T/client.py" <<'PY'
import json, subprocess, sys, threading, time

BIN, WORK = sys.argv[1], sys.argv[2]
fails = []
def check(name, cond, extra=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f": {extra}"))
    if not cond: fails.append(name)

class Acp:
    def __init__(self):
        self.p = subprocess.Popen([BIN, "acp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  text=True, bufsize=1, cwd=WORK)
        self.next_id = 0
        self.results, self.updates, self.lock = {}, [], threading.Lock()
        self.thread = threading.Thread(target=self.pump, daemon=True); self.thread.start()
    def pump(self):
        for line in self.p.stdout:
            try: msg = json.loads(line)
            except Exception: continue
            with self.lock:
                if msg.get("method") == "session/update": self.updates.append(msg["params"])
                elif "id" in msg: self.results[msg["id"]] = msg
    def send(self, method, params=None, notify=False):
        if notify:
            self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method, "params": params or {}}) + "\n")
        else:
            self.next_id += 1
            self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params or {}}) + "\n")
        self.p.stdin.flush(); return self.next_id
    def wait(self, rid, timeout=60):
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                if rid in self.results: return self.results.pop(rid)
            time.sleep(.05)
        raise TimeoutError(f"no answer to request {rid}")
    def call(self, method, params=None): return self.wait(self.send(method, params))
    def kinds(self):
        with self.lock: return [u["update"]["sessionUpdate"] for u in self.updates]
    def texts(self, kind):
        with self.lock: return "".join(u["update"].get("content", {}).get("text", "") for u in self.updates if u["update"]["sessionUpdate"] == kind)
    def close(self):
        try: self.p.stdin.close()
        except Exception: pass
        self.p.wait(timeout=10)

# First process: initialize, new, prompt (with a tool call), set_model, cancel.
a = Acp()
r = a.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
res = r.get("result", {})
check("initialize answers protocol 1", res.get("protocolVersion") == 1 and res.get("agentInfo", {}).get("name") == "odla", r)
check("initialize advertises load, no images or auth", res["agentCapabilities"]["loadSession"] is True
      and res["agentCapabilities"]["promptCapabilities"]["image"] is False and res["authMethods"] == [], res)
r = a.call("session/new", {"cwd": WORK, "mcpServers": []})
sid = r.get("result", {}).get("sessionId", "")
check("session/new gives an id and models", bool(sid) and r["result"]["models"]["currentModelId"].startswith("openrouter/"), r)
rid = a.send("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "usetool"}]})
r = a.wait(rid)
check("prompt ends the turn", r.get("result", {}).get("stopReason") == "end_turn", r)
check("reply streamed as message chunks", "LAST-LINE" in a.texts("agent_message_chunk"), a.kinds())
check("tool call streamed with its result", "tool_call" in a.kinds() and "tool_call_update" in a.kinds(), a.kinds())
r = a.call("session/set_model", {"sessionId": sid, "modelId": "openrouter/z-ai/glm-5.3-flash"})
check("set_model keeps the session", r.get("result", {}).get("sessionId") == sid, r)
# A long reply: a second prompt is busy, and cancel stops the first.
rid = a.send("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "ponder on"}]})
time.sleep(1)
r2 = a.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "again"}]})
check("a busy session refuses a prompt", r2.get("error", {}).get("code") == -32003, r2)
a.send("session/cancel", {"sessionId": sid}, notify=True)
r = a.wait(rid)
check("cancel stops the turn", r.get("result", {}).get("stopReason") == "cancelled", r)
r = a.call("no/such", {})
check("unknown method is -32601", r.get("error", {}).get("code") == -32601, r)
a.close()

# Second process: load replays the first conversation, then answers again.
b = Acp()
b.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
r = b.call("session/load", {"sessionId": sid, "cwd": WORK, "mcpServers": []})
check("load in a fresh process", r.get("result", {}).get("sessionId") == sid, r)
check("load replays the user prompt", "usetool" in b.texts("user_message_chunk"), b.kinds())
check("load replays the reply", "LAST-LINE" in b.texts("agent_message_chunk"), b.kinds())
rid = b.send("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "hello"}]})
r = b.wait(rid)
check("a loaded session answers", r.get("result", {}).get("stopReason") == "end_turn", r)
b.close()
sys.exit(1 if fails else 0)
PY

ODLA_HOME="$T/home" ODLA_MODEL=openrouter/z-ai/glm-5.3-flash OPENROUTER_API_KEY=x OPENROUTER_BASE_URL="http://127.0.0.1:$port" timeout 180 python3 -I "$T/client.py" "$B" "$T/work"
