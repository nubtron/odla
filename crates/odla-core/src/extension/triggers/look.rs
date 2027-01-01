//! One look of a trigger: run its script, and say what it found.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use serde_json::json;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::super::Host;
use crate::tools::{Tool, ToolCtx, ToolOutput, lua, mcp};
use super::journal::{Due, Kind, When, hash};

/// How much of the end of a script's output the model gets.
pub const TAIL: usize = 8 * 1024;
/// The same for what draws a panel, which takes no context.
pub const SEEN: usize = 32 * 1024;
/// In place of what a script printed that `allow` could not look at.
pub const WITHHELD: &str = "[What it printed is not shown, as it did not go through `allow`]";

/// What a script found.
pub enum Look {
    /// Holds what a `WaitFor` printed. Many commands exit with 1 also when they
    /// went wrong, and only this shows it.
    No(String),
    /// All the lines of what is watched, when it is the first look.
    First(Vec<u64>),
    /// With what there is to judge: the new lines, or all that a `WaitFor` printed.
    Yes(Due, Vec<String>),
    /// Exit 1, or it did not finish: a failed look, and it goes on looking.
    Failed { why: String, text: String },
    /// Another exit code: the script is finished, and is told once, as the last time.
    Over { why: String, text: String },
}

impl Look {
    /// A few words for the list, if it was not there.
    pub fn got(&self) -> String {
        let (why, text) = match self {
            Self::No(text) => ("", text),
            Self::Failed { why, text } | Self::Over { why, text } => (why.as_str(), text),
            Self::First(_) | Self::Yes(..) => return String::new(),
        };
        let line: String = text.lines().last().unwrap_or_default().chars().take(100).collect();
        [why, line.trim()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(": ")
    }
}

/// The end of `text`, from the start of a line where that can be.
pub fn tail(text: &str) -> &str {
    last(text, TAIL)
}

pub fn last(text: &str, most: usize) -> &str {
    let text = text.trim();
    let mut from = text.len().saturating_sub(most);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    match text[from..].find('\n') {
        Some(end) if from > 0 => &text[from + end + 1..],
        _ => &text[from..],
    }
}

pub fn new_lines(new: &[String]) -> Due {
    let why = if new.len() == 1 { "there is a new line".into() } else { format!("there are {} new lines", new.len()) };
    Due { text: tail(&new.join("\n")).into(), seen: new.iter().map(|line| hash(line)).collect(), ..Due::new(Kind::Look, why) }
}

/// The output of a script that failed or ended is not lines that a rule can judge.
pub fn withhold(look: Look) -> Look {
    match look {
        Look::Failed { why, .. } => Look::Failed { why, text: WITHHELD.into() },
        Look::Over { why, .. } => Look::Over { why, text: WITHHELD.into() },
        look => look,
    }
}

/// Run the script of `when` once, and give what it printed, too. `known` are the lines
/// seen so far. The tool that runs a bash script is given, so a test can look without
/// a shell; production passes `Bash`. `waiting` is the seconds waited so far, as
/// `$ODLA_WAITING` for the scripts, so a failure check can fail a wait that has gone
/// stale, which checking the thing waited for cannot.
pub async fn look(when: &When, known: Option<&[u64]>, cwd: &Path, host: &Host, seconds: u64, waiting: u64, tool: &Arc<dyn Tool>) -> (Look, String) {
    let (When::WaitFor { script, .. } | When::Watch { script, .. }) = when else { return (Look::No(String::new()), String::new()) };
    let mut ctx = ToolCtx { cwd: cwd.into(), env: host.env(), cancel: CancellationToken::new(), whole: true, printed: Default::default() };
    ctx.env.insert("ODLA_WAITING".into(), Some(waiting.to_string()));
    let output = if matches!(when, When::Watch { lua: true, .. }) {
        in_lua(script, &ctx, host, seconds, Arc::clone(tool)).await
    } else {
        run_bash(script, &ctx, seconds, &**tool).await
    };
    let text = tail(&output.text).to_owned();
    let mut printed = last(&output.text, SEEN).to_owned();
    let look = match (when, output.exit_code) {
        (When::WaitFor { .. }, Some(0)) => {
            let due = Due { text: text.clone(), ..Due::new(Kind::Look, "it is there (exit code 0)") };
            Look::Yes(due, vec![text])
        }
        (When::WaitFor { fail_for, .. }, Some(1)) => match fail_for {
            Some(fail_for) => {
                let failed = run_bash(fail_for, &ctx, seconds, &**tool).await;
                let fail_text = tail(&failed.text).to_owned();
                match failed.exit_code {
                    Some(0) => {
                        printed = last(&failed.text, SEEN).to_owned();
                        Look::Failed { why: "its failure check succeeded".into(), text: fail_text }
                    }
                    Some(1) => Look::No(text),
                    Some(code) => Look::Failed { why: format!("its failure check failed (exit code {code})"), text: fail_text },
                    None => Look::Failed { why: "its failure check did not finish".into(), text: fail_text },
                }
            }
            None => Look::No(text),
        },
        (When::Watch { .. }, Some(0)) => {
            let lines = output.text.lines().map(str::trim_end).filter(|line| !line.is_empty());
            let Some(known) = known else { return (Look::First(lines.map(hash).collect()), printed) };
            let known: std::collections::HashSet<u64> = known.iter().copied().collect();
            let new: Vec<String> = lines.filter(|line| !known.contains(&hash(line))).map(str::to_owned).collect();
            if new.is_empty() { Look::No(String::new()) } else { Look::Yes(new_lines(&new), new) }
        }
        (When::Watch { .. }, Some(code)) if code > 1 => Look::Over { why: format!("the script ended (exit code {code})"), text },
        (_, Some(code)) => Look::Failed { why: format!("the script failed (exit code {code})"), text },
        (_, None) => Look::Failed { why: "the script did not finish".into(), text },
    };
    (look, printed)
}

/// Run a bash look: the waiting script, or its failure check.
pub async fn run_bash(script: &str, ctx: &ToolCtx, seconds: u64, tool: &dyn Tool) -> ToolOutput {
    tool.run(json!({"command": script, "timeout": seconds}), ctx).await
}

/// Run `script` in a Lua of its own, which is gone after it: a trigger should hold
/// nothing between two looks.
pub async fn in_lua(script: &str, ctx: &ToolCtx, host: &Host, seconds: u64, tool: Arc<dyn Tool>) -> ToolOutput {
    let tools: [Arc<dyn Tool>; 2] = [Arc::clone(&tool), Arc::new(host.mcp())];
    let runtime = lua::Runtime::default();
    let run = lua::run(json!({"code": script}), &tools, &ctx.cwd, &runtime, &ctx.cancel, true, move |calls| {
        let tool = Arc::clone(&tool);
        join_all(calls.into_iter().map(move |call| {
            let tool = Arc::clone(&tool);
            async move {
                match call.name.as_str() {
                    mcp::NAME => host.run_mcp(call.arguments).await,
                    _ => tool.run(call.arguments, ctx).await,
                }
            }
        }))
    });
    // What it does ends when it is dropped.
    match timeout(Duration::from_secs(seconds), run).await {
        // As the program `lua` ends. An ordinary error is a failed look, as exit code 1 is for bash.
        Ok(output) => ToolOutput { exit_code: Some(output.exit_code.unwrap_or(if output.is_error { 1 } else { 0 })), ..output },
        Err(_) => ToolOutput::error(String::new()),
    }
}
