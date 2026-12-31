"""A stand-in for OpenRouter, for measure-memory.sh: it answers a prompt with a command
that prints much, and the output of that with a short reply. The tests have another, in
crates/odla-cli/tests/checks/mock.rs.
Usage: mock-server.py <file to write its port to>"""
import http.server, json, sys

class Handler(http.server.BaseHTTPRequestHandler):
    calls = 0

    def do_POST(self):
        asked = json.loads(self.rfile.read(int(self.headers['content-length'])))
        self.send_response(200); self.send_header('content-type', 'text/event-stream'); self.end_headers()
        if asked['messages'][-1]['role'] == 'tool':
            return self.send({"content": "Done.\n\nLAST-LINE\n"}, "stop")
        Handler.calls += 1
        command = f"seq 1 9000 | tr '\\n' ' ' | fold -w 200; echo {Handler.calls}"
        name, arguments = "bash", {"command": command}
        if [tool['function']['name'] for tool in asked['tools']] == ['run_parallel']:
            # As much as a script may show once it reads a file; `bash` by itself shows less.
            name, arguments = "run_parallel", {"scripts": [f"read('/dev/null') print(bash([==[{command}]==]).output)"]}
        call = {"index": 0, "id": f"call_{Handler.calls}", "type": "function", "function": {"name": name, "arguments": json.dumps(arguments)}}
        self.send({"role": "assistant", "tool_calls": [call]}, "tool_calls")

    def send(self, delta, reason):
        for delta, reason in ((delta, None), ({}, reason)):
            chunk = {"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")

    def log_message(self, *_): pass

server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
with open(sys.argv[1], 'w') as file: file.write(str(server.server_port))
server.serve_forever()
