//! What the user sees of a trigger: a view that a snippet of Lua makes after each look.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use mlua::LuaSerdeExt;
use mlua::StdLib;
use mlua::chunk::ChunkMode;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::filter::vm;
use crate::tools::{lua, ui};

const CODE: usize = 8 * 1024;
/// The most bytes of what is kept between looks, and of a view, as JSON.
const STATE: usize = 16 * 1024;
const VIEW: usize = 32 * 1024;
/// Text patterns can take long without an instruction that counts.
const TIME: Duration = Duration::from_secs(2);

/// Still to come, or a `watch` that goes on. One whose script ended it is [`THERE`].
pub const WAITING: &str = "waiting";
pub const THERE: &str = "there";
pub const FAILED: &str = "failed";

/// What the snippet gets.
#[derive(Clone, Debug)]
pub struct Scene {
    pub name: String,
    pub phase: &'static str,
    pub why: String,
    /// What the script printed.
    pub output: String,
}

/// Run `code`: the view it returned as [`ui::read`] takes it, if any, and `state` after it.
pub async fn draw(code: &str, scene: Scene, state: Value) -> Result<(Option<Value>, Value)> {
    let code = code.to_owned();
    timeout(TIME, tokio::task::spawn_blocking(move || evaluate(&code, scene, state))).await.context("it took too long")??
}

/// Whether `code` can show each phase, as a mistake in the last one would come out
/// only when it counts.
pub async fn check(code: &str, name: &str, output: &str) -> Result<()> {
    ensure!(!code.trim().is_empty() && code.len() <= CODE, "`panel` must be 1 to {CODE} bytes of Lua");
    let mut state = json!({});
    for phase in [WAITING, THERE, FAILED] {
        let why = if phase == FAILED { "a trial".into() } else { String::new() };
        let scene = Scene { name: name.into(), phase, why, output: output.into() };
        (_, state) = draw(code, scene, state).await
            .with_context(|| format!("`panel` was tried with what is printed now and `phase` as `{phase}`"))?;
    }
    Ok(())
}

fn evaluate(code: &str, scene: Scene, state: Value) -> Result<(Option<Value>, Value)> {
    let error = |error: mlua::Error| anyhow::anyhow!("{}", lua::message(&error));
    let lua = vm().map_err(error)?;
    let run = || -> mlua::Result<(Value, Value)> {
        lua.load_std_libs(StdLib::STRING)?;
        let globals = lua.globals();
        globals.set("name", scene.name)?;
        globals.set("phase", scene.phase)?;
        globals.set("why", scene.why)?;
        globals.set("output", scene.output)?;
        globals.set("now", Timestamp::now().as_second())?;
        globals.set("state", lua.to_value(&state)?)?;
        let view = lua.load(code).set_name("=panel").set_mode(ChunkMode::Text).call(())?;
        Ok((lua::to_json(&lua, view)?, lua::to_json(&lua, globals.get("state")?)?))
    };
    let (view, state) = run().map_err(error)?;
    ensure!(state.is_object() || state.is_array(), "`state` has to stay a table");
    ensure!(state.to_string().len() <= STATE, "`state` can have {} KB. Drop what is old", STATE / 1024);
    if view.is_null() {
        return Ok((None, state));
    }
    ensure!(view.to_string().len() <= VIEW, "a panel can have {} KB, and shows 10 rows", VIEW / 1024);
    if let Err(why) = ui::read(&view) {
        bail!(why);
    }
    Ok((Some(view), state))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(output: &str) -> Scene {
        Scene { name: "ci".into(), phase: WAITING, why: String::new(), output: output.into() }
    }

    #[test]
    fn a_snippet_makes_a_view_and_keeps_its_state() {
        let code = r#"
            state.seen = state.seen or {}
            state.seen[#state.seen + 1] = tonumber(output:match("%d+"))
            return {name .. " " .. phase, {chart = "spark", series = {{"ms", state.seen}}}}
        "#;
        let (_, state) = evaluate(code, scene("took 5"), json!({})).unwrap();
        let (view, state) = evaluate(code, scene("took 7"), state).unwrap();
        assert_eq!(view.unwrap(), json!(["ci waiting", {"chart": "spark", "series": [["ms", [5, 7]]]}]));
        assert_eq!(state, json!({"seen": [5, 7]}));
        assert_eq!(evaluate("", scene(""), json!({})).unwrap().0, None);
    }

    #[test]
    fn it_is_bounded_and_only_draws() {
        let error = |code: &str| evaluate(code, scene(""), json!({})).unwrap_err().to_string();
        assert!(error("while true do end").contains("instruction limit"));
        assert!(error("return bash('ls')").contains("bash"));
        assert!(evaluate("return io == nil and os == nil and load == nil and 'x' or nil", scene(""), json!({})).unwrap().0.is_some());
        assert!(error("return {txet = 'a'}").contains("a part of a view"));
        assert!(error("state.x = ('x'):rep(20000)").contains("16 KB"));
        assert!(error("state = nil").contains("stay a table"));
    }

    #[tokio::test]
    async fn a_mistake_in_a_later_phase_shows_at_once() {
        let error = check("if phase == 'failed' then return {banner = 'worse'} end", "ci", "").await.unwrap_err();
        assert!(format!("{error:#}").contains("`phase` as `failed`"), "{error:#}");
        assert!(check("return {banner = 'bad', title = 'x'}", "ci", "").await.is_ok());
    }
}
