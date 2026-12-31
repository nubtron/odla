//! `odla acp`, as a client such as Zed uses it.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use serde_json::{Value, json};

use super::*;

struct Client {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    sent: u64,
    updates: Vec<Value>,
}

impl Client {
    fn new(home: &Home) -> Self {
        let mut command = home.command(&["acp"]);
        command.env("ODLA_MODEL", "openrouter/z-ai/glm-5.3-flash");
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (to, from) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut client = Self { child, to, from, sent: 0, updates: Vec::new() };
        let hello = client.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}));
        let hello = &hello["result"];
        assert_eq!((&hello["protocolVersion"], &hello["agentInfo"]["name"]), (&json!(1), &json!("odla")));
        assert_eq!(hello["agentCapabilities"]["loadSession"], true);
        assert_eq!(hello["agentCapabilities"]["promptCapabilities"]["image"], false);
        assert_eq!(hello["authMethods"], json!([]));
        client
    }

    fn write(&mut self, message: &Value) {
        writeln!(self.to, "{message}").unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.sent += 1;
        self.write(&json!({"jsonrpc": "2.0", "id": self.sent, "method": method, "params": params}));
        self.sent
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(self.from.read_line(&mut line).unwrap(), 0, "odla acp ended");
        let message: Value = serde_json::from_str(&line).unwrap();
        if message["method"] == "session/update" {
            self.updates.push(message["params"]["update"].clone());
        }
        message
    }

    fn answer(&mut self, id: u64) -> Value {
        loop {
            let message = self.read();
            if message["id"] == id {
                return message;
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.answer(id)
    }

    fn has(&self, kind: &str, text: &str) -> bool {
        let of_kind = self.updates.iter().filter(|update| update["sessionUpdate"] == kind);
        of_kind.filter_map(|update| update["content"]["text"].as_str()).collect::<String>().contains(text)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn prompt(session: &Value, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

#[test]
fn a_session_answers_and_is_loaded_again() {
    let home = Home::new("");
    let mut client = Client::new(&home);
    let new = client.call("session/new", json!({"cwd": home.path("work"), "mcpServers": []}));
    let id = &new["result"]["sessionId"];
    assert!(id.as_str().is_some_and(|id| !id.is_empty()));
    assert!(new["result"]["models"]["currentModelId"].as_str().unwrap().starts_with("openrouter/"));
    let end = client.call("session/prompt", prompt(id, "usetool"));
    assert_eq!(end["result"]["stopReason"], "end_turn");
    assert!(client.has("agent_message_chunk", "LAST-LINE"));
    for kind in ["tool_call", "tool_call_update"] {
        assert!(client.updates.iter().any(|update| update["sessionUpdate"] == kind), "{kind}");
    }
    let set = client.call("session/set_model", json!({"sessionId": id, "modelId": "openrouter/z-ai/glm-5.3-flash"}));
    assert_eq!(&set["result"]["sessionId"], id);
    drop(client);

    let mut client = Client::new(&home);
    let loaded = client.call("session/load", json!({"sessionId": id, "cwd": home.path("work"), "mcpServers": []}));
    assert_eq!(&loaded["result"]["sessionId"], id);
    assert!(client.has("user_message_chunk", "usetool") && client.has("agent_message_chunk", "LAST-LINE"));
    assert_eq!(client.call("session/prompt", prompt(id, "hello"))["result"]["stopReason"], "end_turn");
}

#[test]
fn a_busy_session_refuses_a_prompt_and_can_be_cancelled() {
    let home = Home::new("");
    let mut client = Client::new(&home);
    let new = client.call("session/new", json!({"cwd": home.path("work"), "mcpServers": []}));
    let id = &new["result"]["sessionId"];
    let long = client.send("session/prompt", prompt(id, "ponder on"));
    assert_eq!(client.call("session/prompt", prompt(id, "again"))["error"]["code"], -32003);
    client.write(&json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": id}}));
    assert_eq!(client.answer(long)["result"]["stopReason"], "cancelled");
    assert_eq!(client.call("no/such", json!({}))["error"]["code"], -32601);
}
