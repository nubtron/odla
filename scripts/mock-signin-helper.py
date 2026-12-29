# Plays a browser on another computer for scripts/check-mcp.sh: odla's stand-in
# extension hands it the sign-in page over a socket, it opens the page without
# following where it ends, and hands that address back over the socket.
import http.client
import socket
import sys
import urllib.parse

socket_path, log_path = sys.argv[1], sys.argv[2]
log = open(log_path, "a")
server = socket.socket(socket.AF_UNIX)
server.bind(socket_path)
server.listen(1)
conn, _ = server.accept()
page = conn.recv(65536).decode().strip()
log.write(f"page {page}\n")
log.flush()
url = urllib.parse.urlparse(page)
client = http.client.HTTPConnection(url.hostname, url.port, timeout=10)
client.request("GET", url.path + "?" + url.query, headers={"User-Agent": "mock-signin-helper"})
response = client.getresponse()
response.read()
ended = urllib.parse.urlparse(response.getheader("Location") or "")
target = ended.path + "?" + ended.query
log.write(f"forwarded {target}\n")
log.flush()
conn.sendall((target + "\n").encode())
conn.close()
