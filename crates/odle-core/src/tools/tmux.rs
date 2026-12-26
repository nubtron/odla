//! Work in tmux panes: long commands, and other agents.
//!
//! tmux keeps everything about them. A pane stays when its command ends, and
//! holds the output and the exit code; other facts are options of the pane.
//! So they cost this process nothing, outlive it, and the user can see them.

use std::ffi::OsStr;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep};

use super::bash::Output;
use super::{MAX_BYTES, MAX_WHOLE, Tool, ToolCtx, ToolOutput, ToolSpec, parse};
use crate::extension::Host;
use crate::{session, trust};

/// Set for an agent that another one started, to the session of that one.
pub const CHILD: &str = "ODLE_CHILD";
/// What an odle last came to, on its own pane: `done` and its session's file,
/// or `failed` and the error. Not set while it works.
pub const RESULT: &str = "@odle_result";
/// On a pane opened here: the pane of the odle that did.
const OWNER: &str = "@odle_owner";
/// On a pane whose result was collected: when, in milliseconds. Such panes are
/// closed when another opens, except for the last agents.
pub const SEEN: &str = "@odle_seen";

/// On a pane with an odle: `ready`, `working`, or `done-unseen` when the work
/// ended out of view. The name is the one pi's extension uses, so what shows
/// pi's status shows ours.
pub const STATUS: &str = "@pi_agent_status";
/// On the pane of an agent opened here: the name of its [`Kind`] and its task.
const AGENT: &str = "@odle_agent";
/// How much of the task that has, in characters.
const ABOUT: usize = 200;

/// How many agents stay open after their reply was collected. The model closes
/// those it is done with; this is for when it forgets.
const KEEP: usize = 50;
const DEFAULT_TIMEOUT: u64 = 600;
const FIRST_LOOK: Duration = Duration::from_millis(50);
const LAST_LOOK: Duration = Duration::from_secs(1);

/// An agent that this one can start, as a tool.
pub struct Kind {
    pub name: &'static str,
    /// What to use it for. How to is added.
    pub about: String,
    /// The command that starts it, to which the task is added.
    pub command: Vec<String>,
    /// The argument for the project this one is in, with the answer about
    /// trust. In another project, that one's own answer counts.
    pub trust: &'static str,
    /// Whether it can be started in another directory.
    pub elsewhere: bool,
}

/// The tools for the tmux pane this process is in; none outside tmux.
pub fn tools(agents: Vec<Kind>, host: Host) -> Vec<Arc<dyn Tool>> {
    let Some(pane) = pane() else { return Vec::new() };
    // One at a time, so that two do not both open a window.
    let opening = Arc::new(Mutex::new(()));
    let mut tools: Vec<Arc<dyn Tool>> =
        vec![Arc::new(Run { pane: pane.clone(), opening: Arc::clone(&opening) }), Arc::new(Wait)];
    tools.extend(agents.into_iter().map(|kind| {
        Arc::new(Agent { pane: pane.clone(), opening: Arc::clone(&opening), kind, host: host.clone() }) as _
    }));
    tools
}

/// The id of the tmux pane this process is in.
pub fn pane() -> Option<String> {
    std::env::var_os("TMUX").filter(|tmux| !tmux.is_empty())?;
    std::env::var("TMUX_PANE").ok().filter(|pane| is_id(pane))
}

fn is_id(pane: &str) -> bool {
    pane.strip_prefix('%').is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// `text` as one word of a shell command.
pub fn quote(text: &OsStr) -> Vec<u8> {
    let mut out = vec![b'\''];
    for byte in text.as_bytes() {
        match byte {
            b'\'' => out.extend_from_slice(b"'\\''"),
            _ => out.push(*byte),
        }
    }
    out.push(b'\'');
    out
}

async fn tmux(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("tmux").args(args).kill_on_drop(true).output().await.context("running tmux")?;
    if !output.status.success() {
        bail!("tmux {}: {}", args[0], String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n').to_owned())
}

/// Write a script that runs `command` as `bash` here would. A new pane has the
/// environment tmux was started with, not this process's, and passing ours as
/// arguments would show any keys in it to other users.
fn script(owner: &str, command: &[u8], child: Option<&Child>) -> std::io::Result<PathBuf> {
    let mut text = b"rm -f \"$0\"\n".to_vec();
    for (name, value) in std::env::vars_os() {
        let bytes = name.as_bytes();
        let valid = bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            && bytes.first().is_some_and(|byte| !byte.is_ascii_digit());
        // These belong to the pane and its shell, some of them read-only.
        let own = [&b"TMUX"[..], b"TERM", b"BASH"].iter().any(|start| bytes.starts_with(start))
            || matches!(bytes, b"PWD" | b"OLDPWD" | b"SHLVL" | b"SHELLOPTS" | b"UID" | b"EUID" | b"PPID" | b"_");
        if valid && !own {
            text.extend_from_slice(b"export ");
            text.extend_from_slice(bytes);
            text.push(b'=');
            text.extend(quote(&value));
            text.push(b'\n');
        }
    }
    if let Some(child) = child {
        text.extend_from_slice(format!("export {CHILD}=").as_bytes());
        text.extend(quote(OsStr::new(&child.parent)));
        text.extend_from_slice(format!("\ntmux set -p -t \"$TMUX_PANE\" {AGENT} ").as_bytes());
        text.extend(quote(OsStr::new(&child.about)));
        text.push(b'\n');
    }
    // Before the command can end.
    text.extend_from_slice(
        format!(
            "tmux set -p -t \"$TMUX_PANE\" remain-on-exit on \\; set -p -t \"$TMUX_PANE\" remain-on-exit-format '' \\; \
             set -p -t \"$TMUX_PANE\" {OWNER} '{owner}'\nexec bash -c "
        )
        .as_bytes(),
    );
    text.extend(quote(OsStr::from_bytes(command)));
    text.push(b'\n');
    // Only the user can read it.
    let mut file = tempfile::Builder::new().prefix("odle-pane-").tempfile()?;
    file.write_all(&text)?;
    Ok(file.keep().map_err(|error| error.error)?.1)
}

/// What is special about a pane with an agent.
struct Child {
    /// The session that gets what it comes to.
    parent: String,
    /// For [`AGENT`].
    about: String,
}

/// `kind` and the start of `task`, in one line. A last `;` would end the tmux
/// command, and a NUL cannot be in one.
fn about(kind: &str, task: &str) -> String {
    let task: String = task.split_whitespace().collect::<Vec<_>>().join(" ").replace('\0', "").chars().take(ABOUT).collect();
    format!("{kind} {}", task.trim_end_matches(';'))
}

/// Run `command` in a new pane, in a window next to the one `owner` is in.
async fn open(owner: &str, cwd: &Path, command: &[u8], child: Option<&Child>) -> anyhow::Result<String> {
    let script = script(owner, command, child)?;
    let result = place(owner, cwd, &script).await;
    if result.is_err() {
        let _ = std::fs::remove_file(&script);
    }
    let pane = result?;
    // After opening, so that the window stays where it is.
    while tidy(owner).await.unwrap_or(false) {}
    Ok(pane)
}

/// Close what is no longer needed of the panes with collected results, and say
/// whether any was: with an agent go the panes that it opened.
async fn tidy(owner: &str) -> anyhow::Result<bool> {
    let format = format!(
        "#{{pane_id}}|#{{session_id}}|#{{{OWNER}}}|#{{{SEEN}}}|#{{window_active}}#{{?session_attached,1,0}}|#{{pane_dead}}|#{{?{RESULT},1,0}}"
    );
    let panes = tmux(&["list-panes", "-a", "-F", &format]).await?;
    let mut closed = false;
    for pane in unneeded(&panes, owner) {
        closed |= tmux(&["kill-pane", "-t", pane]).await.is_ok();
    }
    Ok(closed)
}

/// Those to close, of `panes` as [`tidy`] lists them.
fn unneeded<'a>(panes: &'a str, owner: &str) -> Vec<&'a str> {
    let panes: Vec<Vec<&str>> = panes.lines().map(|line| line.split('|').collect()).filter(|pane: &Vec<_>| pane.len() == 7).collect();
    let Some(session) = panes.iter().find(|pane| pane[0] == owner).map(|pane| pane[1]) else { return Vec::new() };
    let mut close = Vec::new();
    let mut agents = Vec::new();
    for pane in panes.iter().filter(|pane| pane[1] == session && !pane[2].is_empty() && !pane[3].is_empty()) {
        if pane[2] == owner && pane[5..] == ["0", "1"] {
            agents.push(pane);
        } else if pane[2] == owner || !panes.iter().any(|other| other[0] == pane[2]) {
            close.push(pane);
        }
    }
    // The last ones can be asked more.
    agents.sort_by_key(|pane| std::cmp::Reverse(pane[3].parse::<u128>().unwrap_or_default()));
    close.extend(agents.into_iter().skip(KEEP));
    // Someone may be reading a pane that is in view, or typing to the agent in it.
    close.into_iter().filter(|pane| pane[4] != "11").map(|pane| pane[0]).collect()
}

async fn place(owner: &str, cwd: &Path, script: &Path) -> anyhow::Result<String> {
    let (cwd, script) = (cwd.to_string_lossy(), script.to_string_lossy());
    let rest = ["-c", &cwd, "-P", "-F", "#{pane_id}", "bash", &script];
    let ours = format!("#{{==:#{{{OWNER}}},{owner}}}");
    // Split the largest rather than set a layout, which would also move panes
    // that are not from here.
    let format = "#{e|*:#{pane_width},#{pane_height}} #{?#{e|>:#{pane_width},#{e|*:#{pane_height},4}},-h,-v} #{pane_id}";
    let panes = tmux(&["list-panes", "-s", "-t", owner, "-f", &ours, "-F", format]).await?;
    let largest = panes.lines().filter_map(|line| {
        let (area, rest) = line.split_once(' ')?;
        Some((area.parse::<u32>().ok()?, rest.split_once(' ')?))
    });
    if let Some((_, (direction, beside))) = largest.max_by_key(|(area, _)| *area) {
        // Fails when there is no room, and then another window has some.
        if let Ok(pane) = tmux(&[&["split-window", "-d", direction, "-t", beside], &rest[..]].concat()).await {
            return Ok(pane);
        }
    }
    let window = tmux(&["display-message", "-p", "-t", owner, "#{window_id} #{window_name}"]).await?;
    let (window, name) = window.split_once(' ').context("tmux did not name the window")?;
    let name = format!("{name}/jobs");
    tmux(&[&["new-window", "-d", "-a", "-t", window, "-n", &name], &rest[..]].concat()).await
}

/// An agent that was started here, with those that it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentPane {
    pub pane: String,
    /// The name of its [`Kind`].
    pub kind: String,
    /// The start of its task.
    pub task: String,
    pub state: AgentState,
    pub agents: Vec<AgentPane>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    Starting,
    Working,
    /// It has a reply that was not collected yet.
    Done,
    Failed,
    /// It has nothing to do, or was stopped.
    Idle,
    /// It was quit.
    Ended,
}

/// The agents that work for the one in the pane `owner`, those that wait for
/// their own, and those with a result that is not collected yet. None when
/// nobody works.
pub async fn working_agents(owner: &str) -> anyhow::Result<Vec<AgentPane>> {
    // The task is last, as it can have a `|` in it.
    let format =
        format!("#{{pane_id}}|#{{{OWNER}}}|#{{pane_dead}}|#{{{STATUS}}}|#{{=4:{RESULT}}}|#{{?{SEEN},1,}}|#{{{AGENT}}}");
    let panes = tmux(&["list-panes", "-a", "-f", &format!("#{{{AGENT}}}"), "-F", &format]).await?;
    let (agents, working) = tree(&panes, owner);
    Ok(if working { agents } else { Vec::new() })
}

/// Those of `owner`, of `panes` as [`working_agents`] lists them, and whether
/// any works.
fn tree(panes: &str, owner: &str) -> (Vec<AgentPane>, bool) {
    let mut found = Vec::new();
    let mut any = false;
    for line in panes.lines() {
        let fields: Vec<&str> = line.splitn(7, '|').collect();
        let [pane, of, dead, status, result, seen, about] = fields[..] else { continue };
        if of != owner || pane == owner {
            continue;
        }
        let state = match (dead, status, result) {
            ("1", ..) => AgentState::Ended,
            (_, "working", _) => AgentState::Working,
            (_, _, "done") if seen.is_empty() => AgentState::Done,
            (_, _, "fail") if seen.is_empty() => AgentState::Failed,
            (_, "", "") => AgentState::Starting,
            _ => AgentState::Idle,
        };
        let (agents, below) = tree(panes, pane);
        let working = below || matches!(state, AgentState::Starting | AgentState::Working);
        any |= working;
        if working || !agents.is_empty() || matches!(state, AgentState::Done | AgentState::Failed) {
            let (kind, task) = about.split_once(' ').unwrap_or((about, ""));
            found.push(AgentPane { pane: pane.into(), kind: kind.into(), task: task.into(), state, agents });
        }
    }
    // The order they were opened in, not that of the windows.
    found.sort_by_key(|agent| agent.pane[1..].parse::<u64>().unwrap_or_default());
    (found, any)
}

struct Run {
    pane: String,
    opening: Arc<Mutex<()>>,
}

#[derive(Deserialize)]
struct RunArgs {
    command: String,
}

#[async_trait]
impl Tool for Run {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tmux_run".into(),
            description: "Start a bash command in a new tmux pane, in the background, and return the pane's id, such \
                          as %5. For servers, and for what takes more than a minute or two. The user can see it, and \
                          it goes on when you stop. Use the `tmux` command to look at its screen, type into it or \
                          close it."
                .into(),
            parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
        }
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: RunArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let _one = self.opening.lock().await;
        opened(open(&self.pane, &ctx.cwd, args.command.as_bytes(), None).await)
    }
}

fn opened(result: anyhow::Result<String>) -> ToolOutput {
    match result {
        Ok(pane) => ToolOutput::ok(pane),
        Err(error) => ToolOutput::error(format!("Could not open a pane: {error:#}")),
    }
}

struct Agent {
    pane: String,
    opening: Arc<Mutex<()>>,
    kind: Kind,
    host: Host,
}

#[derive(Deserialize)]
struct AgentArgs {
    task: String,
    cwd: Option<String>,
}

#[async_trait]
impl Tool for Agent {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({"task": {"type": "string"}});
        let place = if self.kind.elsewhere {
            properties["cwd"] = json!({
                "type": "string",
                "description": "The directory to work in (default here). Set it for work in another repository or \
                                worktree: the agent then follows the AGENTS.md files and skills from there, not those from here"
            });
            ""
        } else {
            "works in the same directory and "
        };
        ToolSpec {
            name: self.kind.name.into(),
            description: format!(
                "{} It runs in a new tmux pane. Returns the pane's id without waiting; tmux_wait gives its final \
                 reply. It {place}knows nothing of this conversation, so tell it all it needs. After its reply it \
                 stays open for more questions about its work; `tmux kill-pane -t` closes it when you have none.",
                self.kind.about
            ),
            parameters: json!({"type": "object", "properties": properties, "required": ["task"]}),
        }
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: AgentArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let cwd = match args.cwd.filter(|_| self.kind.elsewhere).map(|cwd| ctx.resolve(&cwd)) {
            // tmux would take the home directory instead of one that is not there.
            Some(cwd) => match cwd.canonicalize() {
                Ok(cwd) if cwd.is_dir() => cwd,
                Ok(_) => return ToolOutput::error(format!("{} is not a directory", cwd.display())),
                Err(error) => return ToolOutput::error(format!("{}: {error}", cwd.display())),
            },
            None => ctx.cwd.clone(),
        };
        let trust = (trust::root(&cwd) == trust::root(&ctx.cwd)).then_some(self.kind.trust);
        let mut command = b"exec".to_vec();
        for word in self.kind.command.iter().map(String::as_str).chain(trust).chain(["--", &args.task]) {
            command.push(b' ');
            command.extend(quote(OsStr::new(word)));
        }
        let parent = self.host.session().map(|(id, _)| id).unwrap_or_default();
        let child = Child { parent, about: about(self.kind.name, &args.task) };
        let _one = self.opening.lock().await;
        opened(open(&self.pane, &cwd, &command, Some(&child)).await)
    }
}

struct Wait;

#[derive(Deserialize)]
struct WaitArgs {
    pane: String,
    timeout: Option<u64>,
}

enum State {
    Working,
    /// The command ended, with this exit code.
    Ended(i32),
    /// An odle came to this [`RESULT`].
    Result(String),
}

#[async_trait]
impl Tool for Wait {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tmux_wait".into(),
            description: "Wait until the command in a pane from tmux_run ends, and return its output and exit code. \
                          For a pane with an agent, wait until it is done and return its reply."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pane": {"type": "string", "description": "The pane's id, such as %5"},
                    "timeout": {
                        "type": "integer", "minimum": 1,
                        "description": format!("Seconds to wait (default {DEFAULT_TIMEOUT}). The command goes on after that")
                    }
                },
                "required": ["pane"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: WaitArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        if !is_id(&args.pane) {
            return ToolOutput::error(format!("`{}` is not a pane's id, such as %5", args.pane));
        }
        wait(&args.pane, args.timeout.unwrap_or(DEFAULT_TIMEOUT).max(1), ctx)
            .await
            .unwrap_or_else(|error| ToolOutput::error(format!("{error:#}")))
    }
}

async fn wait(pane: &str, seconds: u64, ctx: &ToolCtx) -> anyhow::Result<ToolOutput> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut pause = FIRST_LOOK;
    let state = loop {
        let state = state(pane).await?;
        if !matches!(state, State::Working) {
            break state;
        }
        if Instant::now() >= deadline {
            return Ok(ToolOutput::error(format!(
                "{}\n[Still running in {pane} after {seconds} s]",
                screen(pane, false).await?
            )));
        }
        tokio::select! {
            () = ctx.cancel.cancelled() => return Ok(ToolOutput::error(format!("[Cancelled. It goes on in {pane}]"))),
            () = sleep(pause.min(deadline - Instant::now())) => {}
        }
        pause = (pause * 2).min(LAST_LOOK);
    };
    let (text, code) = match state {
        State::Result(result) => match result.split_once(' ') {
            Some(("done", path)) => (session::last_reply(Path::new(path))?, 0),
            _ => bail!("the agent {result}"),
        },
        State::Ended(code) => (screen(pane, ctx.whole).await?, code),
        State::Working => unreachable!("the loop goes on"),
    };
    set_seen(pane).await;
    Ok(match code {
        _ if ctx.whole => ToolOutput { text, data: None, is_error: code != 0, exit_code: Some(code), timed_out: false, output_path: None, images: Vec::new() },
        0 if text.is_empty() => ToolOutput::ok("[No output]"),
        0 => ToolOutput::ok(text),
        _ => ToolOutput::error(format!("{text}\n[exit code {code}]")),
    })
}

/// Whether the result in `pane` was collected.
pub(crate) async fn is_seen(pane: &str) -> bool {
    is_id(pane) && tmux(&["show-options", "-pqv", "-t", pane, SEEN]).await.is_ok_and(|seen| !seen.is_empty())
}

pub(crate) async fn set_seen(pane: &str) {
    if is_id(pane) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().to_string();
        let _ = tmux(&["set", "-p", "-t", pane, SEEN, &now]).await;
    }
}

/// Forget what the agent in `pane` came to, as it is about to go on.
pub(crate) async fn clear_result(pane: &str) {
    if is_id(pane) {
        let _ = tmux(&["set", "-pu", "-t", pane, RESULT, ";", "set", "-pu", "-t", pane, SEEN]).await;
    }
}

async fn state(pane: &str) -> anyhow::Result<State> {
    let format = format!("#{{pane_dead}}|#{{pane_dead_status}}|#{{pane_dead_signal}}|#{{{RESULT}}}");
    let line = tmux(&["list-panes", "-a", "-f", &format!("#{{==:#{{pane_id}},{pane}}}"), "-F", &format]).await?;
    let mut fields = line.splitn(4, '|');
    let mut field = || fields.next().unwrap_or_default();
    let (dead, status, signal, result) = (field() == "1", field(), field(), field());
    if line.is_empty() {
        bail!("the pane {pane} was closed");
    }
    if !result.is_empty() {
        return Ok(State::Result(result.to_owned()));
    }
    Ok(match dead {
        true if !status.is_empty() => State::Ended(status.parse()?),
        true if !signal.is_empty() => State::Ended(128),
        // The pane's end is seen before the command's.
        true => State::Working,
        false => State::Working,
    })
}

/// All that is left of what was printed in the pane, without colors.
async fn screen(pane: &str, whole: bool) -> anyhow::Result<String> {
    let text = tmux(&["capture-pane", "-p", "-J", "-S", "-", "-t", pane]).await?;
    let text = text.trim_end();
    if text.is_empty() {
        return Ok(String::new());
    }
    let mut output = Output::new(if whole { MAX_WHOLE } else { MAX_BYTES });
    output.push(text.as_bytes())?;
    output.push(b"\n")?;
    Ok(output.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_no_longer_needed_is_closed() {
        // Id, session, owner, when it was collected, in view, ended, has a reply.
        let mut panes = String::from(
            "%0|$0||||0|\n%1|$0|%0|5|01|1|0\n%2|$0|%0||01|0|0\n%3|$0|%0|5|11|1|0\n%4|$0|%0|5|01|1|1\n\
             %5|$0|%99|5|01|0|1\n%6|$0|%2|5|01|0|1\n%7|$1|%0|5|01|1|0\n",
        );
        // A command, an agent that was quit, and one whose parent is gone.
        assert_eq!(unneeded(&panes, "%0"), ["%1", "%4", "%5"]);
        for n in 0..KEEP + 2 {
            // The first one was asked more, last of all.
            let seen = if n == 0 { 9999 } else { 1000 + n };
            panes += &format!("%{}|$0|%0|{seen}|01|0|1\n", 100 + n);
        }
        assert_eq!(unneeded(&panes, "%0"), ["%1", "%4", "%5", "%102", "%101"]);
    }

    #[test]
    fn agents_are_shown_while_they_or_theirs_work() {
        // Id, owner, ended, status, result, collected, kind and task.
        let panes = "%10|%0|0|working|||agent a | b\n%2|%0|0|done-unseen|done|1|agent waits\n%3|%2|0||||scout starts\n\
                     %4|%0|0|ready|fail||scout x\n%5|%0|0|ready|done|1|scout collected\n%6|%0|0|ready|||agent stopped\n\
                     %7|%0|1||done||agent quit\n%8|%9|0|working|||agent of another\n";
        let (agents, working) = tree(panes, "%0");
        let states: Vec<_> = agents.iter().map(|agent| (agent.pane.as_str(), agent.state)).collect();
        assert_eq!(states, [("%2", AgentState::Idle), ("%4", AgentState::Failed), ("%10", AgentState::Working)]);
        assert!(working);
        assert_eq!((agents[0].agents[0].state, agents[2].task.as_str()), (AgentState::Starting, "a | b"));
        assert!(!tree("%4|%0|0|ready|done||scout x\n", "%0").1);
        assert_eq!(about("scout", "find\n it;"), "scout find it");
    }

    #[test]
    fn a_quoted_word_reaches_the_command_as_it_is() {
        let text = "it's $HOME `x` \"y\"\nz\\";
        let mut command = b"printf %s ".to_vec();
        command.extend(quote(OsStr::new(text)));
        let output = std::process::Command::new("bash").arg("-c").arg(OsStr::from_bytes(&command)).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), text);
    }

    #[test]
    fn only_ids_of_panes_are_taken() {
        assert!(is_id("%5") && is_id("%120"));
        assert!(!is_id("%") && !is_id("5") && !is_id("%5}") && !is_id("jobs"));
    }
}
