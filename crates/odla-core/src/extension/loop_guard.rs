//! Stop a model that keeps running scripts that do nothing, as `print('go')`.
//!
//! The agent already stops one that repeats the same call. This is for those that
//! differ in their text only: a model that takes a function of its scripts for a tool
//! of its own announces to call it, again and again, and never does.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use async_trait::async_trait;

use super::{Extension, Host, Loader};
use crate::agent::Event;
use crate::message::{Message, ToolCall};
use crate::tools::{ToolOutput, lua};

pub(super) const NAME: &str = "loop-guard";
/// From this reply in a row on, the model is told. One alone can be a slip.
const TOLD: u32 = 2;
/// This one ends the turn.
const STOP: u32 = 5;

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {}

pub(super) fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let _: Settings = loader.settings()?;
    Ok(Some(Arc::new(LoopGuard::default())))
}

/// How many replies in a row only had scripts that do nothing.
#[derive(Default)]
struct LoopGuard(AtomicU32);

#[async_trait]
impl Extension for LoopGuard {
    fn name(&self) -> &'static str { NAME }

    fn on_event(&self, event: &Event, _: &Host) {
        match event {
            // Before its calls run.
            Event::Reply { message, .. } => {
                let Message::Assistant(reply) = &**message else { return };
                let mut calls = reply.tool_calls().peekable();
                let idle = calls.peek().is_some() && calls.all(is_idle);
                self.0.store(if idle { self.0.load(Relaxed) + 1 } else { 0 }, Relaxed);
            }
            Event::Prompt { .. } | Event::Idle(_) => self.0.store(0, Relaxed),
            _ => {}
        }
    }

    async fn tool_result(&self, call: &ToolCall, output: &mut ToolOutput, host: &Host) {
        let times = self.0.load(Relaxed);
        if times < TOLD || host.in_script() || !is_idle(call) {
            return;
        }
        output.text.push_str(&format!(
            "\n[This did nothing: your last {times} replies only ran scripts that print fixed text. `{}` is your only \
             tool. All else that its description lists, such as `bash` or `agent`, is a function: call it in a script \
             now, or say what is in the way.]", call.function.name));
        if times >= STOP {
            host.end_turn(format!("Stopped: the model ran scripts that do nothing in {times} replies in a row. Send a prompt to go on."));
        }
    }
}

fn is_idle(call: &ToolCall) -> bool {
    lua::is_name(call.function.name.as_str())
        && lua::scripts(&call.function.arguments).is_some_and(|scripts| scripts.into_iter().all(does_nothing))
}

/// Whether a script only prints or returns constants. Anything not understood counts as work.
fn does_nothing(script: &str) -> bool {
    let mut rest = skip(script);
    while !rest.is_empty() {
        let after = if let Some(after) = word(rest, "print") {
            let after = skip(after);
            match after.strip_prefix('(') {
                Some(list) => constants(list).and_then(|rest| rest.strip_prefix(')')),
                None => text(after),
            }
        } else {
            word(rest, "return").and_then(constants)
        };
        let Some(after) = after else { return false };
        rest = skip(after);
    }
    true
}

/// Past space, `;` and comments.
fn skip(mut code: &str) -> &str {
    loop {
        code = code.trim_start_matches(|c: char| c.is_whitespace() || c == ';');
        let Some(comment) = code.strip_prefix("--") else { return code };
        code = long(comment).unwrap_or_else(|| comment.split_once('\n').map_or("", |(_, rest)| rest));
    }
}

fn word<'a>(code: &'a str, word: &str) -> Option<&'a str> {
    code.strip_prefix(word).filter(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// Past constants with commas between them, if any.
fn constants(code: &str) -> Option<&str> {
    let mut rest = skip(code);
    if rest.is_empty() || rest.starts_with(')') {
        return Some(rest);
    }
    loop {
        rest = skip(constant(rest)?);
        match rest.strip_prefix(',') {
            Some(more) => rest = skip(more),
            None => return Some(rest),
        }
    }
}

fn constant(code: &str) -> Option<&str> {
    if let Some(rest) = text(code).or_else(|| ["true", "false", "nil"].iter().find_map(|name| word(code, name))) {
        return Some(rest);
    }
    let number = code.strip_prefix('-').unwrap_or(code);
    number.starts_with(|c: char| c.is_ascii_digit()).then(|| number.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '.'))
}

/// Past a string.
fn text(code: &str) -> Option<&str> {
    let Some(quote) = code.chars().next().filter(|c| matches!(c, '\'' | '"')) else { return long(code) };
    let mut chars = code.char_indices().skip(1);
    while let Some((at, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == quote {
            return Some(&code[at + 1..]);
        }
    }
    None
}

/// Past a string or the rest of a comment in long brackets, such as `[=[...]=]`.
fn long(code: &str) -> Option<&str> {
    let inner = code.strip_prefix('[')?;
    let level = inner.len() - inner.trim_start_matches('=').len();
    let inner = inner[level..].strip_prefix('[')?;
    inner.split_once(&format!("]{}]", "=".repeat(level))).map(|(_, rest)| rest)
}

#[cfg(test)]
mod tests {
    use super::does_nothing;

    #[test]
    fn tells_scripts_that_do_nothing() {
        for idle in [
            "print('go')", "print(\"it's\\\" on\")", "return 1", "return", "", "print()", "print 'x'", "-- next: agent",
            "print('a', 2, -1.5e3, true, nil) ; print([==[ ]] ]==])\n--[[ a\nb ]] return 'é'",
        ] {
            assert!(does_nothing(idle), "{idle}");
        }
        for work in [
            "print(bash('ls').output)", "print(x)", "x = 1", "print('a' .. b)", "print(1 + 1)", "print('a'):len()",
            "return agent('do it')", "printed('x')", "print('go') bash('make')", "print('open", "for i = 1, 2 do end",
            "print({1})", "print('--' )edit('a', {})", "--[[ a ]] write('a', 'b')",
        ] {
            assert!(!does_nothing(work), "{work}");
        }
    }
}
