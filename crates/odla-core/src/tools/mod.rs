//! The tool interface and the built-in tools.

mod ask;
mod ask_user;
pub(crate) mod bash;
mod decide;
mod files;
mod jobs;
pub mod lua;
pub(crate) mod mcp;
mod session;
pub(crate) mod ui;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::view::View;

pub use ask::Ask;
pub use ask_user::AskUser;
pub use bash::Bash;
pub use decide::Decide;
pub use mcp::Mcp;
pub use files::{Edit, Glob, Read, Write};
pub use jobs::Jobs;
pub use session::{Compact, History, Status};
pub use ui::Ui;

/// The most a tool result may hold. Longer output is cut, and the model is
/// told how to get the rest: a conversation keeps every result in memory.
pub const MAX_BYTES: usize = 50 * 1024;
pub const MAX_LINES: usize = 2000;
/// The most of what a command or script prints, which is rarely all of interest.
pub const MAX_PRINTED: usize = 12 * 1024;

/// How the model gets to use the tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolMode {
    /// As functions in scripts, which the only tool runs.
    #[default]
    Lua,
    /// Each one by itself.
    Separate,
}

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON schema of the arguments.
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    /// The result as a value, for a script that gets more than `text`. An extension
    /// that changes `text` has to change this too.
    pub data: Option<Arc<Value>>,
    pub is_error: bool,
    /// Of a command run for a script, which has no note about it in `text`.
    pub exit_code: Option<i32>,
    /// A script's command was stopped at its timeout, as a note in `text` says.
    pub timed_out: bool,
    /// Complete command output when a script only got its start and end.
    pub output_path: Option<PathBuf>,
    /// The names of images to show to the model.
    pub images: Vec<String>,
    /// What the user sees of it: the end of `text` if there is none, and nothing if it
    /// is empty.
    pub view: Option<View>,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), data: None, is_error: false, exit_code: None, timed_out: false, output_path: None, images: Vec::new(), view: None }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { text: text.into(), data: None, is_error: true, exit_code: None, timed_out: false, output_path: None, images: Vec::new(), view: None }
    }

    /// Show this to the user, instead of the text.
    pub fn shown(self, view: View) -> Self {
        Self { view: Some(view), ..self }
    }

    /// `value` as JSON for the model, and as it is for a script, which would only
    /// have to parse the JSON again.
    pub(crate) fn json(value: &impl Serialize, whole: bool) -> anyhow::Result<Self> {
        let data = if whole { Some(Arc::new(serde_json::to_value(value)?)) } else { None };
        Ok(Self { data, ..Self::ok(fit(serde_json::to_string(value)?, whole)?) })
    }
}

/// What the environment of a command has other than this process: a value, or `None`
/// for a variable that it does not get.
pub type Env = BTreeMap<String, Option<String>>;

#[derive(Clone, Debug)]
pub struct ToolCtx {
    pub cwd: PathBuf,
    /// For the commands that a tool runs; see [`Host::set_env`](crate::extension::Host::set_env).
    pub env: Env,
    /// Tools that can take long must stop when this is cancelled.
    pub cancel: CancellationToken,
    /// The result is for a script, not the model: give all of it, and only it.
    pub whole: bool,
    /// For tools whose output comes bit by bit.
    pub printed: Live,
}

/// What a call printed so far.
#[derive(Clone, Debug)]
pub struct Printed {
    /// The end of it, up to 8 KiB.
    pub tail: String,
    /// How much it was in all.
    pub bytes: usize,
    /// When the last of it came, or when the call began to run.
    pub last: Instant,
}

/// The end of what a call prints, for others to read while it runs.
#[derive(Clone, Debug, Default)]
pub struct Live(Arc<Mutex<Option<Tail>>>);

#[derive(Debug)]
struct Tail {
    kept: Vec<u8>,
    bytes: usize,
    last: Instant,
}

impl Live {
    const TAIL: usize = 8 * 1024;

    /// More came. With nothing yet, this says that something may.
    pub fn push(&self, bytes: &[u8]) {
        let mut live = self.0.lock().unwrap();
        let tail = live.get_or_insert_with(|| Tail { kept: Vec::new(), bytes: 0, last: Instant::now() });
        tail.bytes += bytes.len();
        tail.last = Instant::now();
        tail.kept.extend_from_slice(&bytes[bytes.len().saturating_sub(Self::TAIL)..]);
        tail.kept.drain(..tail.kept.len().saturating_sub(Self::TAIL));
    }

    /// `None` for a tool that does not say, or before it runs.
    pub(crate) fn read(&self) -> Option<Printed> {
        let live = self.0.lock().unwrap();
        let Tail { kept, bytes, last } = live.as_ref()?;
        // The cut may be within a character.
        let within = if *bytes > kept.len() { kept.iter().take(3).take_while(|byte| **byte & 0xC0 == 0x80).count() } else { 0 };
        Some(Printed { tail: String::from_utf8_lossy(&kept[within..]).into_owned(), bytes: *bytes, last: *last })
    }
}

/// The most a script gets from one call.
pub(crate) const MAX_WHOLE: usize = 16 * 1024 * 1024;

impl ToolCtx {
    /// `path` against the working directory, with a leading `~/` expanded.
    pub fn resolve(&self, path: &str) -> PathBuf {
        resolve(&self.cwd, path)
    }
}

/// `path` as the tools take it: against `cwd`, with a leading `~/` expanded.
pub(crate) fn resolve(cwd: &Path, path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => cwd.join(path),
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// Arguments a tool passes to a shell, for command policies and tool exclusions.
    fn shell_arguments(&self) -> &'static [&'static str] {
        &[]
    }

    /// A script that fails does not list calls that only read among what it did.
    fn read_only(&self) -> bool {
        false
    }

    /// What the user sees of a call, after the tool's name. The arguments may be wrong.
    fn show(&self, arguments: &Map<String, Value>) -> View {
        show_arguments(arguments)
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput;
}

/// `text` as one word of a shell command.
pub fn shell_quote(text: &OsStr) -> Vec<u8> {
    let mut out = vec![b'\''];
    for byte in text.as_encoded_bytes().iter() {
        match byte {
            b'\'' => out.extend_from_slice(b"'\\''"),
            _ => out.push(*byte),
        }
    }
    out.push(b'\'');
    out
}

pub(crate) fn show_arguments(arguments: &Map<String, Value>) -> View {
    serde_json::to_string(arguments).unwrap_or_default().into()
}

/// An argument that is a text, for [`Tool::show`].
pub(crate) fn argument<'a>(arguments: &'a Map<String, Value>, key: &str) -> &'a str {
    arguments.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `what`, and where if that is not here.
pub(crate) fn in_cwd(arguments: &Map<String, Value>, what: &str) -> String {
    match arguments.get("cwd").and_then(Value::as_str) {
        Some(cwd) => format!("{cwd}: {what}"),
        None => what.to_owned(),
    }
}

/// How many things a call with `each` is about.
pub(crate) fn items(arguments: &Map<String, Value>, key: &str) -> String {
    match (arguments.get("each"), arguments.get(key)) {
        (Some(Value::Bool(true)), Some(Value::Array(items))) => format!("{} items: ", items.len()),
        _ => String::new(),
    }
}

/// `patient` is for when calls can go on in the background; see [`Bash`].
pub fn builtin(patient: bool) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(Read), Arc::new(Write), Arc::new(Edit), Arc::new(Glob), Arc::new(Bash { patient })]
}

/// Tool names to recognize even when a session does not offer them.
pub const NAMES: [&str; 25] = [
    "agent_send", "agents", "ask", "ask_user", "bash", "claim", "compact", "create_pull_request", "decide", "edit", "exit", "glob", "history", "jobs", "lua", "mcp",
    "read", "reload", "run_parallel", "status", "trigger", "trigger_delete", "triggers", "ui", "write",
];

/// Leave out the `excluded` of the `tools`, and what would do the same: without `bash`,
/// nothing runs commands, and without `mcp`, no trigger looks with a server. Scripts can write files and load C code by themselves, so
/// without `bash` there are none. With it, a file can be written anyway.
pub(crate) fn without(excluded: &[String], tools: &mut Vec<Arc<dyn Tool>>, mode: ToolMode) -> ToolMode {
    let is_out = |name: &str| excluded.iter().any(|excluded| excluded == name);
    let no_commands = is_out("bash");
    tools.retain(|tool| {
        let name = tool.spec().name;
        !is_out(&name)
            && !(no_commands && !tool.shell_arguments().is_empty())
            && !(name == "trigger" && is_out(mcp::NAME))
    });
    let mode = if no_commands || excluded.iter().any(|name| lua::is_name(name)) { ToolMode::Separate } else { mode };
    if mode == ToolMode::Separate {
        tools.retain(|tool| tool.spec().name != ui::NAME);
    }
    mode
}

/// Cut `text` as other output is, unless it is for a script.
pub(crate) fn fit(text: String, whole: bool) -> std::io::Result<String> {
    if whole {
        return Ok(text);
    }
    let mut output = bash::Output::new(MAX_BYTES);
    output.push(text.as_bytes())?;
    output.finish()
}

pub(crate) fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolOutput> {
    serde_json::from_value(arguments).map_err(|error| ToolOutput::error(format!("Invalid arguments: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_what_is_printed_can_be_read() {
        let live = Live::default();
        assert!(live.read().is_none());
        live.push(&[]);
        let printed = live.read().unwrap();
        assert_eq!((printed.tail.as_str(), printed.bytes), ("", 0));
        // Cut within a character, by small parts and by one that is too large.
        for part in ["é".repeat(5), "é".repeat(Live::TAIL)] {
            for _ in 0..2000 {
                live.push(part.as_bytes());
            }
            live.push(b"!");
            let tail = live.read().unwrap().tail;
            assert!(tail.len() == Live::TAIL - 1 && tail.ends_with("é!") && tail.starts_with('é'), "{}", tail.len());
        }
        assert_eq!(live.read().unwrap().bytes, 2000 * 10 + 2000 * 2 * Live::TAIL + 2);
    }
}
