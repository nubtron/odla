//! MCP servers for the tests: a local one, which this test program itself plays, and
//! some behind addresses, most of which want a sign-in.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::FromRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// What the local server is to be: nothing special, or `crash`, `many` or `strict`.
pub const KIND: &str = "MOCK_MCP";

/// Not a test, but the local server, when odla starts this program as one. What the
/// test harness prints must not go to odla, so it has another file for that.
#[test]
fn serves() {
    let Ok(kind) = std::env::var(KIND) else { return };
    if kind == "crash" {
        // Once it was spoken to, or odla may say that instead.
        let _ = std::io::stdin().read_line(&mut String::new());
        eprintln!("the database is missing");
        std::process::exit(1);
    }
    // SAFETY: `mcp::local` opens it for us alone.
    let mut out = unsafe { std::fs::File::from_raw_fd(3) };
    for line in std::io::stdin().lines().map_while(Result::ok) {
        if let Some(reply) = answer(&serde_json::from_str(&line).unwrap(), &kind) {
            writeln!(out, "{reply}").unwrap();
        }
    }
    std::process::exit(0);
}

fn tools(kind: &str) -> Value {
    let tool = |name: &str, about: &str| json!({"name": name, "description": about, "inputSchema": {"type": "object", "properties": {}, "required": []}});
    if kind == "many" {
        let things = (0..46).map(|at| tool(&format!("get_thing_{at}"), "Returns a thing"));
        let others = [("start_trace", "Records what the page does"), ("list_logs", "Lists log lines"), ("search_logs", "Searches log lines"), ("clear_logs", "Removes log lines")];
        return things.chain(others.map(|(name, about)| tool(name, about))).collect();
    }
    let mut search = tool("search-issues", "Search issues by text.\nMore about it.");
    search["inputSchema"]["properties"] = json!({"text": {"type": "string"}, "limit": {"type": "integer"}, "fields": {"type": "object"}});
    search["inputSchema"]["required"] = json!(["text"]);
    json!([search, tool("fail", "Always fails"), tool("delete_all", "Deletes everything"), tool("picture", "Returns an image"), tool("slow", "Takes a second")])
}

fn call(name: &str, given: &Value) -> Value {
    let text = |text: &str| json!({"content": [{"type": "text", "text": text}]});
    match name {
        "search-issues" => {
            let found = vec![&given["text"]; given["limit"].as_u64().unwrap_or(1) as usize];
            text(&json!({"found": found, "given": given}).to_string())
        }
        "fail" => {
            let big = given["big"] == true;
            let mut failed = text(&if big { format!("big-error-begin\n{}\nbig-error-end", "x".repeat(200_000)) } else { "it broke".into() });
            failed["isError"] = true.into();
            failed
        }
        "picture" => json!({"content": [{"type": "image", "data": base64::engine::general_purpose::STANDARD.encode("png!"), "mimeType": "image/png"}]}),
        "slow" => {
            std::thread::sleep(Duration::from_secs(1));
            text("done")
        }
        _ => text("deleted"),
    }
}

fn answer(message: &Value, kind: &str) -> Option<Value> {
    let id = message.get("id")?;
    let params = &message["params"];
    let result = match message["method"].as_str()? {
        "initialize" if kind == "strict" && params["protocolVersion"].as_str()? > "2025-06-18" => {
            let supported = json!({"supported": ["2024-11-05", "2025-03-26", "2025-06-18"]});
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32022, "message": "unsupported protocol version", "data": supported}}));
        }
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock", "version": "1"}, "instructions": "Mock instructions.",
        }),
        "tools/list" => json!({"tools": tools(kind)}),
        "tools/call" => call(params["name"].as_str()?, &params["arguments"]),
        "ping" => json!({}),
        _ => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "no such method"}})),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// How long access lasts, for which there is no sign from outside.
pub const ACCESS: Duration = Duration::from_secs(2);

#[derive(Default)]
struct State {
    codes: HashMap<String, HashMap<String, String>>,
    access: HashMap<String, Instant>,
    /// These work once.
    renewals: HashSet<String>,
    apps: HashMap<String, Vec<String>>,
    names: usize,
    log: Vec<&'static str>,
}

impl State {
    fn name(&mut self) -> String {
        self.names += 1;
        format!("mock-{}", self.names)
    }
}

/// `/open/mcp` needs no sign-in. `/dcr/mcp` registers any app, like Atlassian. `/own/mcp`
/// takes only the app `app` with the secret `s3cret`, and has its sign-in page at another
/// address, like Slack; so has `/far/mcp`, which registers any app, like Datadog.
/// `/stale/mcp` is as `/own/mcp`, but never renews access.
pub struct Remote {
    state: Arc<Mutex<State>>,
    port: u16,
}

impl Remote {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let served = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let state = Arc::clone(&served);
                std::thread::spawn(move || drop(serve(stream, port, &state)));
            }
        });
        Self { state, port }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// What happened to access: `renewed`, `used twice` or `wrong secret`.
    pub fn log(&self) -> Vec<&'static str> {
        self.state.lock().unwrap().log.clone()
    }
}

struct Asked {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// The parts of `a=1&b=2`.
fn parts(text: &str) -> HashMap<String, String> {
    let plain = |text: &str| {
        let text = text.replace('+', " ");
        let mut bytes = Vec::new();
        let mut rest = text.as_bytes();
        while let [first, more @ ..] = rest {
            if let (b'%', Some(code)) = (first, more.get(..2)) {
                bytes.push(u8::from_str_radix(std::str::from_utf8(code).unwrap(), 16).unwrap());
                rest = &more[2..];
            } else {
                bytes.push(*first);
                rest = more;
            }
        }
        String::from_utf8(bytes).unwrap()
    };
    text.split('&').filter_map(|part| part.split_once('=')).map(|(name, value)| (plain(name), plain(value))).collect()
}

fn read(reads: &mut impl BufRead) -> Option<Asked> {
    let mut line = String::new();
    reads.read_line(&mut line).ok()?;
    let mut words = line.split(' ');
    let (method, target) = (words.next()?.to_owned(), words.next()?.to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reads.read_line(&mut line).ok()?;
        let Some((name, value)) = line.split_once(':') else { break };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let mut body = vec![0; headers.get("content-length").and_then(|length| length.parse().ok()).unwrap_or(0)];
    reads.read_exact(&mut body).ok()?;
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    Some(Asked { method, path: path.to_owned(), query: parts(query), headers, body })
}

fn serve(mut stream: TcpStream, port: u16, state: &Mutex<State>) -> std::io::Result<()> {
    let Some(asked) = read(&mut BufReader::new(stream.try_clone()?)) else { return Ok(()) };
    let (status, headers, body) = respond(&asked, port, state);
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    write!(stream, "HTTP/1.1 {status} x\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{headers}\r\n{body}", body.len())
}

type Response = (u16, String, Option<Value>);

fn respond(asked: &Asked, port: u16, state: &Mutex<State>) -> Response {
    let base = format!("http://127.0.0.1:{port}");
    let plain = |status: u16, body: Value| (status, String::new(), Some(body));
    let empty = |status: u16| (status, String::new(), None);
    let parts: Vec<_> = asked.path.trim_matches('/').split('/').collect();
    match (asked.method.as_str(), &parts[..]) {
        ("GET", [".well-known", "oauth-protected-resource", kind, ..]) if *kind != "open" => {
            plain(200, json!({"resource": format!("{base}/{kind}/mcp"), "authorization_servers": [format!("{base}/{kind}")], "scopes_supported": ["read"]}))
        }
        ("GET", [".well-known", "oauth-authorization-server", kind, ..]) => {
            let at = if *kind == "dcr" { base.clone() } else { base.replace("127.0.0.1", "localhost") };
            let mut about = json!({
                "issuer": format!("{base}/{kind}"), "authorization_endpoint": format!("{at}/{kind}/authorize"), "token_endpoint": format!("{base}/{kind}/token"),
                "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"],
            });
            if ["dcr", "far"].contains(kind) {
                about["registration_endpoint"] = format!("{base}/dcr/register").into();
            } else {
                about["token_endpoint_auth_methods_supported"] = json!(["client_secret_post"]);
            }
            plain(200, about)
        }
        ("GET", [kind, "authorize"]) => authorize(kind, asked, &mut state.lock().unwrap()),
        ("GET", [_, "mcp"]) | ("DELETE", _) => empty(405),
        ("POST", ["dcr", "register"]) => {
            let mut state = state.lock().unwrap();
            let id = state.name();
            let to: Value = serde_json::from_slice(&asked.body).unwrap();
            let to = &to["redirect_uris"];
            state.apps.insert(id.clone(), serde_json::from_value(to.clone()).unwrap());
            plain(201, json!({"client_id": id, "redirect_uris": to}))
        }
        ("POST", [kind, "token"]) => token(kind, asked, state),
        ("POST", [kind, "mcp"]) => {
            let given = asked.headers.get("authorization").and_then(|value| value.strip_prefix("Bearer ")).unwrap_or_default();
            let known = *kind == "open" || given == "fixed" || state.lock().unwrap().access.get(given).is_some_and(|until| Instant::now() < *until);
            if !known {
                let header = format!("www-authenticate: Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/{kind}/mcp\"\r\n");
                return (401, header, Some(json!({})));
            }
            answer(&serde_json::from_slice(&asked.body).unwrap(), "").map_or_else(|| empty(202), |reply| plain(200, reply))
        }
        _ => empty(404),
    }
}

/// The sign-in page, where the user agrees at once, unless their browser is called `deny`.
fn authorize(kind: &str, asked: &Asked, state: &mut State) -> Response {
    let query = &asked.query;
    let (app, to) = (&query["client_id"], &query["redirect_uri"]);
    let known = match kind {
        "own" => app == "app",
        "dcr" | "far" => state.apps.get(app).is_some_and(|all| all.contains(to)),
        _ => true,
    };
    if !known {
        return (400, String::new(), Some(json!({"error": "unknown app"})));
    }
    let end = if asked.headers.get("user-agent").is_some_and(|agent| agent.contains("deny")) {
        "error=access_denied&error_description=The+user+said+no".to_owned()
    } else {
        let code = state.name();
        state.codes.insert(code.clone(), query.clone());
        format!("code={code}")
    };
    (302, format!("location: {to}?{end}&state={}\r\n", query["state"]), None)
}

fn token(kind: &str, asked: &Asked, state: &Mutex<State>) -> Response {
    let refuse = |status: u16, why: &str| (status, String::new(), Some(json!({"error": why})));
    let given = parts(std::str::from_utf8(&asked.body).unwrap());
    let get = |name: &str| given.get(name).map(String::as_str).unwrap_or_default();
    if kind == "own" && (get("client_id"), get("client_secret")) != ("app", "s3cret") {
        state.lock().unwrap().log.push("wrong secret");
        return refuse(401, "invalid_client");
    }
    if get("grant_type") == "authorization_code" {
        let proof = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(get("code_verifier")));
        let code = state.lock().unwrap().codes.remove(get("code"));
        if code.is_none_or(|code| code["code_challenge"] != proof) {
            return refuse(400, "invalid_grant");
        }
    } else {
        if kind == "stale" {
            return refuse(400, "invalid_grant");
        }
        // Long enough for another odla to try at the same time.
        std::thread::sleep(Duration::from_millis(300));
        let mut state = state.lock().unwrap();
        let known = state.renewals.remove(get("refresh_token"));
        state.log.push(if known { "renewed" } else { "used twice" });
        if !known {
            return refuse(400, "invalid_grant");
        }
    }
    let mut state = state.lock().unwrap();
    let (access, renewal) = (state.name(), state.name());
    state.access.insert(access.clone(), Instant::now() + ACCESS);
    state.renewals.insert(renewal.clone());
    let granted = json!({"access_token": access, "token_type": "Bearer", "expires_in": ACCESS.as_secs(), "refresh_token": renewal, "scope": "read"});
    (200, String::new(), Some(granted))
}

/// Get `page` as a browser called `agent` would, but without going on to where it sends
/// us: that address, or what the page has.
pub fn get(page: &str, agent: &str) -> Result<String, String> {
    let rest = page.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut stream = TcpStream::connect(host).unwrap();
    write!(stream, "GET /{path} HTTP/1.0\r\nhost: {host}\r\nuser-agent: {agent}\r\n\r\n").unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let location = head.lines().filter_map(|line| line.split_once(": ")).find(|(name, _)| name.eq_ignore_ascii_case("location"));
    location.map(|(_, to)| to.to_owned()).ok_or_else(|| body.to_owned())
}
