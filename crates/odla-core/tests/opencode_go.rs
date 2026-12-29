//! Requests sent to a fake OpenCode Go endpoint, without an account or quota.

use std::time::Duration;

use odla_core::config::{Config, Price};
use odla_core::model::{Effort, ModelClient, Request};
use odla_core::provider::{ModelInfo, RigClient, efforts};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn go_sends_each_models_effort_on_its_own_endpoint() {
    use Effort::*;

    let config = Config::built_in();
    // The list prices of https://opencode.ai/inference/go/v1/models, with no
    // cache-write price listed, so that repeats `input`.
    for (name, price) in [
        ("glm-5.3-flash", Price { input: 0.15, output: 0.5, cache_read: 0.03, cache_write: 0.15 }),
        ("deepseek-v4.1-flash", Price { input: 0.15, output: 0.6, cache_read: 0.003, cache_write: 0.15 }),
        ("muse-ember-1.1", Price { input: 0.07, output: 0.35, cache_read: 0.002, cache_write: 0.07 }),
    ] {
        assert_eq!(config.model(&format!("opencode-go/{name}")).unwrap().limits.price, Some(price), "{name}");
    }
    let chat = &[Low, High, Max][..];
    let responses = &[Minimal, Low, Medium, High, XHigh, Max][..];
    for (model, levels, effort, override_effort, path, cap, field, value) in [
        ("glm-5.3-flash", chat, Medium, false, "chat/completions", 131_072, "reasoning_effort", json!("high")),
        ("deepseek-v4.1-flash", chat, Max, false, "chat/completions", 384_000, "reasoning_effort", json!("max")),
        ("muse-ember-1.1", responses, XHigh, false, "responses", 270_000, "reasoning", json!({"effort": "xhigh"})),
        ("muse-ember-1.1", responses, Max, false, "responses", 270_000, "reasoning", json!({"effort": "max"})),
        ("muse-ember-1.1", responses, Max, true, "responses", 270_000, "reasoning", json!({"effort": "low"})),
    ] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut model = config.model(&format!("opencode-go/{model}")).unwrap();
        assert_eq!(model.api_key_env, "OPENCODE_API_KEY");
        let info = ModelInfo::load(&model.vendor, &model.model);
        assert_eq!(efforts(&model, info.as_ref()), levels);
        model.provider = "opencode-go-test".into();
        model.api_key_env = "ODLA_TEST_UNUSED_KEY".into();
        model.api_key_command = Some("echo test-key".into());
        model.base_url = Some(format!("http://{}", server.local_addr().unwrap()));
        if override_effort {
            model.limits.request.as_mut().unwrap().insert(field.into(), value.clone());
        }
        let client = RigClient::from_config(&model, info).unwrap();
        let request = Request { system: "s".into(), messages: Vec::new(), tools: Vec::new(), effort, session_id: "session-1".into() };
        let mut on_delta = |_| {};
        let (result, (headers, body)) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                async { Ok(client.stream(request, &mut on_delta).await) },
                capture(server),
            )
        }).await.expect("request did not reach the mock server").unwrap();
        assert!(result.unwrap_err().message.contains("mock OpenCode Go"));
        assert!(headers.starts_with(&format!("POST /openai/v1/{path} HTTP/1.1\r\n")), "{headers}");
        assert!(headers.contains("\r\nx-opencode-session: session-1\r\n"), "{headers}");
        assert!(headers.contains("\r\nauthorization: Bearer test-key\r\n"), "{headers}");
        assert_eq!(body["model"], model.model);
        assert_eq!(body[field], value);
        if path == "responses" {
            assert_eq!(body["max_output_tokens"], cap);
            assert_eq!(body["store"], false);
            assert!(body.get("reasoning_effort").is_none());
        } else {
            assert_eq!(body["max_tokens"], cap);
            assert!(body.get("reasoning").is_none());
        }
    }
}

async fn capture(server: TcpListener) -> std::io::Result<(String, Value)> {
    let (mut socket, _) = server.accept().await?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = socket.read(&mut buffer).await?;
        assert_ne!(n, 0, "client closed before sending JSON");
        bytes.extend_from_slice(&buffer[..n]);
        if let Some((headers, body)) = std::str::from_utf8(&bytes).ok().and_then(|text| text.split_once("\r\n\r\n"))
            && let Ok(body) = serde_json::from_str(body)
        {
            let response = r#"{"error":{"message":"mock OpenCode Go"}}"#;
            socket.write_all(format!("HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).as_bytes()).await?;
            return Ok((format!("{headers}\r\n"), body));
        }
    }
}
