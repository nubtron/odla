"""An MCP server for tests.
  mock-mcp.py stdio [crash|many|strict]
                              on stdin and stdout; `many` has 50 tools; `strict` knows only
                              protocol versions up to 2025-06-18 and rejects newer ones
  mock-mcp.py http <file>     writes its port to <file>. /open/mcp needs no sign-in; /dcr/mcp registers any app, like
                              Atlassian; /own/mcp takes only the app `app` with the secret `s3cret`, and has its sign-in
                              page at another address, like Slack; /far/mcp registers any app like /dcr/mcp, but its sign-in page
                              is at another address and its answer carries no iss, like Datadog. Access ends after 2 s, and a
                              renewal token works once.
"""
import http.server,json,os,sys,threading,time,urllib.parse as U,uuid,base64,hashlib
def tool(name,about,properties={},required=[],**more): return {"name":name,"description":about,"inputSchema":{"type":"object","properties":properties,"required":required},**more}
S={"type":"string"}
TOOLS=[tool("search-issues","Search issues by text.\nMore about it.",{"text":S,"limit":{"type":"integer"},"fields":{"type":"object"}},["text"]),tool("fail","Always fails"),tool("delete_all","Deletes everything"),tool("picture","Returns an image"),tool("slow","Takes a second")]
if "many" in sys.argv: TOOLS=[tool("get_thing_%d"%i,"Returns a thing") for i in range(46)]+[tool("start_trace","Records what the page does"),tool("list_logs","Lists log lines"),tool("search_logs","Searches log lines"),tool("clear_logs","Removes log lines")]
def call(name,a):
    text=lambda t,**k: {"content":[{"type":"text","text":t}],**k}
    if name=="search-issues": return text(json.dumps({"found":[a["text"]]*a.get("limit",1),"given":a}))
    if name=="fail": return text("big-error-begin\n"+"x"*200000+"\nbig-error-end" if a.get("big") else "it broke",isError=True)
    if name=="picture": return {"content":[{"type":"image","data":base64.b64encode(b"png!").decode(),"mimeType":"image/png"}]}
    if name=="slow": time.sleep(1); return text("done")
    return text("deleted")
def answer(m):
    if 'id' not in m: return None
    r=lambda x: {"jsonrpc":"2.0","id":m["id"],"result":x}; p=m.get("params") or {}
    if m["method"]=="initialize":
        if "strict" in sys.argv and p["protocolVersion"]>"2025-06-18": return {"jsonrpc":"2.0","id":m["id"],"error":{"code":-32022,"message":"unsupported protocol version","data":{"supported":["2024-11-05","2025-03-26","2025-06-18"]}}}
        return r({"protocolVersion":p["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"},"instructions":"Mock instructions."})
    if m["method"]=="tools/list": return r({"tools":TOOLS})
    if m["method"]=="tools/call": return r(call(p["name"],p.get("arguments") or {}))
    if m["method"]=="ping": return r({})
    return {"jsonrpc":"2.0","id":m["id"],"error":{"code":-32601,"message":"no such method"}}
if sys.argv[1]=="stdio":
    if "crash" in sys.argv: print("the database is missing",file=sys.stderr); sys.exit(1)
    for line in sys.stdin:
        out=answer(json.loads(line))
        if out: print(json.dumps(out),flush=True)
    sys.exit()
codes,access,renewals,clients,lock,log={},{},{},{},threading.Lock(),open(sys.argv[2]+".log","a",buffering=1)
class H(http.server.BaseHTTPRequestHandler):
    protocol_version='HTTP/1.1'
    def send(s,code,body=None,**headers):
        data=b'' if body is None else json.dumps(body).encode()
        s.send_response(code)
        for k,v in {"content-type":"application/json","content-length":str(len(data)),**headers}.items(): s.send_header(k.replace('_','-'),v)
        s.end_headers(); s.wfile.write(data)
    def do_DELETE(s): s.send(405)
    def do_GET(s):
        base="http://127.0.0.1:%d"%s.server.server_port; url=U.urlparse(s.path); q=dict(U.parse_qsl(url.query)); kind=url.path.strip('/').split('/')
        if s.path.startswith('/.well-known/oauth-protected-resource/'):
            k=kind[2]; return s.send(200,{"resource":f"{base}/{k}/mcp","authorization_servers":[f"{base}/{k}"],"scopes_supported":["read"]}) if k!='open' else s.send(404)
        if s.path.startswith('/.well-known/oauth-authorization-server/'):
            k=kind[2]; page=(base if k=='dcr' else base.replace('127.0.0.1','localhost'))+f"/{k}/authorize"
            m={"issuer":f"{base}/{k}","authorization_endpoint":page,"token_endpoint":f"{base}/{k}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}
            m.update({"registration_endpoint":f"{base}/dcr/register"} if k in ('dcr','far') else {"token_endpoint_auth_methods_supported":["client_secret_post"]}); return s.send(200,m)
        if url.path.endswith('/authorize'):
            if kind[0]=='own' and q['client_id']!='app' or kind[0] in ('dcr','far') and q['redirect_uri'] not in clients.get(q['client_id'],[]): return s.send(400,{"error":"unknown app"})
            if 'deny' in s.headers.get('user-agent',''): return s.send(302,None,location=q['redirect_uri']+'?'+U.urlencode({"error":"access_denied","error_description":"The user said no","state":q['state']}))
            code=uuid.uuid4().hex; codes[code]=q; return s.send(302,None,location=q['redirect_uri']+'?'+U.urlencode({"code":code,"state":q['state']}))
        s.send(405 if url.path.endswith('/mcp') else 404)
    def do_POST(s):
        raw=s.rfile.read(int(s.headers.get('content-length',0))); kind=s.path.strip('/').split('/')
        if s.path=='/dcr/register':
            id=uuid.uuid4().hex; clients[id]=json.loads(raw)["redirect_uris"]; return s.send(201,{"client_id":id,"redirect_uris":clients[id]})
        if s.path.endswith('/token'):
            q=dict(U.parse_qsl(raw.decode()))
            if kind[0]=='own' and (q.get('client_id'),q.get('client_secret'))!=('app','s3cret'): log.write("wrong secret\n"); return s.send(401,{"error":"invalid_client"})
            if q['grant_type']=='authorization_code':
                c=codes.pop(q['code'],None); proof=base64.urlsafe_b64encode(hashlib.sha256(q['code_verifier'].encode()).digest()).rstrip(b'=').decode()
                if not c or c['code_challenge']!=proof: return s.send(400,{"error":"invalid_grant"})
            else:
                # The stale server's refresh tokens are all rejected, as a revoked sign-in's are.
                if kind[0]=='stale': return s.send(400,{"error":"invalid_grant"})
                time.sleep(.3)
                with lock: known=renewals.pop(q['refresh_token'],None)
                if not known: log.write("used twice\n"); return s.send(400,{"error":"invalid_grant"})
                log.write("renewed\n")
            a,r=uuid.uuid4().hex,uuid.uuid4().hex; access[a]=time.time()+2; renewals[r]=1
            return s.send(200,{"access_token":a,"token_type":"Bearer","expires_in":2,"refresh_token":r,"scope":"read"})
        given=s.headers.get('authorization','').removeprefix('Bearer ')
        if kind[0]!='open' and given!='fixed' and access.get(given,0)<time.time():
            return s.send(401,{},www_authenticate='Bearer resource_metadata="http://127.0.0.1:%d/.well-known/oauth-protected-resource/%s/mcp"'%(s.server.server_port,kind[0]))
        out=answer(json.loads(raw)); s.send(200,out) if out else s.send(202)
    def log_message(*a): pass
http.server.ThreadingHTTPServer.handle_error=lambda *a: None  # clients that hang up
v=http.server.ThreadingHTTPServer(('127.0.0.1',0),H);open(sys.argv[2]+'.new','w').write(str(v.server_port));os.rename(sys.argv[2]+'.new',sys.argv[2]);v.serve_forever()
