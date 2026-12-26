//! What is sent of an image. By itself, as it needs its own `ODLE_HOME`.

use std::io::{Read, Write};
use std::sync::Arc;

use serde_json::Value;
use odle_core::config::Config;
use odle_core::message::{Message, UserContent};
use odle_core::model::{Effort, ModelClient, Request};
use odle_core::provider::{ModelInfo, RigClient};

fn serve_once() -> (String, std::thread::JoinHandle<Value>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0; 4096];
            let read = socket.read(&mut buffer).unwrap();
            bytes.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&bytes);
            if let Some((_, body)) = text.split_once("\r\n\r\n")
                && let Ok(body) = serde_json::from_str(body)
            {
                socket.write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").unwrap();
                return body;
            }
        }
    });
    (url, thread)
}

#[test]
fn an_image_is_read_when_it_is_sent() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this process, before it starts any thread.
    unsafe { std::env::set_var("ODLE_HOME", home.path()) };
    std::fs::create_dir(home.path().join("images")).unwrap();
    std::fs::write(home.path().join("images/a.png"), b"\x89PNG").unwrap();
    let image = |name: &str| UserContent::image_url(format!("odle:{name}"), None, None);
    let message = Arc::new(Message::User { content: vec![image("a.png"), image("gone.png")] });

    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (name, sees) in [("codex/gpt-6.2-sol", None), ("codex/gpt-6.3-astra", None), ("openrouter/z-ai/glm-5.3-flash", None), ("codex/gpt-6.2-sol", Some(false))] {
        let (url, served) = serve_once();
        let mut model = Config::built_in().model(name).unwrap();
        let info = ModelInfo::load(&model.vendor, &model.model);
        // With a key instead of a login.
        model.provider = "test".into();
        model.api_key_command = Some("echo key".into());
        model.base_url = Some(url);
        model.limits.images = sees;
        let request = Request {
            system: "s".into(),
            messages: vec![Arc::clone(&message)],
            tools: Vec::new(),
            effort: Effort::High,
            session_id: "s".into(),
        };
        let client = RigClient::from_config(&model, info).unwrap();
        runtime.block_on(client.stream(request, &mut |_| {})).unwrap_err();
        let sent = served.join().unwrap().to_string();
        assert_eq!(sent.contains("data:image/png;base64,iVBORw=="), sees != Some(false), "{sent}");
        assert_eq!(sent.contains("its file is gone"), sees != Some(false), "{sent}");
        assert_eq!(sent.matches("does not see images").count(), if sees == Some(false) { 2 } else { 0 });
        assert!(!sent.contains("odle:"));
    }
}
