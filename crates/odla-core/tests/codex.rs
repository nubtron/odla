//! The Codex and OpenRouter wires against a local server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use odla_core::config::{Config, ModelConfig, Price};
use odla_core::decision::DecisionModel;
use odla_core::extension::Host;
use odla_core::message::Message;
use odla_core::model::{Delta, Effort, ModelClient, ReplyTime, Request, Retry, ServiceTier, Verbosity};
use odla_core::provider::{self, Auth, Endpoint, ModelInfo, RigClient};
use odla_core::tools;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The head of a request, in lower case, and its body.
async fn read_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let (head, length) = loop {
        socket.read_buf(&mut bytes).await.unwrap();
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8(bytes[..end].to_vec()).unwrap().to_lowercase();
            let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().parse::<usize>().unwrap();
            bytes.drain(..end + 4);
            break (head, length);
        }
    };
    while bytes.len() < length {
        socket.read_buf(&mut bytes).await.unwrap();
    }
    (head, bytes)
}

async fn respond(socket: &mut TcpStream, status: &str, body: &str) {
    let reply = format!("HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
    socket.write_all(reply.as_bytes()).await.unwrap();
}

/// Answers one request with `body` and returns its head and JSON.
async fn serve_once(status: &str, body: String) -> (String, tokio::task::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let status = status.to_owned();
    let task = tokio::spawn(async move {
        // A client that failed before it got here would leave the test waiting.
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept()).await;
        let (mut socket, _) = accepted.expect("nothing connected").unwrap();
        let (head, bytes) = read_request(&mut socket).await;
        respond(&mut socket, &status, &body).await;
        (head, serde_json::from_slice(&bytes).unwrap())
    });
    (url, task)
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
}

fn request(messages: Vec<Message>) -> Request {
    Request {
        system: "be brief".into(),
        messages: messages.into_iter().map(Arc::new).collect(),
        tools: tools::builtin(false).iter().map(|t| t.spec()).collect(),
        effort: Effort::High,
        session_id: "session-1".into(),
    }
}

fn client(vendor: &str, model: &str, url: String) -> RigClient {
    let endpoint = Endpoint { vendor: vendor.into(), base_url: Some(url), protocol: None };
    // As the command line does: the facts cross a process as JSON.
    let info = ModelInfo::load(vendor, model).and_then(|info| ModelInfo::from_json(&info.to_json()));
    assert!(info.is_some());
    RigClient::new(endpoint, model, Auth::ApiKey("secret".into())).with_info(info)
}

#[tokio::test]
async fn codex_streams_and_replays_encrypted_reasoning() {
    let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "OPAQUE"});
    let text = json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "Hello", "annotations": []}]});
    let response = |status: &str, output: Value| json!({"id": "resp_1", "object": "response", "created_at": 1,
        "model": "gpt-6.2-sol", "status": status, "output": output,
        "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15,
                  "input_tokens_details": {"cached_tokens": 4}, "output_tokens_details": {"reasoning_tokens": 2}}});
    let body = sse(&[
        json!({"type": "response.created", "sequence_number": 0, "response": response("in_progress", json!([]))}),
        json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0, "item": reasoning}),
        json!({"type": "response.output_item.done", "sequence_number": 2, "output_index": 0, "item": reasoning}),
        json!({"type": "response.output_item.added", "sequence_number": 3, "output_index": 1,
               "item": {"type": "message", "id": "msg_1", "role": "assistant", "status": "in_progress", "content": []}}),
        json!({"type": "response.output_text.delta", "sequence_number": 4, "output_index": 1, "content_index": 0, "item_id": "msg_1", "delta": "Hello"}),
        json!({"type": "response.output_item.done", "sequence_number": 5, "output_index": 1, "item": text}),
        json!({"type": "response.completed", "sequence_number": 6, "response": response("completed", json!([]))}),
    ]);

    let (url, served) = serve_once("200 OK", body.clone()).await;
    let mut deltas = Vec::new();
    let turn = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |d| deltas.push(d)).await.unwrap();
    assert_eq!(deltas, [Delta::Text("Hello".into())]);
    assert_eq!(turn.usage.input_tokens, Some(10));
    assert!(!turn.truncated);
    let (head, sent) = served.await.unwrap();
    assert!(head.starts_with("post /responses "), "{head}");
    assert!(head.contains("authorization: bearer secret"));
    assert_eq!(sent["store"], false);
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["reasoning"]["effort"], "high");
    assert_eq!((&sent["input"][0]["role"], sent.get("instructions")), (&json!("developer"), None));
    assert_eq!(sent["input"][0]["content"][0]["text"], "be brief");
    assert_eq!(sent["tools"].as_array().unwrap().len(), 5);
    assert!(sent["include"].as_array().unwrap().contains(&json!("reasoning.encrypted_content")));

    // The saved form of the reply must carry the reasoning back.
    let saved: Message = serde_json::from_str(&serde_json::to_string(&turn.message).unwrap()).unwrap();
    let (url, served) = serve_once("200 OK", body).await;
    client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi"), saved, Message::user("more")]), &mut |_| {}).await.unwrap();
    let (head_after, after) = served.await.unwrap();
    assert!(after["input"].to_string().contains("OPAQUE"), "{}", after["input"]);

    // The provider's cache needs the same start and the same key.
    let (before, now) = (sent["input"].as_array().unwrap(), after["input"].as_array().unwrap());
    assert!(now.len() > before.len() && now.starts_with(before), "{before:?}\n{now:?}");
    for part in ["tools", "reasoning"] {
        assert_eq!(sent[part], after[part]);
    }
    assert!(head.contains("session-id: session-1") && head_after.contains("session-id: session-1"), "{head}");
}

#[tokio::test]
async fn runaway_codex_arguments_are_stopped_before_the_tool_call_finishes() {
    let mut body = sse(&[json!({"type": "response.output_item.added", "output_index": 0,
        "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "run_parallel", "arguments": ""}})]);
    for _ in 0..5 {
        body.push_str(&sse(&[json!({"type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_1", "delta": "x".repeat(64 * 1024)})]));
    }
    let (url, served) = serve_once("200 OK", body).await;
    let mut deltas = Vec::new();
    let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |d| deltas.push(d)).await.unwrap_err();
    assert!(error.message.contains("256 KiB"), "{error}");
    assert!(matches!(error.retry, Retry::Never));
    assert_eq!(deltas.first(), Some(&Delta::ToolInput("run_parallel".into())));
    assert_eq!(deltas.len(), 5, "the excess chunk must not reach the UI");
    served.await.unwrap();
}

#[tokio::test]
async fn the_request_deadline_applies_while_chunks_are_arriving() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").await.unwrap();
        let chunk = format!("data: {}\n\n", json!({"id": "c", "object": "chat.completion.chunk", "created": 1,
            "model": "someone/new-model", "choices": [{"index": 0, "delta": {"content": "more"}, "finish_reason": null}]}));
        while socket.write_all(chunk.as_bytes()).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let mut model = Config::built_in().model("local/someone/new-model").unwrap();
    model.vendor = "openrouter".into();
    model.base_url = Some(url);
    model.api_key_env = "PATH".into();
    model.limits.request_timeout_seconds = std::num::NonZeroU32::new(1);
    let mut chunks = 0;
    let model = configured(&model);
    let error = tokio::time::timeout(Duration::from_secs(5),
        model.stream(request(vec![Message::user("hi")]), &mut |delta| chunks += usize::from(matches!(delta, Delta::Text(_)))))
        .await.expect("stream took too long").unwrap_err();
    assert!(matches!(error.retry, Retry::Never));
    assert!(error.message.contains("request exceeded 1s"), "{error}");
    assert!(chunks > 1, "the stream was not active");
    tokio::time::timeout(Duration::from_secs(2), served).await.expect("request was not closed").unwrap();
}

/// The speed is the tokens over this time, so it must not leave out when they were made.
#[tokio::test]
async fn the_time_of_a_reply_has_what_the_model_did_unseen() {
    const THINKS: Duration = Duration::from_millis(600);
    let chunk = |delta: Value| format!("data: {}\n\n", json!({"id": "c1", "object": "chat.completion.chunk", "created": 1,
        "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]}));
    let shown = &*"word".repeat(1000);
    // The first output follows `THINKS`, and the second follows `pause` later.
    for (text, tokens, pause, whole) in [
        // If we timed only visible output, the first case would read 44k tok/s.
        ("", 8700, 200, true), ("Hm.", 1000, 200, true),
        // All of it is there, or there was next to none.
        (shown, 1000, 200, false), ("", 1, 200, false), ("", 0, 200, false),
        // Held back, and sent at once.
        (shown, 1000, 0, true), ("", 0, 0, true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut body = if text.is_empty() { String::new() } else { chunk(json!({"reasoning": text})) };
        body += &chunk(json!({"role": "assistant", "content": "Yo"}));
        let rest = format!("data: {}\n\ndata: [DONE]\n\n", json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": tokens + 100, "total_tokens": tokens + 101,
                "completion_tokens_details": {"reasoning_tokens": tokens}}}));
        let served = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            socket.write_all(head.as_bytes()).await.unwrap();
            tokio::time::sleep(THINKS).await;
            socket.write_all(body.as_bytes()).await.unwrap();
            if pause != 0 {
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            socket.write_all(chunk(json!({"content": " there"})).as_bytes()).await.unwrap();
            socket.write_all(rest.as_bytes()).await.unwrap();
        });
        let turn = client("openrouter", "z-ai/glm-5.3-flash", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap();
        served.await.unwrap();
        assert_eq!(turn.usage.reasoning_tokens.unwrap_or_default(), tokens);
        match turn.time {
            ReplyTime::EndToEnd(time) if whole => assert!(time >= THINKS),
            ReplyTime::Streamed(time) if !whole => assert!(time >= ReplyTime::MIN_SAMPLE && time < THINKS),
            time => panic!("{} characters for {tokens} tokens, {pause} ms: {time:?}", text.len()),
        }
    }
}

#[tokio::test]
async fn codex_times_output_not_the_wait_for_usage() {
    // The old clock included this tail: 3 tokens in about a second.
    const TAIL: Duration = Duration::from_millis(800);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        socket.write_all(head.as_bytes()).await.unwrap();
        let response = |status: &str| json!({"id": "resp_1", "object": "response", "created_at": 1,
            "model": "gpt-6.2-sol", "status": status, "output": [],
            "usage": {"input_tokens": 1, "output_tokens": 3, "total_tokens": 4}});
        let delta = |sequence: u32, text: &str| json!({"type": "response.output_text.delta", "sequence_number": sequence,
            "output_index": 0, "content_index": 0, "item_id": "msg_1", "delta": text});
        let body = sse(&[
            json!({"type": "response.created", "sequence_number": 0, "response": response("in_progress")}),
            json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "status": "in_progress", "content": []}}),
            delta(2, "Hello"),
        ]);
        socket.write_all(body.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        socket.write_all(sse(&[delta(3, " there!")]).as_bytes()).await.unwrap();
        tokio::time::sleep(TAIL).await;
        let body = sse(&[
            json!({"type": "response.output_item.done", "sequence_number": 4, "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": "Hello there!", "annotations": []}]}}),
            json!({"type": "response.completed", "sequence_number": 5, "response": response("completed")}),
        ]);
        socket.write_all(body.as_bytes()).await.unwrap();
    });
    let mut deltas = Vec::new();
    let turn = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |d| deltas.push(d)).await.unwrap();
    served.await.unwrap();
    assert_eq!(deltas, [Delta::Text("Hello".into()), Delta::Text(" there!".into())]);
    let ReplyTime::Streamed(time) = turn.time else { panic!("{:?}", turn.time) };
    assert!(time >= ReplyTime::MIN_SAMPLE && time < TAIL, "{time:?}");
}

#[tokio::test]
async fn openrouter_uses_chat_completions() {
    let chunk = |delta: Value, finish: Value| format!("data: {}\n\n", json!({"id": "c1", "object": "chat.completion.chunk", "created": 1,
        "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}));
    let body = chunk(json!({"role": "assistant", "content": "Yo"}), Value::Null) + &chunk(json!({}), json!("stop")) + "data: [DONE]\n\n";
    let (url, served) = serve_once("200 OK", body.clone()).await;
    let mut deltas = Vec::new();
    client("openrouter", "z-ai/glm-5.3-flash", url).stream(request(vec![Message::user("hi")]), &mut |d| deltas.push(d)).await.unwrap();
    assert_eq!(deltas, [Delta::Text("Yo".into())]);
    let (head, sent) = served.await.unwrap();
    assert!(head.starts_with("post /chat/completions "), "{head}");
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["session_id"], "session-1");
    assert!(sent.get("cache_control").is_none());

    // Claude has to be asked to cache.
    let (url, served) = serve_once("200 OK", body).await;
    client("openrouter", "anthropic/claude-sonnet-4.5", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap();
    assert_eq!(served.await.unwrap().1["cache_control"], json!({"type": "ephemeral"}));
}

#[tokio::test]
async fn a_service_tier_reaches_the_request() {
    let text = json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "Hello", "annotations": []}]});
    let response = |status: &str, output: Value| json!({"id": "resp_1", "object": "response", "created_at": 1,
        "model": "m", "status": status, "output": output,
        "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}});
    let body = sse(&[
        json!({"type": "response.created", "sequence_number": 0, "response": response("in_progress", json!([]))}),
        json!({"type": "response.output_item.done", "sequence_number": 1, "output_index": 0, "item": text}),
        json!({"type": "response.completed", "sequence_number": 2, "response": response("completed", json!([]))}),
    ]);
    let (url, served) = serve_once("200 OK", body).await;
    let mut model = Config::built_in().model("gateway/someone/new-model").unwrap();
    model.vendor = "openai".into();
    model.base_url = Some(url);
    model.api_key_command = Some("echo key".into());
    model.limits.max_output_tokens = Some(5000);
    model.limits.service_tier = Some(ServiceTier::Flex);
    configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap();
    assert_eq!(served.await.unwrap().1["service_tier"], "flex");
}

#[tokio::test]
async fn a_server_error_can_be_retried_and_a_bad_key_cannot() {
    for (status, retry) in [("503 Service Unavailable", Retry::Soon), ("429 Too Many Requests", Retry::Busy), ("401 Unauthorized", Retry::Never)] {
        let (url, _served) = serve_once(status, "{\"error\":{\"message\":\"no\"}}".into()).await;
        let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
        assert_eq!((error.retry, error.quick), (retry, status.starts_with('5')), "{status}: {error}");
        assert!(!error.overflow);
    }
}

#[tokio::test]
async fn no_connection_is_told_from_a_broken_one() {
    // Nobody listens there, and it is kept, as another test could get the port otherwise.
    let taken = tokio::net::TcpSocket::new_v4().unwrap();
    taken.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", taken.local_addr().unwrap());
    let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
    assert_eq!((error.retry, error.quick), (Retry::Online, true), "{error}");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { drop(listener.accept().await) });
    let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
    assert_eq!((error.retry, error.quick), (Retry::Soon, true), "{error}");
}

#[tokio::test]
async fn a_provider_can_say_how_long_to_wait() {
    let soon = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 7200;
    let limit = |more: Value| {
        let mut error = json!({"type": "usage_limit_reached", "message": "The usage limit has been reached"});
        error.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({"error": error}).to_string()
    };
    for (status, body, retry, wait) in [
        ("429 Too Many Requests\r\nretry-after: 45", "{\"error\":{\"message\":\"no\"}}".to_owned(), Retry::Busy, Some(45)),
        // A plan that is used up.
        ("429 Too Many Requests", limit(json!({"resets_at": soon})), Retry::Never, Some(7200)),
        // A `resets_at` no `SystemTime` can hold: no wait, and still never retried.
        ("429 Too Many Requests", limit(json!({"resets_at": u64::MAX})), Retry::Never, Some(0)),
        ("429 Too Many Requests", limit(json!({})), Retry::Never, None),
        ("429 Too Many Requests", json!({"type": "error", "error": {"type": "GoUsageLimitError", "message": "Go usage limit exceeded"}}).to_string(), Retry::Never, None),
        // A gateway that says nothing of use.
        ("429 Too Many Requests", json!({"errors": [{"status": "429", "title": "Too Many Requests"}]}).to_string(), Retry::Busy, None),
    ] {
        let (url, _served) = serve_once(status, body).await;
        let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
        assert_eq!(error.retry, retry, "{error}");
        assert_eq!(error.wait.map(|wait| wait.as_secs().div_ceil(15) * 15), wait, "{error}");
    }
}

#[tokio::test]
async fn a_request_that_is_too_long_is_recognized() {
    let body = json!({"error": {"code": "context_length_exceeded", "type": "invalid_request_error",
        "message": "Your input exceeds the context window of this model."}});
    let (url, _served) = serve_once("400 Bad Request", body.to_string()).await;
    let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
    assert!(error.overflow && error.retry == Retry::Never, "{error}");
}

/// Whichever API and format it is, also through a gateway: what comes after the
/// conversation is not cached.
#[tokio::test]
async fn the_system_prompt_comes_before_the_conversation() {
    use provider::Protocol::{Anthropic, OpenAi};
    for (vendor, model, format, path, role) in [
        ("chatgpt", "gpt-6.2-sol", None, "/responses", "developer"),
        ("openai", "gpt-6.2-sol", None, "/responses", "system"),
        ("openai", "someone/new-model", Some(OpenAi), "/responses", "system"),
        ("openrouter", "openai/gpt-6.2-sol", None, "/chat/completions", "system"),
        ("anthropic", "claude-sonnet-4-5", Some(Anthropic), "/v1/messages", ""),
    ] {
        let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
        let mut config = Config::built_in().model(&format!("gateway/{model}")).unwrap();
        config.vendor = vendor.into();
        config.format = format;
        config.base_url = Some(url);
        config.api_key_command = Some("echo key".into());
        let error = configured(&config).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
        assert!(error.message.contains("401"), "{vendor}/{model}: {error}");
        let (head, sent) = served.await.unwrap();
        let what = format!("{vendor}/{model} {format:?}: {head}\n{sent}");
        assert!(head.starts_with(&format!("post {path} ")), "{what}");
        assert!(sent.get("instructions").is_none(), "{what}");
        if role.is_empty() {
            // Claude has a field for it, which comes first, and caches when asked.
            assert!(sent["system"].to_string().contains("be brief"), "{what}");
            assert!(sent.to_string().contains("cache_control"), "{what}");
            continue;
        }
        let items = sent.get("input").or(sent.get("messages")).unwrap();
        assert_eq!(items[0]["role"], role, "{what}");
        assert!(items[0].to_string().contains("be brief"), "{what}");
        assert_eq!(items[1]["role"], "user", "{what}");
    }
}

/// Claude's API refuses a request that does not say how long the reply may be.
#[tokio::test]
async fn an_unlisted_claude_needs_a_limit_in_the_config() {
    for (vendor, model, set, field, sent_as) in [
        ("anthropic", "someone/new-claude", Some(5000), "max_tokens", json!(5000)),
        ("anthropic", "claude-sonnet-4-5", None, "max_tokens", json!(64_000)),
        ("openai", "someone/new-model", None, "max_output_tokens", Value::Null),
        ("openai", "someone/new-model", Some(5000), "max_output_tokens", json!(5000)),
    ] {
        let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
        let mut config = Config::built_in().model(&format!("gateway/{model}")).unwrap();
        config.vendor = vendor.into();
        config.base_url = Some(url);
        config.api_key_command = Some("echo key".into());
        config.limits.max_output_tokens = set;
        let error = configured(&config).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
        assert!(error.message.contains("401"), "{model}: {error}");
        let sent = served.await.unwrap().1;
        assert_eq!(sent[field], sent_as, "{model}: {sent}");
    }
    let mut config = Config::built_in().model("gateway/someone/new-claude").unwrap();
    config.vendor = "anthropic".into();
    config.api_key_command = Some("echo key".into());
    let info = ModelInfo::load(&config.vendor, &config.model);
    let error = RigClient::from_config(&config, info).err().unwrap().to_string();
    assert!(error.contains(r#"`providers["gateway"] = {models = {["someone/new-claude"] = {max_output_tokens = ...}}}`"#), "{error}");
}

/// What a client sends must not depend on where its facts come from.
#[tokio::test]
async fn passing_the_facts_along_sends_the_same_as_the_full_catalog() {
    for (vendor, model) in [
        ("chatgpt", "gpt-6.2-sol"),
        ("openrouter", "z-ai/glm-5.3-flash"),
        ("openrouter", "~anthropic/claude-sonnet-latest"),
        ("openrouter", "deepseek/deepseek-v4.1-flash-1017"),
        ("openrouter", "x-ai/grok-4.7"),
        // Not in the catalog.
        ("openrouter", "someone/new-model"),
        ("chatgpt", "gpt-99"),
    ] {
        for effort in [Effort::Low, Effort::High] {
            let mut bodies = Vec::new();
            for passed in [true, false] {
                let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
                let mut client = client(vendor, model, url);
                if !passed {
                    client = client.with_info(None);
                }
                let mut request = request(vec![Message::user("hi")]);
                request.effort = effort;
                let error = client.stream(request, &mut |_| {}).await.unwrap_err();
                assert!(!served.is_finished() || error.message.contains("401"), "{model}: {error}");
                bodies.push(served.await.unwrap().1);
            }
            assert_eq!(bodies[0], bodies[1], "{vendor}/{model}");
        }
    }
}

fn configured(config: &ModelConfig) -> RigClient {
    let info = ModelInfo::load(&config.vendor, &config.model);
    RigClient::from_config(config, info).unwrap()
}

#[test]
fn the_limits_come_from_the_config_then_the_catalog() {
    let config = Config::built_in();
    let limits = |name: &str| {
        let client = configured(&config.model(name).unwrap());
        (client.context_window().unwrap(), client.compact_at().unwrap())
    };
    assert_eq!(limits("codex/gpt-6.2-sol"), (500_000, 483_616));
    assert_eq!(limits("codex/gpt-6.2-astra"), (272_000, 255_616));
    assert_eq!(limits("codex/gpt-99"), (1_000_000, 983_616));
    let mut model = config.model("codex/gpt-6.2-sol").unwrap();
    model.limits.compact_at = Some(100_000);
    assert_eq!(configured(&model).compact_at(), Some(100_000));
    // Never past the point where the window is full.
    model.limits.compact_at = Some(900_000);
    assert_eq!(configured(&model).compact_at(), Some(483_616));
}

#[tokio::test]
async fn the_config_can_add_to_a_request() {
    let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
    let mut model = Config::built_in().model("local/someone/new-model").unwrap();
    model.vendor = "openrouter".into();
    model.base_url = Some(url);
    model.api_key_env = "PATH".into(); // Any variable that is set.
    model.limits.reasoning = Some(false);
    model.limits.request = json!({"provider": {"only": ["modal"]}}).as_object().cloned();
    configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
    let (head, sent) = served.await.unwrap();
    assert!(head.starts_with("post /chat/completions "), "{head}");
    assert_eq!(sent["model"], "someone/new-model");
    assert_eq!(sent["provider"], json!({"only": ["modal"]}));
    assert!(sent.get("reasoning").is_none() && sent.get("reasoning_effort").is_none(), "{sent}");
}

#[tokio::test]
async fn a_gateway_can_get_the_session_in_a_header() {
    for vendor in ["openai", "openrouter", "anthropic"] {
        for header in [None, Some("X-Session-Id")] {
            let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
            let mut model = Config::built_in().model("gateway/someone/new-model").unwrap();
            model.vendor = vendor.into();
            model.base_url = Some(url);
            model.api_key_command = Some("echo key".into());
            model.limits.max_output_tokens = Some(5000);
            model.session_header = header.map(str::to_owned);
            configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
            let head = served.await.unwrap().0;
            assert_eq!(head.contains("x-session-id: session-1"), header.is_some(), "{vendor}: {head}");
        }
    }
}

#[tokio::test]
async fn a_gateway_gets_the_headers_set_for_it() {
    for vendor in ["openai", "openrouter", "anthropic", "gcp.gemini"] {
        let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
        let mut model = Config::built_in().model("gateway/someone/new-model").unwrap();
        model.vendor = vendor.into();
        model.base_url = Some(url);
        model.api_key_command = Some("echo key".into());
        model.limits.max_output_tokens = Some(5000);
        // The last one is in place of rig's own.
        let headers = [("X-Team", "platform"), ("X-Token", "abc"), ("Content-Type", "application/json; v=2")];
        model.headers = headers.map(|(name, value)| (name.into(), value.into())).into();
        configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
        let head = served.await.unwrap().0;
        assert!(head.contains("x-team: platform") && head.contains("x-token: abc"), "{vendor}: {head}");
        let types: Vec<_> = head.lines().filter(|line| line.starts_with("content-type:")).collect();
        assert_eq!(types, ["content-type: application/json; v=2"], "{vendor}");
    }
}

#[tokio::test]
async fn a_gateway_can_get_the_key_as_a_bearer_token() {
    for (vendor, own) in [("openai", "authorization"), ("anthropic", "x-api-key"), ("gcp.gemini", "x-goog-api-key")] {
        for bearer in [false, true] {
            let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
            let mut model = Config::built_in().model("gateway/someone/new-model").unwrap();
            model.vendor = vendor.into();
            model.base_url = Some(url);
            model.api_key_command = Some("echo key".into());
            model.limits.max_output_tokens = Some(5000);
            model.bearer = bearer;
            configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
            let head = served.await.unwrap().0;
            let is_bearer = bearer || own == "authorization";
            assert_eq!(head.contains("authorization: bearer key"), is_bearer, "{vendor}: {head}");
            assert_eq!(head.contains(&format!("{own}: key")), !is_bearer, "{vendor}: {head}");
        }
    }
}

/// Answers 401 to all keys but `good`, and returns the keys it got.
async fn serve_key(good: &'static str, body: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let keys = Arc::new(Mutex::new(Vec::new()));
    let seen = keys.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (head, _) = read_request(&mut socket).await;
            let key = head.lines().find_map(|line| line.strip_prefix("authorization: bearer ")).unwrap().to_owned();
            let (status, body) = if key == good { ("200 OK", &*body) } else { ("401 Unauthorized", "{}") };
            seen.lock().unwrap().push(key);
            respond(&mut socket, status, body).await;
        }
    });
    (url, keys)
}

/// A command that prints `key-1`, then `key-2` and so on.
fn counting(dir: &tempfile::TempDir) -> String {
    let file = dir.path().join("count");
    format!("echo x >> '{0}'; echo key-$(($(wc -l < '{0}')))", file.display())
}

#[tokio::test]
async fn a_key_that_expired_is_asked_for_again() {
    let text = json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "Hello", "annotations": []}]});
    let body = sse(&[
        json!({"type": "response.output_item.done", "output_index": 0, "sequence_number": 0, "item": text}),
        json!({"type": "response.completed", "sequence_number": 1, "response": {
            "id": "resp_1", "object": "response", "created_at": 0, "status": "completed", "model": "gpt-6.2-sol", "output": [text],
            "tools": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2,
                "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}}}),
    ]);
    let mut model = Config::built_in().model("gateway/gpt-6.2-sol").unwrap();
    model.vendor = "openai".into();
    let ask = || request(vec![Message::user("hi")]);

    let temp = tempfile::tempdir().unwrap();
    let (url, keys) = serve_key("key-2", body.clone()).await;
    model.base_url = Some(url);
    model.api_key_command = Some(counting(&temp));
    let client = configured(&model);
    client.stream(ask(), &mut |_| {}).await.unwrap();
    // The new one is kept.
    client.stream(ask(), &mut |_| {}).await.unwrap();
    assert_eq!(*keys.lock().unwrap(), ["key-1", "key-2", "key-2"]);

    // Once for each request, and not when there is no other key.
    let temp = tempfile::tempdir().unwrap();
    for (command, tried) in [(counting(&temp), 2), ("echo key-1".into(), 1)] {
        let (url, keys) = serve_key("none", body.clone()).await;
        model.base_url = Some(url);
        model.api_key_command = Some(command);
        let error = configured(&model).stream(ask(), &mut |_| {}).await.unwrap_err();
        assert!(error.message.contains("401") && error.retry == Retry::Never, "{error}");
        assert_eq!(keys.lock().unwrap().len(), tried);
    }
}

#[tokio::test]
async fn a_decision_model_asks_again_for_a_key_that_expired() {
    let temp = tempfile::tempdir().unwrap();
    let (url, keys) = serve_key("key-2", json!({"answers": {"fine": {"noul": 0.9}}}).to_string()).await;
    let mut model = Config::built_in().model("openrouter/typesafe/jev-1.16").unwrap();
    model.decisions.as_mut().unwrap().url = url;
    model.api_key_env = "ODLA_TEST_UNSET".into();
    model.api_key_command = Some(counting(&temp));
    let model = DecisionModel::new(model, Host::new(|_| None)).unwrap();
    let questions = serde_json::from_value(json!({"fine": "Is it fine?"})).unwrap();
    for _ in 0..2 {
        model.ask(&json!("text"), &questions).await.unwrap();
    }
    assert_eq!(*keys.lock().unwrap(), ["key-1", "key-2", "key-2"]);
}

#[tokio::test]
async fn a_decision_model_gets_the_headers_of_its_provider() {
    let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
    let mut model = Config::built_in().model("openrouter/typesafe/jev-1.16").unwrap();
    model.decisions.as_mut().unwrap().url = url;
    model.api_key_command = Some("echo key".into());
    model.headers = [("X-Team".into(), "platform".into())].into();
    let questions = serde_json::from_value(json!({"fine": "Is it fine?"})).unwrap();
    DecisionModel::new(model, Host::new(|_| None)).unwrap().ask(&json!("text"), &questions).await.unwrap_err();
    let head = served.await.unwrap().0;
    assert!(head.contains("x-team: platform"), "{head}");
}

#[tokio::test]
async fn a_decision_model_is_shown_an_image_file() {
    let (url, served) = serve_once("200 OK", json!({"answers": {"fine": {"noul": 0.9}}}).to_string()).await;
    let mut model = Config::built_in().model("openrouter/typesafe/jev-1.16").unwrap();
    model.decisions.as_mut().unwrap().url = url;
    model.api_key_command = Some("echo key".into());
    // A PNG header and IHDR for a 1x1 image is all `keep` needs to leave it as it is.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.png");
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 13]);
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&1u32.to_be_bytes());
    bytes.extend_from_slice(&1u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
    std::fs::write(&path, &bytes).unwrap();
    let questions = serde_json::from_value(json!({"fine": "Is it fine?"})).unwrap();
    let state = json!({"note": "a screen", "shot": {"type": "image_url", "image_url": {"url": path.display().to_string()}}});
    DecisionModel::new(model, Host::new(|_| None)).unwrap().ask(&state, &questions).await.unwrap();
    let sent = served.await.unwrap().1;
    assert_eq!(sent["state"], json!({"note": "a screen", "shot": "image1"}), "{sent}");
    assert_eq!(sent["assets"]["image1"]["format"], "png");
    assert!(sent["assets"]["image1"]["data_base64"].as_str().unwrap().starts_with("iVBOR"), "{sent}");
}

#[test]
fn a_header_that_cannot_be_sent_is_named_without_its_value() {
    for (name, value) in [("X-Token", "secret\n"), ("X Token", "secret")] {
        let mut model = Config::built_in().model("gateway/someone/new-model").unwrap();
        model.vendor = "openai".into();
        model.api_key_command = Some("echo key".into());
        model.headers = [(name.into(), value.into())].into();
        let error = format!("{:#}", RigClient::from_config(&model, None).err().unwrap());
        assert!(error.contains(name) && !error.contains("secret"), "{error}");
    }
}

#[tokio::test]
async fn verbosity_is_sent_only_when_set() {
    for (name, field, verbosity, value) in
        [("codex/gpt-6.2-sol", "/text/verbosity", Verbosity::Low, "low"), ("openrouter/openai/gpt-6.2-sol", "/verbosity", Verbosity::High, "high")]
    {
        for (set, expected) in [(Some(verbosity), Some(json!(value))), (None, None)] {
            let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
            let mut model = Config::built_in().model(name).unwrap();
            assert_eq!(model.limits.verbosity, None);
            model.limits.verbosity = set;
            model.base_url = Some(url);
            // `codex` would use the login of whoever runs this.
            model.provider = "test".into();
            model.api_key_command = Some("echo key".into());
            configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
            let sent = served.await.unwrap().1;
            assert_eq!(sent.pointer(field), expected.as_ref(), "{name}: {sent}");
        }
    }
    let mut claude = Config::built_in().model("anthropic/claude-sonnet-4-5").unwrap();
    claude.limits.verbosity = Some(Verbosity::Low);
    claude.api_key_command = Some("echo key".into());
    let error = configured(&claude).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
    assert!(error.message.contains("verbosity"), "{error}");
}

#[tokio::test]
async fn an_effort_is_one_that_the_model_takes() {
    let info = |vendor: &str, model: &str| ModelInfo::load(vendor, model);
    let config = Config::built_in();
    let efforts = |name: &str| {
        let model = config.model(name).unwrap();
        Effort::list(&provider::efforts(&model, info(&model.vendor, &model.model).as_ref()))
    };
    assert_eq!(efforts("codex/gpt-6.2-sol"), "low, medium, high, xhigh or max");
    assert_eq!(efforts("codex/gpt-6-luna"), "off, low, medium, high, xhigh or max");
    // From models.lua, then for a model that nothing is known about.
    assert_eq!(efforts("codex/gpt-6.3-astra"), "low, medium, high, xhigh or max");
    assert_eq!(efforts("openrouter/someone/new-model"), "low, medium or high");

    for (model, asked, sent) in [
        ("gpt-6.2-sol", Effort::Max, "max"),
        ("gpt-6.2-sol", Effort::Off, "low"),
        ("gpt-6-luna", Effort::Off, "none"),
        ("gpt-6-luna", Effort::Minimal, "low"),
        ("gpt-99", Effort::Max, "high"),
    ] {
        let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
        let mut request = request(vec![Message::user("hi")]);
        request.effort = asked;
        client("chatgpt", model, url).stream(request, &mut |_| {}).await.unwrap_err();
        assert_eq!(served.await.unwrap().1["reasoning"]["effort"], sent, "{model} {asked:?}");
    }
}

#[tokio::test]
async fn the_config_can_say_which_efforts_there_are() {
    let mut model = Config::built_in().model("codex/gpt-6.3-astra").unwrap();
    model.provider = "test".into();
    model.api_key_command = Some("echo key".into());
    model.limits.efforts = Some(vec![Effort::Max, Effort::Off]);
    for (asked, sent) in [(Effort::Off, "none"), (Effort::Low, "max")] {
        let (url, served) = serve_once("401 Unauthorized", "{}".into()).await;
        model.base_url = Some(url);
        let mut request = request(vec![Message::user("hi")]);
        request.effort = asked;
        configured(&model).stream(request, &mut |_| {}).await.unwrap_err();
        assert_eq!(served.await.unwrap().1["reasoning"]["effort"], sent);
    }
}

/// A reply in the Responses format, with `output` and what it took.
fn completed(output: Value, usage: Value) -> String {
    let items = output.as_array().unwrap().iter().enumerate();
    let mut events: Vec<Value> = items.map(|(at, item)| json!({"type": "response.output_item.done", "output_index": at, "sequence_number": at, "item": item})).collect();
    events.push(json!({"type": "response.completed", "sequence_number": events.len(), "response": {
        "id": "resp_1", "object": "response", "created_at": 0, "status": "completed", "model": "gpt-6.2-sol", "output": output,
        "tools": [], "usage": usage}}));
    sse(&events)
}

fn hello() -> Value {
    json!([{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "Hello", "annotations": []}]}])
}

/// A million tokens of each kind: read from the cache, other input, and output.
fn a_million_each() -> Value {
    json!({"input_tokens": 2_000_000, "output_tokens": 1_000_000, "total_tokens": 3_000_000,
        "input_tokens_details": {"cached_tokens": 1_000_000}, "output_tokens_details": {"reasoning_tokens": 0}})
}

#[tokio::test]
async fn a_chatgpt_plan_has_the_prices_of_the_api() {
    let mut costs = Vec::new();
    for vendor in ["openai", "chatgpt"] {
        for model in ["gpt-6.2-sol", "gpt-6-luna"] {
            let (url, _served) = serve_once("200 OK", completed(hello(), a_million_each())).await;
            let turn = client(vendor, model, url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap();
            costs.push(turn.usage.cost);
        }
    }
    assert!(costs[0].is_some_and(|cost| cost.total > 0.0 && cost.is_complete()));
    assert_eq!(costs[..2], costs[2..]);
}

/// What a reply costs with `price` set, when the provider says it was `reported`.
async fn cost_at(price: Option<Price>, reported: Option<f64>) -> Option<f64> {
    let chunk = json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "new",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Yo"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 2_000_000, "completion_tokens": 1_000_000, "total_tokens": 3_000_000,
            "prompt_tokens_details": {"cached_tokens": 1_000_000}, "cost": reported}});
    let (url, _served) = serve_once("200 OK", format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
    let mut model = Config::built_in().model("gateway/someone/new").unwrap();
    model.vendor = "openrouter".into();
    model.base_url = Some(url);
    model.api_key_command = Some("echo key".into());
    model.limits.price = price;
    let turn = configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap();
    turn.usage.cost.map(|cost| cost.total)
}

const PRICE: Price = Price { input: 1.0, output: 8.0, cache_read: 0.25, cache_write: 2.0 };

#[tokio::test]
async fn a_price_can_be_set_for_a_model_that_is_not_listed() {
    assert_eq!(cost_at(None, None).await, None);
    assert_eq!(cost_at(Some(PRICE), None).await, Some(9.25));
    assert_eq!(cost_at(Some(PRICE), Some(0.5)).await, Some(0.5));
}

#[tokio::test]
async fn a_price_that_is_set_goes_before_the_catalogs() {
    for vendor in ["openai", "chatgpt"] {
        let (url, _served) = serve_once("200 OK", completed(hello(), a_million_each())).await;
        let mut model = Config::built_in().model("gateway/gpt-6.2-sol").unwrap();
        model.vendor = vendor.into();
        model.base_url = Some(url);
        model.api_key_command = Some("echo key".into());
        model.limits.price = Some(PRICE);
        let turn = configured(&model).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap();
        assert_eq!(turn.usage.cost.map(|cost| cost.total), Some(9.25), "{vendor}");
    }
}

#[tokio::test]
async fn an_empty_reply_says_what_it_took() {
    let (url, _served) = serve_once("200 OK", completed(json!([]), a_million_each())).await;
    let error = client("chatgpt", "gpt-6.2-sol", url).stream(request(vec![Message::user("hi")]), &mut |_| {}).await.unwrap_err();
    assert!(error.retry == Retry::Soon && error.message.contains("empty reply"), "{error:?}");
    let usage = error.usage.unwrap();
    assert!(usage.output_tokens == Some(1_000_000) && usage.cost.is_some_and(|cost| cost.total > 0.0), "{usage:?}");
}
