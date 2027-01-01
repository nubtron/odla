//! Messages between the odlas that are open. Each listens on a socket named
//! after its process, so who can be connected to is there, and an answer means
//! that the message arrived. Nothing is kept in files. A terminal adapter is optional,
//! but the id of a pane is an address.

mod claims;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{OnceCell, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

use super::panes::{self, Panes};
use super::{CommandSpec, Extension, Host, Loader, process_running};
use crate::agent::{Event, Outcome, PromptKind};
use crate::config::MAIN;
use crate::dialog::WaitReason;
use crate::mcp::{key_allowed_at, keys};
use crate::model::Delta;
use crate::tools::{MAX_BYTES, Tool, ToolCtx, ToolOutput, ToolSpec, fit, parse, argument};
use crate::session::{self, Session};
use crate::paths;
use crate::view::View;
use crate::decision::DecisionModel;
pub use claims::{Asking, Claim, Claimed};

pub const NAME: &str = "agents";

/// The session that started this process, and the source for a copied conversation.
pub(super) const CHILD: &str = "ODLA_CHILD";
pub(super) const FORK: &str = "ODLA_FORK";

pub fn parent_session() -> Option<String> {
    std::env::var(CHILD).ok()
}

pub fn forked_from() -> Option<String> {
    std::env::var(FORK).ok()
}
/// Whether another agent started this process.
pub fn is_child() -> bool {
    parent_session().is_some()
}

/// Whether another agent started this one with a fresh conversation.
pub fn started_by_another() -> bool {
    is_child() && forked_from().is_none()
}

/// The most a message may hold. A report can be a little longer than
/// [`MAX_BYTES`], and JSON escapes make it longer still.
const MAX_TEXT: usize = 32 * 1024;
const MAX_LINE: u64 = 8 * MAX_BYTES as u64;
/// How long another odla may take to answer.
const PATIENCE: Duration = Duration::from_secs(2);
/// Drawing the agent tree should not wait for a busy or restarting child.
const ACTIVITY_WAIT: Duration = Duration::from_millis(100);
/// How long one that restarts, as on `/reload`, is waited for.
const RESTART: Duration = Duration::from_secs(3);
/// How long an agent that is opened again may take to start.
const START: Duration = Duration::from_secs(20);
/// How long the one that started this one may take to get a key: the user may
/// have to allow it.
const KEY: Duration = Duration::from_secs(180);
/// How many messages an extension may send in [`WINDOW`]. Only one that sends in an
/// endless loop gets there.
const RUNAWAY: u32 = 1000;
const WINDOW: Duration = Duration::from_secs(3600);
/// How much of the last prompt others see, in characters.
const ABOUT: usize = 80;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    /// Messages the model may send until the user says something, so that two
    /// agents cannot go on answering each other for ever.
    limit: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { limit: 20 }
    }
}

/// When a message reaches an agent that works. One that is idle starts on it at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Delivery {
    /// With its next step.
    #[default]
    Steer,
    /// In a turn of its own, once the work in progress is done.
    FollowUp,
}

/// A snapshot for the parent’s tree, not a message to its model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Thinking,
    Reading,
    Searching,
    RunningCommand,
    Writing,
    Summarizing,
    #[serde(other)]
    UsingTool,
}

impl Activity {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Reading => "reading files",
            Self::Searching => "searching",
            Self::RunningCommand => "running a command",
            Self::Writing => "writing a reply",
            Self::Summarizing => "summarizing",
            Self::UsingTool => "using a tool",
        }
    }
}

/// What others are told about an odla.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Peer {
    pub session: String,
    pub pane: Option<String>,
    /// Identifies the adapter instance in which the pane ID is valid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_instance: Option<String>,
    pub cwd: PathBuf,
    pub working: bool,
    /// When the turn it works on started, for whoever reads its state here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_since: Option<SystemTime>,
    /// Last activity of this turn, if the peer supplies it. No tool arguments or text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    /// The call it runs now, as shown to its user: its name and what that shows of it, in a few words. Nothing it is writing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doing: Option<String>,
    /// The model it runs on, for whoever started it to show when it reports.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// A human needs to answer, whether or not a turn is active.
    pub waiting: Option<WaitReason>,
    /// The start of the last prompt.
    pub about: String,
    /// What it works on or looks after, and no other should.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<Claim>,
    /// Whether it started this one.
    #[serde(skip)]
    pub parent: bool,
}

impl Peer {
    fn describe(&self) -> String {
        let pane = self.pane.as_ref().map(|pane| format!("pane {pane}, ")).unwrap_or_default();
        format!("{pane}session {}, in {}", self.session, self.cwd.display())
    }

    fn is(&self, address: &str) -> bool {
        self.pane.as_deref() == Some(address) || (!self.session.is_empty() && self.session == address)
    }

    fn status(&self) -> &'static str {
        match self.waiting {
            Some(WaitReason::Approval) => "waiting for approval",
            Some(WaitReason::Trust) => "waiting for a trust decision",
            Some(WaitReason::Question) => "waiting for an answer",
            Some(WaitReason::Dialog) => "waiting for the user",
            None if self.working => "working",
            None => "idle",
        }
    }
}

/// One line of JSON each way for each connection.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    Who,
    /// `to` is a session, as another may be open there by now.
    /// `by` is the extension that sends this, if it is not the model. One of an
    /// older version does not know that or `delivery`, and steers.
    Send {
        to: String,
        from: Peer,
        text: String,
        #[serde(default)]
        delivery: Delivery,
        #[serde(default)]
        by: Option<String>,
    },
    Report(Report),
    /// Go on in this binary, once free.
    Restart { binary: PathBuf },
    /// What a command in `mcp.json` prints; see [`keys::get`]. `from` is who
    /// asks, so the other can tell whether it may serve it; one of an older
    /// version does not say.
    Key { command: String, wrong: Option<String>, #[serde(default)] from: Option<Peer> },
}

/// What an agent came to, for the one that started it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Report {
    to: String,
    from: Peer,
    text: String,
    /// The user went on in its pane, so it must not be closed.
    keep: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Peer(Peer),
    Taken,
    Refused(String),
    /// Or why there is none.
    Key(Result<String, String>),
}

#[derive(Default)]
struct Now {
    me: Peer,
    /// To the task that listens, if there is one; see [`Agents::hold`].
    listening: Option<mpsc::Sender<oneshot::Sender<Held>>>,
    /// Messages sent since the user last said something.
    sent: u32,
    /// By each extension, and since when.
    sent_by: BTreeMap<&'static str, (Instant, u32)>,
    /// Whether there was a turn; the first of a child is its task.
    started: bool,
    /// The turn there is, and whether the user started it after the first one.
    /// None while only summing up, which is nothing to report.
    turn: Option<bool>,
    /// The user went on in the pane of this child, so it stays open.
    by_user: bool,
    /// The task that this session has claimed.
    claim: Option<String>,
    /// What it looks into claiming.
    asking: Option<Claim>,
}

impl Now {
    fn count(&mut self, by: Option<&'static str>, limit: u32) -> anyhow::Result<()> {
        let Some(by) = by else {
            ensure!(self.sent < limit, "{limit} messages were sent since the user last said something; ask the user before you send more");
            self.sent += 1;
            return Ok(());
        };
        let (since, sent) = self.sent_by.entry(by).or_insert((Instant::now(), 0));
        if since.elapsed() >= WINDOW {
            (*since, *sent) = (Instant::now(), 0);
        }
        ensure!(*sent < RUNAWAY, "the extension {by} sent {RUNAWAY} messages within an hour, so it seems to be in a loop");
        *sent += 1;
        Ok(())
    }
}

struct State {
    settings: Settings,
    /// Where the sockets are.
    dir: PathBuf,
    pid: u32,
    /// The session of the agent that started this one.
    parent: Option<String>,
    /// The type of this agent; `None` for an ordinary one, which is `main`.
    agent: Option<String>,
    /// The types of agents there are, `main` included.
    types: Vec<String>,
    /// Where the sessions are, to tell who started an agent that asks for a key.
    sessions: PathBuf,
    /// Where the MCP servers are; which of their keys may be served is in the file.
    mcp: PathBuf,
    now: Mutex<Now>,
    /// Held while one is opened again, so that two messages do not open it twice.
    opening: tokio::sync::Mutex<()>,
    /// Held while one thing is claimed.
    claiming: Arc<tokio::sync::Mutex<()>>,
    /// Kept, as the command that gets its key may ask the user.
    judge: OnceCell<DecisionModel>,
}

/// For other extensions, from [`Host::extension`].
pub struct Agents(Arc<State>);

impl Agents {
    /// The other odlas that are open. This asks each of them, so do not call it all
    /// the time.
    pub async fn peers(&self) -> Vec<Peer> {
        self.0.peers().await
    }

    /// Send `text` to the agent at `to`: its pane, its session, or `parent`. One that
    /// this session started and that was closed is opened again by its session, through the terminal adapter.
    /// `host` is that of the extension that sends this, which the other is told. Gives
    /// what the other was doing when looked up, just before sending.
    pub async fn send(&self, host: &Host, to: &str, text: &str, delivery: Delivery) -> anyhow::Result<Peer> {
        self.0.message(Some(host.name()), host, to, text, delivery).await
    }

    /// Let those that connect wait, for as long as the result is there.
    pub(crate) async fn hold(&self) -> anyhow::Result<Held> {
        let listening = self.0.now.lock().unwrap().listening.clone().context("other agents cannot reach this one")?;
        let (tx, held) = oneshot::channel();
        listening.send(tx).await?;
        held.await.context("another agent wants something")
    }
}

/// The socket while nobody answers there.
pub(crate) struct Held {
    #[cfg(unix)]
    pub socket: OwnedFd,
    #[cfg(not(unix))]
    pub socket: (),
    /// Lines: what others ask to know who is there, and the answer.
    pub question: String,
    pub answer: String,
    _end: oneshot::Sender<()>,
}

/// What an odla that slept has for the first to listen: its socket, and who is
/// connected already.
#[cfg(unix)]
static BACK: Mutex<Option<(net::UnixListener, Option<net::UnixStream>)>> = Mutex::new(None);

#[cfg(unix)]
pub(crate) fn take_back(socket: OwnedFd, caller: Option<OwnedFd>) {
    *BACK.lock().unwrap() = Some((socket.into(), caller.map(Into::into)));
}

pub fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let settings: Settings = loader.settings()?;
    // Without a session that goes on, there is nobody to get a message.
    Ok(loader.interactive.then(|| {
        Arc::new(Agents(Arc::new(State {
            settings,
            dir: paths::run(),
            pid: std::process::id(),
            parent: parent_session(),
            agent: loader.agent.map(str::to_owned),
            types: loader.types.iter().map(|name| name.to_string()).collect(),
            sessions: paths::sessions(),
            mcp: paths::mcp(),
            now: Mutex::default(),
            opening: Default::default(),
            claiming: Default::default(),
            judge: OnceCell::new(),
        }))) as _
    }))
}

#[async_trait]
impl Extension for Agents {
    fn name(&self) -> &'static str {
        NAME
    }

    fn tools(&self, host: &Host) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(List(Arc::clone(&self.0))), Arc::new(Send(Arc::clone(&self.0), host.clone()))];
        // Another agent works on what the one that started it has claimed. One with a copy
        // of the conversation has the same tools, for the cache, so there the call fails.
        if !started_by_another() {
            tools.push(Arc::new(claims::Tell(Arc::clone(&self.0), host.clone())));
        }
        tools
    }

    fn commands(&self) -> &'static [CommandSpec] {
        &[
            CommandSpec { name: "agents", about: "List the odlas that are open" },
            CommandSpec { name: "claim", about: "Show the task this session has claimed, or release it" },
        ]
    }

    async fn command(&self, name: &str, arguments: &str, host: &Host) -> anyhow::Result<String> {
        if name == "claim" {
            return self.0.claim_command(arguments, host);
        }
        ensure!(arguments.is_empty(), "Use /agents without arguments.");
        Ok(self.0.list().await)
    }

    fn session_start(&self, session_id: &str, cwd: &Path, host: &Host) {
        let mut now = self.0.now.lock().unwrap();
        if now.me.session != session_id {
            let workspace = host.terminal_workspace();
            let claim = host.session().and_then(|(_, file)| claims::saved(&file));
            let me = Peer {
                session: session_id.into(),
                cwd: cwd.into(),
                pane: workspace.as_ref().map(|workspace| workspace.current_pane().into()),
                pane_instance: workspace.as_ref().map(|workspace| workspace.instance().into()),
                ..Peer::default()
            };
            *now = Now { me, listening: now.listening.take(), started: now.started, claim, ..Now::default() };
        }
        // Such as after `/reload`.
        now.started |= host.session().is_some_and(|(_, file)| file.exists());
        if now.listening.is_some() {
            return;
        }
        match listen(&self.0.dir, self.0.pid) {
            Ok(listening) => {
                let (tx, holds) = mpsc::channel(1);
                now.listening = Some(tx);
                // Not with `Host::spawn`: it goes on when the session changes.
                tokio::spawn(serve(listening, holds, Endpoint::Session(Arc::clone(&self.0), host.clone())));
            }
            Err(error) => host.note(format!("Other agents cannot reach this one: {error:#}")),
        }
    }

    fn on_event(&self, event: &Event, host: &Host) {
        let mut now = self.0.now.lock().unwrap();
        match event {
            Event::Prompt { kind, text } => {
                let by_user = now.started && *kind != PromptKind::Wake;
                now.turn.get_or_insert(by_user);
                now.started = true;
                now.me.working = true;
                now.me.working_since.get_or_insert_with(SystemTime::now);
                now.me.doing = None;
                now.me.activity = Some(Activity::Thinking);
                if *kind != PromptKind::Wake {
                    now.sent = 0;
                    now.me.about = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(ABOUT).collect();
                }
            }
            Event::Compacting => {
                now.me.working = true;
                now.me.working_since.get_or_insert_with(SystemTime::now);
                now.me.doing = None;
                now.me.activity = Some(Activity::Summarizing);
            }
            Event::ToolStart(call) if now.me.working => {
                now.me.activity = Some(match call.function.name.as_str() {
                    "read" => Activity::Reading,
                    "glob" | "mcp" => Activity::Searching,
                    "bash" => Activity::RunningCommand,
                    _ => Activity::UsingTool,
                });
                // What the call is, as it is named everywhere else: its tool and its first argument. Whoever started this one can follow the work then, and not only its kind.
                let about = crate::tools::lua::label(call.function.name.as_str(), &call.function.arguments_value());
                now.me.doing = Some(about.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(ABOUT).collect());
            }
            Event::Delta(Delta::Reasoning(_)) if now.me.working => {
                now.me.doing = None;
                now.me.activity = Some(Activity::Thinking);
            }
            Event::Delta(Delta::Text(_)) if now.me.working => {
                now.me.doing = None;
                now.me.activity = Some(Activity::Writing);
            }
            Event::Idle(outcome) => {
                now.me.working = false;
                now.me.working_since = None;
                now.me.doing = None;
                now.me.activity = None;
                if let (Some(parent), Some(by_user)) = (&self.0.parent, now.turn.take()) {
                    now.by_user |= by_user;
                    let keep = now.by_user;
                    let state = Arc::clone(&self.0);
                    let jobs = host.has_jobs().then(|| host.list_jobs());
                    let session = host.session();
                    host.spawn(tell_parent(state, parent.clone(), outcome.clone(), session, keep, jobs, host.extension::<Panes>()));
                }
            }
            _ => {}
        }
    }
}

fn socket(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.sock"))
}

struct Listening {
    socket: crate::sys::ipc::Listener,
    path: Option<PathBuf>,
    /// Who was connected before.
    caller: Option<crate::sys::ipc::Stream>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

fn listen(dir: &Path, pid: u32) -> anyhow::Result<Listening> {
    // Whoever can connect can tell the model what to do.
    crate::sys::private_dir(dir)?;
    let path = socket(dir, pid);
    #[cfg(unix)]
    if let Some((socket, caller)) = BACK.lock().unwrap().take() {
        socket.set_nonblocking(true)?;
        let caller = caller.map(|caller| caller.set_nonblocking(true).and_then(|()| crate::sys::ipc::Stream::from_std(caller))).transpose()?;
        return Ok(Listening { socket: crate::sys::ipc::Listener::from_std(socket)?, path: Some(path), caller });
    }
    // Left by this process before `/reload`, or by an earlier one.
    match fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let socket = crate::sys::ipc::Listener::bind(&path).with_context(|| format!("listening on {}", path.display()))?;
    Ok(Listening { socket, path: Some(path), caller: None })
}

/// Let peers see an interactive startup prompt before the session can take messages.
/// Do not start extensions or use settings that are still awaiting approval.
pub async fn startup_wait<T>(cwd: &Path, session: Option<&str>, pane: Option<&str>, reason: WaitReason, answer: impl Future<Output = T>) -> T {
    let settings = crate::settings::Settings::load();
    if !settings.enabled(NAME, false) || settings.of::<Settings>(NAME).is_err() {
        return answer.await;
    }
    let Ok(listening) = listen_startup() else { return answer.await };
    let peer = Peer { session: session.unwrap_or_default().into(), pane: pane.map(str::to_owned), cwd: cwd.into(), waiting: Some(reason), ..Peer::default() };
    let (_, holds) = mpsc::channel(1);
    tokio::select! {
        biased;
        result = answer => result,
        () = serve(listening, holds, Endpoint::Starting(Arc::new(peer))) => unreachable!("the peer listener never returns"),
    }
}

fn listen_startup() -> anyhow::Result<Listening> {
    // If woken, leave the original socket and caller for the session to take back.
    #[cfg(unix)]
    {
        let back = BACK.lock().unwrap().as_ref().map(|(socket, _)| socket.try_clone()).transpose()?;
        if let Some(socket) = back {
            socket.set_nonblocking(true)?;
            return Ok(Listening { socket: crate::sys::ipc::Listener::from_std(socket)?, path: None, caller: None });
        }
    }
    listen(&paths::run(), std::process::id())
}

#[derive(Clone)]
enum Endpoint {
    Session(Arc<State>, Host),
    Starting(Arc<Peer>),
}

impl Endpoint {
    async fn receive(&self, request: Request) -> anyhow::Result<Reply> {
        Ok(match (self, request) {
            (Self::Starting(peer), Request::Who) => Reply::Peer((**peer).clone()),
            (Self::Starting(peer), _) => Reply::Refused(format!("it is starting and {}", peer.status())),
            (Self::Session(state, _), Request::Key { command, wrong, from }) => state.key_for(from, command, wrong).await,
            (Self::Session(state, host), request) => state.receive(request, host),
        })
    }
}

async fn serve(mut listening: Listening, mut holds: mpsc::Receiver<oneshot::Sender<Held>>, endpoint: Endpoint) {
    let mut calls = JoinSet::new();
    let mut caller = listening.caller.take();
    loop {
        let accepted = match caller.take() {
            Some(caller) => Ok(caller),
            None => tokio::select! {
                Some(_) = calls.join_next() => continue,
                Some(hold) = holds.recv() => {
                    if calls.is_empty() && let Endpoint::Session(state, host) = &endpoint {
                        state.held(&listening.socket, hold, host).await;
                    }
                    continue;
                }
                accepted = listening.socket.accept() => accepted.map(|(stream, _)| stream),
            },
        };
        let Ok(stream) = accepted else {
            // Such as too many open files.
            sleep(Duration::from_secs(1)).await;
            continue;
        };
        let endpoint = endpoint.clone();
        calls.spawn(async move {
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            timeout(PATIENCE, (&mut stream).take(MAX_LINE).read_line(&mut line)).await??;
            let reply = match serde_json::from_str(&line) {
                Ok(request) => endpoint.receive(request).await?,
                Err(error) => Reply::Refused(format!("not understood: {error}")),
            };
            timeout(PATIENCE, write_line(stream.get_mut(), &reply)).await??;
            anyhow::Ok(())
        });
    }
}

async fn write_line(stream: &mut crate::sys::ipc::Stream, value: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

async fn ask(path: &Path, request: &Request) -> io::Result<Reply> {
    ask_within(PATIENCE, path, request).await
}

async fn ask_within(patience: Duration, path: &Path, request: &Request) -> io::Result<Reply> {
    timeout(patience, async {
        let mut stream = crate::sys::ipc::Stream::connect(path).await?;
        write_line(&mut stream, request).await?;
        let mut line = String::new();
        BufReader::new(stream).take(MAX_LINE).read_line(&mut line).await?;
        Ok(serde_json::from_str(&line)?)
    })
    .await?
}

/// When the adapter knows the process ID, ask that agent for its activity.
/// What an agent in `pane` does now: its activity, and the call it runs, as shown to its user.
pub(crate) async fn activity(dir: &Path, pid: u32, instance: &str, pane: &str) -> Option<(Activity, Option<String>)> {
    let Reply::Peer(peer) = ask_within(ACTIVITY_WAIT, &socket(dir, pid), &Request::Who).await.ok()? else { return None };
    if peer.working && peer.pane.as_deref() == Some(pane) && peer.pane_instance.as_deref() == Some(instance) {
        peer.activity.map(|activity| (activity, peer.doing))
    } else {
        None
    }
}

/// What `command` prints, from the agent that started this one. `None` if there
/// is none, or if it cannot tell: it may have ended, or be of an older version.
pub(crate) async fn ask_parent(command: &str, wrong: Option<&str>) -> Option<anyhow::Result<String>> {
    let parent = parent_session()?;
    key_from(&paths::run(), std::process::id(), &parent, command, wrong).await
}

async fn key_from(dir: &Path, own: u32, session: &str, command: &str, wrong: Option<&str>) -> Option<anyhow::Result<String>> {
    let (path, _) = others(dir, own).await.0.into_iter().find(|(_, peer)| peer.session == session)?;
    // Say who asks, so the other can tell whether it may serve the command.
    // Without a socket of our own we cannot say; then the caller runs the
    // command itself, as when there is no parent to ask.
    let me = match ask(&socket(dir, own), &Request::Who).await {
        Ok(Reply::Peer(peer)) if !peer.session.is_empty() => peer,
        _ => return None,
    };
    let request = Request::Key { command: command.into(), wrong: wrong.map(str::to_owned), from: Some(me) };
    match ask_within(KEY, &path, &request).await {
        Ok(Reply::Key(key)) => Some(key.map_err(anyhow::Error::msg)),
        _ => None,
    }
}

/// Give the model what the agent `from` came to.
async fn pass_on(report: Report, host: Host) {
    let Report { from, text, keep, .. } = report;
    if !keep
        && let Some(workspace) = host.terminal_workspace()
        && from.pane_instance.as_deref() == Some(workspace.instance())
        && let Some(pane) = &from.pane
    {
        panes::set_seen(&*workspace, pane).await;
    }
    let model = if from.model.is_empty() { String::new() } else { format!(", model={}", from.model) };
    let message = format!("The agent you started ({}{model}) {text}", from.describe());
    // A prompt asked for with when_done goes first, once, instead of only the report.
    let waited = match (&from.pane, host.extension::<Panes>()) {
        (Some(pane), Some(panes)) => panes.take_wait(pane).await,
        _ => None,
    };
    host.report(&match waited {
        Some(prompt) => format!("{prompt}\n\n{message}"),
        None => message,
    });
}

/// `jobs` is what still runs in the background, and starts another turn later.
async fn tell_parent(state: Arc<State>, parent: String, outcome: Outcome, session: Option<(String, PathBuf)>, keep: bool, jobs: Option<String>, panes: Option<Arc<Panes>>) {
    let mut jobs: Vec<String> = jobs.into_iter().collect();
    if let Some(panes) = panes {
        panes.flush().await;
        if outcome == Outcome::Done {
            // It goes on with their reports, and then there is more to tell.
            if panes.pending_children().await {
                return;
            }
            if let Some((id, _)) = &session {
                jobs.extend(panes.running(id).await);
            }
        }
    }
    let text = match outcome {
        Outcome::Done => {
            let reply = tokio::task::spawn_blocking(move || fit(session::last_reply(&session?.1).ok()?, false).ok()).await;
            let Ok(Some(reply)) = reply else { return };
            if jobs.is_empty() {
                format!("is done. Its reply:\n\n{reply}")
            } else {
                let jobs = jobs.join("\n");
                format!("ended its turn, but this still runs. When it ends, the agent goes on and reports again:\n{jobs}\n\nIts reply so far:\n\n{reply}")
            }
        }
        Outcome::Failed(error) => format!("failed: {error}"),
        // The user takes over.
        Outcome::Aborted => return,
    };
    // Its pane must stay for what it runs.
    let keep = keep || !jobs.is_empty();
    // Without its parent, there is nobody to tell.
    let _ = state.send(&parent, |to, from| Request::Report(Report { to, from, text: text.clone(), keep })).await;
}

impl State {
    /// Give `socket` away through `hold`, and wait until that is over.
    async fn held(&self, socket: &crate::sys::ipc::Listener, hold: oneshot::Sender<Held>, host: &Host) {
        let line = |value: serde_json::Result<String>| Some(value.ok()? + "\n");
        let question = line(serde_json::to_string(&Request::Who));
        let answer = line(serde_json::to_string(&self.peer(host)));
        let (end, ended) = oneshot::channel::<()>();
        #[cfg(unix)]
        if let (Ok(socket), Some(question), Some(answer)) = (socket.as_fd().try_clone_to_owned(), question, answer) {
            let _ = hold.send(Held { socket, question, answer, _end: end });
            let _ = ended.await;
        }
    }

    fn me(&self) -> Peer {
        self.now.lock().unwrap().me.clone()
    }

    fn peer(&self, host: &Host) -> Reply {
        Reply::Peer(Peer { waiting: host.user_wait(), model: host.state().model, claims: self.claims(host), ..self.me() })
    }

    fn is_parent(&self, peer: &Peer) -> bool {
        self.parent.as_ref() == Some(&peer.session)
    }

    /// What `command` prints for `from`, if it is an agent this one started and
    /// its type gets a server that uses the command. A refusal is a `Key` error,
    /// so that the asker does not run the command itself instead.
    async fn key_for(&self, from: Option<Peer>, command: String, wrong: Option<String>) -> Reply {
        let refused = |why: &str| Reply::Key(Err(why.into()));
        let Some(from) = from.filter(|peer| !peer.session.is_empty()) else {
            return refused("a key was asked for without saying who asks");
        };
        let me = self.me().session;
        if me.is_empty() {
            return refused("this agent cannot give keys: it has no session");
        }
        let (root, id) = (self.sessions.clone(), from.session.clone());
        let started = tokio::task::spawn_blocking(move || Session::started_by_in(&root, &me, &id)).await;
        let agent = match started {
            Ok(Ok(Some(child))) => child.agent,
            Ok(Ok(None)) => return refused("the agent that asked for a key was not started by this one"),
            _ => return refused("this agent could not tell who started the asker"),
        };
        // One like this one, such as a fork, has the type of the one that started it.
        let agent = agent.unwrap_or_else(|| self.agent.as_deref().unwrap_or(MAIN).to_owned());
        let (path, types, own) = (self.mcp.clone(), self.types.clone(), command.clone());
        let allowed = tokio::task::spawn_blocking(move || {
            let types: Vec<&str> = types.iter().map(String::as_str).collect();
            key_allowed_at(&path, &own, &agent, &types)
        })
        .await;
        match allowed {
            Ok(true) => {}
            Ok(false) => return refused("that key is not for the agent that asked"),
            Err(_) => return refused("this agent could not tell which keys it may give"),
        }
        let key = tokio::task::spawn_blocking(move || keys::get(&command, wrong.as_deref())).await;
        match key {
            Ok(key) => Reply::Key(key.map_err(|error| format!("{error:#}"))),
            Err(error) => Reply::Key(Err(format!("{error:#}"))),
        }
    }

    fn receive(&self, request: Request, host: &Host) -> Reply {
        if matches!(request, Request::Who) {
            return self.peer(host);
        }
        let now = self.now.lock().unwrap();
        let give = |delivery, text: &str| match delivery {
            Delivery::Steer => host.wake(text),
            Delivery::FollowUp => host.queue(text),
        };
        match request {
            Request::Who => unreachable!(),
            Request::Send { ref to, .. } | Request::Report(Report { ref to, .. }) if *to != now.me.session => {
                return Reply::Refused("it has left that session".into());
            }
            Request::Send { from, text, delivery, by: Some(by), .. } => {
                let (whose, reply) = if self.is_parent(&from) {
                    ("the agent that started you".into(), "Your last reply goes to that agent by itself.")
                } else {
                    (format!("another agent ({})", from.describe()), "It needs no answer.")
                };
                give(delivery, &format!("A message from the extension `{by}` of {whose}, not from the user. {reply}\n\n{text}"));
            }
            Request::Send { from, text, delivery, .. } if self.is_parent(&from) => give(delivery, &format!(
                "A message from the agent that started you, not from the user. Your last reply goes to it by itself.\n\n{text}"
            )),
            Request::Send { from, text, delivery, .. } => give(delivery, &format!(
                "A message from another agent, not from the user ({}). Answer with agent_send if it needs an answer.\n\n{text}",
                from.describe()
            )),
            Request::Report(report) => host.spawn(pass_on(report, host.clone())),
            Request::Restart { binary } => host.restart(binary),
            // This may take long, so `serve` does it.
            Request::Key { .. } => return Reply::Refused("not here".into()),
        }
        Reply::Taken
    }

    async fn find(&self, address: &str) -> anyhow::Result<(PathBuf, Peer)> {
        self.look(address).await?.with_context(|| {
            format!("no open agent has the address `{address}`; agents lists them. Use the session ID to reach one that was opened in a different pane")
        })
    }

    /// `None` when it is not open.
    async fn look(&self, address: &str) -> anyhow::Result<Option<(PathBuf, Peer)>> {
        ensure!(!self.me().is(address), "that is this agent itself");
        let end = Instant::now() + RESTART;
        loop {
            let (mut found, silent) = others(&self.dir, self.pid).await;
            found.retain(|(_, peer)| peer.is(address));
            match found.len() {
                1 => return Ok(found.pop()),
                0 if silent > 0 && Instant::now() < end => sleep(Duration::from_millis(100)).await,
                0 => return Ok(None),
                _ => bail!("{} agents have the address `{address}`; use a distinct session or pane ID", found.len()),
            }
        }
    }

    /// If `address` is the session of an agent that this one started and that was
    /// closed, open it again. `message` is what it will get.
    async fn ensure_open(&self, address: &str, message: &str, host: &Host) -> anyhow::Result<()> {
        let Some(panes) = host.extension::<Panes>() else { return Ok(()) };
        let _one = self.opening.lock().await;
        if self.look(address).await?.is_some() {
            return Ok(());
        }
        let (me, id) = (self.me(), address.to_owned());
        let found = tokio::task::spawn_blocking(move || Session::started_by(&me.session, &id)).await??;
        let Some(agent) = found else { return Ok(()) };
        let pane = panes::reopen(&panes, host, &agent, &me.cwd, message).await.context("could not open it again")?;
        let end = Instant::now() + START;
        while self.look(address).await?.is_none() {
            // Then it said why, which the model gets by itself.
            ensure!(panes.runs(&pane).await, "it was opened again in the pane {pane}, but ended at once");
            ensure!(Instant::now() < end, "it was opened again in the pane {pane}, but does not answer");
            sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    async fn send(&self, address: &str, request: impl Fn(String, Peer) -> Request) -> anyhow::Result<Peer> {
        let (path, peer) = self.find(address).await?;
        match ask(&path, &request(peer.session.clone(), self.me())).await {
            Ok(Reply::Taken) => Ok(peer),
            Ok(Reply::Refused(why)) => bail!("{why}"),
            Ok(Reply::Peer(_) | Reply::Key(_)) => bail!("it gave a wrong answer"),
            Err(error) => bail!("it did not confirm the message, which may have arrived: {error}"),
        }
    }

    /// `by` is the extension that sends this, or `None` for the model.
    async fn message(&self, by: Option<&'static str>, host: &Host, to: &str, text: &str, delivery: Delivery) -> anyhow::Result<Peer> {
        let text = text.trim();
        ensure!(!text.is_empty(), "the message is empty");
        ensure!(text.len() <= MAX_TEXT, "the message is over {MAX_TEXT} bytes; put it in a file and send the path");
        let to = match to.trim() {
            "parent" => self.parent.as_deref().context("no agent started this one")?,
            to => to,
        };
        // Counted before it is sent, as a script can send many at once.
        self.now.lock().unwrap().count(by, self.settings.limit)?;
        self.ensure_open(to, text, host).await?;
        let by = by.map(str::to_owned);
        let peer = self.send(to, |to, from| Request::Send { to, from, text: text.into(), delivery, by: by.clone() }).await?;
        if let Some(panes) = host.extension::<Panes>() {
            panes.changed();
        }
        Ok(peer)
    }

    async fn peers(&self) -> Vec<Peer> {
        let (others, _) = others(&self.dir, self.pid).await;
        others.into_iter().map(|(_, peer)| Peer { parent: self.is_parent(&peer), ..peer }).collect()
    }

    async fn list(&self) -> String {
        listed(&self.peers().await)
    }
}

/// The open odlas, one line each, with their panes, sessions and states under each other so they can be read down a column.
fn listed(peers: &[Peer]) -> String {
    if peers.is_empty() {
        return "No other agent is open.".into();
    }
    let pane: fn(&Peer) -> &str = |peer| peer.pane.as_deref().unwrap_or("no pane");
    let session: fn(&Peer) -> &str = |peer| if peer.session.is_empty() { "starting" } else { &peer.session };
    let panes = peers.iter().map(|peer| pane(peer).chars().count()).max().unwrap_or_default();
    let sessions = peers.iter().map(|peer| session(peer).chars().count()).max().unwrap_or_default();
    let states: Vec<String> = peers.iter().map(|peer| {
        let state = peer.status();
        match peer.working_since {
            Some(since) if state == "working" => format!("{state} for {}", for_how_long(since)),
            _ => state.to_owned(),
        }
    }).collect();
    let state_width = states.iter().map(|state| state.chars().count()).max().unwrap_or_default();
    peers.iter().zip(&states).map(|(peer, state)| {
        let parent = if peer.parent { " · your parent" } else { "" };
        let about = if peer.about.is_empty() { String::new() } else { format!(" · last asked: {}", peer.about) };
        let doing = peer.doing.as_deref().filter(|doing| !doing.is_empty()).map_or_else(String::new, |doing| format!(" · {doing}"));
        let claims: String = peer.claims.iter().filter(|claim| claim.asking.is_none()).map(|claim| format!(" · claimed: {}", claim.describe())).collect();
        format!(
            "{:<panes$} · {:<sessions$} · {:<state_width$} · {}{parent}{about}{doing}{claims}",
            pane(peer),
            session(peer),
            state,
            peer.cwd.display()
        )
    }).collect::<Vec<_>>().join("\n")
}

/// How long a working peer has been at it, as the tree above a prompt shows it.
fn for_how_long(since: SystemTime) -> String {
    let secs = SystemTime::now().duration_since(since).map_or(0, |for_how_long| for_how_long.as_secs());
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, secs % 3600 / 60)
    }
}

/// The odlas but for `own`, with their sockets, and how many did not answer.
/// Those may be restarting.
async fn others(dir: &Path, own: u32) -> (Vec<(PathBuf, Peer)>, usize) {
    let pids = fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|entry| {
        entry.file_name().to_str()?.strip_suffix(".sock")?.parse::<u32>().ok()
    });
    let asked = pids.filter(|pid| *pid != own).map(|pid| async move {
        let path = socket(dir, pid);
        match ask(&path, &Request::Who).await {
            Ok(Reply::Peer(peer)) => Ok(Some((path, peer))),
            Ok(_) => Ok(None),
            Err(_) if process_running(pid) => Err(()),
            Err(_) => {
                // It was killed.
                let _ = fs::remove_file(&path);
                Ok(None)
            }
        }
    });
    let answers = join_all(asked).await;
    let silent = answers.iter().filter(|answer| answer.is_err()).count();
    let mut found: Vec<_> = answers.into_iter().flatten().flatten().collect();
    found.sort_by(|(_, a), (_, b)| (&a.cwd, &a.session).cmp(&(&b.cwd, &b.session)));
    (found, silent)
}

/// Tell the other odlas to go on in `binary`. Returns how many will, and how
/// many could not be told.
pub async fn restart_others(binary: &Path) -> (usize, usize) {
    restart_in(&paths::run(), std::process::id(), binary).await
}

async fn restart_in(dir: &Path, own: u32, binary: &Path) -> (usize, usize) {
    let (found, silent) = others(dir, own).await;
    let request = Request::Restart { binary: binary.into() };
    let answers = join_all(found.iter().map(|(path, _)| ask(path, &request))).await;
    let told = answers.iter().filter(|answer| matches!(answer, Ok(Reply::Taken))).count();
    (told, silent + answers.len() - told)
}

struct List(Arc<State>);

#[async_trait]
impl Tool for List {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: "List the other agents like you that are open on this computer, a line for each: pane, \
                          session, whether it is working (and for how long, and the call it runs), idle or waiting \
                          for the user, directory, what its user last asked, and what it claimed."
                .into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn run(&self, _: Value, ctx: &ToolCtx) -> ToolOutput {
        tokio::select! {
            () = ctx.cancel.cancelled() => ToolOutput::error("[Cancelled]"),
            list = self.0.list() => ToolOutput::ok(list),
        }
    }
}

const SEND: &str = "agent_send";

struct Send(Arc<State>, Host);

#[derive(Deserialize)]
struct Args {
    to: String,
    message: String,
    #[serde(default)]
    delivery: Delivery,
}

#[async_trait]
impl Tool for Send {
    fn spec(&self) -> ToolSpec {
        let parent = if started_by_another() {
            " Your last reply goes to your parent by itself: write to it only with a question, or what cannot wait."
        } else {
            ""
        };
        let reopen = if self.1.extension::<Panes>().is_some() {
            " An agent you started reports by itself when done. Ask it about its work by session ID, and if it was closed \
             it is opened again in a new pane."
        } else {
            ""
        };
        ToolSpec {
            name: SEND.into(),
            description: format!(
                "Send a message to another agent that is open. It gets it with its next step, or as a new turn, and an \
                 answer reaches you the same way: do other work or end your turn rather than wait for it.{reopen}{parent}"
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "Its session ID, its pane if available, or `parent` for the agent that started you."
                    },
                    "message": {"type": "string", "description": "It knows nothing of your conversation"},
                    "delivery": {
                        "type": "string",
                        "enum": ["steer", "followUp"],
                        "description": "When it gets this if it is working: `steer`, the default, with its next step; `followUp` once it is done with that, for what can wait"
                    }
                },
                "required": ["to", "message"]
            }),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        let when = if argument(arguments, "delivery") == "followUp" { ", once it is done" } else { "" };
        format!("{}{when}: {}", argument(arguments, "to"), argument(arguments, "message")).into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        tokio::select! {
            () = ctx.cancel.cancelled() => ToolOutput::error("[Cancelled. The message may have arrived]"),
            sent = self.0.message(None, &self.1, &args.to, &args.message, args.delivery) => match sent {
                Ok(peer) if peer.waiting.is_some() => {
                    ToolOutput::ok(format!("Delivered. When checked, it was {}.", peer.status()))
                }
                Ok(peer) if peer.working && args.delivery == Delivery::FollowUp => {
                    ToolOutput::ok("Delivered. It is working, and gets it once that is done.")
                }
                Ok(peer) if peer.working => ToolOutput::ok("Delivered. It is working, and gets it with its next step."),
                Ok(_) => ToolOutput::ok("Delivered."),
                Err(error) => ToolOutput::error(format!("Not sent: {error:#}")),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::{self, UnboundedReceiver};
    use tokio_util::sync::CancellationToken;

    use super::super::woken;
    use super::*;
    use crate::agent::Command;
    use crate::dialog::Input;

    struct One {
        agents: Agents,
        host: Host,
        commands: UnboundedReceiver<Command>,
        // The host has only weak links to these.
        _links: (mpsc::UnboundedSender<Command>, mpsc::UnboundedSender<Event>),
        events: UnboundedReceiver<Event>,
    }

    /// `pid` is that of a process that runs, as others are looked for by it.
    fn one(dir: &Path, pid: u32, session: &str, parent: Option<&str>) -> One {
        let (command_tx, commands) = mpsc::unbounded_channel();
        let (event_tx, events) = mpsc::unbounded_channel();
        let host = Host::new(|_| None).named(NAME);
        host.attach(&command_tx, &event_tx, session, &dir.join(format!("{session}.jsonl")), dir);
        let agents = Agents(Arc::new(State {
            settings: Settings { limit: 2 },
            dir: dir.join("run"),
            pid,
            parent: parent.map(str::to_owned),
            agent: None,
            types: vec![MAIN.into(), "scout".into()],
            sessions: dir.join("sessions"),
            mcp: dir.join("mcp.json"),
            now: Mutex::default(),
            opening: Default::default(),
            claiming: Default::default(),
            judge: OnceCell::new(),
        }));
        agents.session_start(session, dir, &host);
        One { agents, host, commands, _links: (command_tx, event_tx), events }
    }

    impl One {
        async fn send(&self, to: &str, message: &str) -> ToolOutput {
            let ctx = ToolCtx { cwd: "/".into(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() };
            Send(Arc::clone(&self.agents.0), self.host.clone()).run(json!({"to": to, "message": message}), &ctx).await
        }

        async fn follow_up(&self, to: &str, message: &str) -> ToolOutput {
            let ctx = ToolCtx { cwd: "/".into(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() };
            let arguments = json!({"to": to, "message": message, "delivery": "followUp"});
            Send(Arc::clone(&self.agents.0), self.host.clone()).run(arguments, &ctx).await
        }

        fn event(&self, event: Event) {
            self.agents.on_event(&event, &self.host);
        }

        async fn woken(&mut self) -> String {
            match timeout(Duration::from_secs(5), self.commands.recv()).await.expect("nothing came") {
                Some(Command::Wake(text) | Command::JobEnded { text, .. }) => woken(&text).unwrap().1.to_owned(),
                other => panic!("{other:?}"),
            }
        }
    }

    fn pids() -> (u32, u32) {
        (std::process::id(), crate::sys::parent_pid(std::process::id()).unwrap_or(0))
    }

    fn prompt(kind: PromptKind) -> Event {
        Event::Prompt { kind, text: "do  it".into() }
    }

    #[test]
    fn listed_agents_line_up_in_columns() {
        let peer = |pane: &str, session: &str, working: bool, cwd: &str, about: &str| Peer {
            pane: Some(pane.into()), session: session.into(), working, cwd: cwd.into(), about: about.into(), ..Default::default()
        };
        let peers = vec![peer("%1", "aa", true, "/one", "hi"), peer("%22", "b", false, "/two", "")];
        assert_eq!(listed(&peers), "%1  · aa · working · /one · last asked: hi\n%22 · b  · idle    · /two");
        assert_eq!(listed(&[]), "No other agent is open.");
    }

    #[test]
    fn peer_wait_reasons_are_compatible() {
        let old: Peer = serde_json::from_value(json!({"working": true})).unwrap();
        assert_eq!((old.waiting, old.activity), (None, None));
        let new: Peer = serde_json::from_value(json!({"waiting": "another_reason", "activity": "another_activity"})).unwrap();
        assert_eq!((new.waiting, new.activity), (Some(WaitReason::Dialog), Some(Activity::UsingTool)));
    }

    #[tokio::test]
    async fn activity_is_only_visible_while_the_child_works() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = one(dir.path(), pids().0, "a", None);
        let child = one(dir.path(), pids().1, "b", Some("a"));
        {
            let mut now = child.agents.0.now.lock().unwrap();
            now.me.pane = Some("tab-42".into());
            now.me.pane_instance = Some("test:one".into());
        }
        let run = dir.path().join("run");
        let current = || activity(&run, pids().1, "test:one", "tab-42");
        assert_eq!(current().await, None);
        child.event(prompt(PromptKind::Steering));
        assert_eq!(current().await, Some((Activity::Thinking, None)));
        assert_eq!(activity(&run, pids().1, "test:one", "tab-43").await, None);
        assert_eq!(activity(&run, pids().1, "test:two", "tab-42").await, None);
        child.event(Event::Delta(Delta::Text("not yet a report".into())));
        assert_eq!(current().await, Some((Activity::Writing, None)));
        assert!(parent.commands.try_recv().is_err());
        child.event(Event::Idle(Outcome::Failed("no quota".into())));
        assert!(parent.woken().await.ends_with("failed: no quota"));
        assert_eq!(current().await, None);
        child.event(prompt(PromptKind::Steering));
        assert_eq!(current().await, Some((Activity::Thinking, None)));
        child.event(Event::Idle(Outcome::Aborted));
        assert_eq!(current().await, None);
        assert!(parent.commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_peer_can_work_and_wait_for_its_user_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mut b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        b.event(prompt(PromptKind::Steering));
        b.host.front_end_wait(&b._links.1, Some(WaitReason::Trust));
        let (id, _, _) = b.host.open_dialog(crate::dialog::InFront::wait(&b.host).await, None);
        let peer = |mut peers: Vec<Peer>| peers.pop().unwrap();
        assert_eq!(peer(a.agents.peers().await).waiting, Some(WaitReason::Trust), "not shown yet");
        b.host.dialog_ready(id, WaitReason::Approval);
        let asked = peer(a.agents.peers().await);
        assert!(asked.working);
        assert_eq!(asked.waiting, Some(WaitReason::Approval));
        assert_eq!(a.send("b", "hello").await, ToolOutput::ok("Delivered. When checked, it was waiting for approval."));
        assert!(b.woken().await.ends_with("hello"));
        b.host.dialog_input(id, Input::Closed);
        assert_eq!(peer(a.agents.peers().await).waiting, Some(WaitReason::Trust));
        b.host.close_dialog(id);
        b.host.front_end_wait(&b._links.1, None);
        assert_eq!(peer(a.agents.peers().await).status(), "working");
    }

    #[tokio::test]
    async fn a_message_reaches_the_session_it_is_for() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mut b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        assert_eq!(a.send("b", "hello").await, ToolOutput::ok("Delivered."));
        let text = b.woken().await;
        assert!(text.contains("not from the user (session a, in ") && text.ends_with("\n\nhello"), "{text}");

        b.event(prompt(PromptKind::Steering));
        let list = a.agents.0.list().await;
        assert!(list.starts_with("no pane · b · working for ") && list.ends_with(" · last asked: do it"), "{list}");

        b.agents.session_start("c", dir.path(), &b.host);
        assert!(a.send("b", "hello").await.text.contains("no open agent has the address `b`"));
        let old = Request::Send { to: "b".into(), from: Peer::default(), text: "late".into(), delivery: Delivery::Steer, by: None };
        assert!(matches!(ask(&socket(&dir.path().join("run"), pids().1), &old).await, Ok(Reply::Refused(_))));
        assert!(b.commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_message_can_wait_for_the_end_of_the_work() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mut b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        b.event(prompt(PromptKind::Steering));
        assert!(a.follow_up("b", "then this").await.text.ends_with("once that is done."));
        assert!(matches!(b.commands.recv().await, Some(Command::WakeLater(text)) if text.contains("then this")));
        // From an older version.
        let old = json!({"send": {"to": "b", "from": {}, "text": "old"}});
        assert!(matches!(ask(&socket(&dir.path().join("run"), pids().1), &serde_json::from_value(old).unwrap()).await, Ok(Reply::Taken)));
        assert!(matches!(b.commands.recv().await, Some(Command::Wake(_))));
    }

    #[tokio::test]
    async fn messages_are_limited_until_the_user_says_something() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        for _ in 0..2 {
            assert!(!a.send("b", "again").await.is_error);
        }
        a.event(prompt(PromptKind::Wake));
        assert!(a.send("b", "again").await.text.contains("ask the user"));
        a.event(prompt(PromptKind::Steering));
        assert!(!a.send("b", "again").await.is_error);
    }

    #[tokio::test]
    async fn an_extension_can_list_and_message_others() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = one(dir.path(), pids().0, "a", None);
        let mut child = one(dir.path(), pids().1, "b", Some("a"));
        let peers = child.agents.peers().await;
        assert!(peers.len() == 1 && peers[0].session == "a" && peers[0].parent, "{peers:?}");
        assert!(!parent.agents.peers().await[0].parent);

        let watcher = parent.host.named("watcher");
        let send = |delivery| parent.agents.send(&watcher, "b", "look", delivery);
        assert_eq!(send(Delivery::FollowUp).await.unwrap().session, "b");
        assert!(matches!(child.commands.recv().await, Some(Command::WakeLater(text))
            if text.contains("from the extension `watcher` of the agent that started you, not from the user")));
        // The model's limit is 2.
        for _ in 0..5 {
            send(Delivery::Steer).await.unwrap();
        }
        assert!(child.woken().await.ends_with("\n\nlook"));
        assert!(!parent.send("b", "from the model").await.is_error);
        parent.agents.0.now.lock().unwrap().sent_by.get_mut("watcher").unwrap().1 = RUNAWAY;
        assert!(send(Delivery::Steer).await.unwrap_err().to_string().contains("in a loop"));
        parent.agents.send(&parent.host.named("other"), "b", "look", Delivery::Steer).await.unwrap();

        child.agents.send(&child.host.named("watcher"), "parent", "news", Delivery::Steer).await.unwrap();
        let text = parent.woken().await;
        assert!(text.contains("of another agent (session b, in ") && text.contains("It needs no answer."), "{text}");
    }

    impl One {
        async fn claim(&self, arguments: Value) -> ToolOutput {
            let ctx = ToolCtx { cwd: "/".into(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() };
            claims::Tell(Arc::clone(&self.agents.0), self.host.clone()).run(arguments, &ctx).await
        }
    }

    #[tokio::test]
    async fn a_claim_keeps_others_from_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        assert_eq!(a.claim(json!({"task": "Fix  the parser"})).await, ToolOutput::ok("Claimed."));
        let taken = b.claim(json!({"task": "fix the parser"})).await;
        assert!(taken.is_error && taken.text.contains("- Fix the parser: session a, in "), "{}", taken.text);
        assert!(b.agents.0.claims(&b.host).is_empty());
        // Without a decision model, the model compares them.
        let other = b.claim(json!({"task": "Write the docs"})).await;
        assert!(!other.is_error && other.text.contains("no `decision_model`") && other.text.contains("- Fix the parser: "), "{}", other.text);
        assert!(a.agents.0.list().await.ends_with(" · claimed: Write the docs"));

        // It is there again when the session is, and not in another.
        let c = one(&dir.path().join("c"), pids().1, "c", None);
        b.agents.session_start("c", dir.path(), &c.host);
        assert!(b.agents.0.claims(&b.host).is_empty());
        b.agents.session_start("b", dir.path(), &b.host);
        assert_eq!(b.agents.0.claims(&b.host)[0].task, "Write the docs");

        assert_eq!(a.claim(json!({})).await, ToolOutput::ok("Released: Fix the parser"));
        assert!(!dir.path().join("a.claim").exists());
        assert!(!b.claim(json!({"task": "fix the parser"})).await.is_error);
        assert!(!a.claim(json!({"task": "fix the parser", "anyway": true})).await.is_error);
        assert!(a.claim(json!({"task": " "})).await.is_error);
        let child = one(&dir.path().join("d"), pids().1, "d", Some("a"));
        assert!(child.claim(json!({"task": "fix the parser"})).await.text.contains("without a claim of your own"));
    }

    #[tokio::test]
    async fn of_two_that_claim_at_once_the_first_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        let first = a.agents.claim(&a.host, "x").await.unwrap();
        assert!(matches!(first, Claimed::Free { note: None, .. }));
        assert!(matches!(b.agents.claim(&b.host, "x").await.unwrap(), Claimed::Taken(_)));
        // One that asked later does not keep the first from it.
        drop(first);
        let later = SystemTime::now() + Duration::from_secs(60);
        b.agents.0.now.lock().unwrap().asking = Some(Claim { task: "x".into(), trigger: None, asking: Some(later) });
        assert!(matches!(a.agents.claim(&a.host, "x").await.unwrap(), Claimed::Free { .. }));
        b.agents.0.now.lock().unwrap().asking = None;
        for _ in 0..10 {
            let (one, two) = tokio::join!(a.agents.claim(&a.host, "y"), b.agents.claim(&b.host, "y"));
            let free = [one, two].iter().filter(|got| matches!(got, Ok(Claimed::Free { .. }))).count();
            assert_eq!(free, 1);
        }
    }

    #[tokio::test]
    async fn a_child_reports_also_to_a_busy_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = one(dir.path(), pids().0, "a", None);
        let child = one(dir.path(), pids().1, "b", Some("a"));
        parent.event(prompt(PromptKind::Steering));
        child.event(prompt(PromptKind::Steering));
        child.event(Event::Idle(Outcome::Aborted));
        child.event(prompt(PromptKind::Steering));
        child.event(Event::Idle(Outcome::Failed("no quota".into())));
        // Such as /compact.
        child.event(Event::Compacting);
        child.event(Event::Idle(Outcome::Failed("no summary".into())));
        assert!(parent.woken().await.ends_with("failed: no quota"));
        assert!(!child.send("parent", "a question").await.is_error);
        assert!(parent.woken().await.ends_with("a question"));
        assert!(parent.commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_child_gets_keys_from_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let _parent = one(dir.path(), pids().0, "a", None);
        let run = dir.path().join("run");
        let dir_s = dir.path().to_string_lossy().replace('\\', "/");
        let command = format!("sleep .2; echo x >> {0}/n; wc -l < {0}/n", dir_s);
        let excluded = format!("echo x >> {0}/excluded; wc -l < {0}/excluded", dir_s);
        let mains = format!("echo x >> {0}/mains; wc -l < {0}/mains", dir_s);
        let mcp = json!({"mcpServers": {
            "allowed": {"command": "x", "env": {"K": format!("!{command}")}},
            "private": {"command": "y", "excludeAgents": ["scout"], "env": {"K": format!("!{excluded}")}},
            "scouts": {"command": "z", "excludeAgents": ["main"], "env": {"K": format!("!{mains}")}}
        }});
        crate::approval::write(dir.path().join("mcp.json"), &mcp.to_string());
        // This parent started a scout, and an ordinary agent like itself.
        let started = |id: &str, agent: Option<&str>| {
            let directory = dir.path().join("sessions").join("p");
            std::fs::create_dir_all(&directory).unwrap();
            let mut starter = json!({"session": "a"});
            if let Some(agent) = agent {
                starter["agent"] = json!(agent);
            }
            let header = json!({"type": "session", "version": 1, "id": id, "cwd": "/", "starter": starter});
            std::fs::write(directory.join(format!("{id}.jsonl")), format!("{header}\n")).unwrap();
        };
        let scout = uuid::Uuid::now_v7().to_string();
        started(&scout, Some("scout"));
        let _child = one(dir.path(), pids().1, &scout, Some("a"));
        let get = |wrong| key_from(&run, pids().1, "a", &command, wrong);
        // Several scouts may start at once.
        let (one, two) = tokio::join!(get(None), get(None));
        assert_eq!((one.unwrap().unwrap(), two.unwrap().unwrap()), ("1".into(), "1".into()));
        assert_eq!(get(Some("1")).await.unwrap().unwrap(), "2");
        // A command of a server this scout does not get, and one in no server, are
        // not run at all.
        let arbitrary = format!("echo x >> {}/arbitrary", dir.path().display());
        assert!(key_from(&run, pids().1, "a", &excluded, None).await.unwrap().is_err());
        assert!(key_from(&run, pids().1, "a", &arbitrary, None).await.unwrap().is_err());
        assert!(!dir.path().join("excluded").exists() && !dir.path().join("arbitrary").exists());
        assert!(key_from(&run, pids().1, "gone", &command, None).await.is_none());
        // Who asks must be said, and be an agent this one started; one like this
        // one has its type, so a server not for `main` is not for it either.
        let ordinary = uuid::Uuid::now_v7().to_string();
        started(&ordinary, None);
        let peer = |session: &str| Peer { session: session.into(), ..Peer::default() };
        let ask_request = |request: Request| {
            let path = socket(&run, pids().0);
            async move { ask_within(KEY, &path, &request).await }
        };
        let ask_key = |from| ask_request(Request::Key { command: command.clone(), wrong: None, from });
        assert!(matches!(ask_key(None).await, Ok(Reply::Key(Err(_)))));
        assert!(matches!(ask_key(Some(peer(&uuid::Uuid::now_v7().to_string()))).await, Ok(Reply::Key(Err(_)))));
        let mains = Request::Key { command: mains, wrong: None, from: Some(peer(&ordinary)) };
        assert!(matches!(ask_request(mains).await, Ok(Reply::Key(Err(_)))));
        assert!(!dir.path().join("mains").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn who_connects_while_this_is_held_waits() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mut b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        let held = b.agents.hold().await.unwrap();
        assert_eq!(held.question, "\"who\"\n");
        assert!(matches!(serde_json::from_str(&held.answer), Ok(Reply::Peer(peer)) if peer.session == "b" && !peer.working && peer.waiting.is_none()));
        let (sent, ()) = tokio::join!(a.send("b", "hello"), async {
            sleep(Duration::from_millis(100)).await;
            assert!(b.commands.try_recv().is_err());
            drop(held);
        });
        assert_eq!(sent, ToolOutput::ok("Delivered."));
        assert!(b.woken().await.ends_with("\n\nhello"));
        assert!(b.agents.hold().await.is_ok());
    }

    #[tokio::test]
    async fn the_others_are_told_to_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = (one(dir.path(), pids().0, "a", None), one(dir.path(), pids().1, "b", None));
        assert_eq!(restart_in(&dir.path().join("run"), pids().0, Path::new("/new")).await, (1, 0));
        assert!(matches!(b.events.try_recv(), Ok(Event::Restart(binary)) if binary == Path::new("/new")));
        assert!(a.events.try_recv().is_err());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn the_socket_of_a_process_that_is_gone_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let a = one(dir.path(), pids().0, "a", None);
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let path = socket(&dir.path().join("run"), gone.id());
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert_eq!(a.agents.0.list().await, "No other agent is open.");
        assert!(!path.exists());
    }
}
