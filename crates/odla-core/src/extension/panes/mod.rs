//! Pane jobs, agent launches, and session commands shared by terminal adapters.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tempfile::TempPath;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

mod record;
mod tree;

use self::record::{Description, Record};
use super::agents::{CHILD, FORK, forked_from, parent_session};
use super::terminal::{TerminalWorkspace, OpenPane, Pane, PaneChange, PaneResult, Placement, SessionLocation, Status};
use super::{CommandSpec, Extension, Host, from};
use crate::agent::{Event, Outcome};
use crate::message::Message;
use crate::session::{AgentSession, Session};
use crate::tools::bash::Output;
use crate::tools::{Env, MAX_PRINTED, Tool, ToolCtx, ToolOutput, ToolSpec, argument, in_cwd, parse, shell_quote as quote};
use crate::view::{Line, Span, Style, View};
use crate::{paths, session, trust};

/// What such an agent is told between that conversation and its task.
const FORKED: &str = "You are another agent now, started by the one in the conversation above with a copy of it.\n\
It goes on itself with what the user asked for there, and with what runs in the background. Do only the task that \
follows. Your last reply goes to it by itself, once the agents you started are done. You cannot use `agent`.";
pub(super) const NAME: &str = "panes";
const ABOUT: usize = 80;
const COMMAND: &str = "command";
/// For the descriptions of what [`report`] is about.
const TOLD: &str = " You get its exit code and output by themselves when it ends, however long that takes: do not wait, \
                    sleep or look for that, but do other work or end your turn.";

const FIRST_LOOK: Duration = Duration::from_millis(50);
const LAST_LOOK: Duration = Duration::from_secs(1);
/// Between two looks at what runs for long.
const RARELY: Duration = Duration::from_secs(10);
/// How long a reported agent's pane stays after its reply was collected, so it
/// can still be seen and asked by its pane id. The tree above the prompt lets
/// go of it after the same while (see `tree::show`).
const RETAIN: Duration = Duration::from_secs(30);

/// An agent that this one can start, as a tool.
#[derive(Clone)]
pub struct Kind {
    pub name: String,
    /// What to use it for. How to is added.
    pub about: String,
    /// The model it runs on, resolved where kinds are made: shown with its task, as that is part of what was asked for.
    pub model: String,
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

pub const TOOL_NAMES: &[&str] = &["agent", "pane_run", "pane_wait"];

const FORK_COMMAND: CommandSpec = CommandSpec { name: "fork-pane", about: "Go on in a copy of this session in a new pane." };
const COMMANDS: &[CommandSpec] = &[
    FORK_COMMAND, CLOSE_AGENTS, FOCUS_AGENT,
    CommandSpec { name: "diff", about: "Show the uncommitted changes in a popup." },
    CommandSpec { name: "log", about: "Show the whole session in a popup." },
];
const CLOSE_AGENTS: CommandSpec = CommandSpec { name: "close-agents", about: "Close this session's agent panes that have reported." };
const FOCUS_AGENT: CommandSpec = CommandSpec { name: "focus-agent", about: "Focus an agent's pane, by the pane id it returned: /focus-agent %7" };
const NO_POPUP: &[CommandSpec] = &[FORK_COMMAND, CLOSE_AGENTS, FOCUS_AGENT];

enum Update {
    Session { id: String, file: PathBuf, cwd: PathBuf, start: Option<bool> },
    Working,
    Finished { outcome: Outcome, file: PathBuf, jobs: bool },
    Idle,
    Flush(oneshot::Sender<()>),
    Exit(oneshot::Sender<()>),
}

/// One session's pane tools, sharing the adapter across model changes.
#[derive(Clone)]
pub struct Panes {
    connection: Arc<Connection>,
    launch: Arc<Launch>,
}

struct Connection {
    workspace: Arc<dyn TerminalWorkspace>,
    opening: Mutex<()>,
    opened: Notify,
    changed: Notify,
    updates: Option<mpsc::UnboundedSender<Update>>,
    initial_work: AtomicBool,
    /// The prompt to wake with when a pane reports, by pane, from `when_done`.
    waits: Mutex<std::collections::BTreeMap<String, String>>,
}

#[derive(Default)]
struct Launch {
    agents: Vec<Kind>,
    fork: std::sync::Mutex<Vec<OsString>>,
}

impl Panes {
    pub fn new(workspace: Arc<dyn TerminalWorkspace>, interactive: bool, initial_work: bool) -> Self {
        let (send, receive) = mpsc::unbounded_channel();
        let connection = Arc::new(Connection {
            workspace, opening: Mutex::new(()), opened: Notify::new(), changed: Notify::new(),
            updates: interactive.then_some(send), initial_work: initial_work.into(), waits: Mutex::new(Default::default()),
        });
        if interactive {
            tokio::spawn(updates(Arc::clone(&connection.workspace), receive));
        }
        Self { connection, launch: Arc::default() }
    }

    /// The terminal workspace available to this session.
    pub fn workspace(&self) -> &Arc<dyn TerminalWorkspace> {
        &self.connection.workspace
    }

    pub async fn resume(&self, cwd: &Path) -> Option<PathBuf> {
        let marker = self.workspace().previous_session().await?;
        let same = match (tokio::fs::canonicalize(&marker.cwd).await, tokio::fs::canonicalize(cwd).await) {
            (Ok(saved), Ok(current)) => saved == current,
            _ => marker.cwd == cwd,
        };
        if same && tokio::fs::try_exists(&marker.file).await.ok()? && !Session::in_use(&marker.file) {
            return Some(marker.file);
        }
        None
    }

    /// Keep the pane and its observers when the session or model changes.
    pub fn with_launch(&self, agents: Vec<Kind>, fork: Vec<OsString>) -> Self {
        Self { connection: Arc::clone(&self.connection), launch: Arc::new(Launch { agents, fork: fork.into() }) }
    }

    /// The current session options a new pane should start with.
    pub fn set_fork_arguments(&self, arguments: Vec<OsString>) {
        *self.launch.fork.lock().unwrap() = arguments;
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

    /// The prompt asked for with when_done for `pane`, taken away so it is used once.
    pub(super) async fn take_wait(&self, pane: &str) -> Option<String> {
        self.connection.waits.lock().await.remove(pane)
    }

    pub(super) async fn pending_children(&self) -> bool {
        working_agents(&**self.workspace()).await.is_ok_and(|children| !children.is_empty())
    }

    pub(super) async fn running(&self, session: &str) -> Vec<String> {
        let jobs = jobs(session, &**self.workspace()).await.unwrap_or_default();
        jobs.into_iter().filter(|job| job.end == End::Runs && !job.record.description.agent).map(|job| {
            let Description { pane, about, .. } = job.record.description;
            format!("Pane {pane}: {}", cut(about.strip_prefix("command ").unwrap_or(&about)))
        }).collect()
    }

    pub(super) async fn runs(&self, pane: &str) -> bool {
        self.workspace().panes().await.is_ok_and(|panes| panes.iter().any(|open| open.id == pane && open.running))
    }
}

#[async_trait]
impl Extension for Panes {
    fn name(&self) -> &'static str {
        NAME
    }

    fn tools(&self, host: &Host) -> Vec<Arc<dyn Tool>> {
        let interactive = self.connection.updates.is_some();
        let opener = Opener { connection: Arc::clone(&self.connection), host: host.clone(), interactive };
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        if self.workspace().can_capture() {
            tools.push(Arc::new(Run(opener.clone())));
        }
        if !interactive && (self.workspace().can_capture() || !self.launch.agents.is_empty()) {
            tools.push(Arc::new(Wait(opener.clone())));
        }
        if !interactive || host.extension::<super::Agents>().is_some() {
            tools.extend(self.launch.agents.iter().cloned().map(|kind| {
                Arc::new(Agent { opener: opener.clone(), kind }) as _
            }));
            tools.push(Arc::new(Stop(opener.clone())));
        }
        if interactive && host.extension::<super::Agents>().is_some() {
            tools.push(Arc::new(WhenDone { connection: Arc::clone(&self.connection), host: host.clone() }));
        }
        tools
    }

    fn commands(&self) -> &'static [CommandSpec] {
        if self.connection.updates.is_none() {
            &[]
        } else if self.workspace().can_show_popup() {
            COMMANDS
        } else {
            NO_POPUP
        }
    }

    async fn command(&self, name: &str, arguments: &str, host: &Host) -> anyhow::Result<String> {
        if name == "focus-agent" {
            let pane = arguments.trim();
            ensure!(!pane.is_empty() && !pane.contains(char::is_whitespace), "Use /focus-agent <pane id>.");
            ensure!(self.workspace().panes().await?.iter().any(|open| open.id == pane), "no pane {pane} here");
            self.workspace().focus(pane).await?;
            return Ok(String::new());
        }
        ensure!(arguments.is_empty(), "Use /{name} without arguments.");
        let cwd = host.cwd().context("There is no working directory.")?;
        match name {
            "diff" => self.workspace().popup(" Changes ", &cwd,
                b"{ git -c color.status=always status --short; echo; git -c color.ui=always diff HEAD; } 2>&1 | less -R").await?,
            "log" => {
                let (_, file) = host.session().context("There is nothing in this session yet.")?;
                ensure!(tokio::fs::try_exists(&file).await?, "There is nothing in this session yet.");
                let mut command = quote(paths::executable()?.as_os_str());
                command.extend_from_slice(b" __log ");
                command.extend(quote(file.as_os_str()));
                command.extend_from_slice(b" | less -R");
                self.workspace().popup(" Session ", &cwd, &command).await?;
            }
            "close-agents" => return close_reported(&**self.workspace()).await,
            "fork-pane" => {
                let (_, file) = host.session().context("There is nothing in this session yet.")?;
                ensure!(tokio::fs::try_exists(&file).await?, "There is nothing in this session yet.");
                let arguments = self.launch.fork.lock().unwrap().clone();
                fork(host, Arc::clone(self.workspace()), cwd, file, arguments).await?;
            }
            _ => unreachable!("only the registered commands run here"),
        }
        Ok(String::new())
    }

    fn session_start(&self, _: &str, cwd: &Path, host: &Host) {
        if self.connection.updates.is_none() {
            return;
        }
        let start = self.connection.initial_work.load(Ordering::Relaxed);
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
                self.connection.initial_work.store(false, Ordering::Relaxed);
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
        ensure!(self.running(&session).await.is_empty(), "a command runs in another pane");
        ensure!(!agents_work(&**self.workspace()).await?, "another agent works for this one");
        Ok(())
    }
}

async fn fork(host: &Host, workspace: Arc<dyn TerminalWorkspace>, cwd: PathBuf, file: PathBuf, arguments: Vec<OsString>) -> anyhow::Result<()> {
    let cancel = host.left();
    host.finish(async move {
        let program = paths::executable()?;
        let copy = tokio::task::spawn_blocking({
            let cwd = cwd.clone();
            move || -> anyhow::Result<TempPath> { Ok(TempPath::try_from_path(Session::copy(&file, &cwd)?)?) }
        }).await??;
        let mut command = b"exec ".to_vec();
        command.extend(quote(program.as_os_str()));
        for word in arguments.iter().map(OsString::as_os_str).chain([OsStr::new("--session"), copy.as_os_str()]) {
            command.push(b' ');
            command.extend(quote(word));
        }
        let env = separate_env(Env::new());
        let opened = workspace.open(OpenPane {
            cwd: &cwd, command: &command, env: &env, placement: Placement::Foreground,
            owner: None, label: None, capture_to: None, cancel: &cancel,
        }).await?;
        if opened.is_some() {
            copy.keep()?;
        }
        Ok(())
    }).await?
}

fn separate_env(mut env: Env) -> Env {
    for name in [CHILD, FORK, record::ENV] {
        env.insert(name.into(), None);
    }
    env
}

async fn updates(workspace: Arc<dyn TerminalWorkspace>, mut queue: mpsc::UnboundedReceiver<Update>) {
    let shared = Arc::clone(&workspace);
    let workspace = &*workspace;
    let pane = workspace.current_pane();
    let child = parent_session().is_some();
    while let Some(update) = queue.recv().await {
        match update {
            Update::Session { id, file, cwd, start } => {
                let _ = workspace.remember_session(Some(&SessionLocation { id, file, cwd })).await;
                if let Some(start) = start {
                    let change = if start { PaneChange::Working } else { PaneChange::Ready { clear_result: !child } };
                    let _ = workspace.update(pane, change).await;
                }
            }
            Update::Working => {
                record::set_replied(false).await;
                let _ = workspace.update(pane, PaneChange::Working).await;
            }
            Update::Finished { outcome, file, jobs } => {
                let result = match outcome {
                    Outcome::Done if jobs || (child && agents_work(workspace).await.unwrap_or(false)) => None,
                    Outcome::Done => Some(PaneResult::Done(file)),
                    Outcome::Failed(error) => Some(PaneResult::Failed(error)),
                    Outcome::Aborted => None,
                };
                if let Some(result) = result
                    && workspace.update(pane, PaneChange::Result(&result)).await.is_ok()
                {
                    record::set_replied(true).await;
                }
            }
            Update::Idle => {
                let _ = workspace.update(pane, PaneChange::Idle).await;
                tidy(workspace).await;
                // A reply collected just now is closed when its grace is over,
                // even if nothing else happens here meanwhile.
                let workspace = Arc::clone(&shared);
                tokio::spawn(async move {
                    sleep(RETAIN).await;
                    tidy(&*workspace).await;
                });
            }
            Update::Flush(done) => { let _ = done.send(()); }
            Update::Exit(done) => {
                let _ = workspace.update(pane, PaneChange::Clear { clear_result: !child }).await;
                let _ = workspace.remember_session(None).await;
                let _ = done.send(());
                return;
            }
        }
    }
}

struct Job {
    about: String,
    is_agent: bool,
    is_fork: bool,
    env: Env,
    copy: Option<TempPath>,
}

/// Cut `text` to `max` characters at a word end, with an ellipsis when cut.
fn words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    let head = match head.rfind(' ') {
        Some(at) if at > 0 => &head[..at],
        _ => &head,
    };
    format!("{}…", head.trim_end())
}

/// The label is shown alongside the pane, so a person can tell it apart at a
/// glance. Keep it on one line: the task's first line, which a task begins
/// with to name itself (see the agent tools' descriptions), cut at a word end.
fn about(kind: &str, task: &str) -> String {
    let first = task.lines().find(|line| !line.trim().is_empty()).unwrap_or_default();
    let flat: String = first.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    format!("{kind} {}", words(&flat, ABOUT).trim_end_matches(';'))
}

async fn open(
    connection: &Connection, cwd: &Path, command: &[u8], session: &str, job: Job, cancel: &CancellationToken,
) -> anyhow::Result<Option<String>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let _one = connection.opening.lock().await;
    let workspace = &*connection.workspace;
    let dir = tokio::task::spawn_blocking({
        let workspace = Arc::clone(&connection.workspace);
        let session = session.to_owned();
        move || record::prepare(&session, &*workspace)
    }).await??;
    let mut env = separate_env(job.env);
    let mut script = command.to_vec();
    if job.is_agent {
        env.insert(CHILD.into(), Some(session.to_owned()));
        if job.is_fork {
            env.insert(FORK.into(), Some(session.to_owned()));
        }
        script = format!("export {}=", record::ENV).into_bytes();
        script.extend(quote(dir.path().as_os_str()));
        script.push(b'\n');
        script.extend(command);
        script.extend(b" 2> ");
        script.extend(quote(dir.path().join("output").as_os_str()));
    }
    let pane = workspace.open(OpenPane {
        cwd, command: &script, env: &env, placement: Placement::Background,
        owner: Some(workspace.current_pane()), label: job.is_agent.then_some(job.about.as_str()),
        capture_to: (!job.is_agent).then_some(dir.path()), cancel,
    }).await?;
    if let Some(pane) = &pane {
        // The process may already be using the copy even if recording fails.
        if let Some(copy) = job.copy {
            copy.keep()?;
        }
        let description = Description {
            instance: workspace.instance().to_owned(), pane: pane.clone(), about: job.about, agent: job.is_agent,
        };
        connection.changed.notify_one();
        tokio::task::spawn_blocking(move || record::publish(dir, &description)).await??;
        connection.opened.notify_one();
        tidy(workspace).await;
    }
    Ok(pane)
}

/// Close panes whose result was collected: this one's own once the reply has
/// been collected for RETAIN, and any whose owner pane is gone at once. A pane
/// being looked at is left alone.
async fn tidy(workspace: &dyn TerminalWorkspace) {
    while let Ok(panes) = workspace.panes().await {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let mut closed = false;
        for pane in unneeded(&panes, workspace.current_pane(), now) {
            closed |= workspace.close(pane).await.is_ok();
        }
        if !closed {
            break;
        }
    }
}

fn unneeded<'a>(panes: &'a [Pane], owner: &str, now: u128) -> Vec<&'a str> {
    let Some(current) = panes.iter().find(|pane| pane.id == owner) else { return Vec::new() };
    panes.iter()
        .filter(|pane| pane.group == current.group && pane.result.is_some() && pane.status != Status::Working && !pane.visible)
        .filter(|pane| {
            let Some(parent) = pane.owner.as_deref() else { return false };
            // This one's own: only once its reply was collected a while ago.
            // Working in it again takes the collection away (see `collected`).
            parent == owner && collected(pane, now)
            // Another one's, whose owner pane is gone: nobody is left to close it.
                || parent != owner && !panes.iter().any(|other| other.id == parent)
        })
        .map(|pane| pane.id.as_str())
        .collect()
}

/// Whether `pane`'s reply was collected at least RETAIN ago. `seen` is set
/// when the reply reaches the odla that started it, and taken away when that
/// pane works again, as when the user wrote to it: then it is theirs.
fn collected(pane: &Pane, now: u128) -> bool {
    pane.seen.is_some_and(|seen| now.saturating_sub(seen) >= RETAIN.as_millis())
}

/// Close this session's reported agent panes that are not being looked at, for `/close-agents`.
async fn close_reported(workspace: &dyn TerminalWorkspace) -> anyhow::Result<String> {
    let current = workspace.current_pane();
    let mut closed = 0;
    for pane in workspace.panes().await? {
        if pane.owner.as_deref() == Some(current) && pane.result.is_some() && pane.status != Status::Working && !pane.visible
            && workspace.close(&pane.id).await.is_ok() {
            closed += 1;
        }
    }
    Ok(if closed == 0 {
        "No reported agent pane to close.".into()
    } else if closed == 1 {
        "Closed 1 reported agent pane.".into()
    } else {
        format!("Closed {closed} reported agent panes.")
    })
}

async fn working_agents(workspace: &dyn TerminalWorkspace) -> anyhow::Result<Vec<AgentPane>> {
    let (agents, working) = tree(&workspace.panes().await?, workspace.current_pane());
    Ok(if working { agents } else { Vec::new() })
}

/// Whether [`working_agents`] would find any, and so fails rather than
/// hangs or says no if the workspace does not answer.
async fn agents_work(workspace: &dyn TerminalWorkspace) -> anyhow::Result<bool> {
    Ok(!working_agents(workspace).await?.is_empty())
}

fn tree(panes: &[Pane], owner: &str) -> (Vec<AgentPane>, bool) {
    let mut found = Vec::new();
    let mut any = false;
    for pane in panes.iter().filter(|pane| pane.owner.as_deref() == Some(owner) && pane.id != owner) {
        let Some(about) = &pane.label else { continue };
        let state = match (&pane.result, pane.status, pane.seen) {
            (_, Status::Working, _) => AgentState::Working,
            // A finished agent stays in the tree for a while after its reply was collected, so its end can be seen where it worked; how long is the panel's business (see `tree::show`).
            (Some(PaneResult::Done(_)), _, _) => AgentState::Done,
            (Some(PaneResult::Failed(_)), _, _) => AgentState::Failed,
            (None, Status::Starting, _) if pane.running => AgentState::Starting,
            _ => AgentState::Idle,
        };
        let (agents, below) = tree(panes, &pane.id);
        let working = below || matches!(state, AgentState::Starting | AgentState::Working);
        any |= working;
        if working || !agents.is_empty() || matches!(state, AgentState::Done | AgentState::Failed) {
            let (kind, task) = about.split_once(' ').unwrap_or((about, ""));
            found.push(AgentPane { pane: pane.id.clone(), pid: pane.pid, kind: kind.into(), task: task.into(), state, agents });
        }
    }
    (found, any)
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

/// Opens panes for the odla in `pane`.
#[derive(Clone)]
struct Opener {
    connection: Arc<Connection>,
    host: Host,
    interactive: bool,
}

impl Opener {
    async fn open(&self, cwd: PathBuf, command: Vec<u8>, job: Job, stop: CancellationToken) -> ToolOutput {
        let session = self.host.session().map(|(id, _)| id).unwrap_or_default();
        let connection = Arc::clone(&self.connection);
        let cancel = self.host.left().child_token();
        let opened = self.host.finish(async move {
            let launch = open(&connection, &cwd, &command, &session, job, &cancel);
            tokio::pin!(launch);
            let opened = tokio::select! {
                biased;
                () = stop.cancelled() => {
                    cancel.cancel();
                    launch.await
                }
                opened = &mut launch => opened,
            }?;
            opened.context("launch was cancelled")
        }).await.map_err(anyhow::Error::from).and_then(|result| result);
        match opened {
            Err(error) => ToolOutput::error(format!("Could not open a pane: {error:#}")),
            Ok(pane) => {
                // The text stays the id, for whoever is told to use it in a pane;
                // what is shown gains the name gathered now for this pane, when it has one.
                match self.host.pane_names(std::slice::from_ref(&pane)).await.get(&pane).cloned() {
                    Some(label) => ToolOutput::ok(pane.clone()).shown(format!("{pane} · {label}").into()),
                    None => ToolOutput::ok(pane),
                }
            }
        }
    }
}

/// Open the session of an agent that this one started again, in a new pane. It has
/// nothing to do yet; `message` is what it will get. Returns the pane.
pub(super) async fn reopen(integration: &Panes, host: &Host, agent: &AgentSession, cwd: &Path, message: &str) -> anyhow::Result<String> {
    // Some terminals fall back to a different directory when this one is gone.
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
    let job = Job { about, is_agent: true, is_fork: agent.fork, env: Env::new(), copy: None };
    let connection = Arc::clone(&integration.connection);
    let cwd = agent.cwd.clone();
    let cancel = host.left();
    host.finish(async move {
        open(&connection, &cwd, &command, &session, job, &cancel).await?.context("launch was cancelled")
    }).await?
}

/// Tell the agent of `host` how each command that its session started in a pane
/// ended, also one from before a restart. An agent reports itself, unless it is
/// quit before. This only looks while something runs, and rarely if that is long.
async fn report(host: Host, connection: Arc<Connection>) {
    let Some((session, _)) = host.session() else { return };
    let mut since = Instant::now();
    loop {
        let Ok(jobs) = jobs(&session, &*connection.workspace).await else {
            let _ = timeout(RARELY, connection.opened.notified()).await;
            continue;
        };
        for job in &jobs {
            if matches!(job.end, End::Runs) {
                continue;
            }
            let output = job.record.output(false).await.unwrap_or_else(|error| format!("[{error:#}]"));
            // A prompt asked for with when_done replaces the usual report text, once.
            let prompt = connection.waits.lock().await.remove(&job.record.description.pane);
            host.report(&completion(&job.record.description, &job.end, &output, prompt));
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

/// What a pane's end is told as, with its output: under a prompt from
/// `when_done` instead of the usual text, when there is one. A running pane
/// never reaches here; its caller leaves those alone.
fn completion(description: &Description, end: &End, output: &str, prompt: Option<String>) -> String {
    let (kind, task) = description.about.split_once(' ').unwrap_or((&description.about, ""));
    let how = match end {
        End::Code(code) => format!("ended with exit code {code}. Its output:"),
        End::Closed => "was quit before it had a reply. It said:".to_owned(),
        End::Runs => return String::new(),
    };
    let output = if output.is_empty() { "[No output]" } else { output };
    let message = format!("The {kind} in the pane {} ({}) {how}\n\n{output}", description.pane, cut(task));
    match prompt {
        Some(prompt) => format!("{prompt}\n\n{message}"),
        None => message,
    }
}

fn cut(task: &str) -> String {
    words(task, 80)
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
    end: End,
}

/// What `session` started in each pane of `workspace`, by pane id, also after
/// the pane closed: `command ...` for a command, the kind and task for an agent.
/// For another extension that names panes.
pub(super) async fn job_abouts(session: &str, workspace: &dyn TerminalWorkspace) -> Vec<(String, String)> {
    record::all(session)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|record| record.description.instance == workspace.instance())
        .map(|record| (record.description.pane, record.description.about))
        .collect()
}

async fn jobs(session: &str, workspace: &dyn TerminalWorkspace) -> anyhow::Result<Vec<Started>> {
    let records = record::all(session).await?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    // A command writes its code before its pane closes.
    let panes = workspace.panes().await?;
    Ok(records.into_iter().filter_map(|record| started(record, workspace, &panes)).collect())
}

fn started(record: Record, workspace: &dyn TerminalWorkspace, panes: &[Pane]) -> Option<Started> {
    let description = &record.description;
    let here = description.instance == workspace.instance();
    let is_open = here && panes.iter().any(|pane| pane.id == description.pane && pane.running);
    let end = match record.code() {
        Some(code) => End::Code(code),
        None if record.has_replied() && is_open => return None,
        None if is_open => End::Runs,
        None if !here && workspace.instance_running(&description.instance) != Some(false) => return None,
        None if record.has_replied() || !here || !description.agent => {
            record.remove();
            return None;
        }
        None => End::Closed,
    };
    Some(Started { record, end })
}

struct Stop(Opener);

#[derive(Deserialize)]
struct StopArgs {
    pane: String,
}

#[async_trait]
impl Tool for Stop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "agent_stop".into(),
            description: "Stop an agent this session started, by the pane id its launch returned. Its pane closes \
                          and it sends no report; its session is kept, so agent_send can ask it more by session id. \
                          To redirect it instead, use agent_send.".into(),
            parameters: json!({"type": "object", "properties": {"pane": {"type": "string", "description": "The pane id returned when the agent was started"}}, "required": ["pane"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        argument(arguments, "pane").into()
    }

    async fn run(&self, arguments: Value, _ctx: &ToolCtx) -> ToolOutput {
        let args: StopArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let Some((session, _)) = self.0.host.session() else { return ToolOutput::error("There is no session") };
        let workspace = self.0.connection.workspace.clone();
        let records = record::all(&session).await.unwrap_or_default();
        let Some(record) = records.iter().find(|record| record.description.pane == args.pane && record.description.instance == workspace.instance() && record.description.agent) else {
            return ToolOutput::error(format!("No agent pane {} started by this one", args.pane));
        };
        // Taken away first, so its end is not also reported as a quit.
        record.remove();
        match workspace.close(&args.pane).await {
            Ok(()) => {
                self.0.connection.changed.notify_one();
                ToolOutput::ok(format!("Stopped the agent in pane {}.", args.pane))
            }
            Err(error) => ToolOutput::error(format!("Could not close pane {}: {error:#}", args.pane)),
        }
    }
}

struct WhenDone {
    connection: Arc<Connection>,
    host: Host,
}

#[derive(Deserialize)]
struct WhenDoneArgs {
    pane: String,
    prompt: String,
}

#[async_trait]
impl Tool for WhenDone {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "when_done".into(),
            description: "Wake yourself with `prompt` when the agent in `pane` reports, instead of the usual report \
                          text: the prompt goes first, then what it was told and its reply. It does not block: you keep \
                          working meanwhile, and steering, triggers and other reports still reach you. One prompt per \
                          pane; asking again replaces it.".into(),
            parameters: json!({"type": "object", "properties": {"pane": {"type": "string", "description": "The pane id returned when the agent was started"}, "prompt": {"type": "string", "description": "What to wake yourself with, such as what to do with its reply"}}, "required": ["pane", "prompt"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        format!("{}: {}", argument(arguments, "pane"), argument(arguments, "prompt")).into()
    }

    async fn run(&self, arguments: Value, _ctx: &ToolCtx) -> ToolOutput {
        let args: WhenDoneArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let Some((session, _)) = self.host.session() else { return ToolOutput::error("There is no session") };
        let workspace = &*self.connection.workspace;
        let records = record::all(&session).await.unwrap_or_default();
        if !records.iter().any(|record| record.description.pane == args.pane && record.description.instance == workspace.instance() && record.description.agent) {
            return ToolOutput::error(format!("No running agent pane {} from this one; it may have reported already", args.pane));
        }
        self.connection.waits.lock().await.insert(args.pane, args.prompt.clone());
        ToolOutput::ok(format!("Will wake with: {}", args.prompt))
    }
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
            name: "pane_run".into(),
            description: format!(
                "Start a bash command in a new terminal pane, in the background, and return its pane ID. For \
                 servers, and for what takes more than a minute or two. The user can see it, and it goes on when you \
                 stop.{}",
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
        let job = Job { about: about(COMMAND, &args.command), is_agent: false, is_fork: false, env: ctx.env.clone(), copy: None };
        self.0.open(ctx.cwd.clone(), args.command.into_bytes(), job, ctx.cancel.clone()).await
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
                "{} It runs in a new terminal pane. Returns the pane's id without waiting; {}. It knows nothing of \
                 this conversation, so tell it all it needs. Begin the task with one short line naming it for a \
                 person, such as `Audit odla push state`: that line is the pane's name while it works, and what \
                 is shown of it afterwards. Then the instructions. {}",
                self.kind.about,
                if self.opener.interactive {
                    "its final reply comes to you by itself, however long that takes, so do not wait, sleep or look for \
                     it, but do other work or end your turn"
                } else {
                    "pane_wait gives its final reply"
                },
                if self.opener.interactive {
                    "After its reply, agent_send asks it more about its work, also when its pane was closed."
                } else {
                    "pane_wait closes its pane after its reply."
                }
            ),
            parameters: json!({"type": "object", "properties": properties, "required": ["task"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        let model = if self.kind.model.is_empty() { String::new() } else { format!(" (model={})", self.kind.model) };
        in_cwd(arguments, &format!("\u{2192} {}{model}", argument(arguments, "task"))).into()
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
            // Some terminals use a default directory when this one is missing.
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
        let copy = if fork {
            match self.copy(&cwd).await {
                Ok(copy) => Some(copy),
                Err(error) => return ToolOutput::error(format!("Could not copy this conversation: {error:#}")),
            }
        } else {
            None
        };
        if let Some(copy) = &copy {
            words.extend([OsStr::new("--session"), copy.as_os_str()]);
        }
        if !self.opener.host.compact_view() {
            words.push(OsStr::new("--hide-compact"));
        }
        for word in words.into_iter().chain([OsStr::new("--"), OsStr::new(&args.task)]) {
            command.push(b' ');
            command.extend(quote(word));
        }
        let job = Job { about: about(&self.kind.name, &args.task), is_agent: true, is_fork: fork, env: Env::new(), copy };
        let mut output = self.opener.open(cwd, command, job, ctx.cancel.clone()).await;
        if !output.is_error {
            // Who it is, then what it was asked: the kind and pane are its identity in every session, the task only what it was told. A name the pane already has, beyond the kind, stands in for the task.
            let pane = output.text.clone();
            let named = self.opener.host.pane_names(std::slice::from_ref(&pane)).await.get(&pane).cloned();
            let prefix = format!("{} ", self.kind.name);
            let asked = named.as_deref().and_then(|name| name.strip_prefix(&prefix)).unwrap_or(&args.task);
            output = output.shown(View::from(Line(vec![
                Span::new(format!("{} {pane}", self.kind.name), Style { bold: true, ..Style::ACCENT }),
                Span::new(" · ", Style::DIM),
                Span::new(cut(asked), Style::PLAIN),
            ])));
        }
        output
    }
}

impl Agent {
    /// A session in `cwd` for an agent that has this conversation. Made here, as the
    /// conversation goes on before the agent has started.
    async fn copy(&self, cwd: &Path) -> anyhow::Result<TempPath> {
        let (_, path) = self.opener.host.session().context("there is no session")?;
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || {
            Ok(TempPath::try_from_path(Session::fork(&path, &cwd, &Message::user(from(NAME, FORKED)))?)?)
        }).await?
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
    /// A finished turn in an agent's pane.
    Result(PaneResult),
}

#[async_trait]
impl Tool for Wait {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "pane_wait".into(),
            description: "Wait until the command in a pane from pane_run ends, and return its output and exit code. \
                          For a pane with an agent, wait until it is done, close its pane and return its reply. In Lua, returns a table like bash, \
                          with the reply or command output in output. A timeout raises an error and leaves the pane running."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pane": {"type": "string", "description": "The ID returned when the pane opened"},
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
        let session = self.0.host.session().map(|(id, _)| id).unwrap_or_default();
        wait(&*self.0.connection.workspace, &session, &args.pane, args.timeout.map(|seconds| seconds.max(1)), ctx)
            .await
            .unwrap_or_else(|error| ToolOutput::error(format!("{error:#}")))
    }
}

async fn wait(workspace: &dyn TerminalWorkspace, session: &str, pane: &str, seconds: Option<u64>, ctx: &ToolCtx) -> anyhow::Result<ToolOutput> {
    let record = record::all(session).await?.into_iter().rev().find(|record| {
        record.description.instance == workspace.instance() && record.description.pane == pane
    }).context("this session has no record of that pane")?;
    let start = Instant::now();
    let mut pause = FIRST_LOOK;
    let state = loop {
        let state = state(workspace, pane, &record).await?;
        if !matches!(state, State::Working) {
            break state;
        }
        let left = seconds.map(|seconds| Duration::from_secs(seconds).saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            return Ok(ToolOutput::error(format!(
                "{}\n[Still running in {pane} after {} s]",
                screen(workspace, pane).await.unwrap_or_default(),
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
        State::Result(PaneResult::Done(file)) => (session::last_reply(&file)?, 0),
        State::Result(PaneResult::Failed(error)) => bail!("the agent failed: {error}"),
        State::Ended(code) => (record.output(ctx.whole).await?, code),
        State::Working => unreachable!("the loop goes on"),
    };
    let agent = record.description.agent;
    record.remove();
    set_seen(workspace, pane).await;
    // The reply is collected, so this odla closes the agent's pane itself,
    // unless it is being looked at, as `tidy` leaves those alone too. Its
    // session can be opened again when asked more.
    if agent
        && workspace.panes().await.is_ok_and(|panes| panes.iter().find(|item| item.id == pane).is_some_and(|item| !item.visible))
    {
        let _ = workspace.close(pane).await;
    }
    Ok(match code {
        _ if ctx.whole => ToolOutput { text, data: None, is_error: code != 0, exit_code: Some(code), timed_out: false, output_path: None, images: Vec::new(), view: None },
        0 if text.is_empty() => ToolOutput::ok("[No output]"),
        0 => ToolOutput::ok(text),
        _ => ToolOutput::error(format!("{text}\n[exit code {code}]")),
    })
}

pub(super) async fn set_seen(workspace: &dyn TerminalWorkspace, pane: &str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let _ = workspace.update(pane, PaneChange::Seen(now)).await;
}

async fn state(workspace: &dyn TerminalWorkspace, pane: &str, record: &Record) -> anyhow::Result<State> {
    let panes = workspace.panes().await;
    if let Some(code) = record.code() {
        return Ok(State::Ended(code));
    }
    let found = panes?.into_iter().find(|item| item.id == pane);
    if let Some(found) = found {
        if found.running && found.status == Status::Working {
            return Ok(State::Working);
        }
        if let Some(result) = found.result {
            return Ok(State::Result(result));
        }
        if found.running {
            return Ok(State::Working);
        }
    }
    bail!("the pane {pane} was closed, or its result was given before")
}

async fn screen(workspace: &dyn TerminalWorkspace, pane: &str) -> anyhow::Result<String> {
    let text = workspace.screen(pane).await?;
    let mut output = Output::new(MAX_PRINTED);
    output.push(text.trim_end().as_bytes())?;
    Ok(output.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::Hooks;

    #[test]
    fn a_pane_is_named_by_the_tasks_first_line() {
        // The first line names it for a person; the rest is the instructions.
        assert_eq!(about("agent", "Audit odla push state\n\nYou are auditing git push / merge state. READ-ONLY: do not push."), "agent Audit odla push state");
        assert_eq!(about("scout", "\n  Map the disabled-by-default features  \nDetails follow."), "scout Map the disabled-by-default features");
    }

    #[test]
    fn a_long_task_without_a_title_is_cut_at_a_word_end() {
        let named = about("agent", &"audit ".repeat(30));
        assert!(named.strip_prefix("agent ").is_some_and(|task| task.chars().count() <= ABOUT) && named.ends_with("audit…"), "{named}");
        assert_eq!(cut("one two three"), "one two three");
        assert!(cut(&"word ".repeat(30)).ends_with("word…"));
    }

    #[test]
    fn a_parent_closes_its_collected_panes_after_their_grace() {
        let now = RETAIN.as_millis() + 1000;
        let done = PaneResult::Done("session.jsonl".into());
        let pane = |id: &str, owner: Option<&str>| Pane {
            id: id.into(), group: "ws".into(), owner: owner.map(str::to_owned), running: true, result: Some(done.clone()), ..Pane::default()
        };
        let mut old = pane("%1", Some("%0")); old.seen = Some(1000);
        let mut fresh = pane("%2", Some("%0")); fresh.seen = Some(now);
        let unseen = pane("%3", Some("%0"));
        let mut working = pane("%4", Some("%0")); working.seen = Some(1000); working.status = Status::Working;
        let mut visible = pane("%5", Some("%0")); visible.seen = Some(1000); visible.visible = true;
        let orphan = pane("%6", Some("%gone"));
        let mut other = pane("%7", Some("%0")); other.group = "elsewhere".into(); other.seen = Some(1000);
        let panes = vec![pane("%0", None), old, fresh, unseen, working, visible, orphan, other];
        assert_eq!(unneeded(&panes, "%0", now), ["%1", "%6"]);
    }

    #[derive(Default)]
    struct Tabs {
        panes: Mutex<Vec<Pane>>,
        popups: Mutex<Vec<(String, PathBuf, Vec<u8>)>>,
        focused: Mutex<Vec<String>>,
        show_popup: bool,
    }

    #[async_trait]
    impl TerminalWorkspace for Tabs {
        fn instance(&self) -> &str { "test:tabs" }
        fn current_pane(&self) -> &str { "main-tab" }
        fn can_show_popup(&self) -> bool { self.show_popup }

        async fn open(&self, request: OpenPane<'_>) -> anyhow::Result<Option<String>> {
            if request.cancel.is_cancelled() {
                return Ok(None);
            }
            let id = "other-tab".to_owned();
            self.panes.lock().await.push(Pane {
                id: id.clone(),
                group: "workspace".into(),
                owner: request.owner.map(str::to_owned),
                label: request.label.map(str::to_owned),
                running: true,
                ..Pane::default()
            });
            Ok(Some(id))
        }

        async fn panes(&self) -> anyhow::Result<Vec<Pane>> {
            Ok(self.panes.lock().await.clone())
        }

        async fn close(&self, pane: &str) -> anyhow::Result<()> {
            self.panes.lock().await.retain(|tab| tab.id != pane);
            Ok(())
        }

        async fn update(&self, pane: &str, change: PaneChange<'_>) -> anyhow::Result<()> {
            if let Some(tab) = self.panes.lock().await.iter_mut().find(|tab| tab.id == pane) {
                match change {
                    PaneChange::Result(result) => {
                        tab.status = Status::Ready;
                        tab.result = Some(result.clone());
                    }
                    PaneChange::Seen(when) => tab.seen = Some(when),
                    PaneChange::Topic(topic) => tab.topic = topic.map(str::to_owned),
                    _ => {}
                }
            }
            Ok(())
        }

        async fn popup(&self, title: &str, cwd: &Path, command: &[u8]) -> anyhow::Result<()> {
            self.popups.lock().await.push((title.to_owned(), cwd.to_owned(), command.to_owned()));
            Ok(())
        }

        async fn focus(&self, pane: &str) -> anyhow::Result<()> {
            self.focused.lock().await.push(pane.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn extensions_and_pane_workflows_share_a_terminal_adapter() {
        let tabs = Tabs::default();
        tabs.panes.lock().await.push(Pane { id: "main-tab".into(), group: "workspace".into(), ..Pane::default() });
        let panes = Panes::new(Arc::new(tabs), true, false);
        let host = Host::new(|_| None);
        assert!(host.terminal_workspace().is_none());
        let hooks = Hooks::new(&[Arc::new(panes.clone())], &host, mpsc::unbounded_channel().0);
        assert_eq!(hooks.commands(), NO_POPUP);
        assert_eq!(hooks.tools().count(), 0);
        let terminal = host.terminal_workspace().unwrap();
        let opened = terminal.open(OpenPane {
            cwd: Path::new("."),
            command: b"exec odla",
            env: &Env::new(),
            placement: Placement::Background,
            owner: Some(terminal.current_pane()),
            label: Some("agent review"),
            capture_to: None,
            cancel: &CancellationToken::new(),
        }).await.unwrap().unwrap();
        assert!(panes.pending_children().await);
        assert_eq!(opened, "other-tab");
        terminal.update(&opened, PaneChange::Result(&PaneResult::Done("session.jsonl".into()))).await.unwrap();
        assert!(!panes.pending_children().await);
        // Collected just now, it stays until its grace is over, so it can still
        // be asked by its pane id. The grace itself is tested above.
        set_seen(&*terminal, &opened).await;
        tidy(&*terminal).await;
        assert!(panes.runs(&opened).await);
        panes.shutdown().await;
        assert!(panes.runs(&opened).await);
    }

    #[tokio::test]
    async fn diff_opens_the_uncommitted_changes_in_a_popup() {
        let tabs = Arc::new(Tabs { show_popup: true, ..Default::default() });
        let panes = Panes::new(tabs.clone(), true, false);
        let host = Host::new(|_| None);
        let (commands, _from_commands) = mpsc::unbounded_channel::<crate::agent::Command>();
        let (events, _to_host) = mpsc::unbounded_channel::<Event>();
        host.attach(&commands, &events, "session", Path::new("session.jsonl"), Path::new("/work/project"));
        assert_eq!(panes.commands(), COMMANDS);
        assert_eq!(panes.command("diff", "", &host).await.unwrap(), "");
        {
            let popups = tabs.popups.lock().await;
            assert_eq!(popups.as_slice(), [(" Changes ".to_owned(), PathBuf::from("/work/project"),
                b"{ git -c color.status=always status --short; echo; git -c color.ui=always diff HEAD; } 2>&1 | less -R".to_vec())]);
        }
        let refused = panes.command("diff", "HEAD~1", &host).await.unwrap_err();
        assert!(refused.to_string().contains("without arguments"), "{refused}");
        assert_eq!(tabs.popups.lock().await.len(), 1);
        panes.shutdown().await;
    }

    #[tokio::test]
    async fn log_opens_the_session_in_a_popup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.jsonl");
        std::fs::write(&file, "x").unwrap();
        let tabs = Arc::new(Tabs { show_popup: true, ..Default::default() });
        let panes = Panes::new(tabs.clone(), true, false);
        let host = Host::new(|_| None);
        let (commands, _from_commands) = mpsc::unbounded_channel::<crate::agent::Command>();
        let (events, _to_host) = mpsc::unbounded_channel::<Event>();
        host.attach(&commands, &events, "session", &file, Path::new("/work/project"));
        assert_eq!(panes.command("log", "", &host).await.unwrap(), "");
        let mut command = quote(paths::executable().unwrap().as_os_str());
        command.extend_from_slice(b" __log ");
        command.extend(quote(file.as_os_str()));
        command.extend_from_slice(b" | less -R");
        assert_eq!(tabs.popups.lock().await.as_slice(), [(" Session ".to_owned(), PathBuf::from("/work/project"), command)]);
        // A session file that is not there opens nothing.
        host.attach(&commands, &events, "session", Path::new("/work/none.jsonl"), Path::new("/work/project"));
        let refused = panes.command("log", "", &host).await.unwrap_err();
        assert!(refused.to_string().contains("nothing in this session yet"), "{refused}");
        assert_eq!(tabs.popups.lock().await.len(), 1);
        panes.shutdown().await;
    }

    #[test]
    fn a_finished_pane_is_told_with_its_output() {
        let description = |pane: &str, about: &str| Description {
            instance: "test:tabs".into(), pane: pane.into(), about: about.into(), agent: false,
        };
        let command = description("%2", "command echo hi; exit 3");
        assert_eq!(completion(&command, &End::Code(3), "it's here\n/work", None),
            "The command in the pane %2 (echo hi; exit 3) ended with exit code 3. Its output:\n\nit's here\n/work");
        assert_eq!(completion(&command, &End::Code(0), "", None),
            "The command in the pane %2 (echo hi; exit 3) ended with exit code 0. Its output:\n\n[No output]");
        let scout = description("%3", "scout look there");
        assert_eq!(completion(&scout, &End::Closed, "bye", Some("WAKE ME NOW".into())),
            "WAKE ME NOW\n\nThe scout in the pane %3 (look there) was quit before it had a reply. It said:\n\nbye");
    }

    #[tokio::test]
    async fn close_agents_closes_only_the_reported_panes_of_this_session() {
        let tabs = Tabs::default();
        let pane = |id: &str, owner: Option<&str>, result: bool, visible: bool, status: Status| Pane {
            id: id.into(), group: "workspace".into(), owner: owner.map(str::to_owned),
            running: true, visible, status,
            result: result.then(|| PaneResult::Done("session.jsonl".into())), ..Pane::default()
        };
        tabs.panes.lock().await.extend([
            pane("%1", Some("main-tab"), true, false, Status::Ready),
            pane("%2", Some("main-tab"), true, true, Status::Ready),
            pane("%3", Some("main-tab"), true, false, Status::Working),
            pane("%4", Some("main-tab"), false, false, Status::Ready),
            pane("%5", Some("%other"), true, false, Status::Ready),
        ]);
        assert_eq!(close_reported(&tabs).await.unwrap(), "Closed 1 reported agent pane.");
        assert_eq!(tabs.panes.lock().await.iter().map(|pane| pane.id.clone()).collect::<Vec<_>>(), ["%2", "%3", "%4", "%5"]);
        // Once no longer looked at, %2 goes too, with a new one reported since.
        {
            let mut panes = tabs.panes.lock().await;
            panes.iter_mut().find(|pane| pane.id == "%2").unwrap().visible = false;
            panes.push(pane("%6", Some("main-tab"), true, false, Status::Ready));
        }
        assert_eq!(close_reported(&tabs).await.unwrap(), "Closed 2 reported agent panes.");
        assert_eq!(tabs.panes.lock().await.iter().map(|pane| pane.id.clone()).collect::<Vec<_>>(), ["%3", "%4", "%5"]);
        assert_eq!(close_reported(&tabs).await.unwrap(), "No reported agent pane to close.");
        assert_eq!(tabs.panes.lock().await.iter().map(|pane| pane.id.clone()).collect::<Vec<_>>(), ["%3", "%4", "%5"]);
    }

    #[tokio::test]
    async fn focus_agent_focuses_a_pane_of_this_session_and_no_other() {
        let tabs = Arc::new(Tabs::default());
        tabs.panes.lock().await.push(Pane { id: "%2".into(), group: "workspace".into(), owner: Some("main-tab".into()), ..Pane::default() });
        let panes = Panes::new(tabs.clone(), true, false);
        let host = Host::new(|_| None);
        assert_eq!(panes.command("focus-agent", "%2", &host).await.unwrap(), "");
        assert_eq!(tabs.focused.lock().await.as_slice(), ["%2".to_owned()]);
        for (argument, why) in [("%9", "no pane %9"), ("%2 %3", "Use /focus-agent"), ("", "Use /focus-agent")] {
            let refused = panes.command("focus-agent", argument, &host).await.unwrap_err();
            assert!(refused.to_string().contains(why), "{argument}: {refused}");
        }
        assert_eq!(tabs.focused.lock().await.len(), 1);
        panes.shutdown().await;
    }
}
