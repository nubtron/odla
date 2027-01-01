//! One tool in place of the others: Lua scripts that call them as functions. It takes
//! a list, whose scripts run at the same time, so that a model that writes a call thinks
//! of what else it could do meanwhile. A mere function for that was rarely used.
//!
//! Scripts run on a thread of their own and ask for each call through a channel,
//! so the calls run where all others do, and a script that never ends cannot
//! hold up the agent. All share one Lua state, where each is a coroutine: a call
//! pauses the script that made it, and others go on meanwhile. This is not a
//! sandbox: `bash` can do anything.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as blocking};
use std::time::{Duration, Instant};

use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, MultiValue, ObjectLike, StdLib, Table, Value as LuaValue, VmState};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::bash::Output;
use super::{MAX_BYTES, MAX_PRINTED, MAX_WHOLE, Tool, ToolOutput, ToolSpec, parse};
use crate::message::{Message as Said, UserContent};
use crate::session::is_summary;

pub const NAME: &str = "run_parallel";
/// What it was called when it took one script, as `code`. Old sessions have such calls,
/// and a model that goes on with one may make more of them.
const OLD_NAME: &str = "lua";
/// From when on a call counts as slow in [`InTurn`], and how much time is worth a note.
const SLOW: Duration = Duration::from_secs(3);
const WORTH_SAVING: Duration = Duration::from_secs(10);
/// The longest a script may compute between two calls.
const MAX_COMPUTING: Duration = Duration::from_secs(30);
/// How often to look whether it does.
const LOOK: Duration = Duration::from_secs(5);
/// How long a script told to stop gets to do so.
const STOPPING: Duration = Duration::from_secs(1);
/// The most images a script can show.
const MAX_IMAGES: usize = 20;
const MAX_MEMORY: usize = 256 * 1024 * 1024;
/// With more in use after a script, Lua starts anew.
const MAX_KEPT: usize = 8 * 1024 * 1024;
/// How many instructions run between two looks at whether to stop.
const CHECK_EVERY: u32 = 10_000;

/// A tool's name and arguments.
pub struct Call {
    pub name: String,
    pub arguments: Value,
    /// The line of the script that made it, as [`log`] has it.
    pub source: String,
}

#[derive(Deserialize)]
struct Args {
    code: String,
    /// Globals to set before it runs, for a script that needs a scene of its own.
    #[serde(default)]
    globals: Map<String, Value>,
    /// Give the first value it returns as `data`, instead of printing it.
    #[serde(default)]
    capture: bool,
}

/// Whether a tool of this name runs scripts.
pub fn is_name(name: &str) -> bool {
    [NAME, OLD_NAME].contains(&name)
}

/// The name of a tool as the user sees it. What runs scripts is short, as they are most calls.
pub fn shown(name: &str) -> &str {
    if is_name(name) { "lua" } else { name }
}

/// The scripts of a call. `None` if it has none, or something else among them.
pub(crate) fn scripts(arguments: &Map<String, Value>) -> Option<Vec<&str>> {
    let scripts: Vec<&str> = match arguments.get("scripts").or_else(|| arguments.get("code"))? {
        Value::Array(scripts) => scripts.iter().map(Value::as_str).collect::<Option<_>>()?,
        script => vec![script.as_str()?],
    };
    (!scripts.is_empty()).then_some(scripts)
}

/// The scripts of a call as one text to read. `None` if it is not a call with scripts.
pub fn text(name: &str, arguments: &Map<String, Value>) -> Option<String> {
    let scripts = scripts(arguments).filter(|_| is_name(name))?;
    if let [script] = scripts[..] {
        return Some(script.trim().to_owned());
    }
    let parts: Vec<String> = scripts.iter().zip(1..).map(|(script, number)| format!("-- Script {number}\n{}", script.trim())).collect();
    Some(parts.join("\n"))
}

/// Whether a call has one script that seems to do one thing, going by its text.
pub(crate) fn is_single(arguments: &Map<String, Value>) -> bool {
    // A command may well have several in it.
    matches!(scripts(arguments).as_deref(), Some([script]) if !script.contains(';') && !script.contains("&&"))
}

/// One result of those of the scripts of a call, in their order.
pub(crate) fn joined(mut outputs: Vec<ToolOutput>) -> ToolOutput {
    if outputs.len() == 1 {
        return outputs.remove(0);
    }
    let mut all = ToolOutput::ok("");
    for (output, number) in outputs.into_iter().zip(1..) {
        if !all.text.is_empty() && !all.text.ends_with('\n') {
            all.text.push('\n');
        }
        let failed = if output.is_error { ", which failed" } else { "" };
        all.text += &format!("[Script {number}{failed}]\n{}", output.text);
        all.is_error |= output.is_error;
        for image in output.images {
            if !all.images.contains(&image) {
                all.images.push(image);
            }
        }
    }
    all
}

/// Slow calls of a script that ran one after another, to tell the model what that took.
#[derive(Default)]
pub(crate) struct InTurn {
    slow: Vec<Duration>,
    /// The slow ones up to the last change of a file.
    before: Vec<Duration>,
}

impl InTurn {
    /// Calls that ran together, and for how long.
    pub(crate) fn add(&mut self, calls: &[Call], took: Duration) {
        if calls.iter().any(|call| ["write", "edit"].contains(&call.name.as_str())) {
            // What comes after a change probably needs it.
            let slow = std::mem::take(&mut self.slow);
            if saved(&slow) > saved(&self.before) {
                self.before = slow;
            }
        } else if took >= SLOW {
            self.slow.push(took);
        }
    }

    /// What to tell the model, if running them together could save much.
    pub(crate) fn note(&self) -> Option<String> {
        let slow = if saved(&self.slow) > saved(&self.before) { &self.slow } else { &self.before };
        (saved(slow) >= WORTH_SAVING).then(|| format!(
            "[{} slow calls in this script ran one after another, for {} s in all. If they do not need each other's results, run \
             such calls at the same time, as scripts of their own: that would take about {} s]",
            slow.len(),
            slow.iter().sum::<Duration>().as_secs(),
            slow.iter().max().map_or(0, Duration::as_secs),
        ))
    }
}

/// What running these at the same time would save, at best.
fn saved(slow: &[Duration]) -> Duration {
    slow.iter().sum::<Duration>() - slow.iter().max().copied().unwrap_or_default()
}

/// Different kinds of work, as models copy examples closely, and a step that needs another in the same script.
const EXAMPLE: &str = r#"{"scripts": [
  "print(read('src/client.rs'))",
  "print(bash('git log --oneline -10 -- src/client.rs').output)",
  "for _, f in ipairs(glob('tests/*retry*.rs')) do print(f, read(f)) end"
]}"#;

/// The one tool the model sees, which offers `tools` as functions.
pub fn spec(tools: &[ToolSpec]) -> ToolSpec {
    let functions: Vec<String> = tools.iter().map(describe).collect();
    ToolSpec {
        name: NAME.into(),
        description: format!(
            "Run Lua 5.4 scripts at the same time, and get the output of each. Every call takes a turn, so before you make one, \
             think of all that you can already do: each file to read, search and command that needs no result of another. \
             Give each a script of its own. What depends on something else goes after it in the same script, such as \
             checks after an edit, or later steps on what a search finds. Give a single script only when nothing else can \
             be done yet. Combine calls and filter results in scripts; print or return only what you need. \
             Prefer file functions to shell commands for reads and edits.\n\n\
             For example, to start on a bug in retries:\n{EXAMPLE}\n\n{}\n\
             - parallel({{bash, \"make\", {{cwd=\"a\"}}}}, {{read, \"b\"}}, ...): run calls at the same time within a script, such as one for each \
             file that it found. Also takes one list of calls. Returns a list of what each returns. With {{errors=true}} as the last argument, a call that failed gives \
             {{error=}} in its place, instead of raising an error that loses the others.\n\
             - workspace(dir): returns read, write, edit, glob and bash scoped to dir, e.g. workspace(dir).read(\"a\").\n\
             - Lua globals (including functions and tables) persist across calls in this live session, not after reload or resume. \
             Scripts that run together share them, in no set order. \
             Use local for scratch data. Retaining over 8 MiB resets Lua.\n\
             - inspect(...): show yourself values, one a line, with all that is in them: tables also where print has no \
             JSON for them, and images.\n\
             - json.decode(text), json.encode(value)\n\n\
             Standard library available. Quote code, and commands with backslashes, with [=[...]=]: it keeps backslashes as they are, and ]] ends [[. Tables print as JSON. Of output over {} KB, or {} KB if the script calls read, you get the start and the end, and a file with all of it. Failed calls raise errors.",
            functions.join("\n"),
            MAX_PRINTED / 1024,
            MAX_BYTES / 1024
        ),
        parameters: json!({
            "type": "object",
            "properties": {"scripts": {"type": "array", "items": {"type": "string"}, "description": "All that can run now, a script in Lua for each independent thing"}},
            "required": ["scripts"]
        }),
    }
}

fn describe(tool: &ToolSpec) -> String {
    let background = tool.parameters["properties"]["background"]["description"].as_str();
    // What these return to a script differs from what they return to the model.
    match tool.name.as_str() {
        "read" => "- read(path, {offset=, limit=}): the text of a file, all of it unless given a first line and a \
                   number of lines. Of an image (PNG, JPEG, GIF or WebP), a table with its path and image (its kept name, \
                   which decide takes as odla:<name>), seen only if you inspect, print or return it."
            .into(),
        "write" => "- write(path, content): create a file or replace all of its content. Missing directories are \
                    created."
            .into(),
        "edit" => "- edit(path, {{old_text=, new_text=}, ...}): replace exact text. Each old_text must occur exactly \
                   once in the file as it was before the call. Either all edits are applied or none."
            .into(),
        "glob" => "- glob(pattern, {cwd=}): sorted relative file names, e.g. crates/**/*.rs. Dot names must be explicit; includes gitignored files.".into(),
        "bash" => format!(
            "- bash(command, {{cwd=, timeout=, check={}}}): run in cwd (default here). timeout: {}. Returns output (stdout and stderr), code (exit status), truncated, and path to full output if cut. \
                   At the timeout, output ends with a note, timed_out is true and code is 124. \
                   Nonzero exit and timeout raise only with check=true.{}",
            if background.is_some() { ", background=" } else { "" },
            tool.parameters["properties"]["timeout"]["description"].as_str().unwrap_or_default(),
            background.map(|about| format!(" background, of all scripts of the call: {about}.")).unwrap_or_default()
        ),
        "decide" => format!(
            "- decide(state, questions, {{each=}}): {} state is a text, a table, or a list of parts, with image parts in it as the description says. questions has, by names of your \
             choice, any of\n    \"a yes or no question\", answered with the probability of yes, from 0 to 1\n    \
             {{ask=, yes=, no=}}, the same, saying what each answer means\n    {{ask=, options={{name=meaning, ...}}}}, \
             answered with {{choice=, probabilities=, confidence=}}; an option such as none helps when nothing may fit\n    {{ask=, \
             levels={{lowest, ..., highest}}}}, answered with {{score=, probabilities=, confidence=}}, where 0 is the first level and probabilities has one per level, in order; confidence and a score's probabilities are there only where the provider returns them. `ask=`, `yes=`, `no=`, a meaning and a level may each be text or a table: for instructions, named parts such as {{question=, focus=, inspect=}}; for criteria, such as {{what=, not_for=, examples=}}, the same field names for every option\n  Returns a table \
             with the answers by the same names. With each=true, state is a list, and so is the result, with the \
             answers for each item: decide(lines, {{auth=\"Is this code about signing in?\"}}, {{each=true}})[1].auth",
            tool.description
        ),
        super::ui::NAME => tool.description.clone(),
        super::mcp::NAME => format!(
            "- mcp.<server>.<tool>{{name=value, ...}}: call a tool of an MCP server. Returns a table: text has the \
             answer, and data the same as a table if it is JSON. {}\n\
             - mcp.help(server): its tools, with their arguments, or what they are about if there are many. \
             mcp.help(server, \"what you want to do\") finds those for a task, also by one word, and mcp.help(server, \
             tool) has all about one. Look there before you use a tool for the first time.",
            tool.description
        ),
        _ => {
            let (required, optional) = parameters(tool);
            let mut names = required.clone();
            if !optional.is_empty() {
                names.push(format!("{{{}}}", optional.iter().map(|name| format!("{name}=")).collect::<Vec<_>>().join(", ")));
            }
            let mut text = format!("- {}({}): {}", tool.name, names.join(", "), tool.description);
            for name in required.iter().chain(&optional) {
                if let Some(about) = tool.parameters["properties"][name]["description"].as_str() {
                    text += &format!("\n  {name}: {about}");
                }
            }
            text
        }
    }
}

/// The names of the required parameters, in order, and of the others.
fn parameters(tool: &ToolSpec) -> (Vec<String>, Vec<String>) {
    let required: Vec<String> =
        tool.parameters["required"].as_array().into_iter().flatten().filter_map(|name| Some(name.as_str()?.to_owned())).collect();
    let all = tool.parameters["properties"].as_object().into_iter().flat_map(Map::keys);
    let optional = all.filter(|name| !required.contains(name)).cloned().collect();
    (required, optional)
}

/// `f(a, b, {c = 1})` or `f{a = 1, b = 2, c = 3}` as the tool's arguments.
fn arguments(tool: &ToolSpec, mut given: Vec<Value>) -> Result<Value, String> {
    let (required, optional) = parameters(tool);
    let known = |value: &Value| {
        value.as_object().is_some_and(|map| map.keys().any(|key| required.contains(key) || optional.contains(key)))
    };
    if given.len() == 1 && known(&given[0]) {
        return Ok(given.remove(0));
    }
    let mut out = Map::new();
    let mut given = given.into_iter();
    for (name, value) in required.iter().zip(given.by_ref()) {
        if !value.is_null() {
            out.insert(name.clone(), value);
        }
    }
    for value in given {
        match value {
            Value::Null => {}
            Value::Object(map) => out.extend(map),
            // An empty table.
            Value::Array(list) if list.is_empty() => {}
            // The count from `write(path, text:gsub(...))`. Anything else, such as
            // the "a" of a mode, may ask for what `write` does not do.
            Value::Number(_) if tool.name == "write" => {}
            _ => {
                let optional = if optional.is_empty() { "nothing more".into() } else { format!("a table with {}", optional.join(", ")) };
                return Err(format!("it takes {}, then {optional}", required.join(", ")));
            }
        }
    }
    Ok(Value::Object(out))
}

/// Lua makes `60 / 2` a float; the tools want whole numbers as such.
fn whole_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if let Some(float) = number.as_f64().filter(|float| number.is_f64() && float.fract() == 0.0 && float.abs() < 1e15) {
                *value = (float as i64).into();
            }
        }
        Value::Array(list) => list.iter_mut().for_each(whole_numbers),
        Value::Object(map) => map.values_mut().for_each(whole_numbers),
        _ => {}
    }
}

/// The Lua thread of an agent, started on first use.
#[derive(Default)]
pub struct Runtime {
    engine: Mutex<Option<Engine>>,
    /// Earlier scripts of the conversation had another one, which the model is not told yet.
    lost: AtomicBool,
}

#[derive(Clone)]
struct Engine {
    messages: blocking::Sender<Message>,
    computing: Computing,
}

/// The script that computes now, and since when. None while all of them wait.
type Computing = Arc<Mutex<Option<(u64, Instant)>>>;

enum Message {
    Start(Job),
    /// What the calls of a script came to.
    Results(u64, Vec<ToolOutput>),
    Stop(u64),
}

struct Job {
    id: u64,
    code: String,
    globals: Map<String, Value>,
    capture: bool,
    output: PathBuf,
    images: Images,
    /// Calls to run together. Closed when the script ends.
    calls: mpsc::UnboundedSender<Vec<Call>>,
    stop: CancellationToken,
    end: oneshot::Sender<End>,
}

/// The images that a script shows, in order: the name of each, and the text that stands for it.
type Images = Arc<Mutex<Vec<(String, String)>>>;

/// Show one more, once. `false` if there are too many.
fn add_image(images: &Images, name: String, text: String) -> bool {
    let mut images = images.lock().unwrap();
    let known = images.iter().any(|(known, _)| *known == name);
    let fits = known || images.len() < MAX_IMAGES;
    if fits && !known {
        images.push((name, text));
    }
    fits
}

/// How a script ended, whether its globals are gone, its `os.exit` code if any, and what it returned.
type End = (Result<(), String>, bool, Option<i32>, Option<Value>);

impl Runtime {
    /// For an agent that goes on with these messages.
    pub(crate) fn after(messages: &[Said]) -> Self {
        let lost = messages.iter().any(|message| match message {
            Said::Assistant(reply) => reply.tool_calls().any(|call| is_name(call.function.name.as_str())),
            // It may tell of globals.
            Said::User { content } => matches!(content.first(), Some(UserContent::Text(text)) if is_summary(&text.text)),
            Said::System { .. } => false,
        });
        Self { lost: lost.into(), ..Self::default() }
    }

    fn engine(&self, tools: &[Arc<dyn Tool>], cwd: &Path) -> std::io::Result<Engine> {
        let mut engine = self.engine.lock().unwrap();
        if engine.is_none() {
            *engine = Some(start(tools.iter().map(|tool| tool.spec()).collect(), cwd.to_owned())?);
        }
        Ok(engine.clone().expect("it was just set"))
    }

    /// Leave a thread that hangs behind, so that the next script gets another.
    fn forget(&self, engine: &Engine) {
        self.engine.lock().unwrap().take_if(|kept| Arc::ptr_eq(&kept.computing, &engine.computing));
    }
}

impl Engine {
    /// For how long the script `id` has computed without a call.
    fn computes(&self, id: u64) -> Option<Duration> {
        self.computing.lock().unwrap().filter(|(at, _)| *at == id).map(|(_, since)| since.elapsed())
    }
}

/// Stops a script, also when the future that waits for it is dropped.
struct Stop {
    id: u64,
    token: CancellationToken,
    messages: blocking::Sender<Message>,
}

impl Drop for Stop {
    fn drop(&mut self) {
        // The first is for a script that computes, the other for one that waits.
        self.token.cancel();
        let _ = self.messages.send(Message::Stop(self.id));
    }
}

fn start(tools: Vec<ToolSpec>, cwd: PathBuf) -> std::io::Result<Engine> {
    let (messages, inbox) = blocking::channel();
    let computing = Computing::default();
    let engine = Engine { messages, computing: Arc::clone(&computing) };
    std::thread::Builder::new().name("lua".into()).spawn(move || {
        let scripts = Rc::new(Scripts {
            tools,
            inbox,
            later: RefCell::default(),
            waiting: RefCell::default(),
            now: RefCell::default(),
            computing,
        });
        loop {
            match State::new(&scripts, &cwd) {
                Ok(state) if state.serve() => {}
                Ok(_) => break,
                Err(error) => match scripts.next() {
                    Some(Message::Start(job)) => drop(job.end.send((Err(message(&error)), true, None, None))),
                    Some(_) => {}
                    None => break,
                },
            }
        }
    })?;
    Ok(engine)
}

/// What came of a script, besides what it printed.
#[derive(Default)]
struct Ran {
    /// What has been changed, for a script that fails halfway.
    done: Vec<String>,
    /// What goes with the images, in their order.
    shown: Vec<String>,
    reads_files: bool,
    /// Images that the script got, and may show itself.
    got: usize,
    /// That the globals are gone, and why.
    lost: Option<&'static str>,
    /// Those to show, with their names in the text.
    images: Vec<(String, String)>,
    exit_code: Option<i32>,
    returned: Option<Value>,
    failure: Option<String>,
}

impl Ran {
    /// Add the results of calls: what each is called, whether it only reads, and whether
    /// it is the tool `read`.
    fn add(&mut self, labels: Vec<String>, reads: &[bool], own: &[bool], results: &[ToolOutput], images: &Images) {
        for ((label, read), result) in labels.into_iter().zip(reads.iter().copied()).zip(results) {
            if !read && (!result.is_error || result.exit_code.is_some() || result.timed_out) {
                self.done.push(label);
            }
        }
        self.reads_files |= results.iter().zip(own).any(|(result, own)| *own && result.images.is_empty());
        for (result, own) in results.iter().zip(own.iter().copied()).filter(|(result, _)| !result.images.is_empty()) {
            if own {
                self.got += 1;
                continue;
            }
            self.shown.push(result.text.clone());
            for name in &result.images {
                if !add_image(images, name.clone(), result.text.clone()) {
                    self.shown.push(format!("[No more than {MAX_IMAGES} images are shown]"));
                    break;
                }
            }
        }
    }

    /// Files are read to be seen, where the middle of what a command prints seldom matters.
    fn max(&self, whole: bool) -> usize {
        if whole { MAX_WHOLE } else if self.reads_files { MAX_BYTES } else { MAX_PRINTED }
    }

    /// The result of the script, which printed `text`, of `max` bytes at most.
    fn output(self, mut text: String, max: usize, whole: bool) -> ToolOutput {
        let Self { mut done, mut shown, got, lost, images, failure, exit_code, returned, reads_files: _ } = self;
        if let Some(lost) = lost.filter(|_| !whole) {
            if !text.is_empty() && !text.ends_with('\n') { text.push('\n'); }
            text += lost;
        }
        let (images, names): (Vec<String>, Vec<String>) = images.into_iter().unzip();
        // Else it could not tell which is which.
        if names.iter().any(|name| !text.contains(name) && !shown.contains(name)) {
            shown.push(format!("[The images, in order: {}]", names.join(", ")));
        }
        if got > 0 && images.is_empty() && !whole {
            shown.push(format!("[Read {got} image{}, but showed none: inspect(image) does]", if got == 1 { "" } else { "s" }));
        }
        if failure.is_none() && text.is_empty() && shown.is_empty() && !whole {
            return ToolOutput::ok("[The script printed nothing]");
        }
        if (failure.is_some() || !shown.is_empty()) && !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        // In the order of the images, whatever the script printed.
        text += &shown.join("\n");
        let Some(failure) = failure else {
            return ToolOutput { images, data: returned.map(Arc::new), ..ToolOutput::ok(text) };
        };
        if !shown.is_empty() {
            text.push('\n');
        }
        text += &format!("[{failure}]");
        if !done.is_empty() && !whole {
            let hidden = done.len().saturating_sub(20);
            done.drain(..hidden);
            let more = if hidden > 0 { format!("{hidden} earlier calls, ") } else { String::new() };
            text += &format!("\n[Already done, and not undone: {more}{}]", done.join(", "));
        }
        if !whole {
            // The failure, and what came after the printed output, are not in `printed`'s cap.
            text = capped(text, max);
        }
        // As a bash command: `os.exit(2)` is exit code 2, not only a failure.
        ToolOutput { images, data: returned.map(Arc::new), exit_code, ..ToolOutput::error(text) }
    }
}

/// Run the script in `arguments`. `call` runs tools, together, and returns
/// their results in the same order. With `whole`, what it printed is not for the
/// model: all of it, without notes, but for the error if there is one.
pub async fn run<F, R>(
    arguments: Value,
    tools: &[Arc<dyn Tool>],
    cwd: &Path,
    runtime: &Runtime,
    cancel: &CancellationToken,
    whole: bool,
    mut call: F,
) -> ToolOutput
where
    F: FnMut(Vec<Call>) -> R + Send,
    R: Future<Output = Vec<ToolOutput>> + Send,
{
    let args: Args = match parse(arguments) {
        Ok(args) => args,
        Err(output) => return output,
    };
    // A file, so that `io.stdout` is one, as scripts expect.
    let output = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => return ToolOutput::error(format!("Could not start the script: {error}")),
    };
    let engine = match runtime.engine(tools, cwd) {
        Ok(engine) => engine,
        Err(error) => return ToolOutput::error(format!("Could not start the script: {error}")),
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let stop = Stop { id, token: CancellationToken::new(), messages: engine.messages.clone() };
    let (calls_tx, mut batches) = mpsc::unbounded_channel();
    let (end_tx, mut end) = oneshot::channel();
    let images = Images::default();
    let job = Job { id, code: args.code, globals: args.globals, capture: args.capture, output: output.path().to_owned(), images: Arc::clone(&images), calls: calls_tx, stop: stop.token.clone(), end: end_tx };
    if engine.messages.send(Message::Start(job)).is_err() {
        runtime.forget(&engine);
        return ToolOutput::error("Lua thread stopped; globals reset");
    }

    let mut ran = Ran { lost: runtime.lost.swap(false, Ordering::Relaxed).then_some("[Lua started anew: globals of scripts before this one are gone]\n"), ..Ran::default() };
    ran.failure = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break Some("Cancelled".to_owned()),
            calls = batches.recv() => {
                let Some(calls) = calls else {
                    break match (&mut end).await {
                        Ok((result, full, code, value)) => {
                            ran.exit_code = code;
                            ran.returned = value;
                            ran.lost = full.then_some("[Lua globals reset: retained memory exceeded 8 MiB]\n").or(ran.lost);
                            result.err()
                        }
                        Err(_) => {
                            runtime.forget(&engine);
                            ran.lost = Some("[Lua globals reset]\n");
                            Some("The script's thread crashed".into())
                        }
                    };
                };
                let labels: Vec<String> = calls.iter().map(|call| label(&call.name, &call.arguments)).collect();
                let reads: Vec<bool> = calls.iter().map(|call| tools.iter().any(|tool| tool.spec().name == call.name && tool.read_only())).collect();
                let own: Vec<bool> = calls.iter().map(|call| call.name == "read").collect();
                let results = call(calls).await;
                ran.add(labels, &reads, &own, &results, &images);
                let _ = engine.messages.send(Message::Results(id, results));
            }
            () = sleep(LOOK) => {
                if engine.computes(id).is_some_and(|time| time >= MAX_COMPUTING) {
                    break Some(format!("Stopped: the script computed for {} s without a call", MAX_COMPUTING.as_secs()));
                }
            }
        }
    };
    drop(stop);
    // Not when it ended by itself, as `end` was read then.
    if ran.failure.is_some() && !end.is_terminated() {
        // Another script may keep the thread busy, and then this one stops later.
        // But a thread stuck inside a library function is left behind.
        if timeout(STOPPING, &mut end).await.is_err() && engine.computes(id).is_some() {
            runtime.forget(&engine);
            ran.lost = Some("[Lua globals reset]\n");
        }
    }
    let max = ran.max(whole);
    let text = printed(output.path(), max).unwrap_or_else(|error| format!("[Could not get the output: {error}]"));
    ran.images = std::mem::take(&mut *images.lock().unwrap());
    ran.output(text, max, whole)
}

/// `text` cut to `max` like the output of a command, as [`printed`] cuts a file.
fn capped(text: String, max: usize) -> String {
    let mut output = Output::new(max);
    if output.push(text.as_bytes()).is_err() {
        return text;
    }
    output.finish().unwrap_or(text)
}

/// What was printed to the file at `path`, cut to `max` like the output of a command.
fn printed(path: &Path, max: usize) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut output = Output::new(max);
    let mut buffer = vec![0; 16 * 1024];
    loop {
        match file.read(&mut buffer)? {
            0 => return output.finish(),
            read => output.push(&buffer[..read])?,
        }
    }
}

/// How much of a call [`log`] has, in characters.
const LOGGED: usize = 200;
/// How many calls of a script it has.
const MAX_LOGGED: usize = 200;

/// In one line, and not too long for [`log`].
fn shortened(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = line.chars().take(LOGGED).collect();
    if short.len() < line.len() { short + "…" } else { short }
}

/// Add a line for a call in a script and how it ended to those of the calls before it.
/// `count` is how many there were with this one.
///
/// It has the text of the script, not what the call was given or why it failed: a script may
/// put a secret into a command, which should not get into a file by that. Which files it
/// used is worth having, though.
pub(crate) fn log(lines: &mut Vec<String>, count: usize, call: &Call, output: &ToolOutput) {
    if count > MAX_LOGGED {
        lines.truncate(MAX_LOGGED);
        lines.push(format!("and {} more", count - MAX_LOGGED));
        return;
    }
    let file = match call.name.as_str() {
        "read" | "write" | "edit" => call.arguments["path"].as_str(),
        "glob" => call.arguments["pattern"].as_str(),
        _ => None,
    };
    let what = file.map_or_else(|| call.source.clone(), |file| format!("{} {}", call.name, shortened(file)));
    let end = match output.exit_code {
        _ if output.timed_out => " [timed out]".into(),
        Some(0) => String::new(),
        Some(code) => format!(" [exit code {code}]"),
        None if output.is_error => " [failed]".into(),
        None => String::new(),
    };
    lines.push(what + &end);
}

/// The argument that says best what a call does.
fn about(arguments: &Value) -> Option<&str> {
    ["path", "pattern", "command", "pane", "task", "tool", "prompt", "code"].iter().find_map(|key| arguments[*key].as_str())
        .or_else(|| arguments["scripts"][0].as_str())
}

/// A short name for a call: the tool and its first argument.
pub(crate) fn label(name: &str, arguments: &Value) -> String {
    let about = about(arguments).unwrap_or_default();
    let line = about.lines().next().unwrap_or_default();
    let short: String = line.chars().take(60).collect();
    let dots = if short.len() < about.len() { "…" } else { "" };
    let more = match arguments["scripts"].as_array().map_or(0, Vec::len) {
        0 | 1 => String::new(),
        scripts => format!(" and {} more", scripts - 1),
    };
    format!("{} {short}{dots}{more}", shown(name)).trim_end().to_owned()
}

/// Whether every script parses, without running any of them: Err is what the model is shown.
///
/// Compilation needs no globals, so a fresh Lua does it, dropped straight after. That cannot
/// touch scripts that are already running, and does not queue behind one that is computing on
/// the engine's thread, as a check there would.
pub(crate) fn syntax(codes: &[&str]) -> Result<(), String> {
    let lua = Lua::new_with(StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8, LuaOptions::default()).map_err(|error| message(&error))?;
    lua.set_memory_limit(MAX_MEMORY).map_err(|error| message(&error))?;
    for (code, number) in codes.iter().zip(1..) {
        if let Err(error) = compile_in(&lua, code) {
            return Err(format!("[Script {number}, which failed]\n[{error}]\nNo script of this call ran."));
        }
    }
    Ok(())
}

/// Whether `code` compiles, without running it. `Err` is what Lua says.
pub(crate) fn compile(code: &str) -> Result<(), String> {
    let lua = Lua::new_with(StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8, LuaOptions::default()).map_err(|error| message(&error))?;
    lua.set_memory_limit(MAX_MEMORY).map_err(|error| message(&error))?;
    compile_in(&lua, code)
}

fn compile_in(lua: &Lua, code: &str) -> Result<(), String> {
    load(lua, code).map(drop).map_err(|error| syntax_text(&error, code))
}

/// Load a script. One that fails on an escape Lua does not have, such as `"grep 'a\|b'"`,
/// is loaded with that backslash kept, as was almost surely meant.
fn load(lua: &Lua, code: &str) -> mlua::Result<mlua::Function> {
    let load = |code: &str| lua.load(code).set_name("=script").set_mode(mlua::chunk::ChunkMode::Text).into_function();
    match load(code) {
        Err(mlua::Error::SyntaxError { message, .. }) if message.contains("invalid escape sequence") => load(&keep_backslashes(code)),
        result => result,
    }
}

/// `code` with the backslash doubled of each unknown escape in a quoted string.
fn keep_backslashes(code: &str) -> String {
    let mut kept = String::with_capacity(code.len() + 16);
    let mut rest = code;
    let mut quote = None;
    while let Some(c) = rest.chars().next() {
        let mut end = c.len_utf8();
        if quote.is_some() {
            if c == '\\' {
                let next = rest[1..].chars().next();
                if next.is_some_and(|next| !next.is_ascii_digit() && !"abfnrtvxzu\\\"'\n\r".contains(next)) {
                    kept.push('\\');
                }
                end += next.map_or(0, char::len_utf8);
            } else if quote == Some(c) {
                quote = None;
            }
        } else if let Some(comment) = rest.strip_prefix("--") {
            let after = long(comment).unwrap_or_else(|| comment.find('\n').map_or("", |at| &comment[at..]));
            end = rest.len() - after.len();
        } else if let Some(after) = long(rest) {
            end = rest.len() - after.len();
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        }
        kept.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    kept
}

/// Past a string or the rest of a comment in long brackets, such as `[=[...]=]`.
pub(crate) fn long(code: &str) -> Option<&str> {
    let inner = code.strip_prefix('[')?;
    let level = inner.len() - inner.trim_start_matches('=').len();
    let inner = inner[level..].strip_prefix('[')?;
    inner.split_once(&format!("]{}]", "=".repeat(level))).map(|(_, rest)| rest)
}

/// A failed load, with what is easily missed in quoted code, such as `a[b[0]]`.
fn syntax_text(error: &mlua::Error, code: &str) -> String {
    let mut text = message(error);
    if matches!(error, mlua::Error::SyntaxError { .. }) && code.contains("[[") && code.contains("]]") {
        text += "\nA [[ string ends at the first ]]. Quote text that has ]] with [=[...]=]";
    }
    if matches!(error, mlua::Error::SyntaxError { .. }) {
        if is_shell(code) {
            text += "\nA script is Lua. Run a shell command with print(bash([=[...]=]).output)";
        } else if has_colon_field(&text, code) {
            text += "\nA Lua table takes = and not a colon, such as {timeout=120}";
        }
    }
    text
}

/// Whether code that does not parse seems to be a shell command, going by how it starts:
/// `git status` and `hostname; pwd` are words where Lua would have a call or an assignment.
fn is_shell(code: &str) -> bool {
    let code = code.trim_start();
    let end = code.find(|c: char| !c.is_alphanumeric() && !"_-./~".contains(c)).unwrap_or(code.len());
    let (word, rest) = code.split_at(end);
    let next = rest.trim_start_matches([' ', '\t']);
    match word {
        "" => false,
        // Both have this loop, but only a shell ends the line before `do`.
        "for" => next.lines().next().is_some_and(|line| line.contains("; do")),
        "and" | "break" | "do" | "else" | "elseif" | "end" | "false" | "function" | "goto" | "if" | "in" | "local" | "nil" | "not" | "or"
        | "repeat" | "return" | "then" | "true" | "until" | "while" => false,
        // JavaScript.
        "const" | "let" | "var" => false,
        // Lua would take the text as an argument.
        "echo" => true,
        _ if word.starts_with("--") => false,
        _ if next.is_empty() || next.starts_with([';', '\n', '|', '&']) => true,
        // `n += 1` is a slip in Lua.
        _ => next.len() < rest.len() && !next.starts_with(['=', ',', '.', ':', '(', '[', '{', '"', '\'']) && !["+=", "-=", "*=", "/="].iter().any(|slip| next.starts_with(slip)),
    }
}

/// Whether Lua gave up at a field like that of `{timeout: 120}`, which it reads as a call of a method.
fn has_colon_field(error: &str, code: &str) -> bool {
    if !error.contains("<name> expected") && !error.contains("function arguments expected") {
        return false;
    }
    let number = error.split(':').nth(1).and_then(|number| number.parse::<usize>().ok());
    let Some(line) = number.and_then(|number| code.lines().nth(number.checked_sub(1)?)) else { return false };
    line.match_indices(':').any(|(at, _)| {
        let before = line[..at].trim_end();
        let start = before.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
        start.len() < before.len() && (start.trim().is_empty() || start.trim_end().ends_with(['{', ',']))
    })
}

/// The error without mlua's own words and the stack.
pub(crate) fn message(error: &mlua::Error) -> String {
    let text = match error {
        mlua::Error::RuntimeError(text) => text.clone(),
        mlua::Error::SyntaxError { message, .. } => message.clone(),
        mlua::Error::CallbackError { cause, .. } => return message(cause),
        other => other.to_string(),
    };
    text.split("\nstack traceback:").next().unwrap_or_default().trim().to_owned()
}

/// The error with its place, also where Lua gives none: when a C function or one of
/// ours raised it, such as `ipairs(nil)` or `json.decode("{")`.
fn placed(error: &mlua::Error) -> String {
    let text = message(error);
    let stack = match error {
        mlua::Error::CallbackError { traceback, .. } => traceback,
        mlua::Error::RuntimeError(text) => text,
        _ => return text,
    };
    let Some((_, stack)) = stack.split_once("stack traceback:\n") else { return text };
    // `error` puts the place there itself, unless it was told not to.
    if stack.trim_start().starts_with("[C]: in function 'error'") {
        return text;
    }
    let place = stack.lines().map(str::trim_start).filter(|frame| !frame.starts_with("[C]:") && !frame.starts_with("odla:")).find_map(|frame| {
        let (place, _) = frame.split_once(": in ")?;
        let (_, line) = place.rsplit_once(':')?;
        line.parse::<usize>().is_ok().then_some(place)
    });
    match place {
        Some(place) if !text.starts_with(&format!("{place}:")) => format!("{place}: {text}"),
        _ => text,
    }
}

pub(crate) fn decode(lua: &Lua, value: &Value) -> mlua::Result<LuaValue> {
    // JSON's null becomes nil, so `if x.y then` works.
    lua.to_value_with(value, mlua::serde::SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false))
}

/// What the thread knows of its scripts, whichever Lua state they are in.
struct Scripts {
    tools: Vec<ToolSpec>,
    inbox: blocking::Receiver<Message>,
    /// What came while a call held up the thread.
    later: RefCell<VecDeque<Message>>,
    /// The scripts that are paused in a call.
    waiting: RefCell<HashMap<u64, Script>>,
    /// The one that runs.
    now: RefCell<Option<Rc<Running>>>,
    computing: Computing,
}

struct Running {
    id: u64,
    code: String,
    calls: mpsc::UnboundedSender<Vec<Call>>,
    stop: CancellationToken,
    images: Images,
    /// Set by os.exit.
    exit: Cell<Option<i32>>,
    /// Keep what the script returns as JSON, rather than print it.
    capture: bool,
    returned: RefCell<Option<Value>>,
}

struct Script {
    running: Rc<Running>,
    coroutine: mlua::Thread,
    /// Its standard output and the like, for prelude.lua.
    place: Table,
    end: oneshot::Sender<End>,
}

fn stopped() -> mlua::Error {
    mlua::Error::runtime("stopped")
}

impl Scripts {
    fn next(&self) -> Option<Message> {
        let later = self.later.borrow_mut().pop_front();
        later.or_else(|| self.inbox.recv().ok())
    }

    /// Saved functions act for the script that runs, never for the one that made them.
    fn now(&self) -> mlua::Result<Rc<Running>> {
        self.now.borrow().clone().ok_or_else(stopped)
    }

    /// Let `running` compute, or none.
    fn set_now(&self, running: Option<&Rc<Running>>) {
        *self.now.borrow_mut() = running.cloned();
        self.set_computing(running.map(|running| running.id));
    }

    fn set_computing(&self, id: Option<u64>) {
        *self.computing.lock().unwrap() = id.map(|id| (id, Instant::now()));
    }

    fn check(&self) -> mlua::Result<()> {
        let now = self.now()?;
        if now.stop.is_cancelled() || now.exit.get().is_some() { Err(stopped()) } else { Ok(()) }
    }

    /// Ask for `jobs` to be run. `false` if there are none.
    fn call(&self, lua: &Lua, jobs: Vec<Table>) -> mlua::Result<bool> {
        let fail = |name: &str, error: String| mlua::Error::runtime(format!("{name}: {error}"));
        let mut calls = Vec::with_capacity(jobs.len());
        for job in jobs {
            let name: String = job.get("name")?;
            let tool = self.tools.iter().find(|tool| tool.name == name).ok_or_else(|| fail(&name, "there is no such function".into()))?;
            let packed: Table = job.get("args")?;
            let mut given = Vec::new();
            for at in 1..=packed.get::<i64>("n")? {
                given.push(to_json(lua, packed.get(at)?)?);
            }
            let arguments = arguments(tool, given).map_err(|error| fail(&name, error))?;
            calls.push(Call { source: source(lua, &self.now()?.code, &name), name, arguments });
        }
        if calls.is_empty() {
            return Ok(false);
        }
        self.now()?.calls.send(calls).map_err(|_| stopped())?;
        Ok(true)
    }

    /// Hold up the thread until the results are there, for a script that Lua
    /// cannot pause where it is, such as in the function given to `table.sort`.
    fn wait(&self) -> mlua::Result<Vec<ToolOutput>> {
        let id = self.now()?.id;
        self.set_computing(None);
        let results = loop {
            match self.inbox.recv() {
                Ok(Message::Results(of, results)) if of == id => break Ok(results),
                Ok(Message::Stop(of)) if of == id => break Err(stopped()),
                Ok(Message::Stop(of)) if self.waiting.borrow().contains_key(&of) => {
                    let script = self.waiting.borrow_mut().remove(&of);
                    if let Some(script) = script {
                        let _ = script.end.send((Err("stopped".into()), false, None, None));
                    }
                }
                Ok(message) => self.later.borrow_mut().push_back(message),
                Err(_) => break Err(stopped()),
            }
        };
        self.set_computing(Some(id));
        results
    }
}

/// The line of `code` that calls the tool `name` now, such as `line 2: bash("make")`.
fn source(lua: &Lua, code: &str, name: &str) -> String {
    let mut main = None;
    for level in 0.. {
        let look = |frame: &mlua::debug::Debug| {
            let source = frame.source();
            (source.source.as_deref() == Some("=script")).then(|| (source.what == "main", frame.current_line()))
        };
        let Some(frame) = lua.inspect_stack(level, look) else { break };
        let Some((is_main, Some(at))) = frame else { continue };
        let Some(line) = at.checked_sub(1).and_then(|at| code.lines().nth(at)) else { continue };
        let line = shortened(line);
        if line.contains(name) {
            return format!("line {at}: {line}");
        }
        // A function of an earlier script has lines of that one, but this one called it.
        if is_main {
            main = Some(format!("{name}, line {at}: {line}"));
        }
    }
    main.unwrap_or_else(|| name.to_owned())
}

/// A Lua state, which lasts until too much is kept in it.
struct State {
    scripts: Rc<Scripts>,
    lua: Lua,
    /// Makes the output and input those of a script.
    enter: mlua::Function,
    /// What a script yields when it waits for the results of its calls.
    pause: Table,
}

impl State {
    fn new(scripts: &Rc<Scripts>, cwd: &Path) -> mlua::Result<Self> {
        // SAFETY: none. Scripts get all of `debug` and can load C modules, and a
        // wrong use of either can crash the process. That is the price of a Lua
        // that works as models know it.
        let lua = unsafe { Lua::unsafe_new_with(StdLib::ALL, LuaOptions::default()) };
        lua.set_memory_limit(MAX_MEMORY)?;
        let globals = lua.globals();
        let json = lua.create_table()?;
        json.set("decode", lua.create_function(|lua, text: String| {
            let value: Value = serde_json::from_str(&text).map_err(|error| mlua::Error::runtime(format!("json.decode: {error}")))?;
            decode(lua, &value)
        })?)?;
        json.set("encode", lua.create_function(|lua, value: LuaValue| to_json(lua, value).map(|value| value.to_string()))?)?;
        globals.set("json", json)?;

        let host = lua.create_table()?;
        host.set("names", scripts.tools.iter().map(|tool| tool.name.clone()).collect::<Vec<_>>())?;
        if std::env::current_dir().ok().as_deref() != Some(cwd) {
            host.set("cwd", cwd)?;
        }
        host.set("show", lua.create_function(|lua, value: LuaValue| show(lua, &value))?)?;
        let of = Rc::clone(scripts);
        host.set("image", lua.create_function(move |_, (name, text)| Ok(add_image(&of.now()?.images, name, text)))?)?;
        let pause = lua.create_table()?;
        host.set("pause", &pause)?;
        let of = Rc::clone(scripts);
        host.set("call", lua.create_function(move |lua, jobs: Vec<Table>| of.call(lua, jobs))?)?;
        let of = Rc::clone(scripts);
        host.set("wait", lua.create_function(move |lua, ()| tables(lua, of.wait()?))?)?;
        let of = Rc::clone(scripts);
        host.set("check", lua.create_function(move |_, ()| of.check())?)?;
        let of = Rc::clone(scripts);
        host.set("exit", lua.create_function(move |_, code: i32| {
            let now = of.now()?;
            now.exit.set(now.exit.get().or(Some(code)));
            Ok(())
        })?)?;
        let enter = lua.load(include_str!("prelude.lua")).set_name("=odla").call(host)?;
        let of = Rc::clone(scripts);
        lua.set_global_hook(HookTriggers::new().every_nth_instruction(CHECK_EVERY), move |_, _| {
            of.check().map(|()| VmState::Continue)
        })?;
        Ok(Self { scripts: Rc::clone(scripts), lua, enter, pause })
    }

    /// Run scripts until Lua has to start anew. `false` when no more can come.
    fn serve(&self) -> bool {
        while let Some(message) = self.scripts.next() {
            let full = match message {
                Message::Start(job) => self.start(job),
                Message::Results(id, results) => {
                    let script = self.scripts.waiting.borrow_mut().remove(&id);
                    script.is_some_and(|script| self.go_on(script, Some(results)))
                }
                Message::Stop(id) => {
                    let script = self.scripts.waiting.borrow_mut().remove(&id);
                    script.is_some_and(|script| self.end(script, Err("stopped".into())))
                }
            };
            if full {
                return true;
            }
        }
        // They refer to the state that goes now.
        self.scripts.waiting.borrow_mut().clear();
        false
    }

    /// This and the next two say whether Lua has to start anew.
    fn start(&self, job: Job) -> bool {
        let prepare = || {
            let main = load(&self.lua, &job.code)?;
            if !job.globals.is_empty() {
                let globals = self.lua.globals();
                for (key, value) in &job.globals {
                    globals.set(key.as_str(), decode(&self.lua, value)?)?;
                }
            }
            let place = self.lua.create_table()?;
            place.set("path", job.output.as_path())?;
            Ok((self.lua.create_thread(main)?, place))
        };
        match prepare() {
            Ok((coroutine, place)) => {
                let running = Rc::new(Running {
                    id: job.id, code: job.code, calls: job.calls, stop: job.stop, images: job.images,
                    exit: Cell::new(None), capture: job.capture, returned: RefCell::default(),
                });
                self.go_on(Script { running, coroutine, place, end: job.end }, None)
            }
            Err(error) => {
                let text = syntax_text(&error, &job.code);
                let _ = job.end.send((Err(text), false, None, None));
                false
            }
        }
    }

    /// Run a script until its next call, or its end.
    fn go_on(&self, script: Script, results: Option<Vec<ToolOutput>>) -> bool {
        self.scripts.set_now(Some(&script.running));
        let paused = self.resume(&script, results);
        self.scripts.set_now(None);
        let result = match (script.running.exit.get(), paused) {
            (Some(0), _) => Ok(()),
            (Some(code), _) => Err(format!("The script ended with os.exit({code})")),
            (None, Ok(true)) => {
                self.scripts.waiting.borrow_mut().insert(script.running.id, script);
                return false;
            }
            (None, Ok(false)) => Ok(()),
            (None, Err(error)) => Err(placed(&error)),
        };
        self.end(script, result)
    }

    /// Whether it waits for a call now.
    fn resume(&self, script: &Script, results: Option<Vec<ToolOutput>>) -> mlua::Result<bool> {
        self.enter.call::<()>(&script.place)?;
        let results = results.map(|results| tables(&self.lua, results)).transpose()?;
        let returned: MultiValue = script.coroutine.resume(results)?;
        if script.coroutine.is_resumable() {
            return match returned.front() {
                Some(LuaValue::Table(table)) if *table == self.pause => Ok(true),
                _ => Err(mlua::Error::runtime("attempt to yield from outside a coroutine")),
            };
        }
        if returned.iter().any(|value| !value.is_nil()) {
            if script.running.capture {
                if let Some(value) = returned.iter().find(|value| !value.is_nil()) {
                    let value = to_json(&self.lua, value.clone())?;
                    *script.running.returned.borrow_mut() = Some(value);
                }
            } else {
                self.lua.globals().get::<mlua::Function>("print")?.call::<()>(returned)?;
            }
        }
        Ok(false)
    }

    fn end(&self, script: Script, result: Result<(), String>) -> bool {
        let Script { running, coroutine, place, end } = script;
        if let Ok(stdout) = place.get::<mlua::AnyUserData>("stdout") {
            let _ = stdout.call_method::<()>("close", ());
        }
        let code = running.exit.get();
        let returned = running.returned.borrow_mut().take();
        drop((running, coroutine, place));
        // Others that are paused would lose more than their globals.
        let full = (self.lua.gc_collect().is_err() || self.lua.used_memory() > MAX_KEPT) && self.scripts.waiting.borrow().is_empty();
        let _ = end.send((result, full, code, returned));
        full
    }
}

/// The results of calls as prelude.lua takes them.
fn tables(lua: &Lua, results: Vec<ToolOutput>) -> mlua::Result<Vec<Table>> {
    results
        .into_iter()
        .map(|result| {
            let table = lua.create_table()?;
            table.set("ok", !result.is_error || result.exit_code.is_some() || result.timed_out)?;
            table.set("text", result.text)?;
            table.set("data", result.data.map(|data| decode(lua, &data)).transpose()?)?;
            // 124 is what the command `timeout` gives.
            table.set("code", if result.timed_out { Some(124) } else { result.exit_code })?;
            table.set("timed_out", result.timed_out)?;
            table.set("path", result.output_path)?;
            table.set("image", result.images.into_iter().next())?;
            Ok(table)
        })
        .collect()
}

pub(crate) fn to_json(lua: &Lua, value: LuaValue) -> mlua::Result<Value> {
    let mut value: Value = lua.from_value(value).map_err(|error| mlua::Error::runtime(message(&error)))?;
    whole_numbers(&mut value);
    Ok(value)
}

/// A value as `print` shows it: tables as JSON when they can be.
fn show(lua: &Lua, value: &LuaValue) -> mlua::Result<String> {
    if let LuaValue::String(text) = value {
        return Ok(text.to_string_lossy());
    }
    if let LuaValue::Table(table) = value
        && table.metatable().is_none_or(|meta| !meta.contains_key("__tostring").unwrap_or_default())
        && let Ok(json) = to_json(lua, value.clone())
    {
        return Ok(json.to_string());
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolCtx, builtin};

    async fn script(dir: &std::path::Path, code: &str, cancel: &CancellationToken) -> ToolOutput {
        in_session(&Runtime::default(), dir, code, cancel).await
    }

    async fn in_session(runtime: &Runtime, dir: &Path, code: &str, cancel: &CancellationToken) -> ToolOutput {
        let tools = builtin(false);
        let ctx = ToolCtx { cwd: dir.into(), env: Default::default(), cancel: cancel.clone(), whole: true, printed: Default::default() };
        run(json!({"code": code}), &tools, dir, runtime, cancel, false, |calls| {
            futures::future::join_all(calls.into_iter().map(|call| {
                let tool = tools.iter().find(|tool| tool.spec().name == call.name).unwrap();
                tool.run(call.arguments, &ctx)
            }))
        })
        .await
    }

    async fn ok(dir: &std::path::Path, code: &str) -> String {
        let output = script(dir, code, &CancellationToken::new()).await;
        assert!(!output.is_error, "{}", output.text);
        output.text
    }

    async fn error(dir: &std::path::Path, code: &str) -> String {
        let output = script(dir, code, &CancellationToken::new()).await;
        assert!(output.is_error, "{}", output.text);
        output.text
    }

    #[tokio::test]
    async fn a_script_can_get_globals_and_give_back_what_it_returned() {
        let dir = tempfile::tempdir().unwrap();
        let tools = builtin(false);
        let runtime = Runtime::default();
        let cancel = CancellationToken::new();
        let output = run(
            json!({"code": "count = count + 1 return {seen = count, list = {1, 2}}", "globals": {"count": 4}, "capture": true}),
            &tools,
            dir.path(),
            &runtime,
            &cancel,
            true,
            |_| async { vec![] },
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.text, "");
        assert_eq!(output.data.as_deref(), Some(&json!({"seen": 5, "list": [1, 2]})));
    }

    #[tokio::test]
    async fn a_script_reads_an_images_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        std::fs::write(dir.path().join("x.png"), &bytes).unwrap();
        let code = "local r = read('x.png') print(r.image ~= nil, r.path ~= nil, r.image:match('%.png$') ~= nil)";
        assert!(ok(dir.path(), code).await.starts_with("true\ttrue\ttrue\n"));
    }

    #[tokio::test]
    async fn workspace_and_checked_commands() {
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            local w = workspace('a [dir]')
            w.write('src/a.txt', 'one')
            w.write('z.txt', 'two')
            w.write('.cache/no.txt', 'hidden')
            w.edit('z.txt', {{old_text='two', new_text='edited'}})
            print(w.read('z.txt'), w.glob('**/*.txt'))
            local opts = {cwd='src', check=true}
            print(w.bash('cat a.txt', opts).output, opts.cwd, #w.glob('missing'))
            print(bash('test -d src').code, pcall(function() assert(load('return 42'))() end))
        "#;
        assert_eq!(ok(dir.path(), code).await, "edited\t[\"src/a.txt\",\"z.txt\"]\none\tsrc\t0\n1\ttrue\n");
        let text = error(dir.path(), "bash('echo bad; exit 7', {check=true}); write('oops', 'x')").await;
        assert!(text.contains("exit code 7") && text.contains("bad"), "{text}");
        assert!(!dir.path().join("oops").exists());
        assert!(error(dir.path(), "parallel({bash, 'exit 3', {check=true}})").await.contains("exit code 3"));
    }

    #[tokio::test]
    async fn globals_last_for_one_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::default();
        let cancel = CancellationToken::new();
        let run = |code| in_session(&runtime, dir.path(), code, &cancel);
        let first = run("local x = 1; t = {2}; w = workspace('.'); function f() print(x + t[1], w.read('a')) end; print('first')").await;
        assert_eq!(first.text, "first\n");
        assert_eq!(run("assert(not x and not store and not recall); write('a','ok'); f()").await.text, "3\tok\n");
        assert_eq!(ok(dir.path(), "print(t)").await, "nil\n");
        assert!(run("error('oops')").await.is_error);
        assert_eq!(run("local tmp = ('x'):rep(9*1024*1024); return t").await.text, "[2]\n");
        assert!(run("big = ('x'):rep(9*1024*1024)").await.text.contains("globals reset"));
        assert_eq!(run("print(t, big)").await.text, "nil\tnil\n");
    }

    #[tokio::test]
    async fn a_call_pauses_only_its_script() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, cancel) = (Runtime::default(), CancellationToken::new());
        let until = "bash('until [ -e go ]; do sleep .01; done')";
        let first = format!("count = 1 local mine = 'a' io.output('a.txt') print('before') {until} print(mine, count) io.write('kept') io.close()");
        // Also from within a coroutine, which itself yields to the script.
        let second = format!("for v in coroutine.wrap(function() coroutine.yield(1) {until} coroutine.yield(2) end) do print(v) end");
        let third = async {
            // Until the others wait.
            while in_session(&runtime, dir.path(), "return count", &cancel).await.text != "1\n" {}
            in_session(&runtime, dir.path(), "count = count + 1 write('go', '') print('third')", &cancel).await
        };
        let (first, second, third) = tokio::join!(
            in_session(&runtime, dir.path(), &first, &cancel),
            in_session(&runtime, dir.path(), &second, &cancel),
            third
        );
        assert_eq!((first.text.as_str(), second.text.as_str(), third.text.as_str()), ("before\na\t2\n", "1\n2\n", "third\n"));
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "kept");
    }

    #[tokio::test]
    async fn stopping_a_script_leaves_the_others_and_the_globals() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, cancel, never) = (Runtime::default(), CancellationToken::new(), CancellationToken::new());
        let other = in_session(&runtime, dir.path(), "kept = 1 bash('until [ -e go ]; do sleep .01; done') return kept", &never);
        let rest = async {
            for code in ["bash('sleep 30')", "while true do end", "table.sort({2, 1}, function() bash('sleep 30') end)"] {
                let cancel = CancellationToken::new();
                let stop = async {
                    sleep(Duration::from_millis(100)).await;
                    cancel.cancel();
                };
                let (output, ()) = tokio::join!(in_session(&runtime, dir.path(), code, &cancel), stop);
                assert_eq!(output.text, "[Cancelled]", "{code}");
            }
            in_session(&runtime, dir.path(), "kept = kept + 1 write('go', '')", &cancel).await
        };
        let (other, rest) = tokio::join!(other, rest);
        assert_eq!((other.text.as_str(), rest.is_error), ("2\n", false));
    }

    #[tokio::test]
    async fn calls_work_where_lua_cannot_pause() {
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            print((("a b"):gsub("%a", function(c) return bash("printf " .. c .. c).output end)))
            local list = {3, 1, 2}
            table.sort(list, function(a, b) return bash("test " .. a .. " -lt " .. b).code == 0 end)
            print(list)
            -- A coroutine that can pause, run from where the script cannot.
            print((("x"):gsub("x", function() return coroutine.wrap(function() return bash("printf y").output end)() end)))
            print(pcall(coroutine.wrap(function() error("oops", 0) end)))
            local co = coroutine.create(function(a) local b = coroutine.yield(a + 1) return b * 2 end)
            print(coroutine.resume(co, 1)) print(coroutine.resume(co, 5)) print(coroutine.resume(co))
        "#;
        assert_eq!(ok(dir.path(), code).await, "aa bb\n[1,2,3]\ny\nfalse\toops\ntrue\t2\ntrue\t10\nfalse\tcannot resume dead coroutine\n");
        assert!(error(dir.path(), "coroutine.yield(1)").await.contains("outside a coroutine"));
    }

    #[tokio::test]
    async fn bash_exposes_the_complete_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            local r = bash('head -c 17000000 /dev/zero')
            assert(r.truncated and #r.output < 17000000)
            local file = assert(io.open(r.path))
            print(file:seek('end'))
            file:close()
            os.remove(r.path)
        "#;
        assert_eq!(ok(dir.path(), code).await, "17000000\n");
    }

    #[tokio::test]
    async fn more_is_shown_of_files_than_of_commands() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), format!("{}\n", "x".repeat(34)).repeat(1000)).unwrap();
        assert_eq!(ok(dir.path(), "io.write(read('f'))").await.len(), 35_000);
        let cut = ok(dir.path(), "io.write(bash('cat f').output)").await;
        assert!(cut.contains("were cut here") && cut.len() < MAX_PRINTED + 300, "{}", cut.len());
    }

    #[tokio::test]
    async fn a_script_reads_edits_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            write("a/b.txt", "one\ntwo\nthree\n")
            edit("a/b.txt", {{old_text = "two", new_text = "2"}})
            print(read("a/b.txt", {offset = 2, limit = 4 / 4}))
            local r = bash("cat a/b.txt; exit 3")
            print(#r.output, r.code, {x = 1, y = {1, 2}}, nil)
            local both = parallel({read, "a/b.txt"}, {bash, "echo hi"})
            print(#both, both[1] == read("a/b.txt"), both[2], bash("exit 1"))
            local list = {}
            for i = 1, 3 do list[i] = {"bash", "echo " .. i} end
            for _, r in ipairs(parallel(list)) do table.insert(list, r) end
            print(#list, tonumber(list[6].output), json.encode(list[4]))
            print(read{path = "a/b.txt", limit = 1})
            print(json.decode('{"a": null, "b": [1]}').a, json.encode({b = {1}}))
            return "end"
        "#;
        assert_eq!(
            ok(dir.path(), code).await,
            "2\n\n12\t3\t{\"x\":1,\"y\":[1,2]}\tnil\n2\ttrue\thi\n\t\n[exit code 1]\n6\t3\t{\"code\":0,\"output\":\"1\\n\",\"truncated\":false}\none\n\nnil\t{\"b\":[1]}\nend\n"
        );
        assert_eq!(ok(dir.path(), "local x = 1").await, "[The script printed nothing]");
        // A script gets all of a file, and no notes in the text.
        std::fs::write(dir.path().join("big"), "x".repeat(300_000)).unwrap();
        std::fs::write(dir.path().join("empty"), "").unwrap();
        assert_eq!(ok(dir.path(), "print(#read('big'), #read('empty'), #bash('cat big').output, #bash('true').output)").await, "300000\t0\t300000\t0\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changes_to_one_file_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::os::unix::fs::symlink("d", dir.path().join("link")).unwrap();
        let code = r#"
            local names, edits = {}, {}
            for i = 1, 40 do
                names[i] = "<" .. i .. ">"
                edits[i] = {edit, i % 2 == 0 and "d/a" or "link/a", {{old_text = names[i], new_text = "done"}}}
            end
            write("d/a", table.concat(names))
            parallel(edits)
            print(select(2, read("d/a"):gsub("done", "")))
            -- In the order given, also when the first one makes the file.
            parallel({write, "link/new/b", "one"}, {edit, "d/new/b", {{old_text = "one", new_text = "two"}}})
            print(read("d/new/b"))
        "#;
        assert_eq!(ok(dir.path(), code).await, "40\ntwo\n");
    }

    #[test]
    fn scripts_of_calls_now_and_before() {
        let of = |arguments: Value| scripts(arguments.as_object().unwrap()).map(|scripts| scripts.join("|"));
        assert_eq!(of(json!({"scripts": ["a", "b"]})).unwrap(), "a|b");
        assert_eq!(of(json!({"scripts": "a"})).unwrap(), "a");
        assert_eq!(of(json!({"code": "a"})).unwrap(), "a");
        for none in [json!({}), json!({"scripts": []}), json!({"scripts": ["a", 1]})] {
            assert_eq!(of(none), None);
        }
        let arguments = json!({"scripts": ["a\n", "b"]});
        assert_eq!(text(NAME, arguments.as_object().unwrap()).unwrap(), "-- Script 1\na\n-- Script 2\nb");
        assert_eq!(text("other", arguments.as_object().unwrap()), None);
        assert_eq!(label(NAME, &arguments), "lua a… and 1 more");
        let single = |script: &str| is_single(json!({"scripts": [script]}).as_object().unwrap());
        assert!(single("print(read('a'))") && !single("bash('ls; pwd')") && !single("bash('a && b')"));
    }

    #[test]
    fn slow_calls_one_after_another_are_told_of() {
        let call = |name: &str| [Call { name: name.into(), arguments: json!({}), source: String::new() }];
        let mut turn = InTurn::default();
        let mut add = |name: &str, seconds| {
            turn.add(&call(name), Duration::from_secs(seconds));
            turn.note()
        };
        assert_eq!(add("bash", 40), None);
        assert_eq!(add("read", 0), None);
        // It may need the change.
        assert_eq!(add("edit", 0), None);
        assert_eq!(add("bash", 30), None);
        let note = add("bash", 12).unwrap();
        assert!(note.contains("2 slow calls") && note.contains("42 s in all") && note.contains("about 30 s"), "{note}");
        assert_eq!(add("write", 0).unwrap(), note);
    }

    #[tokio::test]
    async fn options_can_be_named_in_a_parallel_job() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a"), "one\ntwo\n").unwrap();
        let code = r#"
            local r = parallel(
                {bash, "cat a", cwd="d"},
                {bash, "sleep 20", {cwd="d"}, timeout=1},
                {read, "d/a", offset=2},
                {read, path="d/a", limit=1},
                table.pack(bash, "echo hi"))
            print(r[1].output, r[2].timed_out, r[3], r[4], r[5])
        "#;
        assert_eq!(ok(dir.path(), code).await, "one\ntwo\n\ttrue\ttwo\n\tone\n\thi\n\n");
        assert!(error(dir.path(), "parallel({bash, 'exit 3', check=true})").await.contains("exit code 3"));
    }

    #[tokio::test]
    async fn calls_that_worked_are_kept_when_another_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "text").unwrap();
        let code = r#"
            local jobs = {{read, "a"}, {read, "none"}, {bash, "exit 3", {check=true}}, {bash, "exit 4"}}
            local r = parallel(jobs, {errors=true})
            print(#r, r[1], r[1].error, r[2].error:match("^none: ") ~= nil, r[3].error:match("exit code 3"), r[4].code)
            print(#parallel({read, "none"}, {read, "a"}, {errors=true}), #parallel({}, {errors=true}), #parallel())
            print(pcall(parallel, jobs, {errors=false}))
        "#;
        let text = ok(dir.path(), code).await;
        assert!(text.starts_with("4\ttext\tnil\ttrue\texit code 3\t4\n2\t0\t0\nfalse\tread: none: "), "{text}");
    }

    #[tokio::test]
    async fn inspect_shows_all_of_a_value() {
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            local t = {1, "a\nb\"", nil, 4, x = {}, ["a b"] = true, [0.5] = 1/2, [10] = false, f = print}
            t.x.back = t
            setmetatable(t, {__index = error, __pairs = error, __len = error})
            inspect("as it\nis", nil, 3, t)
            inspect(bash("echo hi; exit 2"), {bash("true")}, {{}, {}})
            inspect()
        "#;
        let text = ok(dir.path(), code).await;
        let (function, rest) = text.split_once("f = ").and_then(|(_, rest)| rest.split_once(", x")).unwrap();
        assert!(function.starts_with("function: "), "{text}");
        assert_eq!(
            text,
            format!("as it\nis\nnil\n3\n{{1, \"a\\nb\\\"\", nil, 4, [0.5] = 0.5, [10] = false, [\"a b\"] = true, f = {function}, x{rest}")
        );
        assert_eq!(rest, " = {back = <itself>}}\nhi\n\n[exit code 2]\n{{code = 0, output = \"\", truncated = false}}\n{{}, {}}\n");
    }

    #[tokio::test]
    async fn write_takes_what_gsub_returns() {
        let dir = tempfile::tempdir().unwrap();
        let code = "write('a', ('one'):gsub('o', '0')) workspace('.').write('b', ('two'):gsub('o', '0')) print(read('a'), read('b'))";
        assert_eq!(ok(dir.path(), code).await, "0ne\ttw0\n");
        for code in ["write('a', 'x', 'a')", "workspace('.').write('a', 'x', 'a')"] {
            assert!(error(dir.path(), code).await.contains("it takes path, content, then nothing more"));
        }
        assert_eq!(std::fs::read_to_string(dir.path().join("a")).unwrap(), "0ne");
    }

    #[tokio::test]
    async fn a_timeout_does_not_end_the_script() {
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            local slow = "echo begun; sleep 30"
            local r = parallel({bash, slow, {timeout=1}}, {bash, "echo hi"})
            print(r[1].timed_out, r[1].code, r[2].timed_out, r[2].output)
            print(r[1])
            print(pcall(bash, slow, {timeout=1, check=true}))
            error("end")
        "#;
        let text = error(dir.path(), code).await;
        assert!(text.starts_with("true\t124\tnil\thi\n\nbegun\n\n[Stopped after 1 s]\nfalse\t"), "{text}");
        assert!(text.contains("not undone: bash echo begun; sleep 30, bash echo hi]"), "{text}");
        let code = "local r = bash('head -c 300000 /dev/zero; sleep 30', {timeout=1}) print(#r.output > 300000, r.truncated)";
        assert_eq!(ok(dir.path(), code).await, "true\tfalse\n");
    }

    #[tokio::test]
    async fn an_error_says_where_and_what_was_done() {
        let dir = tempfile::tempdir().unwrap();
        let text = error(dir.path(), "print('before')\nwrite('x', '1')\nread('none')").await;
        assert!(text.starts_with("before\n[script:3: read: none: "), "{text}");
        assert!(text.ends_with("[Already done, and not undone: write x]"), "{text}");
        assert!(error(dir.path(), "x = = 1").await.contains("script:1:"));
        assert!(!error(dir.path(), "x = = 1").await.contains("[=["));
        let text = error(dir.path(), "write('x', '1')\nwrite('x', [[a[b[0]] = 1]])").await;
        assert!(text.starts_with("[script:2:") && text.contains("[=[...]=]") && !text.contains("Already done"), "{text}");
        assert_eq!(ok(dir.path(), "print([=[a[b[0]] = 1]=])").await, "a[b[0]] = 1\n");
        assert!(error(dir.path(), "read('x', 1, 2)").await.contains("it takes path, then a table with limit, offset"));
        assert!(error(dir.path(), "parallel('x')").await.contains("job 1"));
        assert_eq!(ok(dir.path(), "local good, e = pcall(read, 'none') print(good, type(e))").await, "false\tstring\n");
        // Also where C or odla raised it, in the script or in a file that it runs.
        assert_eq!(error(dir.path(), "\nfor _ in ipairs(nil) do end").await, "[script:2: attempt to index a nil value]");
        assert!(error(dir.path(), "\ntable.sort({1, {}})").await.starts_with("[script:2: attempt to compare"));
        assert!(error(dir.path(), "\njson.decode('{')").await.starts_with("[script:2: json.decode: "));
        std::fs::write(dir.path().join("rows.lua"), "return function(rows)\n  for _ in ipairs(rows) do end\nend").unwrap();
        let text = error(dir.path(), "dofile('rows.lua')(nil)").await;
        assert!(text.contains("rows.lua:2: attempt to index"), "{text}");
        assert_eq!(error(dir.path(), "error('mine', 0)").await, "[mine]");
        // A failure itself is cut like what was printed, not appended whole after it.
        let text = error(dir.path(), "error('begin' .. string.rep('x', 200000) .. 'end', 0)").await;
        assert!(text.starts_with("[begin") && text.ends_with("end]") && text.contains("were cut here") && text.len() < MAX_PRINTED + 300, "{} {}", text.len(), text);
        let text = error(dir.path(), "io.write(string.rep('y', 200000)) error('oops', 0)").await;
        assert!(text.contains("were cut here") && text.len() < MAX_PRINTED + 400, "{} {}", text.len(), text);
    }

    // os.execute/io.popen speak the host shell's syntax (cmd.exe on Windows).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_standard_library_works_as_usual() {
        let dir = tempfile::tempdir().unwrap();
        let files = r#"
            local f = assert(io.open("f.txt", "w"))
            f:write("a\nb\n"):close()
            for line in io.lines("f.txt") do io.write(line, ",") end
            io.stdout:write("out ") io.stderr:write("err ") print(io.type(io.stdout))
            assert(os.rename("f.txt", "g.txt"))
            print(io.open("f.txt"), read("g.txt") == "a\nb\n", os.remove("g.txt"))
            io.output("h.txt") io.write("in a file") io.close() io.output(io.stdout)
            print(read("h.txt"), io.read(), io.read("a"))
            write("mod.lua", "return { x = 5 }") write("run.lua", "return 6")
            print(require("mod").x, dofile("run.lua"), require("cjson").encode({ 1 }))
            print(type(os.time()), os.date("%Y") + 0 > 2000, os.getenv("PATH") ~= nil, type(debug.traceback()))
            print(type(debug.sethook), type(debug.getregistry()), type(package.loadlib), package.cpath ~= "")
        "#;
        let text = ok(dir.path(), files).await;
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "a,b,out err file");
        assert!(lines[1].starts_with("nil\t") && lines[1].ends_with("\ttrue\ttrue"), "{text}");
        assert_eq!(lines[2..], ["in a file\tnil\t", "5\t6\t[1]", "number\ttrue\ttrue\tstring", "function\ttable\tfunction\ttrue"]);

        let commands = r#"
            print(os.execute("pwd >&2; echo out; exit 3"))
            local p = io.popen("echo one; echo two; echo noise >&2; exit 2")
            for line in p:lines() do io.write(line, ";") end
            print(p:close())
            local w = io.popen("tr a-z A-Z", "w")
            w:write("shout\n")
            print(w:close())
        "#;
        let text = ok(dir.path(), commands).await;
        let here = dir.path().canonicalize().unwrap();
        assert_eq!(
            text,
            format!("{}\nout\nnil\texit\t3\nnoise\none;two;nil\texit\t2\nSHOUT\ntrue\texit\t0\n", here.display())
        );

        // A generator may call tools.
        let generator = r#"
            local files = coroutine.wrap(function() for i = 1, 3 do coroutine.yield(bash("echo " .. i).output) end end)
            for text in files do io.write((text:gsub("\n", " "))) end
        "#;
        assert_eq!(ok(dir.path(), generator).await, "1 2 3 ");
        assert_eq!(ok(dir.path(), "print(1) pcall(os.exit) print(2)").await, "1\n");
        assert!(error(dir.path(), "coroutine.wrap(function() os.exit(4) end)() print(2)").await.starts_with("[The script ended with os.exit(4)"));
        let output = script(dir.path(), "print('x') os.exit(3)", &CancellationToken::new()).await;
        assert_eq!((output.exit_code, output.is_error), (Some(3), true), "{}", output.text);
    }

    #[test]
    fn syntax_of_a_batch_is_checked_without_running_it() {
        // `error` would fail at once if run, so parsing it proves nothing ran.
        assert!(syntax(&["error('boom')", "write('x', '1')"]).is_ok());
        // An undefined name is a runtime matter, not syntax.
        assert!(syntax(&["nosuchtool('x')"]).is_ok());
        let text = syntax(&["write('x', '1')", "local x = = 1"]).unwrap_err();
        assert!(text.starts_with("[Script 2, which failed]\n[script:1:") && text.ends_with("No script of this call ran."), "{text}");
        let text = syntax(&["write('x', [[a[b[0]] = 1]])"]).unwrap_err();
        assert!(text.contains("[=[...]=]"), "{text}");
    }

    #[test]
    fn mistakes_from_other_languages_get_a_hint() {
        let hint = |code: &str| {
            let text = compile(code).unwrap_err();
            (text.contains("A script is Lua"), text.contains("takes = and not a colon"))
        };
        for code in [
            "git status", "hostname; git log -3", "cd ~/a && FOO=1 make (x)", "scripts/check.sh a=b\necho done", "echo 'a'; git log",
            "for f in $(ls); do echo \"$f\"; done",
        ] {
            assert_eq!(hint(code), (true, false), "{code}");
        }
        for code in [
            "bash('a', {timeout:120})", "bash('a', {cwd: dir})", "bash('a', {cwd='b', timeout: 5})", "local o = {\n  cwd: 'a',\n}",
        ] {
            assert_eq!(hint(code), (false, true), "{code}");
        }
        for code in ["local x = = 1", "n += 1", "const a = 1", "print('a' 'b')", "for _, x in ipairs(a) print(x) end", "-- git status\nx = = 1", "x = a:1"] {
            assert_eq!(hint(code), (false, false), "{code}");
        }
    }

    #[tokio::test]
    async fn unknown_escapes_keep_their_backslash() {
        let dir = tempfile::tempdir().unwrap();
        // The known ones in the same script stay as they are.
        let code = r#"print("a\|b\.c\\|\t\65\"\$", 'é\é\'\(') -- "\|
            print([[\|"]], [=[\.]]]=]) --[[ '\| ]] print("\[")"#;
        assert_eq!(ok(dir.path(), code).await, "a\\|b\\.c\\|\tA\"\\$\té\\é'\\(\n\\|\"\t\\.]]\n\\[\n");
        assert!(syntax(&[code]).is_ok());
        // Another mistake is still told, with its line.
        let text = syntax(&["print('\\|')\nx = = 1"]).unwrap_err();
        assert!(text.contains("script:2:") && !text.contains("escape"), "{text}");
    }

    #[tokio::test]
    async fn an_endless_script_can_be_stopped() {
        let dir = tempfile::tempdir().unwrap();
        for code in [
            "while true do end",
            "while true do pcall(function() while true do end end) end",
            "while true do coroutine.resume(coroutine.create(function() while true do end end)) end",
            "coroutine.wrap(function() while true do end end)()",
            "os.execute('sleep 30')",
            "io.popen('sleep 30')",
            "bash('sleep 30')",
            // Stuck in the library, where the thread cannot be stopped.
            "print(1) string.find(string.rep('a', 40000), string.rep('a-', 30) .. 'b')",
        ] {
            let cancel = CancellationToken::new();
            let started = Instant::now();
            let stop = async {
                sleep(Duration::from_millis(100)).await;
                cancel.cancel();
            };
            let (output, ()) = tokio::join!(script(dir.path(), code, &cancel), stop);
            assert!(output.is_error && output.text.contains("Cancelled"), "{code}: {}", output.text);
            assert!(started.elapsed() < Duration::from_secs(5), "{code}");
        }
        assert!(error(dir.path(), "local t = {} while true do t[#t + 1] = string.rep('x', 1e6) .. #t end").await.contains("memory"));
    }

    #[test]
    fn calls_are_logged_in_a_line_each() {
        let mut lines = Vec::new();
        let mut add = |count, name: &str, arguments, output: &ToolOutput| {
            log(&mut lines, count, &Call { name: name.into(), arguments, source: "line 1: x".into() }, output);
        };
        add(1, "read", json!({"path": format!("a\n{}", "é".repeat(300))}), &ToolOutput::ok(""));
        add(2, "write", json!({"path": "b", "content": "secret"}), &ToolOutput::error("secret"));
        add(3, "glob", json!({"pattern": "*.rs"}), &ToolOutput::ok(""));
        add(4, "bash", json!({"command": "secret"}), &ToolOutput::error("secret"));
        for count in 5..=300 {
            add(count, "mcp", json!({"path": "secret"}), &ToolOutput::ok(""));
        }
        assert_eq!(lines[0], format!("read a {}…", "é".repeat(198)));
        assert_eq!(lines[1..5], ["write b [failed]", "glob *.rs", "line 1: x [failed]", "line 1: x"]);
        assert_eq!((lines.len(), lines[200].as_str()), (201, "and 100 more"));
    }

    #[tokio::test]
    async fn a_call_knows_its_line_but_not_what_is_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, cancel, tools) = (Runtime::default(), CancellationToken::new(), builtin(false));
        let mut sources = Vec::new();
        for code in [
            "\n\nfunction old()\n  bash('true')\nend",
            "local token = 'sec' .. 'ret'\n  bash('echo ' ..\n token)\nlocal function go(x)\n  bash(x)\nend\ngo(token)\n\
             coroutine.wrap(function() bash(token) end)()\nold()\nlocal run = bash\nrun(token)\nparallel({\n  {bash, token},\n})\n\
             table.sort({2, 1}, function() bash(token) end)\nreturn bash(token)",
        ] {
            let output = run(json!({"code": code}), &tools, dir.path(), &runtime, &cancel, false, |calls| {
                sources.extend(calls.iter().map(|call| call.source.clone()));
                std::future::ready(calls.iter().map(|_| ToolOutput::ok("")).collect())
            }).await;
            assert!(!output.is_error, "{}", output.text);
        }
        assert_eq!(sources, [
            "line 2: bash('echo ' ..",
            "line 5: bash(x)",
            "line 8: coroutine.wrap(function() bash(token) end)()",
            "bash, line 9: old()",
            "bash, line 11: run(token)",
            "bash, line 12: parallel({",
            "line 15: table.sort({2, 1}, function() bash(token) end)",
            // Nothing is left of where a tail call was made.
            "bash",
        ]);
    }

    #[tokio::test]
    async fn the_example_of_the_description_works() {
        assert!(spec(&[]).description.contains(EXAMPLE));
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in [("src/client.rs", "the client"), ("tests/a_retry.rs", "a test")] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let example: Map<String, Value> = serde_json::from_str(EXAMPLE).unwrap();
        let example = scripts(&example).unwrap();
        assert_eq!(example.len(), 3);
        assert_eq!(ok(dir.path(), example[0]).await, "the client\n");
        // There is no repository, so git only complains.
        ok(dir.path(), example[1]).await;
        assert_eq!(ok(dir.path(), example[2]).await, "tests/a_retry.rs\ta test\n");
    }

    #[test]
    fn other_tools_are_described_by_their_schema() {
        let tool = ToolSpec {
            name: "search".into(),
            description: "Search the web.".into(),
            parameters: json!({"properties": {"count": {"description": "How many"}, "query": {}}, "required": ["query"]}),
        };
        assert_eq!(describe(&tool), "- search(query, {count=}): Search the web.\n  count: How many");
        assert_eq!(arguments(&tool, vec![json!("q"), json!({"count": 2})]).unwrap(), json!({"query": "q", "count": 2}));
    }

    #[test]
    fn the_output_of_a_script_says_what_else_came_of_it() {
        let of = |ran: Ran, text: &str| ran.output(text.into(), MAX_PRINTED, false);
        assert_eq!(of(Ran::default(), "").text, "[The script printed nothing]");
        assert_eq!(of(Ran { lost: Some("[gone]\n"), ..Ran::default() }, "a").text, "a\n[gone]\n");
        assert_eq!(of(Ran { got: 2, ..Ran::default() }, "a").text, "a\n[Read 2 images, but showed none: inspect(image) does]");

        let images = vec![("1.png".to_owned(), "one".to_owned()), ("2.png".to_owned(), "two".to_owned())];
        let output = of(Ran { images, got: 2, ..Ran::default() }, "one");
        assert_eq!((output.text.as_str(), output.images.len()), ("one\n[The images, in order: one, two]", 2));

        let failed = || Ran { failure: Some("bad".into()), exit_code: Some(2), done: (1..=22).map(|n| n.to_string()).collect(), ..Ran::default() };
        let output = of(failed(), "a");
        assert!(output.is_error && output.exit_code == Some(2));
        assert!(output.text.starts_with("a\n[bad]\n[Already done, and not undone: 2 earlier calls, 3, 4, "), "{}", output.text);
        // For a program, only what was printed and the error.
        assert_eq!(failed().output("a".into(), MAX_WHOLE, true).text, "a\n[bad]");
    }
}
