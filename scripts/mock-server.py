import base64,http.server,json,os,struct,sys,time
MD="# Plan\n\nThis is a **fairly long** paragraph that has to wrap when the pane is narrow, with `code` in it.\n\n- first item that is also long enough to wrap in a narrow pane\n- second\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nLAST-LINE\n"
class H(http.server.BaseHTTPRequestHandler):
    protocol_version='HTTP/1.0'
    def do_POST(s):
        q=json.loads(s.rfile.read(int(s.headers['content-length'])))
        if s.path.endswith('/decisions'): return s.decide(q)
        last=q['messages'][-1]; t=json.dumps(last)
        if 'MOCK_REQUESTS' in os.environ: open(os.environ['MOCK_REQUESTS'],'a').write(json.dumps(q)+'\n')
        # `lua:<code>` runs a script and `call:<tool> <arguments>` one tool.
        said=last.get('content') or ''; said=said if isinstance(said,str) else ''.join(x.get('text','') for x in said)
        # Prompts in a row come as one message: the last one counts.
        texts=[x['text'] for x in last['content'] if x.get('type')=='text'] if isinstance(last.get('content'),list) else []
        does=texts[-1] if texts else said
        # Refuse the first two requests for a prompt with `busytwice`, then answer it.
        if 'busytwice' in does and s.seen.get('busytwice',0)<2:
            s.seen['busytwice']=s.seen.get('busytwice',0)+1
            body=json.dumps({"error":{"message":"MOCK-BUSY","code":429}}).encode()
            s.send_response(429);s.send_header('retry-after','1');s.send_header('content-type','application/json');s.send_header('content-length',str(len(body)));s.end_headers();s.wfile.write(body);return
        # Refuse the first request for a prompt with `failonce`, then answer it.
        if 'failonce' in does and not s.seen.get('failonce'):
            s.seen['failonce']=True
            body=json.dumps({"error":{"message":"MOCK-FORBIDDEN","type":"invalid_request_error","code":403}}).encode()
            s.send_response(403);s.send_header('content-type','application/json');s.send_header('content-length',str(len(body)));s.end_headers();s.wfile.write(body);return
        s.send_response(200);s.send_header('content-type','text/event-stream');s.end_headers()
        # Through a script when that is the only tool.
        lua=[x['function']['name'] for x in q.get('tools',[])]==['run_parallel']
        def script(code): return {"name":"run_parallel","arguments":json.dumps({"scripts":[code]})}
        def bash(command): return script("print(bash([==["+command+"]==]).output)") if lua else {"name":"bash","arguments":json.dumps({"command":command})}
        # As much as a script may show once it reads a file; `bash` by itself shows less.
        def big(command): return script("read('/dev/null') print(bash([==["+command+"]==]).output)") if lua else bash(command)
        def c(d,f=None,**k):
            s.wfile.write(('data: '+json.dumps({"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":d,"finish_reason":f}],**k})+'\n\n').encode());s.wfile.flush()
        asked=None
        # What it sees of images, or that it sees none.
        seen=[x['image_url']['url'] for x in last['content'] if x.get('type')=='image_url'] if isinstance(last.get('content'),list) else []
        size=lambda url: "%dx%d"%struct.unpack('>II',base64.b64decode(url.split(',')[1])[16:24])
        if last['role']!='tool' and does.startswith('lua:'): asked=script(does[4:])
        if last['role']!='tool' and does.startswith('call:'): asked=dict(zip(("name","arguments"),does[5:].split(' ',1)))
        if last['role']=='user' and said.endswith('please reload Odla without quick'):
            if lua and 'reload({quick=})' in q['tools'][0]['function']['description']:
                asked=script("print(reload())")
            elif any(x['function']['name']=='reload' for x in q.get('tools',[])):
                asked={"name":"reload","arguments":"{}"}
        elif last['role']=='user' and said.endswith('please reload Odla'):
            if lua and 'reload({quick=})' in q['tools'][0]['function']['description']:
                asked=script("print(reload({quick=true}))")
            elif any(x['function']['name']=='reload' for x in q.get('tools',[])):
                asked={"name":"reload","arguments":"{\"quick\":true}"}
        try:
            if q['model']=='odla-compaction-test':
                if not q.get('tools') and '[User]\nhello' in said and '[Tool result]' in said:
                    c({"content":"MOCK-COMPACTION-SUMMARY"})
                c({},"stop")
            elif q['model']=='odla-ask-test':
                if said=='bad': s.wfile.write(b'data: {"error":{"code":400,"message":"no"}}\n\n')
                else: c({"content":"ASKED "+said if 'Say it' in str(q['messages'][0]['content']) and not q.get('tools') else "WRONG"});c({},"stop")
            elif seen or 'does not see images' in said:
                c({"content":"SAW "+(' '.join(map(size,seen)) or 'NOTHING')+"\n\nLAST-LINE"});c({},"stop")
            elif not asked and last['role']=='user' and 'a follow-up' in said:
                c({"content":"MOCK-ANSWER"});c({},"stop")
            # Whether the system prompt has this text.
            elif last['role']=='user' and said.startswith('system:'):
                c({"content":"SYSTEM-"+("YES" if said[7:] in str(q['messages'][0]['content']) else "NO")});c({},"stop")
            elif does=='runaway tool input' and not s.seen.get(does):
                s.seen[does]=True
                tool=bash('echo never-run-this')
                c({"role":"assistant","tool_calls":[{"index":0,"id":"call_runaway","type":"function","function":{"name":tool["name"],"arguments":"{\""}}]})
                path=os.path.join(os.path.dirname(sys.argv[1]),'continue-tool-input')
                until=time.monotonic()+15
                while not os.path.exists(path) and time.monotonic()<until: time.sleep(.05)
                for _ in range(5): c({"tool_calls":[{"index":0,"function":{"arguments":"x"*65536}}]})
            elif asked:
                c({"role":"assistant","tool_calls":[{"index":0,"id":"call_%d"%time.time_ns(),"type":"function","function":asked}]});c({},"tool_calls")
            elif last['role']!='tool' and 'bigtool' in t:
                c({"role":"assistant","tool_calls":[{"index":0,"id":"call_%d"%time.time_ns(),"type":"function","function":big("seq 1 9000 | tr '\\n' ' ' | fold -w 200; echo "+str(time.time_ns()))}]});c({},"tool_calls")
            elif last['role']!='tool' and 'usetool' in t:
                c({"role":"assistant","tool_calls":[{"index":0,"id":"call_%d"%time.time_ns(),"type":"function","function":bash("printf '\\033[31mred\\033[0m\\n'; seq 1 9")}]});c({},"tool_calls")
            elif last['role']=='tool' and 'MOCK-CI-PENDING' in said:
                c({"content":"The first CI run is still in progress."});c({},"stop")
            elif last['role']=='tool' and 'Reload requested.' in said:
                time.sleep(1)
                c({"content":"MOCK-RELOAD-FINAL"});c({},"stop")
            # Thinks, and with `ponder on` for long.
            elif last['role']=='user' and 'ponder' in t:
                for part in ["**First** thought\n\n","Second ","thought"]: c({"reasoning":part})
                if 'ponder on' in t:
                    for i in range(200): c({"reasoning":" more%d"%i});time.sleep(.05)
                c({"content":"MOCK-PONDERED\n\nLAST-LINE"});c({},"stop")
            elif does=='preview reply':
                c({"content":"PREVIEW-FIRST\n\nPREVIEW-SECOND\n\n"})
                # Wait until the test has seen both paragraphs in the live area.
                path=os.path.join(os.path.dirname(sys.argv[1]),'finish-reply')
                until=time.monotonic()+15
                while not os.path.exists(path) and time.monotonic()<until: time.sleep(.05)
                c({"content":"LAST-LINE"});c({},"stop")
            elif 'slow' in t:
                for i in range(200): c({"content":"word%d "%i});time.sleep(.05)
                c({},"stop")
            else:
                for i in range(0,len(MD),7): c({"content":MD[i:i+7]});time.sleep(.004)
                c({},"stop",usage={"prompt_tokens":20000,"completion_tokens":100,"total_tokens":20100,"prompt_tokens_details":{"cached_tokens":15000},"cost":.25})
            s.wfile.write(b'data: [DONE]\n\n')
        except OSError: pass
    # Yes to what has "yes" in it, unless exact details are asked for, the first option, the middle of the levels.
    def decide(s,q):
        ok=s.headers['authorization']=='Bearer the-key' and q['model']=='typesafe/jev-1.16'
        def one(key,x):
            c=x.get('criteria')
            state=q['state']
            if key in ('pending','watchable') and isinstance(state,dict) and 'proposed_reply' in state:
                return {"type":"noul","noul":.9 if state['proposed_reply']=='The first CI run is still in progress.' else .1}
            if x['type']=='noul': return {"type":"noul","noul":.9 if 'slow' in json.dumps(q['state']) and 'start_trace' in json.dumps(x) or 'yes' in json.dumps(q['state']) and 'exact details' not in json.dumps(x) else .1}
            if x['type']=='choice': return {"type":"choice","choice":sorted(c)[0],"probabilities":{k:1/len(c) for k in c},"confidence":0}
            mid=round((len(c)-1)/2)
            return {"type":"score","score":(len(c)-1)/2,"probabilities":{str(i):1 if i==mid else 0 for i in range(len(c))},"confidence":1}
        busy='busy' in json.dumps(q['state']) and not s.seen.get('busy'); s.seen['busy']=s.seen.get('busy') or busy
        body=json.dumps({"model":"jev-1.16.0","answers":{k:one(k,x) for k,x in q['questions'].items()},"usage":{"input_tokens":10,"output_tokens":1,"cost":.25}} if ok and not busy else {"error":{"message":"slow down" if ok else "wrong key"}}).encode()
        s.send_response(429 if busy else 200 if ok else 401); s.send_header('content-type','application/json')
        if busy: s.send_header('retry-after','1')
        s.end_headers(); s.wfile.write(body)
    seen={}
    def log_message(*a):pass
v=http.server.ThreadingHTTPServer(('127.0.0.1',0),H);open(sys.argv[1],'w').write(str(v.server_port));v.serve_forever()
