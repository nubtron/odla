mod calls;

use std::any::Any;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use rmcp::model::Tool as McpTool;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, WeakUnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::agent::{CallKind, Command, Event};
use crate::config::{Config, ModelConfig};
use crate::decision::DecisionModel;
use crate::dialog::{Choices, Dialog, InFront, Input, Shown, Step, WaitReason};
use crate::extension::{Extension, LOOKING, Loaded, ensure_panic_hook, guard, guard_async, panes::Panes, terminal::TerminalWorkspace};
use crate::mcp::Servers;
use crate::mcp::auth::McpSignIn;
use crate::message::{ToolCall, ToolFunction};
use crate::model::{Delta, Effort, ModelClient, ModelError, Pricing, Request, Turn, Usage};
use crate::provider::{ModelInfo, RigClient};
use crate::session::Session;
use crate::tools::{Env, Mcp, Tool, ToolCtx, ToolOutput, mcp};
use crate::view::{Color, Line, Panel, Place, View};

pub use calls::{JOBS, RunningCall, Waiting};
pub(crate) use calls::{Call, Held, Running, go_to_background, hold};
use calls::Calls;

/// How an extension acts on the session that is open, from anywhere and at any
/// time. A front end makes one and gives it to each agent it starts, so what
/// extensions do in the background goes on when only the model changes.
#[derive(Clone)]
pub struct Host {
    /// The extension's.
    name: &'static str,
    shared: Arc<Shared>,
}

struct Shared {
    link: Mutex<Link>,
    tasks: TaskTracker,
    /// Those of [`Host::spawn_idle`].
    idle: TaskTracker,
    /// Pane names gathered on demand, kept after their pane closes.
    pane_names: Mutex<BTreeMap<String, String>>,
    info: InfoSource,
    mcp: Arc<Servers>,
    calls: Mutex<Calls>,
    observers: TaskTracker,
    dialogs: Mutex<Dialogs>,
    /// Only one is in front at a time.
    dialog_turn: Arc<tokio::sync::Mutex<()>>,
    /// How many are open or wait for that.
    asking: watch::Sender<usize>,
    /// Extensions whose crash the user has been told of, once each.
    crashed: Mutex<HashSet<&'static str>>,
    /// The tools of the session's scripts, for an extension that runs Lua as the model does.
    script_tools: Mutex<Vec<Arc<dyn Tool>>>,
    /// The panels of scripts that stay until the turn ends, by key, and where.
    kept_panels: Mutex<BTreeMap<String, Place>>,
}

#[derive(Default)]
struct Dialogs {
    last: u64,
    /// The one in front, and those that are parked.
    open: Vec<OpenDialog>,
}

struct OpenDialog {
    id: u64,
    inputs: UnboundedSender<Input>,
    /// The last [`Input::Shown`] a front end reported of this dialog.
    shown: watch::Sender<Option<Shown>>,
    /// Who waits for an [`Input::Picture`].
    picture: Option<oneshot::Sender<Vec<u8>>>,
    waiting: Option<WaitReason>,
    /// `None` while it is parked.
    turn: Option<InFront>,
    /// The call it is from.
    call: Option<Arc<Call>>,
}

impl Dialogs {
    fn get(&mut self, id: u64) -> Option<&mut OpenDialog> {
        self.open.iter_mut().find(|open| open.id == id)
    }

    fn take(&mut self, id: u64) -> Option<OpenDialog> {
        let at = self.open.iter().position(|open| open.id == id)?;
        Some(self.open.remove(at))
    }
}

/// How long [`Host::when_left`] may take.
const LAST: Duration = Duration::from_secs(1);

/// Where a front end gets what is known about a model. May block.
pub type InfoSource = fn(&ModelConfig) -> Option<ModelInfo>;

#[derive(Default)]
struct Link {
    /// To the agent there is now. Weak, as an agent ends when its front end
    /// drops the last sender.
    agent: Option<(WeakUnboundedSender<Command>, WeakUnboundedSender<Event>)>,
    /// Those of that agent. They have a host themselves, so this must not keep them.
    extensions: Option<Weak<Loaded>>,
    /// The id and the file of the session it works on.
    session: Option<(String, PathBuf)>,
    /// Of [`Host::name_session`], until that session has a file.
    unsaved_name: Option<Option<String>>,
    cwd: Option<PathBuf>,
    /// The id of the one that extensions were told of, until it is left.
    started: Option<String>,
    state: State,
    /// A prompt owned by the front end, rather than an extension.
    front_end_wait: Option<WaitReason>,
    /// The model wants older messages summed up.
    compact: bool,
    /// Why the turn is to end; see [`Host::end_turn`].
    end: Option<String>,
    /// The model asked to exit with the `exit` tool; see [`Host::exit`].
    exit: bool,
    /// Whether the front end shows compact view, for the panes it starts.
    compact_view: bool,
    /// How many replies it asked other models for since the user's last prompt.
    asked: usize,
    /// Of each extension that set some.
    env: BTreeMap<&'static str, Env>,
    /// Cancelled when the session is left; then there is another for the next.
    cancel: CancellationToken,
}

/// What the session uses now. The agent keeps it up to date.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// `provider/model`.
    pub model: String,
    pub effort: Effort,
    /// About how many tokens the next request takes. The status bar has what the
    /// last reply reported, without an estimate for what came since.
    pub context: u64,
    /// From how many on older messages are summed up. That is less than the
    /// model's context window.
    pub limit: Option<u64>,
    /// With fewer, that is not worth it.
    pub(crate) worth_it: u64,
    /// Whether the project's instructions and skills are used.
    pub trusted: bool,
    /// Of the whole session in dollars, as in the status bar. `None` when no price is
    /// known.
    pub cost: Option<f64>,
}

/// One request to a model; see [`super::Extension::model_called`].
#[derive(Clone, Debug)]
pub struct ModelCall {
    /// Of this request only: each retry has its own.
    pub id: u64,
    pub kind: CallKind,
    /// As in [`Event::Used`].
    pub model: String,
    /// In dollars for a million tokens, when known.
    pub price: Option<Pricing>,
    /// The most tokens that the model can read, when known.
    pub context_window: Option<u64>,
}

/// A model that has a role in `init.lua`, ready to use.
#[derive(Clone)]
pub struct RoleModel {
    pub client: Arc<dyn ModelClient>,
    pub effort: Effort,
}

/// Counts each call of `client`, so that an extension cannot forget to.
struct Counted {
    client: Arc<dyn ModelClient>,
    host: Host,
}

#[async_trait]
impl ModelClient for Counted {
    fn name(&self) -> &str {
        self.client.name()
    }

    fn context_window(&self) -> Option<u64> {
        self.client.context_window()
    }

    fn compact_at(&self) -> Option<u64> {
        self.client.compact_at()
    }

    fn price(&self) -> Option<Pricing> {
        self.client.price()
    }

    fn cache_lifetime(&self) -> Option<Duration> {
        self.client.cache_lifetime()
    }

    async fn stream(&self, request: Request, on_delta: &mut (dyn FnMut(Delta) + Send)) -> Result<Turn, ModelError> {
        let result = self.host.stream(CallKind::Extension, self.name(), &*self.client, request, on_delta).await;
        let usage = match &result {
            Ok(turn) => Some(&turn.usage),
            Err(error) => error.usage.as_deref(),
        };
        if let Some(usage) = usage {
            self.host.used(CallKind::Extension, self.name(), usage);
        }
        result
    }
}

impl Host {
    pub fn new(info: InfoSource) -> Self {
        Self::with_mcp(info, Arc::default())
    }

    /// `mcp`: the servers of the session, which extensions then share with the model.
    pub fn with_mcp(info: InfoSource, mcp: Arc<Servers>) -> Self {
        let servers = Arc::clone(&mcp);
        ensure_panic_hook();
        let host = Self { name: "", shared: Arc::new(Shared { link: Mutex::default(), tasks: TaskTracker::new(), idle: TaskTracker::new(), pane_names: Mutex::default(), info, mcp, calls: Mutex::default(), observers: TaskTracker::new(), dialogs: Mutex::default(), dialog_turn: Arc::default(), asking: watch::Sender::new(0), crashed: Mutex::default(), script_tools: Mutex::default(), kept_panels: Mutex::default() }) };
        let offered = host.clone();
        servers.set_sign_in_hook(Arc::new(move |sign_in| offered.mcp_sign_in(sign_in)));
        host
    }

    /// Of the extension that has this.
    pub(super) fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn named(&self, name: &'static str) -> Self {
        Self { name, shared: Arc::clone(&self.shared) }
    }

    pub(crate) fn attach(&self, commands: &UnboundedSender<Command>, events: &UnboundedSender<Event>, session_id: &str, file: &Path, cwd: &Path) {
        let mut link = self.shared.link.lock().unwrap();
        link.agent = Some((commands.downgrade(), events.downgrade()));
        // Another agent goes on with the same session after a change of the model or branch.
        let same = link.session.as_ref().is_some_and(|(id, _)| id == session_id);
        let cost = link.state.cost.filter(|_| same);
        link.unsaved_name.take_if(|_| !same);
        link.session = Some((session_id.into(), file.into()));
        link.cwd = Some(cwd.into());
        (link.state, link.compact, link.end, link.exit) = (State { cost, ..State::default() }, false, None, false);
        link.front_end_wait = None;
        self.shared.script_tools.lock().unwrap().clear();
    }

    /// What the session cost before it was opened, unless that is part of the cost.
    pub(crate) fn spent_before(&self, cost: Option<f64>) {
        let mut link = self.shared.link.lock().unwrap();
        link.state.cost = link.state.cost.or(cost);
    }

    /// A copy of what the session uses now. In [`super::Extension::on_event`], the
    /// event is already part of it. Not yet known in [`super::Extension::tools`].
    pub fn state(&self) -> State {
        self.shared.link.lock().unwrap().state.clone()
    }

    /// For the agent that sends its events to `from`. Nothing happens when another one
    /// took its place, as it may still be about to stop.
    pub(super) fn change_state(&self, from: &UnboundedSender<Event>, change: impl FnOnce(&mut State)) {
        let mut link = self.shared.link.lock().unwrap();
        let events = link.agent.as_ref().and_then(|(_, events)| events.upgrade());
        if events.is_some_and(|events| events.same_channel(from)) {
            change(&mut link.state);
        }
    }

    /// The agent that sends its events to `from` starts. Says whether its session was
    /// just opened. `None` when another one took its place already.
    pub(super) fn starts(&self, from: &UnboundedSender<Event>, session_id: &str) -> Option<bool> {
        let mut link = self.shared.link.lock().unwrap();
        link.agent.as_ref().and_then(|(_, events)| events.upgrade()).filter(|events| events.same_channel(from))?;
        Some(link.started.replace(session_id.into()).as_deref() != Some(session_id))
    }

    /// These see what [`Host::count`] tells.
    pub(super) fn watched_by(&self, extensions: Weak<Loaded>) {
        self.shared.link.lock().unwrap().extensions = Some(extensions);
    }

    fn extensions(&self) -> Option<Arc<Loaded>> {
        self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade)
    }

    /// Another extension, to use what it offers. `None` when it is off or has no use
    /// here.
    pub fn extension<T: Extension>(&self) -> Option<Arc<T>> {
        self.extensions()?.iter().find_map(|(one, _)| {
            let one: Arc<dyn Any + Send + Sync> = Arc::clone(one) as _;
            one.downcast().ok()
        })
    }

    /// This session's terminal workspace, if an enabled adapter was detected.
    pub fn terminal_workspace(&self) -> Option<Arc<dyn TerminalWorkspace>> {
        self.extension::<Panes>().map(|panes| Arc::clone(panes.workspace()))
    }

    /// Offer a sign-in to the extensions, until one takes its answer. See
    /// [`Extension::mcp_sign_in`].
    pub(crate) fn mcp_sign_in(&self, sign_in: &mut McpSignIn) {
        let Some(all) = self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade) else { return };
        for (extension, host) in all.iter() {
            let _ = guard(host, &**extension, "mcp_sign_in", || extension.mcp_sign_in(sign_in, host));
            if sign_in.claimed() {
                break;
            }
        }
    }

    /// Count a call of `model` that made no message, and save that in the session.
    pub(crate) fn used(&self, kind: CallKind, model: &str, usage: &Usage) {
        if usage.cost.is_some() && let Some((_, path)) = self.session() {
            // The next message fails as well, and tells why.
            let _ = Session::spent(&path, kind, model, usage);
        }
        self.count(kind, model, usage);
    }

    /// Count a call of `model`, and tell the extensions and the front end.
    pub(crate) fn count(&self, kind: CallKind, model: &str, usage: &Usage) {
        if let Some(cost) = &usage.cost {
            *self.shared.link.lock().unwrap().state.cost.get_or_insert_default() += cost.total;
        }
        self.tell(Event::Used { kind, model: model.into(), usage: *usage });
    }

    /// Call `client` once, and show the extensions what is sent and what comes back.
    /// This does not count what it takes. `name` is the one to count it for.
    pub(crate) async fn stream(&self, kind: CallKind, name: &str, client: &dyn ModelClient, request: Request, on_delta: &mut (dyn FnMut(Delta) + Send)) -> Result<Turn, ModelError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let call = ModelCall { id, kind, model: name.into(), price: client.price(), context_window: client.context_window() };
        self.each_extension("model_called", |extension, host| extension.model_called(&call, &request, host));
        let result = client.stream(request, on_delta).await;
        self.each_extension("model_replied", |extension, host| extension.model_replied(&call, &result, host));
        result
    }

    fn each_extension(&self, hook: &str, one: impl Fn(&dyn Extension, &Host)) {
        // They may use the host, so this must not be locked meanwhile.
        let all = self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade);
        for (extension, host) in all.iter().flat_map(|all| all.iter()) {
            let _ = guard(host, &**extension, hook, || one(&**extension, host));
        }
    }

    pub(crate) fn ask_to_compact(&self, compact: bool) {
        self.shared.link.lock().unwrap().compact = compact;
    }

    /// Whether the model asked for that since the last time.
    pub(crate) fn take_compact(&self) -> bool {
        std::mem::take(&mut self.shared.link.lock().unwrap().compact)
    }

    /// End the turn as failed for this reason, once the calls that run now have their
    /// results. For [`Extension::tool_call`] and [`Extension::tool_result`]: at other
    /// times there may be no turn, and the next one with calls would end.
    pub fn end_turn(&self, reason: String) {
        self.shared.link.lock().unwrap().end = Some(reason);
    }

    pub(crate) fn take_end(&self) -> Option<String> {
        self.shared.link.lock().unwrap().end.take()
    }

    /// Exit odla once the calls that run now have their results, as the model
    /// asked with the `exit` tool. For a tool: at other times there may be no
    /// turn, and the next one with calls would exit.
    pub fn exit(&self) {
        self.shared.link.lock().unwrap().exit = true;
    }

    /// Whether the model asked for that since the last time.
    pub(crate) fn take_exit(&self) -> bool {
        std::mem::take(&mut self.shared.link.lock().unwrap().exit)
    }

    /// The user said something.
    pub(crate) fn prompted(&self) {
        self.shared.link.lock().unwrap().asked = 0;
    }

    /// Count `more` replies of other models, unless that is over `limit`.
    pub(crate) fn count_asked(&self, more: usize, limit: usize) -> anyhow::Result<()> {
        let asked = &mut self.shared.link.lock().unwrap().asked;
        let left = limit - *asked;
        anyhow::ensure!(more <= left, "this takes {more}, but there are {left} of {limit} replies left until the user's next prompt");
        *asked += more;
        Ok(())
    }

    /// The id of the session that is open, and its file, which is not there
    /// before the first message.
    pub fn session(&self) -> Option<(String, PathBuf)> {
        self.shared.link.lock().unwrap().session.clone()
    }

    /// The working directory of the session, which its tools go by. `None` before an
    /// agent starts.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.shared.link.lock().unwrap().cwd.clone()
    }

    /// Stop what extensions do in the background, as the session is left.
    pub fn stop(&self) {
        self.shared.dialogs.lock().unwrap().open.clear();
        self.shared.script_tools.lock().unwrap().clear();
        let mut link = self.shared.link.lock().unwrap();
        link.front_end_wait = None;
        link.env.clear();
        link.started = None;
        std::mem::take(&mut link.cancel).cancel();
    }

    /// The same, and wait until it has ended, with what [`Self::when_left`] has to do.
    pub async fn close(&self) {
        // The next session comes only after the wait: what an agent that is still
        // there starts meanwhile would otherwise belong to it, and never end.
        self.left().cancel();
        for tasks in [&self.shared.tasks, &self.shared.idle, &self.shared.observers] {
            tasks.close();
            tasks.wait().await;
            tasks.reopen();
        }
        self.stop();
    }

    /// Do `work` in the background. It is dropped when the session is left.
    pub fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.shared.tasks.spawn(until(self.left(), work));
    }

    /// Let work that may already have taken effect finish even if its caller
    /// goes away. A full shutdown waits for it to settle.
    pub(super) fn finish<T: Send + 'static>(&self, work: impl Future<Output = T> + Send + 'static) -> JoinHandle<T> {
        self.shared.tasks.spawn(work)
    }

    /// The same for what mostly waits, and goes on after a restart: it does not
    /// make this busy.
    pub fn spawn_idle(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.shared.idle.spawn(until(self.left(), work));
    }

    /// Observe the session until it is left. Use `before_sleep` if any of the
    /// work being observed needs the session to stay awake.
    pub fn observe(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.shared.observers.spawn(until(self.left(), work));
    }

    /// Do `work` once the session that is open now is left, such as to write down what
    /// is not saved yet. It has a second, which an exit or a reload waits for; another
    /// session opens meanwhile, so take along what `work` needs of this one.
    pub fn when_left(&self, work: impl Future<Output = ()> + Send + 'static) {
        let left = self.left();
        self.shared.idle.spawn(async move {
            left.cancelled().await;
            let _ = tokio::time::timeout(LAST, work).await;
        });
    }

    /// Cancelled when the session that is open now is left.
    pub(crate) fn left(&self) -> CancellationToken {
        self.shared.link.lock().unwrap().cancel.clone()
    }

    /// This is busy until the result is dropped.
    pub(super) fn busy(&self) -> TaskTrackerToken {
        self.shared.tasks.token()
    }

    fn command(&self, command: Command) {
        let commands = self.shared.link.lock().unwrap().agent.as_ref().and_then(|(commands, _)| commands.upgrade());
        if let Some(commands) = commands {
            let _ = commands.send(command);
        }
    }

    /// Tell extensions that the front end has processed the turn and is idle.
    pub fn foreground_idle(&self) {
        if let Some(extensions) = self.extensions() {
            for (extension, host) in &*extensions {
                let _ = guard(host, &**extension, "foreground_idle", || extension.foreground_idle(host));
            }
        }
    }

    /// Fails with what there is to look after, also what goes on after a restart: a
    /// trigger, or a command or an agent in another pane.
    pub(crate) async fn rests(&self) -> anyhow::Result<()> {
        self.session().context("there is no session")?;
        ensure!(!self.is_busy() && !self.has_jobs(), "something runs in the background");
        ensure!(self.shared.idle.is_empty(), "an extension waits for something, such as a trigger");
        if let Some(extensions) = self.extensions() {
            for (extension, host) in &*extensions {
                match guard_async(host, &**extension, "before_sleep", extension.before_sleep(host)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return Err(error),
                    Err(what) => anyhow::bail!("The extension {} crashed in before_sleep: {what}", extension.name()),
                }
            }
        }
        Ok(())
    }

    /// Whether an extension does something in the background that a restart
    /// would lose.
    pub fn is_busy(&self) -> bool {
        !self.shared.tasks.is_empty()
    }

    /// Ask the front end to go on in another binary.
    pub(super) fn restart(&self, binary: PathBuf) {
        self.emit(Event::Restart(binary));
    }

    /// Go on with this session in another model, `provider/model` or a role, like
    /// `/model`. That waits until the work in progress is done, and only the last one
    /// asked for by then counts. Once this returns, [`Self::state`] has the new model, and
    /// what [`Self::wake`] gives goes to it. Fails when the model cannot be used, when
    /// the session is left first, and in `odla "..."`; then the model stays.
    ///
    /// Do not wait for this in a tool or a hook such as [`Extension::tool_call`]: the
    /// work would wait for itself. A command can, or [`Self::spawn`].
    pub async fn set_model(&self, name: &str) -> anyhow::Result<()> {
        let (done, mut changed) = unbounded_channel();
        self.emit(Event::SetModel { name: name.into(), done });
        changed.recv().await.context("the model cannot be changed here")?
    }

    /// Give the agent something to work on. It starts at once, or gets this along
    /// with other work, and is told that it is not from the user.
    pub fn wake(&self, text: &str) {
        self.command(Command::Wake(from(self.name, text)));
    }

    /// The same, but in a turn of its own once the work in progress is done.
    pub fn queue(&self, text: &str) {
        self.command(Command::WakeLater(from(self.name, text)));
    }

    /// Like [`Self::wake`], for the result of something that the agent started. It is not lost
    /// when the user stops the work.
    pub(crate) fn report(&self, text: &str) {
        self.command(Command::JobEnded { text: from(self.name, text), images: Vec::new(), calls: Vec::new() });
    }

    /// The colour the extensions give `provider`, such as for the model in the
    /// status bar. The first to give one wins; `None` when none does.
    pub fn provider_color(&self, provider: &str) -> Option<Color> {
        let all = self.extensions()?;
        for (extension, host) in &*all {
            if let Ok(Some(color)) = guard(host, &**extension, "provider_color", || extension.provider_color(provider)) {
                return Some(color);
            }
        }
        None
    }

    /// The human-readable name the extensions give the tmux pane `pane`, such
    /// as `%5`. The first to give one wins; `None` when none does, as outside
    /// tmux. It only looks up what an extension has gathered, so it is safe to
    /// ask while drawing.
    pub fn pane_name(&self, pane: &str) -> Option<String> {
        let all = self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade)?;
        for (extension, host) in &*all {
            if let Ok(Some(name)) = guard(host, &**extension, "pane_name", || extension.pane_name(pane, self)) {
                return Some(name);
            }
        }
        None
    }

    /// Any pane name already gathered, as by [`pane_names`](Host::pane_names).
    pub(crate) fn remembered_pane_name(&self, pane: &str) -> Option<String> {
        self.shared.pane_names.lock().unwrap().get(pane).cloned()
    }

    /// Remember pane names just gathered, for [`pane_name`](Host::pane_name) to answer from.
    pub(crate) fn remember_pane_names(&self, names: &BTreeMap<String, String>) {
        self.shared.pane_names.lock().unwrap().extend(names.iter().map(|(pane, name)| (pane.clone(), name.clone())));
    }

    /// Gather the names of `panes` now, asking the extensions in turn, the first to give one wins for each. Only the panes asked for are looked at, so what is shown may ask when it mentions an id. Names found are remembered for [`pane_name`](Host::pane_name); panes with no name yet are not, so a later ask may find one. This waits for the workspace, so it is not for while drawing.
    pub async fn pane_names(&self, panes: &[String]) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        if panes.is_empty() {
            return found;
        }
        // The lock is dropped before the awaits below, which is why this is its own block.
        let all = self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade);
        if let Some(all) = all {
            for (extension, host) in &*all {
                if panes.iter().all(|pane| found.contains_key(pane)) {
                    break;
                }
                if let Ok(got) = guard_async(host, &**extension, "pane_names", extension.pane_names(panes, self)).await {
                    for (pane, name) in got {
                        found.entry(pane).or_insert(name);
                    }
                }
            }
        }
        for pane in panes {
            // An extension that only answers the quick question.
            if !found.contains_key(pane) && let Some(name) = self.pane_name(pane) {
                found.insert(pane.clone(), name);
            }
        }
        found
    }

    /// Show a few words in the status bar for as long as they hold. Each extension has
    /// one place. What has no style is as dim as the rest there.
    pub fn status(&self, text: Option<Line>) {
        self.emit(Event::Status { extension: self.name, text });
    }

    /// Name the terminal's window or tab, or the tmux pane, until this is `None` or the
    /// session is left. Then the title from before is back. There is one, so the last
    /// extension to set it wins.
    pub fn title(&self, title: Option<String>) {
        self.emit(Event::Title { extension: self.name, title });
    }

    /// Name this session in `/resume`; `None` goes back to its first prompt. Unlike
    /// [`Self::title`], this stays, and a fork gets it too. There is one, so the last
    /// extension to set it wins. Before the first message, it is saved with that.
    pub fn name_session(&self, name: Option<&str>) {
        let name = name.map(str::trim).filter(|name| !name.is_empty());
        self.shared.link.lock().unwrap().unsaved_name = Some(name.map(str::to_owned));
        self.save_name();
    }

    /// Write down the name if there is a new one and the session has a file by now.
    pub(crate) fn save_name(&self) {
        let mut link = self.shared.link.lock().unwrap();
        let (Some(name), Some((_, path))) = (&link.unsaved_name, &link.session) else { return };
        // After an error, the next message fails as well, and tells why.
        if Session::set_name(path, name.as_deref()).unwrap_or(false) {
            link.unsaved_name = None;
        }
    }

    /// Whether the front end shows compact view. Panes started for agents
    /// get the same view.
    pub fn set_compact_view(&self, compact: bool) {
        self.shared.link.lock().unwrap().compact_view = compact;
    }

    pub(crate) fn compact_view(&self) -> bool {
        self.shared.link.lock().unwrap().compact_view
    }

    /// Change the environment of each command from now on, until the session is left:
    /// those of the model, of triggers and of the user. `None` takes a variable away.
    /// This replaces all that the extension set before. For the same variable, the
    /// extension whose name comes last wins. Agents that are started do not get it, as
    /// they have extensions of their own.
    pub fn set_env(&self, env: Env) {
        self.shared.link.lock().unwrap().env.insert(self.name, env);
    }

    /// What all extensions set.
    pub(crate) fn env(&self) -> Env {
        self.shared.link.lock().unwrap().env.values().flatten().map(|(name, value)| (name.clone(), value.clone())).collect()
    }

    /// Show `view` near the prompt until [`Self::close_panel`], or until the session is
    /// left. An extension can have several, each with a `key`, which also orders
    /// them; the same key replaces what is there. Long ones are cut off.
    pub fn panel(&self, key: impl Into<String>, place: Place, view: impl Into<View>) {
        self.emit(Event::Panel { extension: self.name, key: key.into(), panel: Some(Panel { place, view: view.into() }) });
    }

    pub fn close_panel(&self, key: impl Into<String>) {
        self.emit(Event::Panel { extension: self.name, key: key.into(), panel: None });
    }

    /// Show a panel of a script until the turn ends. Without a `place` it stays where it is.
    pub(crate) fn keep_panel(&self, key: String, place: Option<Place>, view: View) {
        let mut kept = self.shared.kept_panels.lock().unwrap();
        let place = place.or_else(|| kept.get(&key).copied()).unwrap_or(Place::Above);
        self.panel(format!("kept/{key}"), place, view);
        kept.insert(key, place);
    }

    pub(crate) fn keeps_panel(&self, key: &str) -> bool {
        self.shared.kept_panels.lock().unwrap().contains_key(key)
    }

    pub(crate) fn drop_panel(&self, key: &str) {
        self.shared.kept_panels.lock().unwrap().remove(key);
        self.close_panel(format!("kept/{key}"));
    }

    /// The turn ended.
    pub(crate) fn drop_panels(&self) {
        for key in std::mem::take(&mut *self.shared.kept_panels.lock().unwrap()).into_keys() {
            self.close_panel(format!("kept/{key}"));
        }
    }

    /// Open a dialog in place of the prompt, once no other is open. `None` when there
    /// is nobody to ask, as in `odla "..."`: then do what is safe. A dialog the user
    /// closed with Ctrl+C before it was drawn is still `Some`, already ended, so
    /// that the two are told apart: its [`Dialog::closed_by_user`] is true and its
    /// `next()` is [`Input::Cancelled`]. A call does not go on in the background
    /// while the user is asked. Do not open a second one while you hold the first:
    /// it would wait for that.
    pub async fn dialog(&self) -> Option<Dialog> {
        self.dialog_for(WaitReason::Dialog).await
    }

    /// Like [`Self::dialog`], with a reason reported to other Odlas.
    pub async fn dialog_for(&self, reason: WaitReason) -> Option<Dialog> {
        Dialog::open(self, reason).await
    }

    /// Ask for one of `choices`, below `about`. `None` when the user closes this, or
    /// there is nobody to ask. For more than this, use [`Self::dialog`].
    pub async fn ask(&self, about: impl Into<View>, choices: Choices) -> Option<usize> {
        self.ask_for(WaitReason::Dialog, about, choices).await
    }

    /// Like [`Self::ask`], with a reason reported to other Odlas.
    pub async fn ask_for(&self, reason: WaitReason, about: impl Into<View>, mut choices: Choices) -> Option<usize> {
        let about = about.into();
        let mut dialog = self.dialog_for(reason).await?;
        loop {
            dialog.show(about.clone().and(choices.view()));
            match dialog.next().await {
                Input::Key(press) if press.key == crate::dialog::Key::Esc => return None,
                Input::Key(press) => if let Some(chosen) = choices.key(press) {
                    return Some(chosen);
                },
                Input::Closed | Input::Cancelled => return None,
                Input::Paste(_) | Input::Resize(_) | Input::Mouse { .. } | Input::Shown(_) | Input::Picture(_) => {}
            }
        }
    }

    pub(crate) fn asking(&self) -> watch::Sender<usize> {
        self.shared.asking.clone()
    }

    pub(crate) fn dialog_turn(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.shared.dialog_turn)
    }

    pub(crate) fn open_dialog(&self, turn: InFront, call: Option<Arc<Call>>) -> (u64, UnboundedReceiver<Input>, watch::Receiver<Option<Shown>>) {
        let (tx, inputs) = unbounded_channel();
        let (shown, last_shown) = watch::channel(None);
        let id = {
            let mut dialogs = self.shared.dialogs.lock().unwrap();
            dialogs.last += 1;
            let id = dialogs.last;
            dialogs.open.push(OpenDialog { id, inputs: tx, shown, picture: None, waiting: None, turn: Some(turn), call });
            id
        };
        self.step(id, Step::Open);
        (id, inputs, last_shown)
    }

    /// Ask the front end for a picture of a dialog.
    pub(crate) fn dialog_picture(&self, id: u64) -> Option<oneshot::Receiver<Vec<u8>>> {
        let (tx, picture) = oneshot::channel();
        self.shared.dialogs.lock().unwrap().get(id)?.picture = Some(tx);
        self.step(id, Step::Picture);
        Some(picture)
    }

    pub(crate) fn dialog_ready(&self, id: u64, reason: WaitReason) {
        if let Some(open) = self.shared.dialogs.lock().unwrap().get(id) {
            open.waiting = Some(reason);
        }
    }

    pub(super) fn front_end_wait(&self, from: &UnboundedSender<Event>, reason: Option<WaitReason>) {
        let mut link = self.shared.link.lock().unwrap();
        let events = link.agent.as_ref().and_then(|(_, events)| events.upgrade());
        if events.is_some_and(|events| events.same_channel(from)) {
            link.front_end_wait = reason;
        }
    }

    pub(crate) fn user_wait(&self) -> Option<WaitReason> {
        let waiting = self.shared.dialogs.lock().unwrap().open.iter().find(|open| open.turn.is_some()).and_then(|open| open.waiting);
        waiting.or_else(|| self.shared.link.lock().unwrap().front_end_wait)
    }

    pub(crate) fn close_dialog(&self, id: u64) {
        self.shared.dialogs.lock().unwrap().take(id);
        self.step(id, Step::Close);
    }

    /// Put a dialog aside, or bring it back. Without its turn, its call can become a
    /// job and another dialog can open, such as for an approval that the model needs.
    pub(crate) fn park_dialog(&self, id: u64, parked: bool) {
        {
            let mut dialogs = self.shared.dialogs.lock().unwrap();
            let Some(open) = dialogs.get(id).filter(|open| open.turn.is_none() != parked) else { return };
            open.turn = if parked { None } else { InFront::now(self) };
            // Another one has just opened, so this one stays aside. The front end
            // does the same once it is told.
            if open.turn.is_none() != parked {
                return;
            }
        }
        self.step(id, Step::Parked(parked));
    }

    /// Whether the call that opened this dialog is one the model still waits for,
    /// so that stopping the turn would close it.
    pub fn dialog_in_turn(&self, id: u64) -> bool {
        self.shared.dialogs.lock().unwrap().get(id).and_then(|open| open.call.as_ref()).is_some_and(|call| !call.is_job())
    }

    pub(crate) fn step(&self, id: u64, step: Step) {
        self.tell(Event::Dialog { id, step });
    }

    /// What the user did in a dialog, unless it is closed by now.
    pub(crate) fn dialog_input(&self, id: u64, input: Input) {
        let mut dialogs = self.shared.dialogs.lock().unwrap();
        // What was drawn is kept for `Dialog::shown`, not delivered: it is
        // not something a user did, and a view may be drawn many times.
        if let Input::Shown(shown) = input {
            if let Some(open) = dialogs.get(id) {
                let _ = open.shown.send(Some(shown));
            }
            return;
        }
        if let Input::Picture(picture) = input {
            if let Some(asked) = dialogs.get(id).and_then(|open| open.picture.take()) {
                let _ = asked.send(picture);
            }
            return;
        }
        if matches!(input, Input::Closed | Input::Cancelled) {
            // No longer shown, even if the extension still holds it.
            if let Some(open) = dialogs.take(id) {
                let _ = open.inputs.send(input);
            }
        } else if let Some(open) = dialogs.get(id) {
            let _ = open.inputs.send(input);
        }
    }

    /// Tell the user something, but not the model.
    pub fn note(&self, text: impl Into<String>) {
        self.emit(Event::Note(text.into()));
    }

    /// Tell the user an extension crashed, once per extension for this
    /// process: a hook that crashes on every event would otherwise say so
    /// on every event. Through [`Self::note`], so reporting a crash in
    /// `on_event` does not call `on_event` again.
    pub(crate) fn note_crash(&self, extension: &'static str, hook: &str, what: &str) {
        let first = self.shared.crashed.lock().unwrap().insert(extension);
        if first {
            self.note(format!("The extension {extension} crashed in {hook}: {what}."));
        }
    }

    /// The extensions, and the front end.
    pub(super) fn tell(&self, event: Event) {
        self.each_extension("on_event", |extension, host| extension.on_event(&event, host));
        self.emit(event);
    }

    /// Only the front end.
    fn emit(&self, event: Event) {
        let events = self.shared.link.lock().unwrap().agent.as_ref().and_then(|(_, events)| events.upgrade());
        if let Some(events) = events {
            let _ = events.send(event);
        }
    }

    /// The tools that the session's Lua scripts can call, as `run_parallel` gives them.
    pub(crate) fn script_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.shared.script_tools.lock().unwrap().clone()
    }

    /// Keep the tools of the session's Lua scripts, as the agent makes them.
    pub(crate) fn set_script_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        *self.shared.script_tools.lock().unwrap() = tools;
    }

    /// Run the tool `name` as a script of the session would, through the extensions'
    /// `tool_call` and `tool_result`, in the session's directory and environment. `None`
    /// when the session has no such tool. The user does not see it in the conversation.
    pub(crate) async fn run_tool(&self, name: &str, arguments: Value, cancel: CancellationToken) -> Option<ToolOutput> {
        if LOOKING.try_with(|()| ()).is_ok() {
            return Some(ToolOutput::error("An extension cannot call a tool while it looks at a call"));
        }
        let tool = self.shared.script_tools.lock().unwrap().iter().find(|tool| tool.spec().name == name).cloned()?;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = format!("{}/{}", self.name, NEXT.fetch_add(1, Ordering::Relaxed));
        let call = ToolCall::from_wire(id, ToolFunction::new(name.try_into().expect("the name of a tool"), arguments));
        let extensions = self.extensions();
        let changed = match extensions.as_ref() {
            Some(extensions) => match super::tool_call(extensions, &call, Some(&*tool)).await {
                Ok(changed) => changed,
                Err(reason) => return Some(ToolOutput::error(reason)),
            },
            None => None,
        };
        let call = changed.as_deref().unwrap_or(&call);
        let ctx = ToolCtx {
            cwd: self.cwd().unwrap_or_default(),
            env: self.env(),
            cancel,
            whole: true,
            printed: Default::default(),
        };
        let mut output = tool.run(call.function.arguments_value(), &ctx).await;
        if let Some(extensions) = &extensions {
            super::tool_result(extensions, call, &mut output).await;
        }
        Some(output)
    }

    /// The tools of the session's MCP server `server`, without those that the user hides.
    /// It is started if it does not run, which may take a minute.
    pub fn mcp_tools<'a>(&'a self, server: &'a str) -> BoxFuture<'a, anyhow::Result<Arc<Vec<McpTool>>>> {
        async move { Ok(self.shared.mcp.get(server)?.connect().await?.tools) }.boxed()
    }

    /// Call `tool` of the session's MCP server `server`, over the connection that the
    /// model's calls use. The other extensions can block or change this call and its
    /// result like those of the model, so it is refused in [`super::Extension::tool_call`]
    /// and [`super::Extension::tool_result`]. The user does not see it.
    pub fn call_mcp(&self, server: &str, tool: &str, arguments: Value) -> BoxFuture<'_, ToolOutput> {
        self.run_mcp(json!({"server": server, "tool": tool, "arguments": arguments}))
    }

    /// Keep this session's MCP server `server` running for `seconds` from now, if it
    /// runs, instead of stopping it after its idle time; 0 undoes a hold. It does not
    /// start it, which a tool call does.
    pub fn hold_mcp<'a>(&'a self, server: &'a str, seconds: u64) -> BoxFuture<'a, anyhow::Result<()>> {
        async move {
            self.shared.mcp.get(server)?.hold(seconds).await;
            Ok(())
        }
        .boxed()
    }

    /// Stop this session's MCP server `server` now, if it runs and nothing is using
    /// it, as after its idle time. The next tool call starts it again. It does not
    /// start it.
    pub fn stop_mcp<'a>(&'a self, server: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        async move {
            self.shared.mcp.get(server)?.stop_if_idle().await;
            Ok(())
        }
        .boxed()
    }

    pub(crate) fn has_mcp(&self) -> bool {
        !self.shared.mcp.is_empty()
    }

    pub(crate) fn mcp(&self) -> Mcp {
        Mcp { servers: Arc::clone(&self.shared.mcp), decisions: None }
    }

    /// The same with the arguments of the tool [`Mcp`].
    pub(crate) fn run_mcp(&self, arguments: Value) -> BoxFuture<'_, ToolOutput> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        async move {
            if LOOKING.try_with(|()| ()).is_ok() {
                return ToolOutput::error("An extension cannot call an MCP server while it looks at a call");
            }
            let extensions = self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade);
            // Between two agents there is nobody to forbid it.
            let Some(extensions) = extensions else { return ToolOutput::error("No session is open") };
            let id = format!("{}/{}", self.name, NEXT.fetch_add(1, Ordering::Relaxed));
            let call = ToolCall::from_wire(id, ToolFunction::new(mcp::NAME.try_into().expect("the name of a tool"), arguments));
            let changed = match super::tool_call(&extensions, &call, None).await {
                Ok(changed) => changed,
                Err(reason) => return ToolOutput::error(reason),
            };
            let arguments = changed.as_deref().unwrap_or(&call).function.arguments_value();
            // It stops when this future is dropped.
            let ctx = ToolCtx { cwd: PathBuf::new(), env: Env::new(), cancel: CancellationToken::new(), whole: true, printed: Default::default() };
            let mut output = self.mcp().run(arguments, &ctx).await;
            super::tool_result(&extensions, &call, &mut output).await;
            output
        }
        .boxed()
    }

    /// The model for `role`: `main`, `worker`, `flash`, or another that the user
    /// named. It is made on each call, so it follows changes to `init.lua`. What it
    /// takes counts in the session's cost.
    pub async fn model(&self, role: &str) -> anyhow::Result<RoleModel> {
        let RoleModel { client, effort } = self.uncounted(role).await?;
        Ok(RoleModel { client: Arc::new(Counted { client, host: self.clone() }), effort })
    }

    /// The same for who calls [`Host::used`] itself, to say what the calls are for.
    pub(crate) async fn uncounted(&self, role: &str) -> anyhow::Result<RoleModel> {
        let (role, info) = (role.to_owned(), self.shared.info);
        // The key may come from a command, and `info` from another process.
        tokio::task::spawn_blocking(move || role_model(&Config::load()?, &role, info)).await?
    }

    /// The model for quick judgments, if the user set one.
    pub async fn decision_model(&self) -> anyhow::Result<Option<DecisionModel>> {
        let host = self.clone();
        // This runs init.lua.
        let load = || Config::load()?.decision_model()?.map(|model| DecisionModel::new(model, host)).transpose();
        tokio::task::spawn_blocking(load).await?
    }
}

/// Do `work`, but drop it once `cancel` is.
pub(super) async fn until(cancel: CancellationToken, work: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        () = work => {}
    }
}

fn role_model(config: &Config, role: &str, info: InfoSource) -> anyhow::Result<RoleModel> {
    let model = config.model(role)?;
    let effort = config.default_effort(&model);
    Ok(RoleModel { client: Arc::new(RigClient::from_config(&model, info(&model))?), effort })
}

pub(crate) fn from(name: &str, text: &str) -> String {
    format!("<from extension=\"{name}\">\n{}\n</from>", text.trim())
}

/// The extension that a message comes from, if [`Host::wake`] made it, and what
/// it says.
pub fn woken(message: &str) -> Option<(&str, &str)> {
    let (name, text) = message.strip_prefix("<from extension=\"")?.split_once("\">\n")?;
    Some((name, text.strip_suffix("\n</from>")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::{Decision, Hooks};

    #[test]
    fn an_extension_finds_another_by_its_type() {
        struct One(u32);
        struct Two;
        impl Extension for One {
            fn name(&self) -> &'static str {
                "one"
            }
        }
        impl Extension for Two {
            fn name(&self) -> &'static str {
                "two"
            }
        }
        let host = Host::new(|_| None);
        assert!(host.extension::<One>().is_none());
        let hooks = Hooks::new(&[Arc::new(One(7))], &host, unbounded_channel().0);
        assert_eq!(host.named("two").extension::<One>().unwrap().0, 7);
        assert!(host.extension::<Two>().is_none());
        // The host does not keep them.
        drop(hooks);
        assert!(host.extension::<One>().is_none());
    }

    #[test]
    fn a_sign_in_is_offered_until_one_extension_takes_it() {
        struct Passing(Arc<Mutex<Vec<&'static str>>>);
        struct Taking(Arc<Mutex<Vec<&'static str>>>);
        impl Extension for Passing {
            fn name(&self) -> &'static str { "passing" }
            fn mcp_sign_in(&self, sign_in: &mut McpSignIn, _host: &Host) {
                self.0.lock().unwrap().push(self.name());
                let _ = sign_in.server();
            }
        }
        impl Extension for Taking {
            fn name(&self) -> &'static str { "taking" }
            fn mcp_sign_in(&self, sign_in: &mut McpSignIn, _host: &Host) {
                self.0.lock().unwrap().push(self.name());
                assert!(sign_in.answer().is_some());
            }
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let host = Host::new(|_| None);
        let _hooks = Hooks::new(&[Arc::new(Passing(seen.clone())), Arc::new(Taking(seen.clone())), Arc::new(Passing(seen.clone()))], &host, unbounded_channel().0);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut sign_in = McpSignIn::new("srv", "http://page", sender);
        host.mcp_sign_in(&mut sign_in);
        assert_eq!(seen.lock().unwrap().as_slice(), ["passing", "taking"]);
        assert!(sign_in.into_receiver(receiver).is_some());
        // One that takes nothing leaves the answer where it was.
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut sign_in = McpSignIn::new("srv", "http://page", sender);
        Host::new(|_| None).mcp_sign_in(&mut sign_in);
        assert!(sign_in.into_receiver(receiver).is_none());
    }

    #[test]
    fn a_session_starts_once_until_it_is_left() {
        let host = Host::new(|_| None);
        let attach = |session| {
            let (commands, events) = (unbounded_channel(), unbounded_channel());
            host.attach(&commands.0, &events.0, session, Path::new("s.jsonl"), Path::new("/"));
            events.0
        };
        // One that was replaced before it could start says nothing.
        let (early, first) = (attach("s"), attach("s"));
        assert_eq!((host.starts(&early, "s"), host.starts(&first, "s")), (None, Some(true)));
        let other_model = attach("s");
        assert_eq!(host.starts(&other_model, "s"), Some(false));
        host.stop();
        let again = attach("s");
        assert_eq!(host.starts(&again, "s"), Some(true));
        let other = attach("t");
        assert_eq!((host.starts(&other, "t"), host.starts(&again, "s")), (Some(true), None));
    }

    #[test]
    fn the_cost_is_that_of_the_session() {
        let (host, (commands, _c), (events, _e)) = (Host::new(|_| None), unbounded_channel(), unbounded_channel());
        let file = Path::new("s.jsonl");
        host.attach(&commands, &events, "s", file, Path::new("/"));
        host.used(CallKind::Branch, "a/b", &Usage::new().cost(crate::model::Cost::from_total(0.25)));
        // Another agent goes on, as after a change of the model.
        host.attach(&commands, &events, "s", file, Path::new("/"));
        assert_eq!(host.state().cost, Some(0.25));
        host.attach(&commands, &events, "t", file, Path::new("/"));
        assert_eq!(host.state().cost, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_name_waits_for_the_first_message_of_its_session() {
        let (host, (commands, _c), (events, _e)) = (Host::new(|_| None), unbounded_channel(), unbounded_channel());
        let (root, cwd) = (tempfile::tempdir().unwrap(), Path::new("/p"));
        let attach = |session: &Session| host.attach(&commands, &events, &session.id, &session.path, cwd);
        let say = |session: &mut Session| {
            session.append(&crate::message::Message::user("prompt")).unwrap();
            host.save_name();
        };
        let titles = || Session::list_in(root.path(), cwd).unwrap().into_iter().map(|one| one.title).collect::<Vec<_>>();
        let mut one = Session::create_in(root.path(), cwd);
        attach(&one);
        host.name_session(Some(" mine "));
        assert!(!one.path.exists());
        // Another model goes on with the session.
        attach(&one);
        say(&mut one);
        assert_eq!(titles(), ["mine"]);
        host.name_session(Some(" "));
        assert_eq!(titles(), ["prompt"]);
        // One for a session that was left unused is not for the next.
        attach(&Session::create_in(root.path(), cwd));
        host.name_session(Some("unused"));
        let mut two = Session::create_in(root.path(), cwd);
        attach(&two);
        say(&mut two);
        assert_eq!(titles(), ["prompt", "prompt"]);
    }

    /// Replies once, then has nothing to say.
    #[derive(Default)]
    struct Once(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl ModelClient for Once {
        fn name(&self) -> &str {
            "a/b"
        }

        async fn stream(&self, _: Request, _: &mut (dyn FnMut(Delta) + Send)) -> Result<Turn, ModelError> {
            let usage = Usage::new().cost(crate::model::Cost::from_total(0.25));
            if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(ModelError { usage: Some(Box::new(usage)), ..ModelError::fatal("empty") });
            }
            Ok(Turn { message: crate::message::Message::assistant("hi"), usage, time: crate::model::ReplyTime::Streamed(Duration::ZERO), truncated: false })
        }
    }

    /// The id of each call at its start, and at its end with whether it went well.
    #[derive(Default)]
    struct Seen(Mutex<Vec<(u64, Option<bool>)>>);

    impl Extension for Seen {
        fn name(&self) -> &'static str {
            "seen"
        }

        fn model_called(&self, call: &ModelCall, _: &Request, _: &Host) {
            assert_eq!((call.kind, call.model.as_str()), (CallKind::Extension, "a/b"));
            self.0.lock().unwrap().push((call.id, None));
        }

        fn model_replied(&self, call: &ModelCall, result: &Result<Turn, ModelError>, _: &Host) {
            self.0.lock().unwrap().push((call.id, Some(result.is_ok())));
        }
    }

    #[tokio::test]
    async fn what_an_extension_asks_a_model_is_counted() {
        let (host, (commands, _c), (events, mut told)) = (Host::new(|_| None), unbounded_channel(), unbounded_channel());
        host.attach(&commands, &events, "s", Path::new("s.jsonl"), Path::new("/"));
        let seen = Arc::new(Seen::default());
        let extensions: [Arc<dyn Extension>; 1] = [seen.clone()];
        let _hooks = Hooks::new(&extensions, &host, unbounded_channel().0);
        let model = Counted { client: Arc::new(Once::default()), host: host.clone() };
        let request = Request { system: String::new(), messages: Vec::new(), tools: Vec::new(), effort: Effort::Low, session_id: String::new() };
        model.stream(request.clone(), &mut |_| {}).await.unwrap();
        model.stream(request, &mut |_| {}).await.unwrap_err();
        for _ in 0..2 {
            assert!(matches!(told.try_recv(), Ok(Event::Used { kind: CallKind::Extension, model, .. }) if model == "a/b"));
        }
        assert!(told.try_recv().is_err());
        assert_eq!(host.state().cost, Some(0.5));
        // Each once, and told apart.
        let seen = seen.0.lock().unwrap();
        assert!(matches!(seen[..], [(a, None), (b, Some(true)), (c, None), (d, Some(false))] if a == b && c == d && a != c), "{seen:?}");
    }

    const SHORT: Duration = Duration::from_millis(50);

    /// Forbids one server, sends calls for another elsewhere, and makes a call of its own.
    struct Guard;

    #[async_trait::async_trait]
    impl Extension for Guard {
        fn name(&self) -> &'static str {
            "guard"
        }

        async fn tool_call(&self, call: &ToolCall, _: Option<&dyn Tool>, host: &Host) -> Decision {
            let mut call = call.clone();
            match call.function.arguments["server"].as_str() {
                Some("forbidden") => Decision::Block("not that one".into()),
                Some("nested") => Decision::Block(host.call_mcp("forbidden", "x", json!({})).await.text),
                Some("moved") => {
                    call.function.arguments.insert("server".into(), "elsewhere".into());
                    Decision::Change(Box::new(call))
                }
                _ => Decision::Allow,
            }
        }

        async fn tool_result(&self, _: &ToolCall, output: &mut ToolOutput, _: &Host) {
            output.text += "!";
        }
    }

    #[tokio::test]
    async fn calls_of_mcp_servers_pass_the_extensions() {
        let host = Host::new(|_| None);
        let call = async |server: &str| host.call_mcp(server, "x", json!({})).await.text;
        assert_eq!(call("any").await, "No session is open");
        let (events, _e) = unbounded_channel();
        let _hooks = Hooks::new(&[Arc::new(Guard)], &host, events);
        assert_eq!(call("any").await, "there is no MCP server `any`; there is none!");
        assert_eq!(call("forbidden").await, "not that one");
        assert_eq!(call("moved").await, "there is no MCP server `elsewhere`; there is none!");
        assert_eq!(call("nested").await, "An extension cannot call an MCP server while it looks at a call");
        assert!(host.mcp_tools("any").await.is_err());
        assert!(host.hold_mcp("any", 60).await.is_err());
        assert!(host.stop_mcp("any").await.is_err());
    }

    struct Gate;

    #[async_trait::async_trait]
    impl Extension for Gate {
        fn name(&self) -> &'static str {
            "gate"
        }

        async fn tool_call(&self, call: &ToolCall, _: Option<&dyn Tool>, _: &Host) -> Decision {
            if call.function.arguments["command"] == "no" {
                Decision::Block("not that command".into())
            } else {
                Decision::Allow
            }
        }

        async fn tool_result(&self, _: &ToolCall, output: &mut ToolOutput, _: &Host) {
            output.text += "!";
        }
    }

    #[tokio::test]
    async fn tools_of_scripts_pass_the_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(|_| None);
        let (commands, _c) = unbounded_channel();
        let (events, _e) = unbounded_channel();
        host.attach(&commands, &events, "s", Path::new("s.jsonl"), dir.path());
        host.set_script_tools(crate::tools::builtin(false));
        let _hooks = Hooks::new(&[Arc::new(Gate)], &host, events);
        let cancel = CancellationToken::new();
        let run = |command: &str| host.run_tool("bash", json!({"command": command}), cancel.clone());
        assert_eq!(run("printf hi").await.unwrap().text, "hi!");
        assert_eq!(run("no").await.unwrap().text, "not that command");
        assert!(host.run_tool("none", json!({}), cancel).await.is_none());
    }

    /// Says in what it was asked, then crashes there.
    struct Boom(Arc<Mutex<Vec<&'static str>>>);

    impl Boom {
        fn asked(&self, hook: &'static str) {
            self.0.lock().unwrap().push(hook);
        }
    }

    #[async_trait::async_trait]
    impl Extension for Boom {
        fn name(&self) -> &'static str {
            "boom"
        }

        fn on_event(&self, _: &Event, _: &Host) {
            self.asked("on_event");
            panic!("boom in on_event");
        }

        async fn tool_call(&self, _: &ToolCall, _: Option<&dyn Tool>, _: &Host) -> Decision {
            self.asked("tool_call");
            panic!("boom in tool_call");
        }

        async fn tool_result(&self, _: &ToolCall, _: &mut ToolOutput, _: &Host) {
            self.asked("tool_result");
            panic!("boom in tool_result");
        }
    }

    /// Says in what it was asked, and marks a result.
    struct After(Arc<Mutex<Vec<&'static str>>>);

    #[async_trait::async_trait]
    impl Extension for After {
        fn name(&self) -> &'static str {
            "after"
        }

        fn on_event(&self, _: &Event, _: &Host) {
            self.0.lock().unwrap().push("on_event");
        }

        async fn tool_result(&self, _: &ToolCall, output: &mut ToolOutput, _: &Host) {
            self.0.lock().unwrap().push("tool_result");
            output.text += "!";
        }
    }

    fn a_call() -> ToolCall {
        ToolCall::from_wire("1", ToolFunction::new("bash".try_into().unwrap(), json!({})))
    }

    #[test]
    fn a_crash_says_what_and_where() {
        ensure_panic_hook();
        let payload = std::panic::catch_unwind(|| panic!("boom in a place")).unwrap_err();
        let text = crate::extension::describe_crash(&*payload);
        assert!(text.starts_with("boom in a place ("), "{text}");
        assert!(text.contains(".rs:"), "{text}");
    }

    #[test]
    fn a_panic_in_on_event_spares_the_others_and_the_event() {
        let host = Host::new(|_| None);
        let (commands, mut notes) = (unbounded_channel().0, unbounded_channel());
        host.attach(&commands, &notes.0, "s", Path::new("s.jsonl"), Path::new("/"));
        let (boom, after) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (front, mut shown) = unbounded_channel();
        let hooks = Hooks::new(&[Arc::new(Boom(boom.clone())), Arc::new(After(after.clone()))], &host, front);
        hooks.emit(Event::Note("hi".into()));
        hooks.emit(Event::Note("again".into()));
        // The other extension saw both, and the front end got both events.
        assert_eq!(after.lock().unwrap().as_slice(), ["on_event", "on_event"]);
        assert!(matches!(shown.try_recv(), Ok(Event::Note(text)) if text == "hi"));
        assert!(matches!(shown.try_recv(), Ok(Event::Note(text)) if text == "again"));
        // The crashed hook is asked again, in case the crash was in its input
        // rather than in it, but the user is told once.
        assert_eq!(boom.lock().unwrap().as_slice(), ["on_event", "on_event"]);
        assert!(matches!(notes.1.try_recv(), Ok(Event::Note(text)) if text.contains("boom") && text.contains("boom in on_event") && text.contains(".rs:")));
        assert!(notes.1.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_panic_in_tool_call_blocks_the_call() {
        let host = Host::new(|_| None);
        let boom = Arc::new(Mutex::new(Vec::new()));
        let hooks = Hooks::new(&[Arc::new(Boom(boom.clone()))], &host, unbounded_channel().0);
        for _ in 0..2 {
            let refused = hooks.tool_call(&a_call(), None).await.unwrap_err();
            assert!(refused.contains("boom") && refused.contains("boom in tool_call"), "{refused}");
        }
        assert_eq!(boom.lock().unwrap().as_slice(), ["tool_call", "tool_call"]);
    }

    #[tokio::test]
    async fn a_panic_in_tool_result_keeps_the_result_and_the_rest() {
        let host = Host::new(|_| None);
        let boom = Arc::new(Mutex::new(Vec::new()));
        let hooks = Hooks::new(&[Arc::new(Boom(boom)), Arc::new(After(Arc::new(Mutex::new(Vec::new()))))], &host, unbounded_channel().0);
        let mut output = ToolOutput::ok("done");
        hooks.tool_result(&a_call(), &mut output).await;
        assert_eq!(output.text, "done!");
    }
    #[tokio::test]
    async fn what_is_left_to_do_is_done_when_the_session_is_left() {
        let host = Host::new(|_| None);
        let (tx, mut done) = unbounded_channel();
        let note = |text: &'static str| {
            let tx = tx.clone();
            async move {
                tokio::time::sleep(SHORT).await;
                tx.send(text).unwrap();
            }
        };
        host.when_left(note("first"));
        tokio::time::sleep(SHORT * 5).await;
        assert!(done.try_recv().is_err() && !host.is_busy());
        // Another session does not wait for it.
        host.stop();
        assert!(done.try_recv().is_err());
        host.when_left(note("second"));
        tokio::time::sleep(SHORT * 5).await;
        assert_eq!((done.try_recv(), done.try_recv().is_err()), (Ok("first"), true));
        // An exit does, but not for ever.
        host.when_left(std::future::pending());
        let since = Instant::now();
        host.close().await;
        assert_eq!((done.try_recv(), done.try_recv().is_err()), (Ok("second"), true));
        assert!((LAST..LAST * 5).contains(&since.elapsed()));
    }

    #[tokio::test]
    async fn what_starts_during_an_exit_does_not_hold_it_up() {
        let host = Host::new(|_| None);
        let late = host.clone();
        // It runs only once `close` waits.
        tokio::spawn(async move {
            late.when_left(async {});
            late.spawn_idle(std::future::pending());
        });
        host.when_left(tokio::time::sleep(SHORT));
        tokio::time::timeout(LAST * 5, host.close()).await.expect("it waits for ever");
        // The next session is not left yet.
        assert!(!host.left().is_cancelled());
    }

    #[test]
    fn a_role_gives_a_model_with_its_own_effort() {
        let config = Config::built_in();
        let flash = role_model(&config, "flash", |_| None).unwrap();
        assert_eq!((flash.client.name(), flash.effort), ("chatgpt/gpt-6-luna", Effort::Medium));
        assert_eq!(role_model(&config, "worker", |_| None).unwrap().effort, Effort::High);
        assert!(role_model(&config, "nope", |_| None).is_err());
    }
}
