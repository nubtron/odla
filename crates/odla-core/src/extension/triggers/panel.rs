//! What the user sees of a trigger: a view that Lua makes after each look, in the
//! same Lua as a `run_parallel` script, with the same tools.

use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::Host;
use crate::tools::{ToolOutput, lua, ui::{self, Screen}};

const CODE: usize = 8 * 1024;
/// The most bytes of what is kept between looks, as JSON.
const STATE: usize = 16 * 1024;

/// Still to come, or a `watch` that goes on. One whose script ended it is [`THERE`].
pub const WAITING: &str = "waiting";
pub const THERE: &str = "there";
pub const FAILED: &str = "failed";

/// What the panel gets besides the globals of a script.
#[derive(Clone, Debug)]
pub struct Scene {
    pub name: String,
    pub phase: &'static str,
    pub why: String,
    /// What the script printed.
    pub output: String,
}

/// The panel code as a script that keeps what it returned and the `state` it left.
fn wrap(code: &str) -> String {
    format!("local __view = (function(...) {code}\nend)()\nreturn {{view = __view, state = state}}")
}

/// Whether `code` compiles, without running it: setting a trigger must not run its
/// tools, and a mistake in one phase shows in the panel when it comes.
pub fn check(code: &str) -> Result<(), String> {
    if code.trim().is_empty() || code.len() > CODE {
        return Err(format!("`panel` must be 1 to {CODE} bytes of Lua"));
    }
    lua::compile(&wrap(code)).map_err(|error| format!("`panel`: {error}"))
}

/// Run `code` as a script with the session's tools, and get the view it returns (or
/// the last one it gave to `panel()`) and the `state` it left.
pub async fn draw(host: &Host, code: &str, scene: Scene, state: Value) -> Result<(Option<Value>, Value), String> {
    let globals = json!({
        "name": scene.name,
        "phase": scene.phase,
        "why": scene.why,
        "output": scene.output,
        "now": Timestamp::now().as_second(),
        "state": state.clone(),
    });
    let tools = host.script_tools();
    let cwd = host.cwd().unwrap_or_default();
    let cancel = CancellationToken::new();
    let _cancel = CancelOnDrop(cancel.clone());
    let runtime = lua::Runtime::default();
    let drawn: Arc<Mutex<Option<Value>>> = Arc::default();
    let drawn_by_script = Arc::clone(&drawn);
    let screen = Arc::new(AsyncMutex::new(Screen::new(host.clone())));
    let running = host.clone();
    let stop = cancel.clone();
    let output = lua::run(
        json!({"code": wrap(code), "globals": globals, "capture": true}),
        &tools,
        &cwd,
        &runtime,
        &stop,
        true,
        move |calls| {
            let host = running.clone();
            let cancel = cancel.clone();
            let drawn = Arc::clone(&drawn_by_script);
            let screen = Arc::clone(&screen);
            async move {
                if calls.iter().any(|call| call.name == ui::NAME) {
                    if calls.len() != 1 {
                        return calls.iter().map(|_| ToolOutput::error("dialogs and panels cannot be used with parallel")).collect();
                    }
                    let mut call = calls.into_iter().next().expect("one call");
                    if call.arguments.get("step").and_then(Value::as_str) == Some("panel") {
                        return vec![show_panel(&drawn, &call.arguments)];
                    }
                    let output = tokio::select! {
                        biased;
                        () = cancel.cancelled() => ToolOutput::error("[Cancelled]"),
                        output = async {
                            let mut screen = screen.lock().await;
                            screen.run(call.arguments.take()).await
                        } => output,
                    };
                    return vec![output];
                }
                let calls = calls.into_iter().map(|call| {
                    let host = host.clone();
                    let cancel = cancel.clone();
                    async move {
                        host.run_tool(&call.name, call.arguments, cancel).await
                            .unwrap_or_else(|| ToolOutput::error(format!("There is no tool named `{}`", call.name)))
                    }
                });
                futures::future::join_all(calls).await
            }
        },
    )
    .await;
    if output.is_error {
        return Err(failure(&output.text));
    }
    let (view, state) = match output.data.as_deref() {
        Some(Value::Object(map)) => (map.get("view").cloned(), map.get("state").cloned()),
        _ => (None, Some(state)),
    };
    let state = match state {
        Some(state) if state.is_object() || state.is_array() => state,
        _ => return Err("`state` has to stay a table".into()),
    };
    if state.to_string().len() > STATE {
        return Err(format!("`state` can have {} KB. Drop what is old", STATE / 1024));
    }
    let view = view.or_else(|| drawn.lock().unwrap().take());
    if let Some(view) = &view {
        ui::read(view)?;
    }
    Ok((view, state))
}

/// `panel(key, view)` in a trigger's panel sets what is shown after the script ends.
fn show_panel(drawn: &Arc<Mutex<Option<Value>>>, arguments: &Value) -> ToolOutput {
    let view = arguments.get("view").cloned().filter(|view| !view.is_null());
    match view {
        Some(view) => {
            if let Err(why) = ui::read(&view) {
                return ToolOutput::error(why);
            }
            *drawn.lock().unwrap() = Some(view);
        }
        None => *drawn.lock().unwrap() = None,
    }
    ToolOutput::ok("")
}

/// What a failed script said, without the brackets `lua::run` puts around it and what
/// it printed before.
fn failure(text: &str) -> String {
    let text = text.trim_end();
    let start = text.rfind("\n[").map(|at| at + 1).or_else(|| text.starts_with('[').then_some(0));
    match start {
        Some(start) => {
            let bracketed = &text[start..];
            bracketed.strip_prefix('[').and_then(|line| line.strip_suffix(']')).unwrap_or(bracketed).to_owned()
        }
        None => text.lines().last().unwrap_or_default().trim().to_owned(),
    }
}

/// Stops what the panel runs if the future goes away, as when the trigger is deleted.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// How it ended, for a trigger without a snippet. That it is there is good news only
/// where its script would have told a failure.
pub fn ending(scene: &Scene, can_fail: bool) -> Value {
    let (banner, title) = match scene.phase {
        FAILED => ("bad", format!("{}: {}", scene.name, scene.why)),
        _ => (if can_fail { "good" } else { "accent" }, format!("{}: {}", scene.name, if scene.why.is_empty() { "it is there" } else { &scene.why })),
    };
    let lines: Vec<&str> = scene.output.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    json!({"banner": banner, "title": title, "text": lines[lines.len().saturating_sub(3)..].join("\n")})
}
