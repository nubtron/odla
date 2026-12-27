//! Work in tmux panes: long commands, and other agents.
//!
//! tmux keeps everything about them. A pane stays when its command ends, and
//! holds the output and the exit code; other facts are options of the pane.
//! So they cost this process nothing, outlive it, and the user can see them.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout};

use super::bash::Output;
use super::{Env, MAX_BYTES, MAX_WHOLE, Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument, in_cwd};
use crate::view::View;
use crate::extension::{Host, from};
use crate::message::Message;
use crate::session::{AgentSession, Session};
use crate::{session, trust};

/// Set for an agent that another one started, to the session of that one.
pub const CHILD: &str = "ODLE_CHILD";
/// Set for an agent that was started with the conversation of another one, to the
/// session of that one. Its requests start like those of the other, so that the
/// provider has most of them in its cache. That needs the same system prompt and
/// tools, so it is offered `agent` too, which only says that it cannot be used.
const FORK: &str = "ODLE_FORK";
/// What such an agent is told between that conversation and its task.
const FORKED: &str = "You are another agent now, started by the one in the conversation above with a copy of it.\n\
It goes on itself with what the user asked for there, and with what runs in the background. Do only the task that \
follows. Your last reply goes to it by itself, once the agents you started are done. You cannot use `agent`.";
/// What an odle last came to, on its own pane: `done` and its session's file,
/// or `failed` and the error. Not set while it works.
pub const RESULT: &str = "@odle_result";
/// On a pane opened here: the pane of the odle that did.
const OWNER: &str = "@odle_owner";
/// On a pane whose result was collected: when, in milliseconds. [`tidy`] closes
/// such panes, except for the last agents.
pub const SEEN: &str = "@odle_seen";

/// On a pane with an odle: `ready`, `working`, or `done-unseen` when the work
/// ended out of view. The name is the one pi's extension uses, so what shows
/// pi's status shows ours.
pub const STATUS: &str = "@pi_agent_status";
/// On the pane of an agent opened here: the name of its [`Kind`] and its task.
const AGENT: &str = "@odle_agent";
/// On a pane opened by an odle that is told when the command or the agent in it
/// ends: its session, and the same as in [`AGENT`].
const JOB: &str = "@odle_job";
/// Who a message about a pane is from, as [`crate::extension::woken`] tells.
pub const NAME: &str = "tmux";
/// How much of the task that has, in characters.
const ABOUT: usize = 200;

/// In [`JOB`], in place of the name of a [`Kind`].
const COMMAND: &str = "command";
/// For the descriptions of what [`report`] is about.
const TOLD: &str = " You get its exit code and output by themselves when it ends, however long that takes: do not wait, \
                    sleep or look for that, but do other work or end your turn.";

/// How many agents stay open after their reply was collected, for the user to look
/// at. The others can be opened again; see [`reopen`].
const KEEP: usize = 3;
/// How to split a pane: next to each other where it is wide.
const DIRECTION: &str = "#{?#{e|>:#{pane_width},#{e|*:#{pane_height},4}},-h,-v}";
const FIRST_LOOK: Duration = Duration::from_millis(50);
const LAST_LOOK: Duration = Duration::from_secs(1);
/// Between two looks at what runs for long.
const RARELY: Duration = Duration::from_secs(10);

/// An agent that this one can start, as a tool.
pub struct Kind {
    pub name: String,
    /// What to use it for. How to is added.
    pub about: String,
    /// The command that starts it, to which the task is added.
    pub command: Vec<String>,
    /// The argument for the project this one is in, with the answer about
    /// trust. In another project, that one's own answer counts.
    pub trust: &'static str,
    /// Whether it is one like this, which can work in another directory and start
    /// with this conversation.
    pub peer: bool,
}

/// The tools for the tmux pane this process is in; none outside tmux. `interactive`
/// is when [`report`] tells the model what ended, so that it need not wait.
pub fn tools(agents: Vec<Kind>, host: Host, interactive: bool) -> Vec<Arc<dyn Tool>> {
    let Some(pane) = pane() else { return Vec::new() };
    let opener = Opener { pane, opening: Arc::default(), host, interactive };
    let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Run(opener.clone()))];
    if !interactive {
        tools.push(Arc::new(Wait));
    }
    tools.extend(agents.into_iter().map(|kind| {
        Arc::new(Agent { opener: opener.clone(), kind }) as _
    }));
    tools
}

/// The session that this agent was started with a copy of, if it was.
pub fn forked_from() -> Option<String> {
    std::env::var(FORK).ok()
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

/// The start of a script for a new pane: it removes itself, and exports what `bash`
/// here has, with the changes of `env`. A new pane has the environment tmux was
/// started with, not this process's, and passing ours as arguments would show any
/// keys in it to other users.
fn exports(env: &Env) -> Vec<u8> {
    let mut text = b"rm -f \"$0\"\n".to_vec();
    let mut all: BTreeMap<OsString, Option<OsString>> = std::env::vars_os().map(|(name, value)| (name, Some(value))).collect();
    all.extend(env.iter().map(|(name, value)| (name.into(), value.as_ref().map(OsString::from))));
    for (name, value) in all {
        let bytes = name.as_bytes();
        let valid = bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            && bytes.first().is_some_and(|byte| !byte.is_ascii_digit());
        // These belong to the pane and its shell, some of them read-only.
        let own = [&b"TMUX"[..], b"TERM", b"BASH"].iter().any(|start| bytes.starts_with(start))
            || matches!(bytes, b"PWD" | b"OLDPWD" | b"SHLVL" | b"SHELLOPTS" | b"UID" | b"EUID" | b"PPID" | b"_");
        if valid && !own {
            text.extend_from_slice(if value.is_some() { b"export " } else { b"unset " });
            text.extend_from_slice(bytes);
            if let Some(value) = value {
                text.push(b'=');
                text.extend(quote(&value));
            }
            text.push(b'\n');
        }
    }
    text
}

/// Only the user can read the file.
fn save(script: &[u8]) -> std::io::Result<PathBuf> {
    let mut file = tempfile::Builder::new().prefix("odle-pane-").tempfile()?;
    file.write_all(script)?;
    Ok(file.keep().map_err(|error| error.error)?.1)
}

/// Run `command` in a pane next to `beside`, and go there. It is the user's own: it is
/// not in the way of those opened for the model, and closes when the command ends.
pub fn split(beside: &str, cwd: &Path, command: &[u8]) -> anyhow::Result<()> {
    let tmux = |args: &[&OsStr]| -> anyhow::Result<String> {
        let output = std::process::Command::new("tmux").args(args).output().context("running tmux")?;
        ensure!(output.status.success(), "tmux: {}", String::from_utf8_lossy(&output.stderr).trim());
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let direction = tmux(&["display-message", "-p", "-t", beside, DIRECTION].map(OsStr::new))?;
    // The user's, also when this odle is the agent of another.
    let mut text = exports(&Env::new());
    text.extend_from_slice(format!("unset {FORK} {CHILD}\nexec ").as_bytes());
    text.extend_from_slice(command);
    text.push(b'\n');
    let script = save(&text)?;
    let words = ["split-window", &direction, "-t", beside, "-c"].map(OsStr::new);
    let result = tmux(&[&words[..], &[cwd.as_os_str(), OsStr::new("bash"), script.as_os_str()]].concat());
    if result.is_err() {
        let _ = std::fs::remove_file(&script);
    }
    result.map(drop)
}

/// Write a script that runs `command` as `bash` here would, for `job`.
fn script(owner: &str, command: &[u8], job: &Job) -> std::io::Result<PathBuf> {
    let mut text = exports(&job.env);
    // Exported above when this one is a fork.
    text.extend_from_slice(format!("unset {FORK}\n").as_bytes());
    if job.is_agent {
        text.extend_from_slice(format!("export {CHILD}=").as_bytes());
        text.extend(quote(OsStr::new(&job.session)));
        if job.is_fork {
            text.extend_from_slice(format!("\nexport {FORK}=\"${CHILD}\"").as_bytes());
        }
        text.extend_from_slice(format!("\ntmux set -p -t \"$TMUX_PANE\" {AGENT} ").as_bytes());
        text.extend(quote(OsStr::new(&job.about)));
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
    save(&text)
}

/// What is started in a pane.
struct Job {
    /// The one that starts it.
    session: String,
    /// See [`about`].
    about: String,
    is_agent: bool,
    /// It is one with this conversation; see [`FORK`].
    is_fork: bool,
    /// Whether [`report`] tells how it ended.
    report: bool,
    /// For a command. An agent has extensions of its own, for its own directory.
    env: Env,
}

/// `kind` and the start of `task`, in one line. A last `;` would end the tmux
/// command, and a NUL cannot be in one.
fn about(kind: &str, task: &str) -> String {
    let task: String = task.split_whitespace().collect::<Vec<_>>().join(" ").replace('\0', "").chars().take(ABOUT).collect();
    format!("{kind} {}", task.trim_end_matches(';'))
}

/// Run `command` in a new pane, in a window next to the one `owner` is in.
async fn open(owner: &str, cwd: &Path, command: &[u8], job: &Job) -> anyhow::Result<String> {
    let script = script(owner, command, job)?;
    let result = place(owner, cwd, &script).await;
    if result.is_err() {
        let _ = std::fs::remove_file(&script);
    }
    let pane = result?;
    if job.report {
        // Not by the script, which may only start after `report` looks for it.
        tmux(&["set", "-p", "-t", &pane, JOB, &format!("{} {}", job.session, job.about)]).await?;
    }
    // After opening, so that the window stays where it is.
    tidy(owner, false).await;
    Ok(pane)
}

/// Close what the odle in the pane `owner` no longer needs of the panes with
/// collected results. When it is `quitting`, those are all.
pub async fn tidy(owner: &str, quitting: bool) {
    // With an agent go the panes that it opened.
    while close_unneeded(owner, if quitting { 0 } else { KEEP }).await.unwrap_or(false) {}
}

/// Leaves the last `keep` agents. Tells whether any pane was closed.
async fn close_unneeded(owner: &str, keep: usize) -> anyhow::Result<bool> {
    let format = format!(
        "#{{pane_id}}|#{{session_id}}|#{{{OWNER}}}|#{{{SEEN}}}|#{{window_active}}#{{?session_attached,1,0}}|#{{pane_dead}}|#{{?{RESULT},1,0}}"
    );
    let panes = tmux(&["list-panes", "-a", "-F", &format]).await?;
    let mut closed = false;
    for pane in unneeded(&panes, owner, keep) {
        closed |= tmux(&["kill-pane", "-t", pane]).await.is_ok();
    }
    Ok(closed)
}

/// Those to close, of `panes` as [`close_unneeded`] lists them.
fn unneeded<'a>(panes: &'a str, owner: &str, keep: usize) -> Vec<&'a str> {
    let panes: Vec<Vec<&str>> = panes.lines().map(|line| line.split('|').collect()).filter(|pane: &Vec<_>| pane.len() == 7).collect();
    let Some(session) = panes.iter().find(|pane| pane[0] == owner).map(|pane| pane[1]) else { return Vec::new() };
    let mut close = Vec::new();
    let mut agents = Vec::new();
    for pane in panes.iter().filter(|pane| pane[1] == session && !pane[2].is_empty() && !pane[3].is_empty()) {
        let (ours, ended, result) = (pane[2] == owner, pane[5] == "1", pane[6] == "1");
        if !ours && panes.iter().any(|other| other[0] == pane[2]) || !ended && !result {
            // Another odle's, or an agent that was given more to do since.
            continue;
        }
        if ours && !ended { agents.push(pane) } else { close.push(pane) }
    }
    agents.sort_by_key(|pane| std::cmp::Reverse(pane[3].parse::<u128>().unwrap_or_default()));
    close.extend(agents.into_iter().skip(keep));
    // Someone may be reading a pane that is in view, or typing to the agent in it.
    close.into_iter().filter(|pane| pane[4] != "11").map(|pane| pane[0]).collect()
}

async fn place(owner: &str, cwd: &Path, script: &Path) -> anyhow::Result<String> {
    let (cwd, script) = (cwd.to_string_lossy(), script.to_string_lossy());
    let rest = ["-c", &cwd, "-P", "-F", "#{pane_id}", "bash", &script];
    let ours = format!("#{{==:#{{{OWNER}}},{owner}}}");
    // Split the largest rather than set a layout, which would also move panes
    // that are not from here.
    let format = format!("#{{e|*:#{{pane_width}},#{{pane_height}}}} {DIRECTION} #{{pane_id}}");
    let panes = tmux(&["list-panes", "-s", "-t", owner, "-f", &ours, "-F", &format]).await?;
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
pub(crate) struct AgentPane {
    pub pane: String,
    /// The name of its [`Kind`].
    pub kind: String,
    /// The start of its task.
    pub task: String,
    pub state: AgentState,
    pub agents: Vec<AgentPane>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentState {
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
pub(crate) async fn working_agents(owner: &str) -> anyhow::Result<Vec<AgentPane>> {
    let [only, format] = agents_format();
    let (agents, working) = tree(&tmux(&["list-panes", "-a", "-f", &only, "-F", &format]).await?, owner);
    Ok(if working { agents } else { Vec::new() })
}

/// Whether [`working_agents`] would find any. It takes a few milliseconds.
pub fn agents_work(owner: &str) -> bool {
    let [only, format] = agents_format();
    let panes = std::process::Command::new("tmux").args(["list-panes", "-a", "-f", &only, "-F", &format]).output();
    panes.is_ok_and(|panes| tree(&String::from_utf8_lossy(&panes.stdout), owner).1)
}

/// Which panes, and what about each, for [`tree`].
fn agents_format() -> [String; 2] {
    // The task is last, as it can have a `|` in it.
    let format =
        format!("#{{pane_id}}|#{{{OWNER}}}|#{{pane_dead}}|#{{{STATUS}}}|#{{=4:{RESULT}}}|#{{?{SEEN},1,}}|#{{{AGENT}}}");
    [format!("#{{{AGENT}}}"), format]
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

/// Opens panes for the odle in `pane`.
#[derive(Clone)]
struct Opener {
    pane: String,
    /// One at a time, so that two do not both open a window.
    opening: Arc<Mutex<()>>,
    host: Host,
    interactive: bool,
}

impl Opener {
    async fn open(&self, cwd: &Path, command: &[u8], about: String, is_agent: bool, is_fork: bool, env: Env) -> ToolOutput {
        let session = self.host.session().map(|(id, _)| id).unwrap_or_default();
        let job = Job { session, about, is_agent, is_fork, report: self.interactive, env };
        let _one = self.opening.lock().await;
        let opened = open(&self.pane, cwd, command, &job).await;
        self.host.opened().notify_one();
        self.host.look_for_agents();
        match opened {
            Ok(pane) => ToolOutput::ok(pane),
            Err(error) => ToolOutput::error(format!("Could not open a pane: {error:#}")),
        }
    }
}

/// Open the session of an agent that this one started again, in a new pane. It has
/// nothing to do yet; `message` is what it will get. Returns the pane.
pub(crate) async fn reopen(host: &Host, agent: &AgentSession, cwd: &Path, message: &str) -> anyhow::Result<String> {
    let owner = pane().context("this odle is not in tmux")?;
    // tmux would take the home directory instead of one that is not there.
    ensure!(agent.cwd.is_dir(), "its directory {} is gone", agent.cwd.display());
    let program = std::env::current_exe()?;
    let mut words = vec![program.as_os_str(), OsStr::new("-i")];
    if let Some(name) = &agent.agent {
        words.extend([OsStr::new("--agent"), OsStr::new(name)]);
    }
    if trust::root(&agent.cwd) == trust::root(cwd) {
        words.push(OsStr::new(if host.state().trusted { "--approve" } else { "--no-approve" }));
    }
    words.extend([OsStr::new("--session"), agent.path.as_os_str()]);
    // It goes on with the model that it had.
    let mut command = b"unset ODLE_MODEL; exec".to_vec();
    for word in words {
        command.push(b' ');
        command.extend(quote(word));
    }
    let session = host.session().map(|(id, _)| id).unwrap_or_default();
    let about = about(agent.agent.as_deref().unwrap_or("agent"), message);
    let job = Job { session, about, is_agent: true, is_fork: agent.fork, report: true, env: Env::new() };
    let pane = open(&owner, &agent.cwd, &command, &job).await?;
    host.opened().notify_one();
    Ok(pane)
}

/// Whether what was started in `pane` still runs.
pub(crate) async fn runs(pane: &str) -> bool {
    matches!(state(pane).await, Ok(State::Working))
}

/// Tell the agent of `host` how each command that its session started in a pane
/// ended, also one from before a restart. An agent reports itself, unless it is
/// quit before. tmux is only asked while something runs, and rarely if that is long.
pub(crate) async fn report(host: Host) {
    if pane().is_none() {
        return;
    }
    let host = host.named(NAME);
    let Some((session, _)) = host.session() else { return };
    let mut since = Instant::now();
    loop {
        let jobs = jobs(&session).await.unwrap_or_default();
        for (pane, about, code) in jobs.iter().filter_map(|job| Some((&job.pane, &job.about, job.code?))) {
            let output = screen(pane, false).await.unwrap_or_else(|error| format!("[{error:#}]"));
            let (kind, task) = about.split_once(' ').unwrap_or((about, ""));
            let how = if kind == COMMAND { format!("ended with exit code {code}. Its output:") } else { "was quit before it had a reply. Its screen:".into() };
            host.report(&format!("The {kind} in the pane {pane} ({}) {how}\n\n{}", cut(task), if output.is_empty() { "[No output]" } else { &output }));
            set_seen(pane).await;
        }
        if jobs.iter().any(|job| job.code.is_none()) {
            let pause = (since.elapsed() / 10).clamp(FIRST_LOOK, RARELY);
            if timeout(pause, host.opened().notified()).await.is_err() {
                continue;
            }
        } else {
            host.opened().notified().await;
        }
        since = Instant::now();
    }
}

fn cut(task: &str) -> String {
    let short: String = task.chars().take(80).collect();
    if short.len() < task.len() { short + "…" } else { short }
}

struct Started {
    pane: String,
    about: String,
    /// `None` while it runs.
    code: Option<i32>,
}

/// What `session` started, and what was not told yet of it.
async fn jobs(session: &str) -> anyhow::Result<Vec<Started>> {
    // An agent that has a result reports that.
    let only = format!("#{{&&:#{{{JOB}}},#{{&&:#{{==:#{{{SEEN}}},}},#{{==:#{{{RESULT}}},}}}}}}");
    let format = format!("#{{pane_id}}|#{{pane_dead}}|#{{pane_dead_status}}|#{{pane_dead_signal}}|#{{{JOB}}}");
    let panes = tmux(&["list-panes", "-a", "-f", &only, "-F", &format]).await?;
    Ok(started(&panes, session))
}

fn started(panes: &str, session: &str) -> Vec<Started> {
    let found = panes.lines().filter_map(|line| {
        let [pane, dead, status, signal, job] = line.splitn(5, '|').collect::<Vec<_>>()[..] else { return None };
        let (of, about) = job.split_once(' ')?;
        (of == session).then(|| Started { pane: pane.into(), about: about.into(), code: code(dead, status, signal) })
    });
    found.collect()
}

/// The commands that `session` started in panes and that still run, a line for each.
pub(crate) async fn running(session: &str) -> Vec<String> {
    let jobs = jobs(session).await.unwrap_or_default();
    let commands = jobs.iter().filter(|job| job.code.is_none()).filter_map(|job| Some((&job.pane, job.about.strip_prefix(COMMAND)?)));
    commands.map(|(pane, command)| format!("Pane {pane}:{}", cut(command))).collect()
}

struct Run(Opener);

#[derive(Deserialize)]
struct RunArgs {
    command: String,
}

#[async_trait]
impl Tool for Run {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tmux_run".into(),
            description: format!(
                "Start a bash command in a new tmux pane, in the background, and return the pane's id, such as %5. For \
                 servers, and for what takes more than a minute or two. The user can see it, and it goes on when you \
                 stop.{} Use the `tmux` command to look at its screen, type into it or close it.",
                if self.0.interactive { TOLD } else { "" }
            ),
            parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        View::code("sh", in_cwd(arguments, argument(arguments, "command")))
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: RunArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        self.0.open(&ctx.cwd, args.command.as_bytes(), about(COMMAND, &args.command), false, false, ctx.env.clone()).await
    }
}

struct Agent {
    opener: Opener,
    kind: Kind,
}

#[derive(Deserialize)]
struct AgentArgs {
    task: String,
    cwd: Option<String>,
    #[serde(default)]
    fork: bool,
}

#[async_trait]
impl Tool for Agent {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({"task": {"type": "string"}});
        let place = if self.kind.peer {
            properties["cwd"] = json!({
                "type": "string",
                "description": "The directory to work in (default here). Set it for work in another repository or \
                                worktree: the agent then follows the AGENTS.md files and skills from there, not those from here"
            });
            properties["fork"] = json!({
                "type": "boolean",
                "description": "Start it with a copy of this conversation, up to before this reply (default false). For \
                                work that needs much of it, such as a second look at what you did. It then reads all of \
                                it, so for other work a task that says what is needed is cheaper"
            });
            ""
        } else {
            "works in the same directory and "
        };
        ToolSpec {
            name: self.kind.name.clone(),
            description: format!(
                "{} It runs in a new tmux pane. Returns the pane's id without waiting; {}. It {place}knows nothing of \
                 this conversation, so tell it all it needs. {}",
                self.kind.about,
                if self.opener.interactive {
                    "its final reply comes to you by itself, however long that takes, so do not wait, sleep or look for \
                     it, but do other work or end your turn"
                } else {
                    "tmux_wait gives its final reply"
                },
                if self.opener.interactive {
                    "After its reply, agent_send asks it more about its work, also when its pane was closed."
                } else {
                    "`tmux kill-pane -t` closes it after its reply."
                }
            ),
            parameters: json!({"type": "object", "properties": properties, "required": ["task"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        in_cwd(arguments, argument(arguments, "task")).into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: AgentArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        if self.kind.peer && forked_from().is_some() {
            return ToolOutput::error("You were started by another agent, so you cannot start agents. Do the work yourself.");
        }
        let fork = args.fork && self.kind.peer;
        let cwd = match args.cwd.filter(|_| self.kind.peer).map(|cwd| ctx.resolve(&cwd)) {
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
        let mut words: Vec<&OsStr> = self.kind.command.iter().map(String::as_str).chain(trust).map(OsStr::new).collect();
        let copy = if fork { Some(self.copy(&cwd).await) } else { None };
        match &copy {
            Some(Ok(copy)) => words.extend([OsStr::new("--session"), copy.as_os_str()]),
            Some(Err(error)) => return ToolOutput::error(format!("Could not copy this conversation: {error:#}")),
            None => {}
        }
        for word in words.into_iter().chain([OsStr::new("--"), OsStr::new(&args.task)]) {
            command.push(b' ');
            command.extend(quote(word));
        }
        let output = self.opener.open(&cwd, &command, about(&self.kind.name, &args.task), true, fork, Env::new()).await;
        if output.is_error && let Some(Ok(copy)) = copy {
            let _ = std::fs::remove_file(copy);
        }
        output
    }
}

impl Agent {
    /// A session in `cwd` for an agent that has this conversation. Made here, as the
    /// conversation goes on before the agent has started.
    async fn copy(&self, cwd: &Path) -> anyhow::Result<PathBuf> {
        let (_, path) = self.opener.host.session().context("there is no session")?;
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || Session::fork(&path, &cwd, &Message::user(from(NAME, FORKED)))).await?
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
                        "description": "Seconds to wait (default until it ends). The command goes on after that"
                    }
                },
                "required": ["pane"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        argument(arguments, "pane").into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: WaitArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        if !is_id(&args.pane) {
            return ToolOutput::error(format!("`{}` is not a pane's id, such as %5", args.pane));
        }
        wait(&args.pane, args.timeout.map(|seconds| seconds.max(1)), ctx)
            .await
            .unwrap_or_else(|error| ToolOutput::error(format!("{error:#}")))
    }
}

async fn wait(pane: &str, seconds: Option<u64>, ctx: &ToolCtx) -> anyhow::Result<ToolOutput> {
    let start = Instant::now();
    let mut pause = FIRST_LOOK;
    let state = loop {
        let state = state(pane).await?;
        if !matches!(state, State::Working) {
            break state;
        }
        let left = seconds.map(|seconds| Duration::from_secs(seconds).saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            return Ok(ToolOutput::error(format!(
                "{}\n[Still running in {pane} after {} s]",
                screen(pane, false).await?,
                seconds.unwrap_or_default()
            )));
        }
        tokio::select! {
            () = ctx.cancel.cancelled() => return Ok(ToolOutput::error(format!("[Cancelled. It goes on in {pane}]"))),
            () = sleep(left.map_or(pause, |left| pause.min(left))) => {}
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
        _ if ctx.whole => ToolOutput { text, data: None, is_error: code != 0, exit_code: Some(code), timed_out: false, output_path: None, images: Vec::new(), view: None },
        0 if text.is_empty() => ToolOutput::ok("[No output]"),
        0 => ToolOutput::ok(text),
        _ => ToolOutput::error(format!("{text}\n[exit code {code}]")),
    })
}

pub(crate) async fn set_seen(pane: &str) {
    if is_id(pane) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().to_string();
        let _ = tmux(&["set", "-p", "-t", pane, SEEN, &now]).await;
    }
}

async fn state(pane: &str) -> anyhow::Result<State> {
    let format = format!("#{{pane_dead}}|#{{pane_dead_status}}|#{{pane_dead_signal}}|#{{{RESULT}}}");
    let line = tmux(&["list-panes", "-a", "-f", &format!("#{{==:#{{pane_id}},{pane}}}"), "-F", &format]).await?;
    let mut fields = line.splitn(4, '|');
    let mut field = || fields.next().unwrap_or_default();
    let (dead, status, signal, result) = (field(), field(), field(), field());
    if line.is_empty() {
        bail!("the pane {pane} was closed");
    }
    if !result.is_empty() {
        return Ok(State::Result(result.to_owned()));
    }
    Ok(code(dead, status, signal).map_or(State::Working, State::Ended))
}

/// The exit code of a command, once it ended.
fn code(dead: &str, status: &str, signal: &str) -> Option<i32> {
    match (dead, status, signal) {
        // The pane's end is seen before the command's.
        ("1", "", "") => None,
        ("1", "", _) => Some(128),
        ("1", ..) => status.parse().ok(),
        _ => None,
    }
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
        assert_eq!(unneeded(&panes, "%0", KEEP), ["%1", "%4", "%5"]);
        // An agent that works again.
        assert_eq!(unneeded(&format!("{panes}%9|$0|%0|5|01|0|0\n"), "%0", 0), ["%1", "%4", "%5"]);
        for n in 0..KEEP + 2 {
            // The first one was asked more, last of all.
            let seen = if n == 0 { 9999 } else { 1000 + n };
            panes += &format!("%{}|$0|%0|{seen}|01|0|1\n", 100 + n);
        }
        assert_eq!(unneeded(&panes, "%0", KEEP), ["%1", "%4", "%5", "%102", "%101"]);
        assert_eq!(unneeded(&panes, "%0", 0).len(), 3 + KEEP + 2);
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
    fn what_a_session_started_is_found() {
        let panes = "%1|0|||a command make a|b\n%2|1|3||a command false\n%3|1|||a command ends now\n%4|1||9|a agent x\n%5|1|0||b command true\n";
        let found: Vec<_> = started(panes, "a").into_iter().map(|job| (job.pane, job.about, job.code)).collect();
        let one = |pane: &str, about: &str, code| (pane.to_owned(), about.to_owned(), code);
        assert_eq!(found, [one("%1", "command make a|b", None), one("%2", "command false", Some(3)), one("%3", "command ends now", None), one("%4", "agent x", Some(128))]);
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
    fn a_pane_gets_the_changed_environment() {
        let env = Env::from([("ODLE_T".into(), Some("it's".into())), ("HOME".into(), None), ("a;b".into(), Some("x".into()))]);
        let job = Job { session: String::new(), about: String::new(), is_agent: false, is_fork: false, report: false, env };
        let path = script("%1", b"true", &job).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(text.contains("\nexport ODLE_T='it'\\''s'\n") && text.contains("\nunset HOME\n"), "{text}");
        assert!(!text.contains("export HOME=") && !text.contains("a;b"));
    }

    #[test]
    fn only_ids_of_panes_are_taken() {
        assert!(is_id("%5") && is_id("%120"));
        assert!(!is_id("%") && !is_id("5") && !is_id("%5}") && !is_id("jobs"));
    }
}
