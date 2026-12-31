//! A provider's server that answers by what the prompt says, so that no quota is used.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

const REPLY: &str = "# Plan\n\nThis is a **fairly long** paragraph that has to wrap when the pane is narrow, with `code` in it.\n\n- first item that is also long enough to wrap in a narrow pane\n- second\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nLAST-LINE\n";

/// After this a reply that waits goes on by itself, so that no thread stays for ever.
const HELD: Duration = Duration::from_secs(20);

#[derive(Default)]
struct State {
    /// How often each thing that happens only at first was asked for.
    seen: HashMap<String, usize>,
    /// What the test let go on.
    released: HashSet<&'static str>,
    calls: usize,
    requests: Vec<Value>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

pub struct Mock {
    shared: Arc<Shared>,
    port: u16,
}

impl Mock {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared::default());
        let served = Arc::clone(&shared);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let shared = Arc::clone(&served);
                // An odla that stops reading ends its reply with an error.
                std::thread::spawn(move || drop(answer(stream, &shared)));
            }
        });
        Self { shared, port }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Let the replies go on that wait for `what`: `slow`, `ponder`, `preview`,
    /// `runaway` or `reload`.
    pub fn release(&self, what: &'static str) {
        self.shared.state.lock().unwrap().released.insert(what);
        self.shared.changed.notify_all();
    }

    /// Make them wait again.
    pub fn hold(&self, what: &'static str) {
        self.shared.state.lock().unwrap().released.remove(what);
    }

    pub fn requests(&self) -> Vec<Value> {
        self.shared.state.lock().unwrap().requests.clone()
    }
}

impl Shared {
    /// Whether `what` was asked for fewer than `most` times, this one included.
    fn first(&self, what: &str, most: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        let count = state.seen.entry(what.into()).or_default();
        *count += 1;
        *count <= most
    }

    fn wait(&self, what: &str) {
        let state = self.state.lock().unwrap();
        drop(self.changed.wait_timeout_while(state, HELD, |state| !state.released.contains(what)).unwrap());
    }

    /// Wait for `what` a little: whether it was released.
    fn released(&self, what: &str, wait: Duration) -> bool {
        let state = self.state.lock().unwrap();
        self.changed.wait_timeout_while(state, wait, |state| !state.released.contains(what)).unwrap().0.released.contains(what)
    }
}

/// The text of a message, and of its last part: prompts in a row come as one message.
fn texts(message: &Value) -> (String, String) {
    match &message["content"] {
        Value::String(text) => (text.clone(), text.clone()),
        Value::Array(parts) => {
            let texts: Vec<_> = parts.iter().filter_map(|part| part["text"].as_str()).collect();
            (texts.concat(), texts.last().copied().unwrap_or_default().to_owned())
        }
        _ => Default::default(),
    }
}

struct Reply {
    out: TcpStream,
}

impl Reply {
    fn chunk(&mut self, delta: Value, finish: Option<&str>, more: Value) -> std::io::Result<()> {
        let mut chunk = json!({
            "id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        if let (Value::Object(chunk), Value::Object(more)) = (&mut chunk, more) {
            chunk.extend(more);
        }
        write!(self.out, "data: {chunk}\n\n")
    }

    fn text(&mut self, text: &str) -> std::io::Result<()> {
        self.chunk(json!({"content": text}), None, Value::Null)
    }

    fn end(&mut self) -> std::io::Result<()> {
        self.chunk(json!({}), Some("stop"), Value::Null)
    }

    fn call(&mut self, id: usize, (name, arguments): (String, String)) -> std::io::Result<()> {
        let call = json!({"index": 0, "id": format!("call_{id}"), "type": "function", "function": {"name": name, "arguments": arguments}});
        self.chunk(json!({"role": "assistant", "tool_calls": [call]}), None, Value::Null)?;
        self.chunk(json!({}), Some("tool_calls"), Value::Null)
    }
}

fn refuse(out: &mut TcpStream, status: &str, headers: &str, error: Value) -> std::io::Result<()> {
    let body = json!({"error": error}).to_string();
    write!(out, "HTTP/1.0 {status}\r\n{headers}content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len())
}

fn answer(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    let mut reads = BufReader::new(stream.try_clone()?);
    let (mut length, mut key) = (0, String::new());
    let mut first = String::new();
    reads.read_line(&mut first)?;
    loop {
        let mut line = String::new();
        if reads.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        match line.split_once(':') {
            Some((name, value)) if name.eq_ignore_ascii_case("content-length") => length = value.trim().parse().unwrap_or(0),
            Some((name, value)) if name.eq_ignore_ascii_case("authorization") => key = value.trim().into(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reads.read_exact(&mut body)?;
    let asked: Value = serde_json::from_slice(&body)?;
    if first.contains("/decisions ") { decide(stream, &key, &asked, shared) } else { chat(stream, &asked, shared) }
}

/// Yes to what has "yes" in it, unless exact details are asked for, the first option,
/// and the middle of the levels.
fn decide(mut out: TcpStream, key: &str, asked: &Value, shared: &Shared) -> std::io::Result<()> {
    if key != "Bearer the-key" || asked["model"] != "typesafe/jev-1.16" {
        return refuse(&mut out, "401 Unauthorized", "", json!({"message": "wrong key"}));
    }
    let state = asked["state"].to_string();
    if state.contains("busy") && shared.first("busy", 1) {
        return refuse(&mut out, "429 Too Many Requests", "retry-after: 1\r\n", json!({"message": "slow down"}));
    }
    let one = |name: &str, question: &Value| {
        if ["pending", "watchable"].contains(&name) && let Some(reply) = asked["state"]["proposed_reply"].as_str() {
            return json!({"type": "noul", "noul": if reply == "The first CI run is still in progress." { 0.9 } else { 0.1 }});
        }
        let (text, criteria) = (question.to_string(), &question["criteria"]);
        match question["type"].as_str() {
            Some("noul") => {
                let yes = state.contains("slow") && text.contains("start_trace") || state.contains("yes") && !text.contains("exact details");
                json!({"type": "noul", "noul": if yes { 0.9 } else { 0.1 }})
            }
            Some("choice") => {
                let mut names: Vec<_> = criteria.as_object().unwrap().keys().collect();
                names.sort();
                let each = 1.0 / names.len() as f64;
                let all: serde_json::Map<_, _> = names.iter().map(|name| ((*name).clone(), json!(each))).collect();
                json!({"type": "choice", "choice": names[0], "probabilities": all, "confidence": 0})
            }
            _ => {
                let count = criteria.as_array().map(Vec::len).or_else(|| criteria.as_object().map(|all| all.len())).unwrap();
                let all: serde_json::Map<_, _> = (0..count).map(|at| (at.to_string(), json!(i32::from(at == (count - 1) / 2)))).collect();
                json!({"type": "score", "score": (count - 1) as f64 / 2.0, "probabilities": all, "confidence": 1})
            }
        }
    };
    let answers: serde_json::Map<_, _> = asked["questions"].as_object().unwrap().iter().map(|(name, question)| (name.clone(), one(name, question))).collect();
    let body = json!({"model": "jev-1.16.0", "answers": answers, "usage": {"input_tokens": 10, "output_tokens": 1, "cost": 0.25}}).to_string();
    write!(out, "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len())
}

/// The width and height of a PNG in a `data:` address, which are in bytes 16 to 24.
fn size(url: &str) -> String {
    let value = |byte: u8| match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        _ => 63,
    };
    let text = url.split_once(',').unwrap().1.as_bytes();
    let bytes: Vec<u8> = text[..32].chunks(4).flat_map(|four| {
        let bits = four.iter().fold(0u32, |bits, byte| bits << 6 | u32::from(value(*byte)));
        bits.to_be_bytes()[1..].to_vec()
    }).collect();
    let number = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    format!("{}x{}", number(16), number(20))
}

fn chat(mut out: TcpStream, asked: &Value, shared: &Shared) -> std::io::Result<()> {
    let id = {
        let mut state = shared.state.lock().unwrap();
        state.requests.push(asked.clone());
        state.calls += 1;
        state.calls
    };
    let last = asked["messages"].as_array().and_then(|all| all.last()).cloned().unwrap_or_default();
    let (said, does) = texts(&last);
    let is_result = last["role"] == "tool";
    let raw = last.to_string();
    if does.contains("busytwice") && shared.first("busytwice", 2) {
        return refuse(&mut out, "429 Too Many Requests", "retry-after: 1\r\n", json!({"message": "MOCK-BUSY", "code": 429}));
    }
    if does.contains("failonce") && shared.first("failonce", 1) {
        return refuse(&mut out, "403 Forbidden", "", json!({"message": "MOCK-FORBIDDEN", "type": "invalid_request_error", "code": 403}));
    }
    write!(out, "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")?;
    let tools: Vec<_> = asked["tools"].as_array().into_iter().flatten().filter_map(|tool| tool["function"]["name"].as_str()).collect();
    // Through a script when that is the only tool.
    let lua = tools == ["run_parallel"];
    let script = |code: &str| ("run_parallel".to_owned(), json!({"scripts": [code]}).to_string());
    let bash = |command: &str| {
        if lua { script(&format!("print(bash([==[{command}]==]).output)")) } else { ("bash".into(), json!({"command": command}).to_string()) }
    };
    let images: Vec<_> = last["content"].as_array().into_iter().flatten()
        .filter_map(|part| part["image_url"]["url"].as_str()).map(size).collect();
    let mut reply = Reply { out };
    if asked["model"] == "odla-compaction-test" {
        if tools.is_empty() && said.contains("[User]\nhello") && said.contains("[Tool result]") {
            reply.text("MOCK-COMPACTION-SUMMARY")?;
        }
        reply.end()?;
    } else if asked["model"] == "odla-ask-test" {
        if said == "bad" {
            write!(reply.out, "data: {}\n\n", json!({"error": {"code": 400, "message": "no"}}))?;
        } else {
            let right = tools.is_empty() && asked["messages"][0]["content"].to_string().contains("Say it");
            reply.text(&if right { format!("ASKED {said}") } else { "WRONG".into() })?;
            reply.end()?;
        }
    } else if !images.is_empty() || said.contains("does not see images") {
        reply.text(&format!("SAW {}\n\nLAST-LINE", if images.is_empty() { "NOTHING".into() } else { images.join(" ") }))?;
        reply.end()?;
    } else if last["role"] == "user" && said.ends_with("please reload Odla") {
        reply.call(id, if lua { script("print(reload({quick=true}))") } else { ("reload".into(), r#"{"quick":true}"#.into()) })?;
    } else if last["role"] == "user" && said.ends_with("please reload Odla without quick") {
        reply.call(id, if lua { script("print(reload())") } else { ("reload".into(), "{}".into()) })?;
    } else if is_result && said.contains("Reload requested.") {
        shared.wait("reload");
        reply.text("MOCK-RELOAD-FINAL")?;
        reply.end()?;
    } else if is_result && said.contains("MOCK-CI-PENDING") {
        reply.text("The first CI run is still in progress.")?;
        reply.end()?;
    } else if last["role"] == "user" && said.contains("a follow-up") && !does.starts_with("lua:") {
        reply.text("MOCK-ANSWER")?;
        reply.end()?;
    } else if let Some(text) = said.strip_prefix("system:").filter(|_| last["role"] == "user") {
        // Whether the system prompt has this text.
        let has = asked["messages"][0]["content"].to_string().contains(text);
        reply.text(if has { "SYSTEM-YES" } else { "SYSTEM-NO" })?;
        reply.end()?;
    } else if let Some(code) = does.strip_prefix("lua:").filter(|_| !is_result) {
        reply.call(id, script(code))?;
    } else if let Some((name, arguments)) = does.strip_prefix("call:").filter(|_| !is_result).and_then(|call| call.split_once(' ')) {
        reply.call(id, (name.into(), arguments.into()))?;
    } else if does == "runaway tool input" && shared.first(&does, 1) {
        let call = json!({"index": 0, "id": "call_runaway", "type": "function", "function": {"name": bash("").0, "arguments": "{\""}});
        reply.chunk(json!({"role": "assistant", "tool_calls": [call]}), None, Value::Null)?;
        shared.wait("runaway");
        for _ in 0..5 {
            reply.chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "x".repeat(65536)}}]}), None, Value::Null)?;
        }
    } else if !is_result && raw.contains("bigtool") {
        // As much as a script may show once it reads a file; `bash` by itself shows less.
        let command = format!("seq 1 9000 | tr '\\n' ' ' | fold -w 200; echo {id}");
        let call = if lua { script(&format!("read('/dev/null') print(bash([==[{command}]==]).output)")) } else { bash(&command) };
        reply.call(id, call)?;
    } else if !is_result && raw.contains("usetool") {
        reply.call(id, bash("printf '\\033[31mred\\033[0m\\n'; seq 1 9"))?;
    } else if last["role"] == "user" && raw.contains("ponder") {
        for part in ["**First** thought\n\n", "Second ", "thought"] {
            reply.chunk(json!({"reasoning": part}), None, Value::Null)?;
        }
        if raw.contains("ponder on") {
            for at in 0..400 {
                reply.chunk(json!({"reasoning": format!(" more{at}")}), None, Value::Null)?;
                if shared.released("ponder", Duration::from_millis(50)) {
                    break;
                }
            }
        }
        reply.text("MOCK-PONDERED\n\nLAST-LINE")?;
        reply.end()?;
    } else if does == "preview reply" {
        reply.text("PREVIEW-FIRST\n\nPREVIEW-SECOND\n\n")?;
        shared.wait("preview");
        reply.text("LAST-LINE")?;
        reply.end()?;
    } else if raw.contains("slow") {
        // Word by word until it is released, and then all of the rest.
        for at in 0..200 {
            reply.text(&format!("word{at} "))?;
            shared.released("slow", Duration::from_millis(50));
        }
        reply.end()?;
    } else {
        for part in REPLY.as_bytes().chunks(7) {
            reply.text(std::str::from_utf8(part).unwrap())?;
            if raw.contains("paced") {
                // Long enough to tell how fast it is.
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        let usage = json!({
            "prompt_tokens": 20000, "completion_tokens": 100, "total_tokens": 20100,
            "prompt_tokens_details": {"cached_tokens": 15000}, "cost": 0.25,
        });
        reply.chunk(json!({}), Some("stop"), json!({"usage": usage}))?;
    }
    write!(reply.out, "data: [DONE]\n\n")
}
