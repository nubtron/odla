//! Work in tmux panes: long commands, and other agents.
//!
//! What is known about them is in options of the pane, and in files for what is
//! needed after it closed; see [`Record`]. So they cost this process nothing,
//! outlive it, and the user can see them.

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
use super::record::{self, Record};
use super::{Env, MAX_PRINTED, Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument, in_cwd};
use crate::view::View;
use crate::extension::{Host, from};
use crate::message::Message;
use crate::session::{AgentSession, Session};
use crate::{paths, session, trust};

/// Set for an agent that another one started, to the session of that one.
const CHILD: &str = "ODLA_CHILD";
/// Set for an agent that was started with the conversation of another one, to the
/// session of that one. Its requests start like those of the other, so that the
/// provider has most of them in its cache. That needs the same system prompt and
/// tools, so it is offered `agent` too, which only says that it cannot be used.
const FORK: &str = "ODLA_FORK";
/// What such an agent is told between that conversation and its task.
const FORKED: &str = "You are another agent now, started by the one in the conversation above with a copy of it.\n\
It goes on itself with what the user asked for there, and with what runs in the background. Do only the task that \
follows. Your last reply goes to it by itself, once the agents you started are done. You cannot use `agent`.";
/// What an odla last came to, on its own pane: `done` and its session's file,
/// or `failed` and the error. Not set while it works.
pub const RESULT: &str = "@odla_result";
/// On a pane opened here: the pane of the odla that did.
const OWNER: &str = "@odla_owner";
/// On a pane whose result was collected: when, in milliseconds. [`tidy`] closes
/// such panes, except for the last agents.
pub const SEEN: &str = "@odla_seen";

/// On a pane with an odla: `ready`, `working`, or `done-unseen` when the work
/// ended out of view. The name is the one pi's extension uses, so what shows
/// pi's status shows ours.
pub const STATUS: &str = "@pi_agent_status";
/// On the pane of an agent opened here: the name of its [`Kind`] and its task.
const AGENT: &str = "@odla_agent";

/// Who a message about a pane is from, as [`crate::extension::woken`] tells.
pub const NAME: &str = "tmux";
/// How much of the task that has, in characters.
const ABOUT: usize = 200;

/// In [`Job::about`], in place of the name of a [`Kind`].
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
    /// Whether it is one like this, which can start with this conversation. For others
    /// that would cost more, as the provider's cache is of no use with another prompt,
    /// and a scout should not take the conversation to the pages of strangers.
    pub peer: bool,
}

/// The tools for the tmux pane this process is in; none outside tmux. `interactive`
/// is when [`report`] tells the model what ended, so that it need not wait.
pub fn tools(agents: Vec<Kind>, host: Host, interactive: bool) -> Vec<Arc<dyn Tool>> {
    let Some(pane) = pane() else { return Vec::new() };
    let opener = Opener { pane, opening: Arc::default(), host, interactive };
    let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Run(opener.clone()))];
    if !interactive {
        tools.push(Arc::new(Wait(opener.clone())));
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

pub fn parent_session() -> Option<String> {
    std::env::var(CHILD).ok()
}

/// Whether another agent started this one, as a fork of its conversation or not.
/// Nobody may be looking at its pane.
pub fn is_child() -> bool {
    parent_session().is_some()
}

/// Whether another agent started this one as an agent of its own, not as a fork of
/// its conversation: its last reply goes to that agent, not to the user.
pub fn started_by_another() -> bool {
    is_child() && forked_from().is_none()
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
    let mut file = tempfile::Builder::new().prefix("odla-pane-").tempfile()?;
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
    // The user's, also when this odla is the agent of another.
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
    // tmux copies what a command prints, so that it still has a terminal. All of it is in
    // the file once the mark is, which no terminal shows. The exit code comes last.
    // An agent draws on its screen, and stderr is for why it could not start.
    text.extend_from_slice(b"_odla_record=");
    text.extend(quote(record::prefix(&job.session).as_os_str()));
    text.extend_from_slice(
        format!(
            "\n_odla_server=${{TMUX%,*}}; _odla_record=$_odla_record${{_odla_server##*,}}.${{TMUX_PANE#%}}; mkdir -p -m 700 \"$_odla_record\"\n\
             tmux set -p -t \"$TMUX_PANE\" {OWNER} '{owner}'\n"
        )
        .as_bytes(),
    );
    let command = quote(OsStr::from_bytes(command));
    if job.is_agent {
        text.extend_from_slice(b"exec bash -c ");
        text.extend(command);
        text.extend_from_slice(b" 2> \"$_odla_record/output\"\n");
    } else {
        text.extend_from_slice(COPY);
        text.extend(command);
        text.extend_from_slice(KEEP_CODE);
    }
    save(&text)
}

/// tmux expands `#` and `%` in the command. A Ctrl-C is for the command alone, and what
/// this shell says about its end is not output.
const COPY: &[u8] = br#"_odla_to=$(printf %q "$_odla_record/output"); _odla_to=${_odla_to//\#/##}; _odla_to=${_odla_to//\%/%%}
tmux pipe-pane -t "$TMUX_PANE" "exec cat > $_odla_to"
trap : INT QUIT
exec 3>&2 2> /dev/null
bash -c "#;
const KEEP_CODE: &[u8] = br#" 2>&3 3>&-
_odla_code=$?
printf '\033]5379;end-%s\a' $$
for _ in {1..100}; do
    tail -c 4096 "$_odla_record/output" | LC_ALL=C grep -aq "5379;end-$$" && break
    sleep .05
done
echo $_odla_code > "$_odla_record/code"
"#;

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
    record::prepare()?;
    let script = script(owner, command, job)?;
    let result = place(owner, cwd, &script).await;
    if result.is_err() {
        let _ = std::fs::remove_file(&script);
    }
    let pane = result?;
    if job.report {
        // It may have ended already. It is told only from here on.
        record::of(&job.session, &pane).context("tmux has no server")?.describe(&job.about)?;
    }
    // After opening, so that the window stays where it is.
    tidy(owner, false).await;
    Ok(pane)
}

/// Close the agents with collected results that the odla in the pane `owner` no longer
/// needs. When it is `quitting`, those are all. The pane of a command closes by itself.
pub async fn tidy(owner: &str, quitting: bool) {
    // With an agent go the panes that it opened.
    while close_unneeded(owner, if quitting { 0 } else { KEEP }).await.unwrap_or(false) {}
}

/// Leaves the last `keep` agents. Tells whether any pane was closed.
async fn close_unneeded(owner: &str, keep: usize) -> anyhow::Result<bool> {
    let format =
        format!("#{{pane_id}}|#{{session_id}}|#{{{OWNER}}}|#{{{SEEN}}}|#{{window_active}}#{{?session_attached,1,0}}|#{{?{RESULT},1,0}}");
    let panes = tmux(&["list-panes", "-a", "-F", &format]).await?;
    let mut closed = false;
    for pane in unneeded(&panes, owner, keep) {
        closed |= tmux(&["kill-pane", "-t", pane]).await.is_ok();
    }
    Ok(closed)
}

/// Those to close, of `panes` as [`close_unneeded`] lists them.
fn unneeded<'a>(panes: &'a str, owner: &str, keep: usize) -> Vec<&'a str> {
    let panes: Vec<Vec<&str>> = panes.lines().map(|line| line.split('|').collect()).filter(|pane: &Vec<_>| pane.len() == 6).collect();
    let Some(session) = panes.iter().find(|pane| pane[0] == owner).map(|pane| pane[1]) else { return Vec::new() };
    let mut close = Vec::new();
    let mut agents = Vec::new();
    for pane in panes.iter().filter(|pane| pane[1] == session && !pane[2].is_empty() && !pane[3].is_empty()) {
        let ours = pane[2] == owner;
        if !ours && panes.iter().any(|other| other[0] == pane[2]) || pane[5] != "1" {
            // Another odla's, or an agent that was given more to do since.
            continue;
        }
        if ours { agents.push(pane) } else { close.push(pane) }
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

/// One pane of the tmux server, as [`all_panes`] tells it. What an extension
/// makes of it is its name for the pane; see [`crate::extension::Extension::pane_name`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaneInfo {
    /// The pane's id, such as `%5`.
    pub id: String,
    /// Its window as `index:name`.
    pub window: String,
    /// The pane's title; tmux defaults it to the host name.
    pub title: String,
    /// The directory the pane is in.
    pub cwd: PathBuf,
    /// The program running in it.
    pub command: String,
    /// On a pane opened for an agent: the kind of agent and the start of its task.
    pub agent: Option<String>,
    /// Whether odla opened the pane, for a command or an agent.
    pub owner: bool,
}

/// Field separator in [`all_panes`]: titles and tasks may hold any other character.
const SEPARATOR: char = '\u{1f}';

/// Every pane of the tmux server. An extension that names panes asks this in
/// the background, from time to time, and answers [`crate::Host::pane_name`]
/// from what it got.
pub(crate) async fn all_panes() -> anyhow::Result<Vec<PaneInfo>> {
    let format = format!("#{{pane_id}}{SEPARATOR}#{{window_index}}:#{{window_name}}{SEPARATOR}#{{pane_title}}{SEPARATOR}#{{pane_current_path}}{SEPARATOR}#{{pane_current_command}}{SEPARATOR}#{{=80:{AGENT}}}{SEPARATOR}#{{?{OWNER},1,0}}");
    Ok(parse_panes(&tmux(&["list-panes", "-a", "-F", &format]).await?))
}

/// Those of [`all_panes`], as it lists them.
fn parse_panes(text: &str) -> Vec<PaneInfo> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(7, SEPARATOR);
            let pane = PaneInfo {
                id: fields.next()?.to_owned(),
                window: fields.next()?.to_owned(),
                title: fields.next()?.to_owned(),
                cwd: PathBuf::from(fields.next()?),
                command: fields.next()?.to_owned(),
                agent: fields.next().filter(|agent| !agent.is_empty()).map(str::to_owned),
                owner: fields.next() == Some("1"),
            };
            is_id(&pane.id).then_some(pane)
        })
        .collect()
}

/// What `session` started in `pane`, as its job record says, also after the pane
/// closed: `command ...` for a command, the kind and task for an agent.
pub(crate) fn job_about(session: &str, pane: &str) -> Option<String> {
    record::of(session, pane)?.about()
}

/// The panes of this tmux server that `session` started a job in, open or closed.
pub(crate) fn job_panes(session: &str) -> Vec<String> {
    record::all(session).into_iter().filter(|job| job.is_here()).map(|job| job.pane()).collect()
}

/// An agent that was started here, with those that it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentPane {
    pub pane: String,
    pub pid: Option<u32>,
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
        format!("#{{pane_id}}|#{{{OWNER}}}|#{{{STATUS}}}|#{{=4:{RESULT}}}|#{{?{SEEN},1,}}|#{{pane_pid}}|#{{{AGENT}}}");
    [format!("#{{{AGENT}}}"), format]
}

/// Those of `owner`, of `panes` as [`working_agents`] lists them, and whether
/// any works.
fn tree(panes: &str, owner: &str) -> (Vec<AgentPane>, bool) {
    let mut found = Vec::new();
    let mut any = false;
    for line in panes.lines() {
        let fields: Vec<&str> = line.splitn(7, '|').collect();
        let [pane, of, status, result, seen, pid, about] = fields[..] else { continue };
        if of != owner || pane == owner {
            continue;
        }
        let state = match (status, result) {
            ("working", _) => AgentState::Working,
            (_, "done") if seen.is_empty() => AgentState::Done,
            (_, "fail") if seen.is_empty() => AgentState::Failed,
            ("", "") => AgentState::Starting,
            _ => AgentState::Idle,
        };
        let (agents, below) = tree(panes, pane);
        let working = below || matches!(state, AgentState::Starting | AgentState::Working);
        any |= working;
        if working || !agents.is_empty() || matches!(state, AgentState::Done | AgentState::Failed) {
            let (kind, task) = about.split_once(' ').unwrap_or((about, ""));
            found.push(AgentPane { pane: pane.into(), pid: pid.parse().ok(), kind: kind.into(), task: task.into(), state, agents });
        }
    }
    // The order they were opened in, not that of the windows.
    found.sort_by_key(|agent| agent.pane[1..].parse::<u64>().unwrap_or_default());
    (found, any)
}

/// Opens panes for the odla in `pane`.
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
            // The text stays the id, for whoever is told to use it in a pane;
            // what is shown gains the name an extension gives it, when it has one already.
            Ok(pane) => match self.host.pane_name(&pane) {
                Some(label) => ToolOutput::ok(pane.clone()).shown(format!("{pane} · {label}").into()),
                None => ToolOutput::ok(pane),
            },
            Err(error) => ToolOutput::error(format!("Could not open a pane: {error:#}")),
        }
    }
}

/// Open the session of an agent that this one started again, in a new pane. It has
/// nothing to do yet; `message` is what it will get. Returns the pane.
pub(crate) async fn reopen(host: &Host, agent: &AgentSession, cwd: &Path, message: &str) -> anyhow::Result<String> {
    let owner = pane().context("this odla is not in tmux")?;
    // tmux would take the home directory instead of one that is not there.
    ensure!(agent.cwd.is_dir(), "its directory {} is gone", agent.cwd.display());
    let program = paths::executable()?;
    let mut words = vec![program.as_os_str(), OsStr::new("-i")];
    if let Some(name) = &agent.agent {
        words.extend([OsStr::new("--agent"), OsStr::new(name)]);
    }
    if trust::root(&agent.cwd) == trust::root(cwd) {
        words.push(OsStr::new(if host.state().trusted { "--approve" } else { "--no-approve" }));
    }
    words.extend([OsStr::new("--session"), agent.path.as_os_str()]);
    if !host.compact_view() {
        words.push(OsStr::new("--hide-compact"));
    }
    // It goes on with the model that it had.
    let mut command = b"unset ODLA_MODEL; exec".to_vec();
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
    open_panes().await.is_ok_and(|panes| panes.lines().any(|open| open == pane))
}

/// Those with something in them: the user may have tmux keep the others.
async fn open_panes() -> anyhow::Result<String> {
    tmux(&["list-panes", "-a", "-f", "#{==:#{pane_dead},0}", "-F", "#{pane_id}"]).await
}

/// Note whether this agent, if it is one, has a reply. When its pane closes without
/// one, the agent that started it is told.
pub fn set_replied(replied: bool) {
    if let (Some(session), Some(pane)) = (parent_session(), pane())
        && let Some(record) = record::of(&session, &pane)
    {
        record.set_replied(replied);
    }
}

/// Tell the agent of `host` how each command that its session started in a pane
/// ended, also one from before a restart. An agent reports itself, unless it is
/// quit before. This only looks while something runs, and rarely if that is long.
pub(crate) async fn report(host: Host) {
    if pane().is_none() {
        return;
    }
    let host = host.named(NAME);
    let Some((session, _)) = host.session() else { return };
    let mut since = Instant::now();
    loop {
        let jobs = jobs(&session).await.unwrap_or_default();
        for job in &jobs {
            let (kind, task) = job.about.split_once(' ').unwrap_or((&job.about, ""));
            let how = match job.end {
                End::Runs => continue,
                End::Code(code) => format!("ended with exit code {code}. Its output:"),
                End::Closed => "was quit before it had a reply. It said:".into(),
            };
            let output = job.record.output(false).await.unwrap_or_else(|error| format!("[{error:#}]"));
            let output = if output.is_empty() { "[No output]" } else { &output };
            host.report(&format!("The {kind} in the pane {} ({}) {how}\n\n{output}", job.pane, cut(task)));
            job.record.remove();
        }
        if jobs.iter().any(|job| job.end == End::Runs) {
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

#[derive(Debug, PartialEq, Eq)]
enum End {
    Runs,
    Code(i32),
    /// An agent whose pane closed.
    Closed,
}

struct Started {
    record: Record,
    pane: String,
    about: String,
    end: End,
}

/// What `session` started, and what was not told yet of it.
async fn jobs(session: &str) -> anyhow::Result<Vec<Started>> {
    let records = record::all(session);
    if records.is_empty() {
        return Ok(Vec::new());
    }
    // Before looking for exit codes: a command leaves that first, then its pane closes.
    let panes = open_panes().await?;
    Ok(records.into_iter().filter_map(|record| started(record, &panes)).collect())
}

/// `None` when there is nothing to tell, now or ever; then the record is removed.
fn started(record: Record, panes: &str) -> Option<Started> {
    let about = record.about()?;
    let pane = record.pane();
    let is_open = record.is_here() && panes.lines().any(|open| open == pane);
    let end = match record.code() {
        Some(code) => End::Code(code),
        // An agent that has a result reports that.
        None if record.has_replied() && is_open => return None,
        None if is_open => End::Runs,
        // That of another tmux, which may still run.
        None if !record.is_here() && record.has_server() => return None,
        // The user closed that of a command. All agents end with a tmux.
        None if record.has_replied() || !record.is_here() || about.split(' ').next() == Some(COMMAND) => {
            record.remove();
            return None;
        }
        None => End::Closed,
    };
    Some(Started { record, pane, about, end })
}

/// The commands that `session` started in panes and that still run, a line for each.
pub(crate) async fn running(session: &str) -> Vec<String> {
    let jobs = jobs(session).await.unwrap_or_default();
    let commands = jobs.iter().filter(|job| job.end == End::Runs).filter_map(|job| Some((&job.pane, job.about.strip_prefix(COMMAND)?)));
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
        let mut properties = json!({"task": {"type": "string"}, "cwd": {
            "type": "string",
            "description": "The directory to work in (default here). Set it for work in another repository or \
                            worktree: the agent then follows the AGENTS.md files and skills from there, not those from here"
        }});
        if self.kind.peer {
            properties["fork"] = json!({
                "type": "boolean",
                "description": "Start it with a copy of this conversation, up to before this reply (default false). For \
                                work that needs much of it, such as a second look at what you did. It then reads all of \
                                it, so for other work a task that says what is needed is cheaper"
            });
        }
        ToolSpec {
            name: self.kind.name.clone(),
            description: format!(
                "{} It runs in a new tmux pane. Returns the pane's id without waiting; {}. It knows nothing of \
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
        let cwd = match args.cwd.map(|cwd| ctx.resolve(&cwd)) {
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
        if !self.opener.host.compact_view() {
            words.push(OsStr::new("--hide-compact"));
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

struct Wait(Opener);

#[derive(Deserialize)]
struct WaitArgs {
    pane: String,
    timeout: Option<u64>,
}

enum State {
    Working,
    /// The command ended, with this exit code.
    Ended(i32),
    /// An odla came to this [`RESULT`].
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
        let session = self.0.host.session().map(|(id, _)| id).unwrap_or_default();
        wait(&session, &args.pane, args.timeout.map(|seconds| seconds.max(1)), ctx)
            .await
            .unwrap_or_else(|error| ToolOutput::error(format!("{error:#}")))
    }
}

async fn wait(session: &str, pane: &str, seconds: Option<u64>, ctx: &ToolCtx) -> anyhow::Result<ToolOutput> {
    let record = record::of(session, pane).context("tmux has no server")?;
    let start = Instant::now();
    let mut pause = FIRST_LOOK;
    let state = loop {
        let state = state(pane, &record).await?;
        if !matches!(state, State::Working) {
            break state;
        }
        let left = seconds.map(|seconds| Duration::from_secs(seconds).saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            return Ok(ToolOutput::error(format!(
                "{}\n[Still running in {pane} after {} s]",
                screen(pane).await?,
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
        State::Ended(code) => (record.output(ctx.whole).await?, code),
        State::Working => unreachable!("the loop goes on"),
    };
    record.remove();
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

async fn state(pane: &str, record: &Record) -> anyhow::Result<State> {
    let format = format!("#{{pane_dead}}|#{{{RESULT}}}");
    let line = tmux(&["list-panes", "-a", "-f", &format!("#{{==:#{{pane_id}},{pane}}}"), "-F", &format]).await?;
    // After that, as in `jobs`.
    if let Some(code) = record.code() {
        return Ok(State::Ended(code));
    }
    match line.split_once('|') {
        Some((_, result)) if !result.is_empty() => Ok(State::Result(result.to_owned())),
        Some(("0", _)) => Ok(State::Working),
        _ => bail!("the pane {pane} was closed, or its result was given before"),
    }
}

/// What is left of what was printed in the pane, without colors.
async fn screen(pane: &str) -> anyhow::Result<String> {
    let text = tmux(&["capture-pane", "-p", "-J", "-S", "-", "-t", pane]).await?;
    let mut output = Output::new(MAX_PRINTED);
    output.push(text.trim_end().as_bytes())?;
    Ok(output.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_no_longer_needed_is_closed() {
        // Id, session, owner, when it was collected, in view, has a reply.
        let mut panes = String::from(
            "%0|$0||||0\n%2|$0|%0||01|0\n%3|$0|%0|5|11|1\n%5|$0|%99|5|01|1\n%6|$0|%2|5|01|1\n%7|$1|%0|5|01|1\n",
        );
        // One whose parent is gone.
        assert_eq!(unneeded(&panes, "%0", KEEP), ["%5"]);
        // An agent that works again.
        assert_eq!(unneeded(&format!("{panes}%9|$0|%0|5|01|0\n"), "%0", 0), ["%5"]);
        for n in 0..KEEP + 2 {
            // The first one was asked more, last of all.
            let seen = if n == 0 { 9999 } else { 1000 + n };
            panes += &format!("%{}|$0|%0|{seen}|01|1\n", 100 + n);
        }
        assert_eq!(unneeded(&panes, "%0", KEEP), ["%5", "%102", "%101"]);
        assert_eq!(unneeded(&panes, "%0", 0).len(), 1 + KEEP + 2);
    }

    #[test]
    fn agents_are_shown_while_they_or_theirs_work() {
        // Id, owner, status, result, collected, pid, kind and task.
        let panes = "%10|%0|working|||123|agent a | b\n%2|%0|done-unseen|done|1||agent waits\n%3|%2|||||scout starts\n\
                     %4|%0|ready|fail|||scout x\n%5|%0|ready|done|1||scout collected\n%6|%0|ready||||agent stopped\n\
                     %8|%9|working|||456|agent of another\n";
        let (agents, working) = tree(panes, "%0");
        let states: Vec<_> = agents.iter().map(|agent| (agent.pane.as_str(), agent.state)).collect();
        assert_eq!(states, [("%2", AgentState::Idle), ("%4", AgentState::Failed), ("%10", AgentState::Working)]);
        assert!(working);
        assert_eq!((agents[0].agents[0].state, agents[2].pid, agents[2].task.as_str()), (AgentState::Starting, Some(123), "a | b"));
        assert!(!tree("%4|%0|ready|done|||scout x\n", "%0").1);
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
    fn a_pane_gets_the_changed_environment() {
        let env = Env::from([("ODLA_T".into(), Some("it's".into())), ("HOME".into(), None), ("a;b".into(), Some("x".into()))]);
        let job = Job { session: String::new(), about: String::new(), is_agent: false, is_fork: false, report: false, env };
        let path = script("%1", b"true", &job).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(text.contains("\nexport ODLA_T='it'\\''s'\n") && text.contains("\nunset HOME\n"), "{text}");
        assert!(!text.contains("export HOME=") && !text.contains("a;b"));
    }

    #[test]
    fn panes_are_read_as_they_are_listed() {
        let sep = SEPARATOR.to_string();
        let joined = |fields: [&str; 7]| fields.join(&sep);
        let text = format!("{}\n{}\n{}", joined(["%113", "5:chezmoi/jobs", "host", "/workstation-config", "bash", "", "1"]), joined(["%42", "4:chezmoi", "π - odla", "/odla", "odla", "scout look | here", "1"]), joined(["nope", "0:x", "", "/", "zsh", "", ""]));
        assert_eq!(
            parse_panes(&text),
            [
                PaneInfo { id: "%113".into(), window: "5:chezmoi/jobs".into(), title: "host".into(), cwd: PathBuf::from("/workstation-config"), command: "bash".into(), agent: None, owner: true },
                PaneInfo { id: "%42".into(), window: "4:chezmoi".into(), title: "π - odla".into(), cwd: PathBuf::from("/odla"), command: "odla".into(), agent: Some("scout look | here".into()), owner: true },
            ]
        );
    }

    #[test]
    fn only_ids_of_panes_are_taken() {
        assert!(is_id("%5") && is_id("%120"));
        assert!(!is_id("%") && !is_id("5") && !is_id("%5}") && !is_id("jobs"));
    }
}
