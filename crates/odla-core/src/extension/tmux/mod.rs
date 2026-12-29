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
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tempfile::TempPath;

mod pane;
mod record;
mod tree;

use self::record::Record;
use crate::agent::{Event, Outcome};
use crate::tools::bash::Output;
use crate::tools::{shell_quote as quote, Env, MAX_PRINTED, Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument, in_cwd};
use crate::view::View;
use super::{CommandSpec, Extension, Host, from};
use super::agents::{CHILD, FORK, forked_from, parent_session};
use crate::settings::Settings;
use crate::message::Message;
use crate::session::{AgentSession, Session};
use crate::{paths, session, trust};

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
#[derive(Clone)]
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

pub const TOOL_NAMES: &[&str] = &["agent", "tmux_run", "tmux_wait"];

const COMMANDS: &[CommandSpec] = &[
    CommandSpec { name: "fork-tmux", about: "Go on in a copy of this session in a new tmux pane." },
    CommandSpec { name: "diff", about: "Show the uncommitted changes in a tmux popup." },
    CommandSpec { name: "log", about: "Show the whole session in a tmux popup." },
];

enum Update {
    Session { id: String, file: PathBuf, cwd: PathBuf, start: Option<bool> },
    Working,
    Finished { outcome: Outcome, file: PathBuf, jobs: bool },
    Idle,
    Flush(oneshot::Sender<()>),
    Exit(oneshot::Sender<()>),
}

/// The integration of this process with one tmux pane.
#[derive(Clone)]
pub struct Tmux {
    connection: Arc<Connection>,
    launch: Arc<Launch>,
}

struct Connection {
    pane: String,
    opening: Mutex<()>,
    opened: Notify,
    changed: Notify,
    updates: Option<mpsc::UnboundedSender<Update>>,
    initial_work: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Launch {
    agents: Vec<Kind>,
    fork: std::sync::Mutex<Vec<OsString>>,
}

impl Tmux {
    /// Start only when the user has enabled the integration and the pane is live.
    /// The CLI asks here before it chooses what session to open.
    pub async fn detect(interactive: bool, initial_work: bool) -> Option<Self> {
        let id = pane()?;
        if !Settings::load().enabled(NAME, false) {
            return None;
        }
        let found = timeout(Duration::from_secs(1), tmux(&["display-message", "-p", "-t", &id, "#{pane_id}"])).await.ok()?.ok()?;
        if found != id {
            return None;
        }
        let updates = interactive.then(|| {
            let (send, receive) = mpsc::unbounded_channel();
            tokio::spawn(pane::update(id.clone(), receive));
            send
        });
        Some(Self {
            connection: Arc::new(Connection {
                pane: id, opening: Mutex::new(()), opened: Notify::new(), changed: Notify::new(), updates,
                initial_work: initial_work.into(),
            }),
            launch: Arc::default(),
        })
    }

    /// Keep the pane and its observers when the session or model changes.
    pub fn with_launch(&self, agents: Vec<Kind>, fork: Vec<OsString>) -> Self {
        Self { connection: Arc::clone(&self.connection), launch: Arc::new(Launch { agents, fork: fork.into() }) }
    }

    /// The current session options a new pane should start with.
    pub fn set_fork_arguments(&self, arguments: Vec<OsString>) {
        *self.launch.fork.lock().unwrap() = arguments;
    }

    pub fn pane(&self) -> &str {
        &self.connection.pane
    }

    pub async fn resume(&self, cwd: &Path) -> Option<PathBuf> {
        pane::left(self.pane(), cwd).await
    }

    pub async fn shutdown(&self) {
        self.sync(Update::Exit).await;
    }

    /// Let a parent see the turn's pane result and its record before the reply arrives.
    pub(super) async fn flush(&self) {
        self.sync(Update::Flush).await;
    }

    async fn sync(&self, update: impl FnOnce(oneshot::Sender<()>) -> Update) {
        if let Some(updates) = &self.connection.updates {
            let (send, receive) = oneshot::channel();
            if updates.send(update(send)).is_ok() {
                let _ = receive.await;
            }
        }
    }

    fn update(&self, update: Update) {
        if let Some(updates) = &self.connection.updates {
            let _ = updates.send(update);
        }
    }

    fn session(&self, host: &Host, cwd: &Path, start: Option<bool>) {
        if self.connection.updates.is_some() && let Some((id, file)) = host.session() {
            self.update(Update::Session { id, file, cwd: cwd.into(), start });
        }
    }

    pub(super) fn changed(&self) {
        self.connection.changed.notify_one();
    }

    pub(super) async fn pending_children(&self) -> bool {
        working_agents(self.pane()).await.is_ok_and(|children| !children.is_empty())
    }
}

#[async_trait]
impl Extension for Tmux {
    fn name(&self) -> &'static str {
        NAME
    }

    fn tools(&self, host: &Host) -> Vec<Arc<dyn Tool>> {
        let interactive = self.connection.updates.is_some();
        let opener = Opener { connection: Arc::clone(&self.connection), host: host.clone(), interactive };
        let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Run(opener.clone()))];
        if !interactive {
            tools.push(Arc::new(Wait(opener.clone())));
        }
        if !interactive || host.extension::<super::Agents>().is_some() {
            tools.extend(self.launch.agents.iter().cloned().map(|kind| {
                Arc::new(Agent { opener: opener.clone(), kind }) as _
            }));
        }
        tools
    }

    fn commands(&self) -> &'static [CommandSpec] {
        if self.connection.updates.is_some() { COMMANDS } else { &[] }
    }

    async fn command(&self, name: &str, arguments: &str, host: &Host) -> anyhow::Result<String> {
        ensure!(arguments.is_empty(), "Use /{name} without arguments.");
        let cwd = host.cwd().context("There is no working directory.")?;
        match name {
            "diff" => pane::diff(self.pane(), &cwd).await?,
            "log" => {
                let (_, file) = host.session().context("There is nothing in this session yet.")?;
                pane::log(self.pane(), &cwd, &file).await?;
            }
            "fork-tmux" => {
                let (_, file) = host.session().context("There is nothing in this session yet.")?;
                ensure!(tokio::fs::try_exists(&file).await?, "There is nothing in this session yet.");
                let pane = self.pane().to_owned();
                let arguments = self.launch.fork.lock().unwrap().clone();
                let left = host.left();
                tokio::task::spawn_blocking(move || fork(&pane, &cwd, &file, &arguments, &left)).await??;
            }
            _ => unreachable!("only the registered commands run here"),
        }
        Ok(String::new())
    }

    fn session_start(&self, _: &str, cwd: &Path, host: &Host) {
        if self.connection.updates.is_none() {
            return;
        }
        let start = self.connection.initial_work.load(std::sync::atomic::Ordering::Relaxed);
        self.session(host, cwd, Some(start));
        host.observe(report(host.clone(), Arc::clone(&self.connection)));
        host.observe(tree::show(host.clone(), Arc::clone(&self.connection)));
    }

    fn agent_replaced(&self, host: &Host) {
        if let Some(cwd) = host.cwd() {
            self.session(host, &cwd, None);
        }
    }

    fn on_event(&self, event: &Event, host: &Host) {
        if self.connection.updates.is_none() {
            return;
        }
        match event {
            Event::Prompt { .. } | Event::Compacting => {
                self.connection.initial_work.store(false, std::sync::atomic::Ordering::Relaxed);
                self.update(Update::Working);
                self.changed();
            }
            Event::Idle(outcome) => {
                if let Some((_, file)) = host.session() {
                    self.update(Update::Finished { outcome: outcome.clone(), file, jobs: host.has_jobs() });
                }
            }
            _ => {}
        }
    }

    fn wake_preview<'a>(&self, text: &'a str) -> &'a str {
        text.lines().next().unwrap_or_default().trim_end_matches(" Its output:").trim_end_matches(" Its screen:")
    }

    fn foreground_idle(&self, _: &Host) {
        self.update(Update::Idle);
    }

    async fn before_sleep(&self, host: &Host) -> anyhow::Result<()> {
        self.flush().await;
        let (session, _) = host.session().context("there is no session")?;
        ensure!(running(&session).await.is_empty(), "a command runs in another pane");
        ensure!(!agents_work(self.pane()).await, "another agent works for this one");
        Ok(())
    }
}

/// The id of the tmux pane this process is in.
fn pane() -> Option<String> {
    std::env::var_os("TMUX").filter(|tmux| !tmux.is_empty())?;
    std::env::var("TMUX_PANE").ok().filter(|pane| is_id(pane))
}

fn is_id(pane: &str) -> bool {
    pane.strip_prefix('%').is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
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

/// Copy the session and open a pane for it. Once we ask tmux to open the
/// pane, wait for its answer so the copy and pane are committed together.
fn fork(pane: &str, cwd: &Path, file: &Path, arguments: &[OsString], left: &CancellationToken) -> anyhow::Result<()> {
    let program = paths::executable()?;
    let copy = TempPath::try_from_path(Session::copy(file, cwd)?)?;
    if left.is_cancelled() {
        return Ok(());
    }

    let direction = std::process::Command::new("tmux").args(["display-message", "-p", "-t", pane, DIRECTION])
        .output().context("running tmux")?;
    ensure!(direction.status.success(), "tmux: {}", String::from_utf8_lossy(&direction.stderr).trim());
    let direction = String::from_utf8_lossy(&direction.stdout);
    let mut text = exports(&Env::new());
    text.extend_from_slice(format!("unset {FORK} {CHILD}\nexec ").as_bytes());
    text.extend(quote(program.as_os_str()));
    for word in arguments.iter().map(OsString::as_os_str).chain([OsStr::new("--session"), copy.as_os_str()]) {
        text.push(b' ');
        text.extend(quote(word));
    }
    text.push(b'\n');
    let mut script = tempfile::Builder::new().prefix("odla-pane-").tempfile()?;
    script.write_all(&text)?;
    let script = script.into_temp_path();
    if left.is_cancelled() {
        return Ok(());
    }

    let result = std::process::Command::new("tmux").args(["split-window", direction.trim(), "-t", pane, "-c"])
        .arg(cwd).arg("bash").arg(script.as_os_str()).output().context("running tmux")?;
    ensure!(result.status.success(), "tmux: {}", String::from_utf8_lossy(&result.stderr).trim());
    // The new pane may still be opening the files. The script removes itself.
    script.keep()?;
    copy.keep()?;
    Ok(())
}

/// Write a script that runs `command` as `bash` here would, for `job`.
fn script(command: &[u8], job: &Job) -> std::io::Result<PathBuf> {
    let mut text = exports(&job.env);
    // Exported above when this one is a fork.
    text.extend_from_slice(format!("unset {FORK}\n").as_bytes());
    if job.is_agent {
        text.extend_from_slice(format!("export {CHILD}=").as_bytes());
        text.extend(quote(OsStr::new(&job.session)));
        if job.is_fork {
            text.extend_from_slice(format!("\nexport {FORK}=\"${CHILD}\"").as_bytes());
        }
        text.push(b'\n');
    }
    // tmux copies what a command prints, so that it still has a terminal. All of it is in
    // the file once the mark is, which no terminal shows. The exit code comes last.
    // An agent draws on its screen, and stderr is for why it could not start.
    text.extend_from_slice(b"_odla_record=");
    text.extend(quote(record::prefix(&job.session).as_os_str()));
    text.extend_from_slice(b"\n_odla_server=${TMUX%,*}; _odla_record=$_odla_record${_odla_server##*,}.${TMUX_PANE#%}; mkdir -p -m 700 \"$_odla_record\"\n");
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
    let script = script(command, job)?;
    let result = place(owner, cwd, &script).await;
    if result.is_err() {
        let _ = std::fs::remove_file(&script);
    }
    let pane = result?;
    // Record ownership before returning the pane to the model. Its shell can
    // still be starting when the model finishes the turn and looks for children.
    let mut metadata = vec!["set", "-p", "-t", &pane, OWNER, owner];
    if job.is_agent {
        metadata.extend([";", "set", "-p", "-t", &pane, AGENT, &job.about]);
    }
    let _ = tmux(&metadata).await;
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
async fn tidy(owner: &str, quitting: bool) {
    // With an agent go the panes that it opened.
    while close_unneeded(owner, if quitting { 0 } else { KEEP }).await.unwrap_or(false) {}
}

/// Leaves the last `keep` agents. Tells whether any pane was closed.
async fn close_unneeded(owner: &str, keep: usize) -> anyhow::Result<bool> {
    let finished = format!("#{{&&:#{{{RESULT}}},#{{!=:#{{{STATUS}}},working}}}}");
    let format =
        format!("#{{pane_id}}|#{{session_id}}|#{{{OWNER}}}|#{{{SEEN}}}|#{{window_active}}#{{?session_attached,1,0}}|{finished}");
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
async fn working_agents(owner: &str) -> anyhow::Result<Vec<AgentPane>> {
    let [only, format] = agents_format();
    let (agents, working) = tree(&tmux(&["list-panes", "-a", "-f", &only, "-F", &format]).await?, owner);
    Ok(if working { agents } else { Vec::new() })
}

/// Whether [`working_agents`] would find any. It takes a few milliseconds.
async fn agents_work(owner: &str) -> bool {
    let [only, format] = agents_format();
    tmux(&["list-panes", "-a", "-f", &only, "-F", &format]).await.is_ok_and(|panes| tree(&panes, owner).1)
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
    connection: Arc<Connection>,
    host: Host,
    interactive: bool,
}

impl Opener {
    async fn open(&self, cwd: &Path, command: &[u8], about: String, is_agent: bool, is_fork: bool, env: Env) -> ToolOutput {
        let session = self.host.session().map(|(id, _)| id).unwrap_or_default();
        let job = Job { session, about, is_agent, is_fork, report: self.interactive, env };
        let _one = self.connection.opening.lock().await;
        let opened = open(&self.connection.pane, cwd, command, &job).await;
        self.connection.opened.notify_one();
        self.connection.changed.notify_one();
        match opened {
            Ok(pane) => ToolOutput::ok(pane),
            Err(error) => ToolOutput::error(format!("Could not open a pane: {error:#}")),
        }
    }
}

/// Open the session of an agent that this one started again, in a new pane. It has
/// nothing to do yet; `message` is what it will get. Returns the pane.
pub(super) async fn reopen(integration: &Tmux, host: &Host, agent: &AgentSession, cwd: &Path, message: &str) -> anyhow::Result<String> {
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
    let _one = integration.connection.opening.lock().await;
    let pane = open(integration.pane(), &agent.cwd, &command, &job).await?;
    integration.connection.opened.notify_one();
    integration.changed();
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
async fn set_replied(pane: &str, replied: bool) {
    if let Some(session) = parent_session()
        && let Some(record) = record::of(&session, pane)
    {
        record.set_replied(replied).await;
    }
}

/// Tell the agent of `host` how each command that its session started in a pane
/// ended, also one from before a restart. An agent reports itself, unless it is
/// quit before. This only looks while something runs, and rarely if that is long.
async fn report(host: Host, connection: Arc<Connection>) {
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
            if timeout(pause, connection.opened.notified()).await.is_err() {
                continue;
            }
        } else {
            connection.opened.notified().await;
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
    fn shell_arguments(&self) -> &'static [&'static str] {
        &["command"]
    }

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
                          For a pane with an agent, wait until it is done and return its reply. In Lua, returns a table like bash, \
                          with the reply or command output in output. A timeout raises an error and leaves the pane running."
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
    let format = format!("#{{pane_dead}}|#{{{STATUS}}}|#{{{RESULT}}}");
    let line = tmux(&["list-panes", "-a", "-f", &format!("#{{==:#{{pane_id}},{pane}}}"), "-F", &format]).await?;
    // After that, as in `jobs`.
    if let Some(code) = record.code() {
        return Ok(State::Ended(code));
    }
    let mut fields = line.splitn(3, '|');
    match (fields.next(), fields.next(), fields.next()) {
        (Some("0"), Some("working"), _) => Ok(State::Working),
        (_, _, Some(result)) if !result.is_empty() => Ok(State::Result(result.to_owned())),
        (Some("0"), _, _) => Ok(State::Working),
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
        let path = script(b"true", &job).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(text.contains("\nexport ODLA_T='it'\\''s'\n") && text.contains("\nunset HOME\n"), "{text}");
        assert!(!text.contains("export HOME=") && !text.contains("a;b"));
    }

    #[test]
    fn only_ids_of_panes_are_taken() {
        assert!(is_id("%5") && is_id("%120"));
        assert!(!is_id("%") && !is_id("5") && !is_id("%5}") && !is_id("jobs"));
    }
}
