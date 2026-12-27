use std::any::Any;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use rmcp::model::Tool as McpTool;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, WeakUnboundedSender, unbounded_channel};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::agent::{CallKind, Command, Event};
use crate::config::{Config, ModelConfig};
use crate::decision::DecisionModel;
use crate::dialog::{Choices, Dialog, Input, Step};
use crate::extension::{Extension, LOOKING, Loaded};
use crate::mcp::Servers;
use crate::message::{ToolCall, ToolFunction};
use crate::model::{Delta, Effort, ModelClient, ModelError, Request, Turn, Usage};
use crate::provider::{ModelInfo, RigClient};
use crate::session::Session;
use crate::tools::lua::label;
use crate::tools::{Env, Live, Mcp, Printed, Tool, ToolCtx, ToolOutput, mcp};
use crate::view::{Line, Panel, Place, View};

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
    info: InfoSource,
    mcp: Arc<Servers>,
    jobs: Mutex<Jobs>,
    /// Not to be locked before `jobs`.
    calls: Mutex<Vec<Arc<Running>>>,
    /// A command or an agent was started in a tmux pane.
    opened: Notify,
    /// Agents that this one started may have something to do.
    agents: Notify,
    dialogs: Mutex<Dialogs>,
    /// Only one is open at a time.
    dialog_turn: Arc<tokio::sync::Mutex<()>>,
    /// How many are open or wait for that.
    asking: watch::Sender<usize>,
}

#[derive(Default)]
struct Dialogs {
    last: u64,
    open: Option<(u64, UnboundedSender<Input>)>,
}

/// The calls that go on in the background.
#[derive(Default)]
struct Jobs {
    /// The number of the last one.
    last: u32,
    running: Vec<Job>,
}

struct Job {
    number: u32,
    about: String,
    since: Instant,
    stop: CancellationToken,
    waits: Waits,
    /// The session it is of.
    left: CancellationToken,
    /// A restart would lose it.
    _busy: TaskTrackerToken,
}

/// What a call waits for outside this terminal, from [`Host::waiting`].
#[derive(Clone, Default)]
pub(crate) struct Waits(Arc<Mutex<Vec<Arc<str>>>>);

tokio::task_local! {
    /// Those of the call that this task runs.
    static WAITS: Waits;
}

impl Waits {
    /// Run a call, whose waits are these.
    pub(crate) async fn during<T>(self, call: impl Future<Output = T>) -> T {
        WAITS.scope(self, call).await
    }

    fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// `None` when it waits for nothing. A script can wait for several things.
    pub(crate) fn about(&self) -> Option<String> {
        let waits = self.0.lock().unwrap();
        (!waits.is_empty()).then(|| waits.join(" and "))
    }
}

/// From [`Host::waiting`]. Dropping it says that the wait is over.
#[must_use = "the wait is over once this is dropped"]
pub struct Waiting(Option<(Waits, Arc<str>)>);

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some((waits, about)) = &self.0 {
            waits.0.lock().unwrap().retain(|other| !Arc::ptr_eq(other, about));
        }
    }
}

/// A call that runs, from [`Host::calls`].
#[derive(Clone, Debug)]
pub struct RunningCall {
    /// As in [`Event::ToolStart`]. For a call in a script, `<id of the script>/<number>`.
    pub id: String,
    pub tool: String,
    /// The tool and its first argument, as in the list of jobs.
    pub about: String,
    /// Before any extension looked at it.
    pub since: Instant,
    /// Its number for [`Host::stop_job`] once it is a job, or the script that it is in.
    pub job: Option<u32>,
    /// `None` for a tool that does not say, such as a script itself, and before it runs.
    pub output: Option<Printed>,
}

struct Running {
    id: String,
    tool: String,
    about: String,
    since: Instant,
    /// Those of the model's call that this is, or is in.
    of: Option<Waits>,
    printed: Live,
}

impl Running {
    fn is_of(&self, job: &Job) -> bool {
        self.of.as_ref().is_some_and(|of| of.is(&job.waits))
    }
}

/// A call runs until this is dropped.
pub(crate) struct Runs {
    host: Host,
    call: Arc<Running>,
    pub printed: Live,
}

impl Drop for Runs {
    fn drop(&mut self) {
        self.host.shared.calls.lock().unwrap().retain(|call| !Arc::ptr_eq(call, &self.call));
    }
}

/// How long [`Host::when_left`] may take.
const LAST: Duration = Duration::from_secs(1);

/// Who a message about a job is from, as [`woken`] tells.
pub const JOBS: &str = "jobs";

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
    state: State,
    /// The model wants older messages summed up.
    compact: bool,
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

    fn cache_lifetime(&self) -> Option<Duration> {
        self.client.cache_lifetime()
    }

    async fn stream(&self, request: Request, on_delta: &mut (dyn FnMut(Delta) + Send)) -> Result<Turn, ModelError> {
        let result = self.client.stream(request, on_delta).await;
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
        Self { name: "", shared: Arc::new(Shared { link: Mutex::default(), tasks: TaskTracker::new(), idle: TaskTracker::new(), info, mcp, jobs: Mutex::default(), calls: Mutex::default(), opened: Notify::new(), agents: Notify::new(), dialogs: Mutex::default(), dialog_turn: Arc::default(), asking: watch::Sender::new(0) }) }
    }

    /// Of the extension that has this.
    pub(super) fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn named(&self, name: &'static str) -> Self {
        Self { name, shared: Arc::clone(&self.shared) }
    }

    pub(crate) fn attach(&self, commands: &UnboundedSender<Command>, events: &UnboundedSender<Event>, session_id: &str, file: &Path) {
        let mut link = self.shared.link.lock().unwrap();
        link.agent = Some((commands.downgrade(), events.downgrade()));
        // Another agent goes on with the same session after a change of the model or branch.
        let cost = link.state.cost.filter(|_| link.session.as_ref().is_some_and(|(id, _)| id == session_id));
        link.session = Some((session_id.into(), file.into()));
        (link.state, link.compact) = (State { cost, ..State::default() }, false);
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

    /// These see what [`Host::count`] tells.
    pub(super) fn watched_by(&self, extensions: Weak<Loaded>) {
        self.shared.link.lock().unwrap().extensions = Some(extensions);
    }

    /// Another extension, to use what it offers. `None` when it is off or has no use
    /// here.
    pub fn extension<T: Extension>(&self) -> Option<Arc<T>> {
        let all = self.shared.link.lock().unwrap().extensions.as_ref().and_then(Weak::upgrade)?;
        all.iter().find_map(|(one, _)| {
            let one: Arc<dyn Any + Send + Sync> = Arc::clone(one) as _;
            one.downcast().ok()
        })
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
        let extensions = {
            let mut link = self.shared.link.lock().unwrap();
            if let Some(cost) = &usage.cost {
                *link.state.cost.get_or_insert_default() += cost.total;
            }
            link.extensions.as_ref().and_then(Weak::upgrade)
        };
        let event = Event::Used { kind, model: model.into(), usage: *usage };
        for (extension, host) in extensions.iter().flat_map(|all| all.iter()) {
            extension.on_event(&event, host);
        }
        self.emit(event);
    }

    pub(crate) fn ask_to_compact(&self, compact: bool) {
        self.shared.link.lock().unwrap().compact = compact;
    }

    /// Whether the model asked for that since the last time.
    pub(crate) fn take_compact(&self) -> bool {
        std::mem::take(&mut self.shared.link.lock().unwrap().compact)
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

    /// Stop what extensions do in the background, as the session is left.
    pub fn stop(&self) {
        let mut link = self.shared.link.lock().unwrap();
        link.env.clear();
        std::mem::take(&mut link.cancel).cancel();
    }

    /// The same, and wait until it has ended, with what [`Self::when_left`] has to do.
    pub async fn close(&self) {
        // The next session comes only after the wait: what an agent that is still
        // there starts meanwhile would otherwise belong to it, and never end.
        self.left().cancel();
        for tasks in [&self.shared.tasks, &self.shared.idle] {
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

    /// The same for what mostly waits, and goes on after a restart: it does not
    /// make this busy.
    pub fn spawn_idle(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.shared.idle.spawn(until(self.left(), work));
    }

    /// Do `work` once the session that is open now is left, such as to write down what
    /// is not saved yet. It has a second, which an exit or a reload waits for; another
    /// session opens meanwhile, so take along what `work` needs of this one. Call this
    /// once for a session: `session_start` also comes for another model.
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

    /// A call goes on in the background from now on. Gives its number.
    pub(crate) fn add_job(&self, about: String, since: Instant, stop: CancellationToken, waits: Waits) -> u32 {
        let (left, busy) = (self.left(), self.busy());
        let number = {
            let mut jobs = self.shared.jobs.lock().unwrap();
            jobs.last += 1;
            let number = jobs.last;
            jobs.running.push(Job { number, about, since, stop, waits, left, _busy: busy });
            number
        };
        self.show_jobs();
        number
    }

    /// It ended before it was one.
    pub(crate) fn drop_job(&self, number: u32) {
        self.shared.jobs.lock().unwrap().running.retain(|job| job.number != number);
        self.show_jobs();
    }

    /// Tell the agent there is now, which may be another one than made the call.
    pub(crate) fn end_job(&self, number: u32, output: ToolOutput) {
        let job = {
            let mut jobs = self.shared.jobs.lock().unwrap();
            let Some(at) = jobs.running.iter().position(|job| job.number == number) else { return };
            jobs.running.remove(at)
        };
        self.show_jobs();
        if job.left.is_cancelled() {
            return;
        }
        let how = if output.is_error { "failed" } else { "ended" };
        let text = format!("Job {number} ({}) {how} after {}. Its result:\n\n{}", job.about, lasted(job.since.elapsed()), output.text);
        self.command(Command::JobEnded { text: from(JOBS, &text), images: output.images });
    }

    /// `call` runs from now on.
    pub(crate) fn runs(&self, call: &ToolCall) -> Runs {
        let tool = call.function.name.to_string();
        let printed = Live::default();
        let call = Arc::new(Running {
            id: call.id.to_string(),
            about: label(&(tool.clone(), call.function.arguments_value())),
            tool,
            since: Instant::now(),
            of: WAITS.try_with(Clone::clone).ok(),
            printed: printed.clone(),
        });
        self.shared.calls.lock().unwrap().push(Arc::clone(&call));
        Runs { host: self.clone(), call, printed }
    }

    /// The calls that run now, with jobs and the calls in scripts, and what they
    /// printed so far. To watch one, look again from time to time.
    pub fn calls(&self) -> Vec<RunningCall> {
        let jobs = self.shared.jobs.lock().unwrap();
        let calls = self.shared.calls.lock().unwrap();
        calls.iter().map(|call| RunningCall {
            id: call.id.clone(),
            tool: call.tool.clone(),
            about: call.about.clone(),
            since: call.since,
            job: jobs.running.iter().find(|job| call.is_of(job)).map(|job| job.number),
            output: call.printed.read(),
        }).collect()
    }

    /// What still runs in the background, and the last line that each printed.
    pub fn list_jobs(&self) -> String {
        let jobs = self.shared.jobs.lock().unwrap();
        if jobs.running.is_empty() {
            return "No jobs are running.".into();
        }
        let line = |job: &Job| {
            let waits = job.waits.about().map(|about| format!(", waits for {about}")).unwrap_or_default();
            let calls = self.shared.calls.lock().unwrap();
            // A script can run several commands at once.
            let printed = calls.iter().filter(|call| call.is_of(job)).filter_map(|call| call.printed.read()).max_by_key(|printed| printed.last);
            let printed = printed.map(|printed| format!("\n  {}", last_line(&printed))).unwrap_or_default();
            format!("Job {} ({}) for {}{waits}{printed}", job.number, job.about, lasted(job.since.elapsed()))
        };
        jobs.running.iter().map(line).collect::<Vec<_>>().join("\n")
    }

    pub fn has_jobs(&self) -> bool {
        !self.shared.jobs.lock().unwrap().running.is_empty()
    }

    /// `false` if there is none with this number. The agent is told once it stopped.
    pub fn stop_job(&self, number: u32) -> bool {
        let jobs = self.shared.jobs.lock().unwrap();
        let job = jobs.running.iter().find(|job| job.number == number);
        job.inspect(|job| job.stop.cancel()).is_some()
    }

    fn show_jobs(&self) {
        let text = match self.shared.jobs.lock().unwrap().running.len() {
            0 => None,
            1 => Some("1 job".into()),
            count => Some(format!("{count} jobs").into()),
        };
        self.emit(Event::Status { extension: JOBS, text });
    }

    fn command(&self, command: Command) {
        let commands = self.shared.link.lock().unwrap().agent.as_ref().and_then(|(commands, _)| commands.upgrade());
        if let Some(commands) = commands {
            let _ = commands.send(command);
        }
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
        self.command(Command::JobEnded { text: from(self.name, text), images: Vec::new() });
    }

    pub(crate) fn opened(&self) -> &Notify {
        &self.shared.opened
    }

    pub(crate) fn agents_may_work(&self) -> &Notify {
        &self.shared.agents
    }

    /// Look which agents work, to show them.
    pub(crate) fn look_for_agents(&self) {
        self.shared.agents.notify_one();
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

    /// Say that the current call waits for something outside this terminal, such as
    /// "approval in #ops", until the result is dropped. It becomes a job like any
    /// other, but the model and the list of jobs are told what it waits for. Call this
    /// where the call runs, as in [`Extension::tool_call`] or a tool: in a task of your
    /// own, there is no current call, and it does nothing.
    pub fn waiting(&self, about: impl Into<String>) -> Waiting {
        let about: Arc<str> = about.into().into();
        Waiting(WAITS.try_with(|waits| {
            waits.0.lock().unwrap().push(Arc::clone(&about));
            (waits.clone(), about)
        }).ok())
    }

    /// Open a dialog in place of the prompt, once no other is open. `None` when there
    /// is nobody to ask, as in `odle "..."`: then do what is safe. A call does not
    /// go on in the background while the user is asked. Do not open a second one
    /// while you hold the first: it would wait for that.
    pub async fn dialog(&self) -> Option<Dialog> {
        Dialog::open(self).await
    }

    /// Ask for one of `choices`, below `about`. `None` when the user closes this, or
    /// there is nobody to ask. For more than this, use [`Self::dialog`].
    pub async fn ask(&self, about: impl Into<View>, mut choices: Choices) -> Option<usize> {
        let about = about.into();
        let mut dialog = self.dialog().await?;
        loop {
            dialog.show(about.clone().and(choices.view()));
            match dialog.next().await {
                Input::Key(press) if press.key == crate::dialog::Key::Esc => return None,
                Input::Key(press) => if let Some(chosen) = choices.key(press) {
                    return Some(chosen);
                },
                Input::Closed => return None,
                Input::Paste(_) | Input::Resize(_) => {}
            }
        }
    }

    pub(crate) fn asking(&self) -> watch::Sender<usize> {
        self.shared.asking.clone()
    }

    pub(crate) fn dialog_turn(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.shared.dialog_turn)
    }

    pub(crate) fn open_dialog(&self) -> (u64, UnboundedReceiver<Input>) {
        let (tx, inputs) = unbounded_channel();
        let id = {
            let mut dialogs = self.shared.dialogs.lock().unwrap();
            dialogs.last += 1;
            dialogs.open = Some((dialogs.last, tx));
            dialogs.last
        };
        self.step(id, Step::Open);
        (id, inputs)
    }

    pub(crate) fn close_dialog(&self, id: u64) {
        self.shared.dialogs.lock().unwrap().open.take_if(|(open, _)| *open == id);
        self.step(id, Step::Close);
    }

    pub(crate) fn step(&self, id: u64, step: Step) {
        self.emit(Event::Dialog { id, step });
    }

    /// What the user did in a dialog, unless it is closed by now.
    pub(crate) fn dialog_input(&self, id: u64, input: Input) {
        if let Some((_, inputs)) = self.shared.dialogs.lock().unwrap().open.as_ref().filter(|(open, _)| *open == id) {
            let _ = inputs.send(input);
        }
    }

    /// Tell the user something, but not the model.
    pub fn note(&self, text: impl Into<String>) {
        self.emit(Event::Note(text.into()));
    }

    fn emit(&self, event: Event) {
        let events = self.shared.link.lock().unwrap().agent.as_ref().and_then(|(_, events)| events.upgrade());
        if let Some(events) = events {
            let _ = events.send(event);
        }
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
            let changed = match super::tool_call(&extensions, &call).await {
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
    pub fn decision_model(&self) -> anyhow::Result<Option<DecisionModel>> {
        Config::load()?.decision_model()?.map(|model| DecisionModel::new(model, self.clone())).transpose()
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

/// What a call printed last, and when.
fn last_line(printed: &Printed) -> String {
    // A progress bar goes back to the start of its line.
    let line = printed.tail.split(['\n', '\r']).map(str::trim).rfind(|line| !line.is_empty());
    match line {
        Some(line) => format!("printed {} ago: {}", lasted(printed.last.elapsed()), line.chars().take(200).collect::<String>()),
        None => "printed nothing so far".into(),
    }
}

fn lasted(time: Duration) -> String {
    match time.as_secs() {
        seconds @ ..120 => format!("{seconds} s"),
        seconds @ ..7200 => format!("{} min", seconds / 60),
        seconds => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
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
    fn the_cost_is_that_of_the_session() {
        let (host, (commands, _c), (events, _e)) = (Host::new(|_| None), unbounded_channel(), unbounded_channel());
        let file = Path::new("s.jsonl");
        host.attach(&commands, &events, "s", file);
        host.used(CallKind::Branch, "a/b", &Usage::new().cost(crate::model::Cost::from_total(0.25)));
        // Another agent goes on, as after a change of the model.
        host.attach(&commands, &events, "s", file);
        assert_eq!(host.state().cost, Some(0.25));
        host.attach(&commands, &events, "t", file);
        assert_eq!(host.state().cost, None);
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
            Ok(Turn { message: crate::message::Message::assistant("hi"), usage, time: Duration::ZERO, truncated: false })
        }
    }

    #[tokio::test]
    async fn what_an_extension_asks_a_model_is_counted() {
        let (host, (commands, _c), (events, mut told)) = (Host::new(|_| None), unbounded_channel(), unbounded_channel());
        host.attach(&commands, &events, "s", Path::new("s.jsonl"));
        let model = Counted { client: Arc::new(Once::default()), host: host.clone() };
        let request = Request { system: String::new(), messages: Vec::new(), tools: Vec::new(), effort: Effort::Low, session_id: String::new() };
        model.stream(request.clone(), &mut |_| {}).await.unwrap();
        model.stream(request, &mut |_| {}).await.unwrap_err();
        for _ in 0..2 {
            assert!(matches!(told.try_recv(), Ok(Event::Used { kind: CallKind::Extension, model, .. }) if model == "a/b"));
        }
        assert!(told.try_recv().is_err());
        assert_eq!(host.state().cost, Some(0.5));
    }

    const SHORT: Duration = Duration::from_millis(50);

    /// Forbids one server, sends calls for another elsewhere, and makes a call of its own.
    struct Guard;

    #[async_trait::async_trait]
    impl Extension for Guard {
        fn name(&self) -> &'static str {
            "guard"
        }

        async fn tool_call(&self, call: &ToolCall, host: &Host) -> Decision {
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

        async fn tool_result(&self, _: &ToolCall, output: &mut ToolOutput) {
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
