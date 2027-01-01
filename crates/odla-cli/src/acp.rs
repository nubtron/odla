//! The Agent Client Protocol front end: `odla acp`.
//!
//! A client such as Zed or bb spawns this process and drives sessions over
//! newline-delimited JSON-RPC on stdio. Stdout is protocol only; anything
//! for a human goes to stderr. This module is a front end like the terminal
//! interface: it speaks to the agent only through `Command` and `Event`.
//!
//! Deliberately a small subset, advertised as such in `initialize`: text
//! prompts, session new/load, cancel. No images, no client MCP servers
//! (odla loads `~/.odla/mcp.json` itself), no permission requests (odla
//! runs tools without asking), no steering hook. A session spawned here is
//! trusted (`--approve`): the client launched odla in the user's project,
//! so its instructions and skills are of that project.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{Asked, Setup, Shared};
use odla_core::agent::{Agent, Command, Event, Outcome};
use odla_core::approval;
use odla_core::config::{self, ModelConfig};
use odla_core::dialog::{Input, Step};
use odla_core::message::{AssistantContent, Message, ToolCall, ToolResultContent, UserContent};
use odla_core::model::{Delta, Effort, Usage};
use odla_core::session::{Session, Used};

/// JSON-RPC errors, following the codes ACP clients use for these.
const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
const NOT_FOUND: i64 = -32002;
const BUSY: i64 = -32003;

/// What a session task is told to do.
enum SessionCmd {
    Prompt { id: Value, text: String },
    Cancel,
}

/// What a session task sends back to the one writer.
enum Out {
    Notify(Value),
    Result { id: Value, result: Value },
    Error { id: Value, code: i64, message: String },
}

struct Handle {
    cmd: mpsc::UnboundedSender<SessionCmd>,
    join: JoinHandle<()>,
    cwd: PathBuf,
    path: PathBuf,
}

/// Sets up agents, one `Setup` per working directory and model.
struct Front {
    config: Arc<config::Config>,
    asked: Asked,
    exclude_tools: Vec<String>,
    append_system_prompt: Option<String>,
    setups: HashMap<(PathBuf, String), Setup>,
    sessions: HashMap<String, Handle>,
    /// Prompt requests in flight, by request id: what `$/cancel_request` stops.
    active: HashMap<String, String>,
}

pub async fn run(asked: Asked, exclude_tools: Vec<String>, append_system_prompt: Option<String>) -> anyhow::Result<()> {
    let (config, warnings) = config::Config::load_with_warnings()?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    let mut front = Front {
        config: Arc::new(config),
        asked,
        exclude_tools,
        append_system_prompt,
        setups: HashMap::new(),
        sessions: HashMap::new(),
        active: HashMap::new(),
    };
    let result = front.serve().await;
    for handle in front.sessions.drain().map(|(_, handle)| handle).collect::<Vec<_>>() {
        drop(handle.cmd);
        let _ = handle.join.await;
    }
    for setup in front.setups.values() {
        setup.shared.host.close().await;
        setup.shared.mcp.close().await;
    }
    result
}

impl Front {
    async fn serve(&mut self) -> anyhow::Result<()> {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut stdout = tokio::io::stdout();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Out>();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line? else { return Ok(()) };
                    if line.trim().is_empty() { continue; }
                    let message: Value = match serde_json::from_str(&line) {
                        Ok(message) => message,
                        Err(error) => {
                            write_out(&mut stdout, &error_reply(Value::Null, PARSE_ERROR, &error.to_string())).await?;
                            continue;
                        }
                    };
                    if self.handle(&message, &out_tx, &mut stdout).await? { return Ok(()) }
                }
                out = out_rx.recv() => {
                    let Some(out) = out else { return Ok(()) };
                    match out {
                        Out::Notify(update) => write_out(&mut stdout, &update).await?,
                        Out::Result { id, result } => {
                            self.active.remove(&id_key(&id));
                            write_out(&mut stdout, &json!({"jsonrpc": "2.0", "id": id, "result": result})).await?;
                        }
                        Out::Error { id, code, message } => {
                            self.active.remove(&id_key(&id));
                            write_out(&mut stdout, &error_reply(id, code, &message)).await?;
                        }
                    }
                }
            }
        }
    }

    /// Handle one message. `true` says the client asked us to exit.
    async fn handle(&mut self, message: &Value, out: &mpsc::UnboundedSender<Out>, stdout: &mut tokio::io::Stdout) -> anyhow::Result<bool> {
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned() else {
            // A notification: no answer is owed, and most need no action.
            match method {
                "session/cancel" => self.cancel(&params),
                "$/cancel_request" => {
                    if let Some(request) = params.get("requestId").map(id_key)
                        && let Some(session) = self.active.get(&request).cloned() {
                        self.cancel_session(&session);
                    }
                }
                "exit" => return Ok(true),
                _ => {}
            }
            return Ok(false);
        };
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id.clone(), "result": result});
        let failure = |code: i64, message: &str| error_reply(id.clone(), code, message);
        match method {
            "initialize" => write_out(stdout, &reply(initialize_result())).await?,
            "authenticate" => write_out(stdout, &reply(json!({}))).await?,
            "session/new" => match self.new_session(&params, out) {
                Ok(result) => write_out(stdout, &reply(result)).await?,
                Err(error) => write_out(stdout, &failure(INTERNAL, &format!("{error:#}"))).await?,
            },
            "session/load" => match self.load_session(&params, out, stdout).await {
                Ok(result) => write_out(stdout, &reply(result)).await?,
                Err(error) => write_out(stdout, &failure(NOT_FOUND, &format!("{error:#}"))).await?,
            },
            "session/prompt" => match self.prompt(&id, &params) {
                Ok(()) => {}
                Err((code, text)) => write_out(stdout, &failure(code, &text)).await?,
            },
            "session/set_model" => match self.set_model(&params, out).await {
                Ok(result) => write_out(stdout, &reply(result)).await?,
                Err((code, text)) => write_out(stdout, &failure(code, &text)).await?,
            },
            _ => write_out(stdout, &failure(METHOD_NOT_FOUND, &format!("no such method: {method}"))).await?,
        }
        Ok(false)
    }

    fn cancel(&self, params: &Value) {
        if let Some(session) = params.get("sessionId").and_then(Value::as_str) {
            self.cancel_session(session);
        }
    }

    fn cancel_session(&self, session: &str) {
        if let Some(handle) = self.sessions.get(session) {
            let _ = handle.cmd.send(SessionCmd::Cancel);
        }
    }

    fn prompt(&mut self, id: &Value, params: &Value) -> Result<(), (i64, String)> {
        let session = params.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_owned();
        let text = prompt_text(params).map_err(|text| (INVALID_PARAMS, text))?;
        let handle = self.sessions.get(&session).ok_or_else(|| (NOT_FOUND, format!("session not found: {session}")))?;
        let _ = handle.cmd.send(SessionCmd::Prompt { id: id.clone(), text });
        self.active.insert(id_key(id), session);
        Ok(())
    }

    /// The key of the setup for `cwd` and the model `used` asks for, making it if needed.
    fn setup_for(&mut self, cwd: &Path, used: Option<&Used>) -> anyhow::Result<(PathBuf, String)> {
        let (model, effort) = self.asked.or_usable(used, &self.config)?;
        self.insert_setup(cwd.to_path_buf(), model, effort)
    }

    fn insert_setup(&mut self, cwd: PathBuf, model: ModelConfig, effort: Effort) -> anyhow::Result<(PathBuf, String)> {
        let key = (cwd.clone(), model.name.clone());
        if !self.setups.contains_key(&key) {
            let types = self.config.agents()?;
            let mut shared = Shared::new(&cwd, false, types, self.config.mcp_idle_after(), None, self.exclude_tools.clone(), None)?;
            shared.append_system_prompt = self.append_system_prompt.clone();
            let waiting = approval::problem();
            for problem in shared.problems.iter().chain(waiting.iter()) {
                eprintln!("warning: {problem}");
            }
            let setup = Setup::new(model, &self.config, effort, cwd.clone(), shared, Some(true))?;
            self.setups.insert(key.clone(), setup);
        }
        Ok(key)
    }

    fn models(&self, current: &str) -> Value {
        let mut available: Vec<Value> = self.config.selectable_models().iter()
            .filter(|name| self.config.model(name).is_ok())
            .map(|name| json!({"modelId": name, "name": name}))
            .collect();
        if !available.iter().any(|m| m["modelId"] == current) {
            available.insert(0, json!({"modelId": current, "name": current}));
        }
        json!({"currentModelId": current, "availableModels": available})
    }

    fn start(&mut self, key: &(PathBuf, String), session: Session, history: Vec<Message>, out: &mpsc::UnboundedSender<Out>) -> anyhow::Result<Value> {
        let setup = &self.setups[key];
        let id = session.id.clone();
        let path = session.path.clone();
        let cwd = setup.cwd.clone();
        let model = setup.model.name.clone();
        let agent = setup.spawn(session, history)?;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let join = tokio::spawn(pump(agent, id.clone(), cmd_rx, out.clone()));
        self.sessions.insert(id.clone(), Handle { cmd: cmd_tx, join, cwd, path });
        Ok(json!({"sessionId": id, "models": self.models(&model)}))
    }

    fn new_session(&mut self, params: &Value, out: &mpsc::UnboundedSender<Out>) -> anyhow::Result<Value> {
        let cwd = cwd_of(params)?;
        let key = self.setup_for(&cwd, None)?;
        let session = self.setups[&key].new_session();
        self.start(&key, session, Vec::new(), out)
    }

    async fn load_session(&mut self, params: &Value, out: &mpsc::UnboundedSender<Out>, stdout: &mut tokio::io::Stdout) -> anyhow::Result<Value> {
        let cwd = cwd_of(params)?;
        let session_id = params.get("sessionId").and_then(Value::as_str).context("no sessionId")?;
        if self.sessions.contains_key(session_id) {
            bail!("session already open: {session_id}");
        }
        let path = Session::find(&cwd, Path::new(session_id))?;
        let (session, history) = Session::open(&path)?;
        let used = session.used.clone();
        let key = self.setup_for(&cwd, used.as_ref())?;
        let result = self.start(&key, session, history.clone(), out)?;
        // Replay before answering, so the client rebuilds its timeline in order.
        for update in replay(&history) {
            write_out(stdout, &json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session_id, "update": update}})).await?;
        }
        Ok(result)
    }

    async fn set_model(&mut self, params: &Value, out: &mpsc::UnboundedSender<Out>) -> Result<Value, (i64, String)> {
        let session_id = params.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_owned();
        let model_id = params.get("modelId").and_then(Value::as_str).unwrap_or_default().to_owned();
        let handle = self.sessions.remove(&session_id).ok_or_else(|| (NOT_FOUND, format!("session not found: {session_id}")))?;
        if self.active.values().any(|s| *s == session_id) {
            self.sessions.insert(session_id.clone(), handle);
            return Err((BUSY, "session is working".into()));
        }
        drop(handle.cmd);
        let _ = handle.join.await;
        let asked = Asked { model: Some(model_id), effort: None, type_model: None };
        let (model, effort) = asked.or(None, &self.config).map_err(|e| (INVALID_PARAMS, format!("{e:#}")))?;
        let key = self.insert_setup(handle.cwd.clone(), model, effort).map_err(|e| (INTERNAL, format!("{e:#}")))?;
        let (session, history) = if handle.path.exists() {
            Session::open(&handle.path).map_err(|e| (INTERNAL, format!("{e:#}")))?
        } else {
            (Session::fresh_at(&handle.path, &handle.cwd), Vec::new())
        };
        self.start(&key, session, history, out).map_err(|e| (INTERNAL, format!("{e:#}")))
    }
}

/// The pumping task of one session: commands in, updates out, until dropped.
async fn pump(mut agent: Agent, session: String, mut cmd: mpsc::UnboundedReceiver<SessionCmd>, out: mpsc::UnboundedSender<Out>) {
    let notify = |update: Value| Out::Notify(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": update}}));
    let mut active: Option<Value> = None;
    let mut usage = Usage::new();
    loop {
        tokio::select! {
            command = cmd.recv() => {
                match command {
                    None => return,
                    Some(SessionCmd::Cancel) => {
                        if active.is_some() { agent.send(Command::Abort); }
                    }
                    Some(SessionCmd::Prompt { id, text }) => {
                        if active.is_some() {
                            let _ = out.send(Out::Error { id, code: BUSY, message: "session is working".into() });
                        } else {
                            usage = Usage::new();
                            agent.send(Command::Prompt(text));
                            active = Some(id);
                        }
                    }
                }
            }
            event = agent.next(), if active.is_some() => {
                let Some(event) = event else { return };
                match event {
                    Event::Delta(Delta::Text(text)) => { let _ = out.send(notify(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}))); }
                    Event::Delta(Delta::Reasoning(text)) => { let _ = out.send(notify(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}))); }
                    Event::Delta(_) => {}
                    Event::ToolStart(call) => { let _ = out.send(notify(tool_call(&call))); }
                    Event::BecameJob { call, output, .. } => { let _ = out.send(notify(tool_update(&call, Some(output.text.clone())))); }
                    Event::ToolEnd { call, output } => {
                        let status = if output.is_error { "failed" } else { "completed" };
                        let _ = out.send(notify(json!({
                            "sessionUpdate": "tool_call_update", "toolCallId": call.id.to_string(), "status": status,
                            "content": [{"type": "content", "content": {"type": "text", "text": output.text}}],
                            "rawOutput": output.data.clone().map(|d| (*d).clone()),
                        })));
                    }
                    Event::Used { usage: spent, .. } => { usage += spent; }
                    Event::Dialog { id, step } => {
                        if step == Step::Open { agent.send(Command::Dialog { id, input: Input::Closed }); }
                    }
                    Event::Warning(text) | Event::Note(text) => eprintln!("{text}"),
                    Event::Idle(outcome) => {
                        let Some(id) = active.take() else { continue };
                        let sent = match outcome {
                            Outcome::Done => Out::Result { id, result: prompt_result(&usage) },
                            Outcome::Aborted => Out::Result { id, result: json!({"stopReason": "cancelled"}) },
                            Outcome::Failed(error) => Out::Error { id, code: INTERNAL, message: error },
                        };
                        let _ = out.send(sent);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn prompt_result(usage: &Usage) -> Value {
    let mut result = json!({"stopReason": "end_turn"});
    if usage.total_tokens.is_some() || usage.input_tokens.is_some() {
        result["usage"] = json!({
            "inputTokens": usage.input_tokens.unwrap_or_default(),
            "outputTokens": usage.output_tokens.unwrap_or_default(),
            "totalTokens": usage.total_tokens.unwrap_or_else(|| usage.input_tokens.unwrap_or_default() + usage.output_tokens.unwrap_or_default()),
            "thoughtTokens": usage.reasoning_tokens.unwrap_or_default(),
            "cachedReadTokens": usage.cached_input_tokens.unwrap_or_default(),
            "cachedWriteTokens": usage.cache_creation_input_tokens.unwrap_or_default(),
        });
    }
    result
}

/// A tool call that has just started.
fn tool_call(call: &ToolCall) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call.id.to_string(),
        "title": tool_title(call),
        "kind": tool_kind(&call.function.name),
        "status": "pending",
        "rawInput": Value::Object(call.function.arguments.clone()),
        "locations": locations(&call.function.arguments),
    })
}

fn tool_update(call: &ToolCall, text: Option<String>) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call.id.to_string(),
        "status": "in_progress",
        "content": text.map(|text| json!([{"type": "content", "content": {"type": "text", "text": text}}])),
        "locations": locations(&call.function.arguments),
    })
}

fn tool_title(call: &ToolCall) -> String {
    let name = call.function.name.as_str();
    for key in ["command", "path", "file_path", "script", "pattern"] {
        if let Some(text) = call.function.arguments.get(key).and_then(Value::as_str) {
            let first = text.lines().next().unwrap_or_default().trim();
            if !first.is_empty() {
                let cut: String = first.chars().take(80).collect();
                return format!("{name}: {cut}");
            }
        }
    }
    name.to_owned()
}

fn tool_kind(name: &str) -> &'static str {
    match name {
        "read" => "read",
        "write" | "edit" => "edit",
        "glob" => "search",
        "bash" | "run_parallel" => "execute",
        _ => "other",
    }
}

fn locations(arguments: &serde_json::Map<String, Value>) -> Value {
    match arguments.get("path").and_then(Value::as_str) {
        Some(path) => json!([{"path": path}]),
        None => json!([]),
    }
}

/// What a prompt's content blocks say, as one prompt. Images and audio are
/// not advertised, and are refused rather than silently dropped.
fn prompt_text(params: &Value) -> Result<String, String> {
    let blocks = params.get("prompt").and_then(Value::as_array).ok_or("no prompt blocks")?;
    let mut parts = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" => parts.push(block.get("text").and_then(Value::as_str).unwrap_or_default().to_owned()),
            "resource" => {
                let resource = block.get("resource").cloned().unwrap_or(Value::Null);
                match resource.get("text").and_then(Value::as_str) {
                    Some(text) => parts.push(text.to_owned()),
                    None => return Err("a resource prompt block without text is not supported".into()),
                }
            }
            "resource_link" => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("resource");
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
                parts.push(format!("[{name}]({uri})"));
            }
            other => return Err(format!("prompt blocks of type `{other}` are not supported")),
        }
    }
    let text = parts.join("\n\n");
    if text.trim().is_empty() { return Err("empty prompt".into()); }
    Ok(text)
}

/// History as `session/update`s, for `session/load`.
fn replay(history: &[Message]) -> Vec<Value> {
    let mut updates = Vec::new();
    let chunk = |kind: &str, text: &str| json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
    for message in history {
        match message {
            Message::User { content } => {
                for part in content {
                    match part {
                        UserContent::Text(text) => updates.push(chunk("user_message_chunk", &text.text)),
                        UserContent::ToolResult(result) => {
                            let text = result.content.iter().filter_map(|c| match c {
                                ToolResultContent::Text(text) => Some(text.text.clone()),
                                ToolResultContent::Json { value } => Some(value.to_string()),
                                _ => None,
                            }).collect::<Vec<_>>().join("\n");
                            updates.push(json!({
                                "sessionUpdate": "tool_call_update", "toolCallId": result.call.to_string(),
                                "status": if result.is_error { "failed" } else { "completed" },
                                "content": [{"type": "content", "content": {"type": "text", "text": text}}],
                            }));
                        }
                        _ => {}
                    }
                }
            }
            Message::Assistant(message) => {
                for part in &message.content {
                    match part {
                        AssistantContent::Text(text) => updates.push(chunk("agent_message_chunk", &text.text)),
                        AssistantContent::Reasoning(reasoning) => updates.push(chunk("agent_thought_chunk", &reasoning.text)),
                        AssistantContent::ToolCall(call) => updates.push(tool_call(call)),
                        _ => {}
                    }
                }
            }
            Message::System { .. } => {}
        }
    }
    updates
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
            "mcpCapabilities": {"http": false, "sse": false},
        },
        "agentInfo": {"name": "odla", "title": "Odla", "version": env!("CARGO_PKG_VERSION")},
        "authMethods": [],
    })
}

fn cwd_of(params: &Value) -> anyhow::Result<PathBuf> {
    let cwd = params.get("cwd").and_then(Value::as_str).context("no cwd")?;
    let path = PathBuf::from(cwd);
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn write_out(stdout: &mut tokio::io::Stdout, value: &Value) -> anyhow::Result<()> {
    stdout.write_all(value.to_string().as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_text_prompt_is_joined() {
        let params = json!({"prompt": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]});
        assert_eq!(prompt_text(&params).unwrap(), "one\n\ntwo");
    }

    #[test]
    fn an_image_prompt_is_refused() {
        let params = json!({"prompt": [{"type": "image", "data": "x"}]});
        assert!(prompt_text(&params).is_err());
    }

    #[test]
    fn tools_are_classified() {
        assert_eq!(tool_kind("read"), "read");
        assert_eq!(tool_kind("edit"), "edit");
        assert_eq!(tool_kind("bash"), "execute");
        assert_eq!(tool_kind("run_parallel"), "execute");
        assert_eq!(tool_kind("decide"), "other");
    }

    #[test]
    fn history_replays_as_chunks_and_calls() {
        let history: Vec<Message> = serde_json::from_value(json!([
            {"role": "user", "content": [{"type": "text", "text": "do it"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "working"},
                {"type": "toolcall", "id": {"provider": "call-1"}, "function": {"name": "read", "arguments": {"path": "a.rs"}}},
            ]},
        ]))
        .unwrap();
        let updates = replay(&history);
        assert_eq!(updates[0]["sessionUpdate"], "user_message_chunk");
        assert_eq!(updates[1]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(updates[2]["sessionUpdate"], "tool_call");
        assert_eq!(updates[2]["toolCallId"], "call-1");
        assert_eq!(updates[2]["locations"][0]["path"], "a.rs");
    }

    #[test]
    fn initialize_advertises_no_auth_or_images() {
        let result = initialize_result();
        assert_eq!(result["authMethods"], json!([]));
        assert_eq!(result["agentCapabilities"]["promptCapabilities"]["image"], false);
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
    }
}
