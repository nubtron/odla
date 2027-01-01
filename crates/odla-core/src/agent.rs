//! The agent loop: prompt, model reply, tool calls, until the model is done.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use futures::future::{BoxFuture, FutureExt, join_all};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cache::CacheMiss;
use crate::compaction::{self, Job, Judge, KEEP, Log, PATIENT, Pending, Saved, Told, TooSlow, WORTH_IT, cut_point, estimate, since};
use crate::decision::DecisionModel;
use crate::dialog::{Input, Step, WaitReason};
use crate::duration;
use crate::extension::{self, Call, CommandSpec, Extension, Hooks, Host, Loaded, Running, Settling, ShownReply, State};
use crate::images;
use crate::message::{Message, ToolCall, ToolFunction, ToolResultContent, UserContent};
use crate::model::{Delta, Effort, ModelClient, ModelError, ReplyTime, Request, Turn, Usage, compaction_limit};
use crate::session::{Session, TreeNode, Used, ran_message};
use crate::skills;
use crate::view::{Line, Panel, View};
use crate::tools::ui::{self, Screen};
use crate::tools::{self, Bash, Tool, ToolCtx, ToolMode, ToolOutput, ToolSpec, lua};

/// How much longer a call gets once something came in. Most end within that, and
/// need not become jobs.
const GRACE: Duration = Duration::from_secs(1);

/// From this identical call in a row on, the model is told that it repeats itself.
const REPEATED: u32 = 3;
/// After how many replies in a row with a single quick call the model is asked to do more at once.
const SINGLE: u32 = 3;
/// This one is not run, and ends the turn.
const STUCK: u32 = 20;
/// A call that takes so long is taken to wait for something, and does not count.
const WAITS: Duration = Duration::from_secs(10);

/// What the model does over and over in a turn, and is told about.
#[derive(Default)]
struct Habits {
    /// The calls of the last reply, by name and arguments.
    last: Vec<(String, String)>,
    /// How often they came in a row.
    times: u32,
    /// How many replies in a row made only one quick call.
    single: u32,
}

impl Habits {
    /// With a new prompt, the same call may make sense again.
    fn prompted(&mut self) {
        self.times = 0;
    }

    /// Count the calls of a reply. Whether they came too often to run them again.
    fn stuck(&mut self, calls: &[ToolCall]) -> bool {
        let same = calls.iter().map(|call| (call.function.name.to_string(), call.function.arguments_json().to_string())).collect();
        self.times = if self.last == same { self.times + 1 } else { 1 };
        self.last = same;
        self.times >= STUCK
    }

    /// What to tell the model after its calls, which took so long and `made` these of their own.
    fn ran(&mut self, calls: &[ToolCall], made: &[String], took: Duration) -> String {
        let mut note = String::new();
        if took >= WAITS {
            self.times -= 1;
        } else if self.times >= REPEATED {
            note += &format!("\n[You made this same call {} times in a row. Do something else, or say what \
                is in the way. If you wait for something, wait longer in one call.]", self.times);
        }
        let looked = matches!(made, [one] if !one.starts_with("write ") && !one.starts_with("edit "));
        let is_single = matches!(calls, [call] if lua::is_single(&call.function.arguments));
        self.single = if looked && is_single && took < WAITS { self.single + 1 } else { 0 };
        if self.single > 0 && self.single.is_multiple_of(SINGLE) {
            note += &format!("\n[Your last {} replies made one call each, and every reply takes time. If you \
                can tell what else you will need, do it all in the next call, each thing in a script of its own.]", self.single);
        }
        note
    }
}

/// The result of a call when odla was killed or crashed during it.
const CUT_OFF: &str = "[Odla ended while this ran, so its result is lost. It may have done all, a part or none of its \
work. Check how things stand before you do it again.]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Start working on this, or add it to the work in progress. When it starts
    /// with `/` and the name of a skill, the model also gets the skill's text.
    Prompt(String),
    /// Start a separate turn once the current work is done.
    Queue(String),
    /// Give back steering prompts that have not been taken up yet.
    CancelSteering,
    /// Like `Prompt`, but from an extension; see [`Host::wake`].
    Wake(String),
    /// Like `Queue`, but from an extension; see [`Host::queue`].
    WakeLater(String),
    /// A call that went on in the background has this result, in the same form.
    JobEnded { text: String, images: Vec<String>, calls: Vec<String> },
    /// Run an extension's command, one of [`Agent::commands`], at once.
    Run { name: String, arguments: String },
    /// Run a command for the user, at once, also during other work. With `tell`,
    /// the model sees it and its output from the next request on. One runs at a
    /// time, for as long as it takes.
    Shell { command: String, tell: bool },
    /// Stop that command. `Abort` leaves it alone.
    StopShell,
    /// What the user did in the dialog `id`.
    Dialog { id: u64, input: Input },
    /// Put aside a dialog that is [`Step::Parkable`], or bring it back.
    ParkDialog { id: u64, parked: bool },
    /// A front-end prompt waiting for the user, or `None` when it is closed.
    UserWait(Option<WaitReason>),
    /// Set the thinking level for new model requests.
    SetEffort(Effort),
    /// Sum up the conversation to free context. Once the work in progress is
    /// done, if it is still going.
    Compact,
    /// Reply again to what is already there, without a new prompt: what a failed
    /// or stopped turn still waits for. Once the work in progress is done, if
    /// it is still going.
    Retry,
    /// Sum up what the conversation has and `TreeNode` has not, to go there with
    /// [`Event::Left`]. Once the work in progress is done, if it is still going.
    Leave(TreeNode),
    /// Stop the work in progress and drop prompts still waiting. What runs in the
    /// background goes on.
    Abort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Steering,
    FollowUp,
    /// From an extension or a job, with a mark that [`crate::extension::woken`] reads.
    Wake,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// The agent took up this prompt; it is now part of the conversation.
    Prompt { kind: PromptKind, text: String },
    /// Pending prompts removed without sending them to the model.
    PromptsCancelled(Vec<(PromptKind, String)>),
    Delta(Delta),
    /// A model reply is complete and saved, with its entry id and output timing.
    Reply { id: Uuid, message: Arc<Message>, usage: Usage, time: ReplyTime, miss: Option<CacheMiss> },
    /// A model was called, for the conversation or anything else. All that is spent
    /// is told here, once; what the provider does not report is missing in `usage`.
    Used { kind: CallKind, model: String, usage: Usage },
    ToolStart(ToolCall),
    /// The model goes on without waiting for this call, and got `output` for now.
    /// `ToolEnd` comes once the call ends.
    BecameJob { call: ToolCall, job: u32, output: ToolOutput },
    ToolEnd { call: ToolCall, output: ToolOutput },
    /// The command of [`Command::Shell`] ended.
    ShellEnd { command: String, tell: bool, output: ToolOutput },
    /// The call failed and is sent again after `wait`; forget the reply's deltas so far.
    Retry { attempt: u32, wait: Duration, error: String },
    Warning(String),
    /// From an extension, for the user.
    Note(String),
    /// Another odla installed this binary. Restart into it when nothing is lost
    /// by that; see [`Host::is_busy`].
    Restart(PathBuf),
    /// An extension wants another model; see [`Host::set_model`]. Go on with the session
    /// in an agent that has it once there is no work, then tell `done` how that went.
    /// Dropping `done` says that it does not happen.
    SetModel { name: String, done: mpsc::UnboundedSender<anyhow::Result<()>> },
    /// What to show of an extension from now on; one text for each.
    Status { extension: &'static str, text: Option<Line> },
    /// The title that an extension wants for the window, or `None` for the one before.
    Title { extension: &'static str, title: Option<String> },
    /// Show this near the prompt from now on, instead of what the extension had there
    /// under the same key. `None` takes it away.
    Panel { extension: &'static str, key: String, panel: Option<Panel> },
    /// An extension asks the user something. One dialog is in front at a time. All
    /// extensions see this, so that one can tell others that the user is needed.
    Dialog { id: u64, step: Step },
    /// The work waits for older messages to be summed up.
    Compacting,
    /// They are, taking the context from about `before` to `after` tokens.
    Compacted { before: u64, after: u64, why: Why },
    /// The work of [`Command::Leave`] is done, and this agent does no more: go on in
    /// another. There is no summary if nothing is left behind. `waiting` came for
    /// this agent meanwhile, each for a [`Command::Wake`].
    Left { summary: Option<String>, waiting: Vec<String> },
    /// The model asked, with the `exit` extension's tool, for the front end to
    /// exit once this turn's calls have their results. The work is done.
    Exit,
    /// Nothing left to do until the next prompt.
    Idle(Outcome),
}

/// What a model was called for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    /// The next message of the conversation.
    Reply,
    /// A summary of older messages, also one that is not used in the end.
    Compaction,
    /// A summary of a branch that is left.
    Branch,
    /// The tool `ask`.
    Ask,
    /// What an extension wanted, with a model from [`Host::model`].
    Extension,
    /// A question to a decision model.
    Decision,
}

/// Why older messages were replaced with a summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The context is.
    Full,
    /// With [`Command::Compact`].
    Asked,
    /// The model asked for it.
    Model,
    /// By the provider, which would have to read them all again.
    Forgotten,
    /// The prompt starts one.
    NewTask,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Aborted,
    Failed(String),
}

#[derive(Clone)]
pub struct CompactionModel {
    pub client: Arc<dyn ModelClient>,
    pub effort: Effort,
}

pub struct Config {
    pub model: Arc<dyn ModelClient>,
    /// Kept in the session, to go on with the same model later.
    pub model_name: String,
    pub compaction_model: Option<CompactionModel>,
    /// For judgments about parts of the conversation, if the user set one.
    pub decisions: Option<Arc<DecisionModel>>,
    pub compact_at_checkpoints: bool,
    /// How long after a reply to write a summary for later, whatever the provider remembers.
    pub summarize_after: Option<Duration>,
    /// Where to note what was summed up and why.
    pub compaction_log: Option<PathBuf>,
    pub tools: Vec<Arc<dyn Tool>>,
    pub tool_mode: ToolMode,
    /// Tools not to offer, also of extensions; see [`tools::without`].
    pub exclude_tools: Vec<String>,
    pub extensions: Vec<Arc<dyn Extension>>,
    pub host: Host,
    pub effort: Effort,
    pub cwd: PathBuf,
    /// The session whose provider's cache this one uses, if not its own.
    pub cache_of: Option<String>,
    /// How long the model waits for a call, which then goes on in the background.
    /// `None` is until it ends, for when nobody would be there to get the result.
    pub patience: Option<Duration>,
    /// Whether the skills of the project in `cwd` can be used.
    pub trusted: bool,
    pub system: String,
}

/// A running agent. Dropping it stops the work in progress.
pub struct Agent {
    commands: mpsc::UnboundedSender<Command>,
    events: mpsc::UnboundedReceiver<Event>,
    extra: Vec<CommandSpec>,
    /// By name, to show their calls.
    tools: BTreeMap<String, Arc<dyn Tool>>,
    /// Without the rest of [`Hooks`]: its sender would keep `events` open.
    extensions: Arc<Loaded>,
}

impl Agent {
    /// `history` is what [`Session::open`] returned, or empty.
    pub fn spawn(config: Config, session: Session, history: Vec<Message>) -> Self {
        Self::spawn_inner(config, session, history, None::<fn(&Self, &Session, &[Arc<Message>])>)
    }

    /// Like [`Self::spawn`], with a callback to render the selected history. The
    /// session is attached and extensions have started, but the worker has not run.
    /// The history is in the same order as [`Session::ids`].
    pub fn spawn_replaying(
        config: Config, session: Session, history: Vec<Message>,
        replay: impl FnOnce(&Self, &Session, &[Arc<Message>]),
    ) -> Self {
        Self::spawn_inner(config, session, history, Some(replay))
    }

    fn spawn_inner(
        config: Config, session: Session, history: Vec<Message>,
        replay: Option<impl FnOnce(&Self, &Session, &[Arc<Message>])>,
    ) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (event_tx, events) = mpsc::unbounded_channel();
        let mut tools = config.tools.clone();
        config.host.attach(&commands, &event_tx, &session.id, &session.path, &config.cwd);
        config.host.spent_before(session.cost);
        let hooks = Hooks::new(&config.extensions, &config.host, event_tx);
        let extra = hooks.commands();
        let extensions = Arc::clone(&hooks.all);
        tools.extend(hooks.tools());
        let mode = tools::without(&config.exclude_tools, &mut tools, config.tool_mode);
        config.host.set_script_tools(tools.clone());
        let names: Vec<ToolSpec> = tools.iter().map(|tool| tool.spec()).collect();
        let shown = names.iter().map(|spec| spec.name.clone()).zip(tools.iter().cloned()).collect();
        let agent = Self { commands, events, extra, tools: shown, extensions };
        let worker = Worker {
            specs: match mode {
                ToolMode::Separate => names.clone(),
                ToolMode::Lua => vec![lua::spec(&names)],
            },
            caller: Arc::new(Caller {
                lua: lua::Runtime::after(&history),
                names: names.into_iter().map(|spec| spec.name).collect(),
                tools,
                mode,
                cwd: config.cwd.clone(),
                hooks: hooks.clone(),
            }),
            news: Arc::default(),
            inbox: Arc::new(Mutex::new(Inbox { prompts: VecDeque::new(), ran: Vec::new(), effort: config.effort, task: None })),
            made: Mutex::default(),
            log: Log { path: config.compaction_log.clone(), session: session.id.clone() },
            pending: None,
            judging: JoinSet::new(),
            judge_failed: false,
            replied: None,
            idled: false,
            timed: false,
            reported: session.reported,
            config,
            session,
            messages: history.into_iter().map(Arc::new).collect(),
            hooks,
            cancel: CancellationToken::new(),
            may_compact: true,
        };
        worker.share_state();
        let replayed = replay.is_some();
        if let Some(replay) = replay {
            worker.start_extensions();
            replay(&agent, &worker.session, &worker.messages);
        }
        tokio::spawn(worker.run(command_rx, replayed));
        agent
    }

    pub fn send(&self, command: Command) {
        // Fails only when the worker panicked, which `next` reports as `None`.
        let _ = self.commands.send(command);
    }

    /// What the user sees of `call`, after its name. It may be from an old session,
    /// and of a tool that is not there any more.
    pub fn show(&self, call: &ToolCall) -> View {
        let (name, arguments) = (call.function.name.as_str(), &call.function.arguments);
        match self.tools.get(name) {
            Some(tool) => tool.show(arguments),
            None => lua::text(name, arguments).map_or_else(|| tools::show_arguments(arguments), |text| View::code("lua", text)),
        }
    }

    /// What extensions want the user to see instead of the saved reply's Markdown.
    pub fn show_reply(&self, reply: ShownReply<'_>) -> Option<String> {
        extension::show_reply(&self.extensions, reply)
    }

    /// Gather now the names of `panes`, so [`show_reply`](Agent::show_reply) and the like answer from them while drawing. Callers ask only for ids a message mentions.
    pub async fn pane_names(&self, panes: &[String]) -> std::collections::BTreeMap<String, String> {
        match self.extensions.first() {
            Some((_, host)) => host.pane_names(panes).await,
            None => std::collections::BTreeMap::new(),
        }
    }

    /// What to show of a prompt from an extension or a completed background call.
    pub fn wake_preview<'a>(&self, (name, text): (&str, &'a str)) -> &'a str {
        if name == crate::extension::JOBS {
            return text.lines().next().unwrap_or_default().trim_end_matches(" Its result:");
        }
        self.extensions.iter().find(|(ext, _)| ext.name() == name).map_or(text, |(ext, host)| extension::guard(host, &**ext, "wake_preview", || ext.wake_preview(text)).unwrap_or(text))
    }

    /// The commands that extensions add.
    pub fn commands(&self) -> &[CommandSpec] {
        &self.extra
    }

    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

struct Worker {
    config: Config,
    caller: Arc<Caller>,
    /// Something was put into the inbox.
    news: Arc<Notify>,
    /// What the model is told it can call.
    specs: Vec<ToolSpec>,
    session: Session,
    messages: Vec<Arc<Message>>,
    hooks: Hooks,
    inbox: Arc<Mutex<Inbox>>,
    cancel: CancellationToken,
    /// The context size the last reply reported, and how many messages it covers.
    reported: Option<(u64, usize)>,
    /// Cleared when summing up fails, so it is not tried on every reply.
    may_compact: bool,
    /// The calls of the scripts that just ran, for the session's file.
    made: Mutex<Vec<String>>,
    log: Log,
    /// A summary for later.
    pending: Option<Pending>,
    /// Whether the task that ended last is done.
    judging: JoinSet<anyhow::Result<bool>>,
    /// The user was told.
    judge_failed: bool,
    /// When the provider last had the conversation.
    replied: Option<SystemTime>,
    /// A summary was considered since then, as the provider was about to forget it.
    idled: bool,
    /// The same for `summarize_after`.
    timed: bool,
}

/// Something for the model to read.
struct Waiting {
    kind: PromptKind,
    text: String,
    /// The names of those that a job shows.
    images: Vec<String>,
    /// Those that its script made.
    calls: Vec<String>,
    /// The result of a job, which the model has to get in any case.
    is_result: bool,
    /// Until the work in progress is done, for a turn of its own.
    waits: bool,
}

impl Waiting {
    fn new(kind: PromptKind, text: String) -> Self {
        Self { waits: kind == PromptKind::FollowUp, kind, text, images: Vec::new(), calls: Vec::new(), is_result: false }
    }

    fn message(text: String, images: &[String]) -> Message {
        let mut message = Message::user(text);
        if let Message::User { content } = &mut message {
            content.extend(images.iter().map(|name| images::part(name)));
        }
        message
    }
}

struct Inbox {
    prompts: VecDeque<Waiting>,
    /// Commands the user ran, to add to the conversation where that can be done.
    ran: Vec<(Message, Vec<String>)>,
    effort: Effort,
    /// A task asked for during other work, to run once it is done.
    task: Option<Task>,
}

impl Inbox {
    fn receive(&mut self, command: Command, hooks: &Hooks) {
        match command {
            Command::Prompt(text) => self.prompts.push_back(Waiting::new(PromptKind::Steering, text)),
            Command::Queue(text) => self.prompts.push_back(Waiting::new(PromptKind::FollowUp, text)),
            Command::Wake(text) => self.prompts.push_back(Waiting::new(PromptKind::Wake, text)),
            Command::WakeLater(text) => {
                self.prompts.push_back(Waiting { waits: true, ..Waiting::new(PromptKind::Wake, text) });
            }
            Command::JobEnded { text, images, calls } => {
                self.prompts.push_back(Waiting { images, calls, is_result: true, ..Waiting::new(PromptKind::Wake, text) });
            }
            Command::Run { name, arguments } => hooks.command(name, arguments),
            Command::Dialog { id, input } => hooks.host.dialog_input(id, input),
            Command::ParkDialog { id, parked } => hooks.host.park_dialog(id, parked),
            Command::UserWait(reason) => hooks.front_end_wait(reason),
            Command::CancelSteering => self.cancel(false, hooks),
            Command::SetEffort(effort) => {
                self.effort = effort;
                hooks.set_effort(effort);
            }
            Command::Abort => self.cancel(true, hooks),
            Command::Compact => self.task = Some(Task::Compact),
            Command::Retry => self.task = Some(Task::Retry),
            Command::Leave(node) => self.task = Some(Task::Leave(node)),
            // These are not for the work in progress.
            Command::Shell { .. } | Command::StopShell => {}
        }
    }

    fn ended(&mut self, (command, tell, output): (String, bool, ToolOutput), hooks: &Hooks) {
        if tell {
            self.ran.push((ran_message(&command, &output.text), Vec::new()));
        }
        hooks.emit(Event::ShellEnd { command, tell, output });
    }

    fn cancel(&mut self, all: bool, hooks: &Hooks) {
        if all {
            // Stopping the work drops what was asked to run after it, too.
            self.task = None;
        }
        let mut removed = Vec::new();
        self.prompts.retain_mut(|waiting| {
            if all && waiting.is_result {
                // The model reads it with the next prompt, but does not start for it.
                let message = Waiting::message(std::mem::take(&mut waiting.text), &waiting.images);
                self.ran.push((message, std::mem::take(&mut waiting.calls)));
                false
            } else if all || waiting.kind == PromptKind::Steering {
                removed.push((waiting.kind, std::mem::take(&mut waiting.text)));
                false
            } else {
                true
            }
        });
        if !removed.is_empty() {
            hooks.emit(Event::PromptsCancelled(removed));
        }
    }

    /// The next for a new turn, or for the one there is.
    fn take(&mut self, starting: bool) -> Option<Waiting> {
        let at = if starting { 0 } else { self.news()? };
        self.prompts.remove(at)
    }

    /// Where the first is that does not wait for the end of the turn.
    fn news(&self) -> Option<usize> {
        self.prompts.iter().position(|waiting| !waiting.waits)
    }
}

/// The command that the user runs. Dropping this stops it.
struct Shell {
    cwd: PathBuf,
    /// One at most.
    running: JoinSet<(String, bool, ToolOutput)>,
    stop: CancellationToken,
    /// Whether the model has to know of it before it starts on a prompt.
    awaited: bool,
}

impl Shell {
    /// Do what `command` says, if it is for this.
    fn receive(&mut self, command: &Command, hooks: &Hooks) {
        match command {
            Command::StopShell => self.stop.cancel(),
            Command::Shell { .. } if !self.running.is_empty() => {
                hooks.emit(Event::Warning("Another command is still running.".into()));
            }
            Command::Shell { command, tell } => {
                self.stop = CancellationToken::new();
                self.awaited = *tell;
                let ctx = ToolCtx { cwd: self.cwd.clone(), env: hooks.host.env(), cancel: self.stop.clone(), whole: false, printed: Default::default() };
                let (command, tell, hooks) = (command.clone(), *tell, hooks.clone());
                self.running.spawn(async move {
                    let allowed = tokio::select! {
                        biased;
                        () = ctx.cancel.cancelled() => Err("[Cancelled before it ran]".into()),
                        allowed = hooks.user_command(&command) => allowed,
                    };
                    let output = match allowed {
                        Ok(()) => Bash { patient: true }.run(json!({"command": command}), &ctx).await,
                        Err(why) => ToolOutput::error(why),
                    };
                    (command, tell, output)
                });
            }
            _ => {}
        }
    }

    /// Wait for the command to end. `None` when there is none.
    async fn ended(&mut self) -> Option<(String, bool, ToolOutput)> {
        let ended = self.running.join_next().await?;
        self.awaited = false;
        Some(ended.unwrap_or_else(|error| (String::new(), false, ToolOutput::error(error.to_string()))))
    }
}

enum Task {
    Turns,
    Compact,
    Retry,
    Leave(TreeNode),
}

enum Compaction {
    Done,
    Nothing,
    Aborted,
}

impl Worker {
    fn start_extensions(&self) {
        self.hooks.session_start(&self.session.id, &self.config.cwd);
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>, replayed: bool) {
        if !replayed {
            self.start_extensions();
        }
        self.resume().await;
        // A prompt that is there already goes on with the conversation.
        if commands.is_empty() && self.ends_with_reply() {
            self.judge_end();
        }
        let mut shell =
            Shell { cwd: self.config.cwd.clone(), running: JoinSet::new(), stop: CancellationToken::new(), awaited: false };
        loop {
            let mut task = Task::Turns;
            loop {
                if let Err(error) = self.add_ran() {
                    self.emit(Event::Warning(format!("{error:#}")));
                }
                // What was asked for during the work before, before new prompts:
                // a leave carries those over, and a retry answers what is there.
                if let Some(queued) = self.inbox.lock().unwrap().task.take() {
                    task = queued;
                    break;
                }
                let waiting = !self.inbox.lock().unwrap().prompts.is_empty();
                // A prompt may be about the output of the command before it.
                if waiting && !shell.awaited {
                    break;
                }
                let due = self.summary_due();
                tokio::select! {
                    Some(judged) = self.judging.join_next() => self.judged(judged),
                    () = tokio::time::sleep(due.unwrap_or_default().0), if due.is_some() => {
                        let timer = due.is_some_and(|(_, timer)| timer);
                        *(if timer { &mut self.timed } else { &mut self.idled }) = true;
                        self.prepare(if timer { "timer" } else { "idle" });
                    }
                    Some(ended) = shell.ended() => self.inbox.lock().unwrap().ended(ended, &self.hooks),
                    command = commands.recv() => match command {
                        Some(Command::Compact) => {
                            task = Task::Compact;
                            break;
                        }
                        Some(Command::Retry) => {
                            task = Task::Retry;
                            break;
                        }
                        Some(Command::Leave(node)) => {
                            task = Task::Leave(node);
                            break;
                        }
                        Some(command) => {
                            shell.receive(&command, &self.hooks);
                            let stopped = waiting && command == Command::Abort;
                            self.inbox.lock().unwrap().receive(command, &self.hooks);
                            if stopped {
                                self.emit(Event::Idle(Outcome::Aborted));
                            }
                        }
                        None => return,
                    },
                }
            }
            // It was about the task before.
            self.judging = JoinSet::new();
            self.cancel = CancellationToken::new();
            let cancel = self.cancel.clone();
            let inbox = Arc::clone(&self.inbox);
            let hooks = self.hooks.clone();
            let news = Arc::clone(&self.news);
            let mut connected = true;
            let (turns, leaves) = (matches!(task, Task::Turns | Task::Retry), matches!(task, Task::Leave(_)));
            let outcome = {
                let work = self.work(task);
                tokio::pin!(work);
                loop {
                    tokio::select! {
                        // Apply keys already received before starting another request.
                        biased;
                        command = commands.recv(), if connected => match command {
                            Some(command) => {
                                if command == Command::Abort {
                                    cancel.cancel();
                                }
                                shell.receive(&command, &hooks);
                                inbox.lock().unwrap().receive(command, &hooks);
                                news.notify_one();
                            }
                            None => {
                                connected = false;
                                cancel.cancel();
                            }
                        },
                        Some(ended) = shell.ended() => inbox.lock().unwrap().ended(ended, &hooks),
                        outcome = &mut work => break outcome,
                    }
                }
            };
            let done = outcome == Outcome::Done;
            self.hooks.host.drop_panels();
            self.emit(Event::Idle(outcome));
            // Another agent has the session's file now.
            if !connected || (leaves && done) {
                return;
            }
            (self.idled, self.timed) = (false, false);
            if done && turns {
                self.judge_end();
            }
        }
    }

    fn emit(&self, event: Event) {
        self.hooks.emit(event);
    }

    fn push(&mut self, message: Message) -> anyhow::Result<()> {
        self.push_with(message, Vec::new())
    }

    /// With the `calls` of the scripts whose results it has.
    fn push_with(&mut self, message: Message, calls: Vec<String>) -> anyhow::Result<()> {
        self.set_used();
        self.session.append_with(&message, calls)?;
        self.hooks.host.save_name();
        self.messages.push(Arc::new(message));
        self.share_state();
        Ok(())
    }

    fn push_reply(&mut self, message: Arc<Message>, usage: &Usage) -> anyhow::Result<Option<CacheMiss>> {
        self.set_used();
        let miss = self.session.append_reply(&message, usage, self.config.model.price())?;
        self.messages.push(message);
        Ok(miss)
    }

    fn set_used(&mut self) {
        let effort = self.inbox.lock().unwrap().effort;
        self.session.used = Some(Used { model: self.config.model_name.clone(), effort });
    }

    /// Add the commands that the user ran since the last time.
    fn add_ran(&mut self) -> anyhow::Result<()> {
        let ran = std::mem::take(&mut self.inbox.lock().unwrap().ran);
        if !ran.is_empty() {
            self.answer_cut_off()?;
        }
        ran.into_iter().try_for_each(|(message, calls)| self.push_with(message, calls))
    }

    async fn work(&mut self, task: Task) -> Outcome {
        self.may_compact = true;
        if let Err(error) = self.answer_cut_off() {
            return Outcome::Failed(format!("{error:#}"));
        }
        let outcome = match task {
            Task::Turns => self.turns(false).await,
            Task::Retry => self.turns(true).await,
            Task::Compact => self.compact_now().await,
            Task::Leave(node) => self.leave(&node).await,
        };
        outcome.unwrap_or_else(|error| Outcome::Failed(format!("{error:#}")))
    }

    async fn compact_now(&mut self) -> anyhow::Result<Outcome> {
        let compacted = if self.is_just_compacted() { Compaction::Nothing } else { self.compact(0, Why::Asked).await? };
        Ok(match compacted {
            Compaction::Done => Outcome::Done,
            Compaction::Aborted => Outcome::Aborted,
            Compaction::Nothing => {
                self.emit(Event::Warning("There is nothing new to sum up.".into()));
                Outcome::Done
            }
        })
    }

    /// Whether nothing came after the last summary, which may have left the latest
    /// messages as they are. Not when they still wait for a reply: that may have failed
    /// as they are too long.
    fn is_just_compacted(&self) -> bool {
        let summary = self.messages.first().is_some_and(|first| !compaction::has_news(std::slice::from_ref(first)));
        summary && self.session.last() == self.session.ids().first().copied() && self.ends_with_reply()
    }

    async fn leave(&mut self, node: &TreeNode) -> anyhow::Result<Outcome> {
        let stays = if self.messages.is_empty() { Default::default() } else { node.entries(&self.session.path)? };
        let left: Vec<_> = self.session.ids().iter().zip(&self.messages)
            .filter(|(id, _)| !stays.contains(id)).map(|(_, message)| Arc::clone(message)).collect();
        let mut summary = None;
        if compaction::has_news(&left) {
            self.emit(Event::Compacting);
            let mut on_retry = |attempt, wait, error| self.emit(Event::Retry { attempt, wait, error });
            let written = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Ok(Outcome::Aborted),
                written = self.transcript_job(CallKind::Branch, compaction::SUMMARIZE_BRANCH, &left).run(PATIENT, &mut on_retry) => written,
            };
            summary = Some(written?.0);
        }
        let waiting = self.inbox.lock().unwrap().prompts.drain(..).map(|waiting| waiting.text).collect();
        self.emit(Event::Left { summary, waiting });
        Ok(Outcome::Done)
    }

    /// About how many tokens the next request takes.
    fn context(&self) -> u64 {
        let (reported, covered) = self.reported.unwrap_or_default();
        reported + self.messages[covered..].iter().map(|message| estimate(message)).sum::<u64>()
    }

    fn compact_at(&self) -> Option<u64> {
        let summary_limit = self.config.compaction_model.as_ref()
            .and_then(|model| model.client.context_window())
            .map(compaction_limit);
        self.config.model.compact_at().into_iter().chain(summary_limit).min()
    }

    fn keep(&self) -> u64 {
        self.compact_at().map_or(KEEP, |limit| KEEP.min(limit / 4))
    }

    fn worth_it(&self) -> u64 {
        self.compact_at().map_or(WORTH_IT, |limit| WORTH_IT.min(limit / 4))
    }

    fn tail_tokens(&self, cut: usize) -> u64 {
        self.messages[cut..].iter().map(|message| estimate(message)).sum()
    }

    /// Whether the summary for later leaves at most one in `parts` of the context.
    fn is_fresh(&self, parts: u64) -> bool {
        self.pending.as_ref().is_some_and(|pending| self.tail_tokens(pending.cut) * parts <= self.context())
    }

    /// Whether the summary for later may be used for `why`. Asked is stricter than the
    /// rest: it was asked for now, so it is only used when what came since it was
    /// written still fits in the window kept aside then (`keep`). Otherwise a new
    /// summary is written, including what came since.
    fn usable(&self, why: Why) -> bool {
        match why {
            Why::Asked => self.pending.as_ref().is_some_and(|pending| self.tail_tokens(pending.cut) <= self.keep()),
            _ => self.is_fresh(2),
        }
    }

    fn job(&self, cut: usize) -> Job {
        let old = &self.messages[..cut];
        if self.config.compaction_model.is_some() {
            return self.transcript_job(CallKind::Compaction, compaction::SUMMARIZE, old);
        }
        // The same start as other requests, so the provider's cache applies.
        Job {
            model: Arc::clone(&self.config.model),
            request: self.request(Vec::new()),
            messages: old.to_vec(),
            ask: Some(compaction::SUMMARIZE),
            separate: false,
            kind: CallKind::Compaction,
            host: self.config.host.clone(),
        }
    }

    /// Have `messages` summed up as the text of a single one, by the compaction
    /// model if there is one.
    fn transcript_job(&self, kind: CallKind, instructions: &str, messages: &[Arc<Message>]) -> Job {
        let (model, effort, separate) = match &self.config.compaction_model {
            Some(model) => (&model.client, model.effort, true),
            None => (&self.config.model, self.inbox.lock().unwrap().effort, false),
        };
        let request = Request {
            system: format!("{instructions}\n\n{}", compaction::AS_SOURCE),
            messages: Vec::new(),
            tools: Vec::new(),
            effort,
            session_id: self.session.id.clone(),
        };
        Job { model: Arc::clone(model), request, messages: messages.to_vec(), ask: None, separate, kind, host: self.config.host.clone() }
    }

    /// Start on a summary for later, unless there is one that still helps. One that
    /// failed counts, so that this is not tried on every reply.
    fn prepare(&mut self, on: &str) {
        let filling = on == "filling";
        if (!filling && self.context() < self.worth_it()) || self.is_fresh(if filling { 3 } else { 2 }) {
            return;
        }
        let cut = cut_point(&self.messages, self.keep());
        if !compaction::has_news(&self.messages[..cut]) {
            return;
        }
        let id = Uuid::now_v7();
        self.log.write("started", json!({"summary": id, "on": on, "context": self.context(), "after": self.session.last()}));
        self.pending = Some(Pending::start(self.job(cut), cut, self.session.ids()[cut - 1], id, &self.session.path, self.log.clone()));
    }

    /// Take up what is known of a conversation from before, as after a reload.
    async fn resume(&mut self) {
        self.pending = Pending::restore(&self.session.path, self.session.ids()).await;
        // Another model's provider never had it.
        if self.session.used.as_ref().is_some_and(|used| used.model == self.config.model_name) {
            let reply = self.messages.iter().rposition(|message| matches!(**message, Message::Assistant(_)));
            self.replied = reply.and_then(|at| crate::session::time(self.session.ids()[at]));
        }
        // When it is forgotten already, or the timer is over, a summary saves nothing
        // until there is a prompt, and the user may only want to look.
        self.idled = self.is_forgotten();
        self.timed = self.config.summarize_after.zip(self.replied).is_some_and(|(after, replied)| since(replied) >= after);
        if self.cut_off().is_some() {
            self.emit(Event::Warning("Odla ended during the last call, so it is not known how far that got. \
                The model is told to check, with your next prompt.".into()));
        }
    }

    /// The last reply, if its calls have no results. That only happens when odla
    /// was killed or crashed.
    fn cut_off(&self) -> Option<&Message> {
        self.messages.last().map(|message| &**message)
            .filter(|message| matches!(message, Message::Assistant(reply) if reply.tool_calls().next().is_some()))
    }

    /// Say so in place of the results, before anything else is added. Not when the
    /// session is opened: the user may only want to look.
    fn answer_cut_off(&mut self) -> anyhow::Result<()> {
        let Some(Message::Assistant(reply)) = self.cut_off() else { return Ok(()) };
        let content = reply.tool_calls().map(|call| {
            let mut result = call.result(vec![ToolResultContent::text(CUT_OFF)]);
            result.is_error = true;
            UserContent::ToolResult(result)
        }).collect();
        self.push(Message::User { content })
    }

    /// Whether the last turn came to its end.
    fn ends_with_reply(&self) -> bool {
        matches!(self.messages.last().map(|message| &**message), Some(Message::Assistant(reply)) if reply.tool_calls().next().is_none())
    }

    /// Whether the conversation waits for a reply: a prompt or tool results last,
    /// or a reply whose calls have none yet. [`Worker::answer_cut_off`] runs
    /// before a turn, so the last of these is results by then.
    fn awaiting_reply(&self) -> bool {
        match self.messages.last().map(|message| &**message) {
            Some(Message::User { .. }) => true,
            Some(Message::Assistant(reply)) => reply.tool_calls().next().is_some(),
            _ => false,
        }
    }

    /// Whether the break was too long for the provider.
    fn is_forgotten(&self) -> bool {
        self.config.model.cache_lifetime().zip(self.replied).is_some_and(|(lifetime, replied)| since(replied) >= lifetime)
    }

    /// How long until a summary is due if nothing happens, and whether that is for
    /// `summarize_after`. Else the provider is about to forget the conversation, less
    /// the time to sum it up. `None` when there is nothing to wait for.
    fn summary_due(&self) -> Option<(Duration, bool)> {
        let replied = self.replied.filter(|_| self.context() >= self.worth_it())?;
        let forgets = self.config.model.cache_lifetime().filter(|_| !self.idled).map(|lifetime| (lifetime * 5 / 6, false));
        let timer = self.config.summarize_after.filter(|_| !self.timed).map(|after| (after, true));
        let (after, timer) = forgets.into_iter().chain(timer).min()?;
        Some((after.saturating_sub(since(replied)), timer))
    }

    fn checkpoint_judge(&self) -> Option<&Arc<DecisionModel>> {
        self.config.decisions.as_ref().filter(|_| self.config.compact_at_checkpoints)
    }

    /// Ask whether the task is done.
    fn judge_end(&mut self) {
        let Some(model) = self.checkpoint_judge() else { return };
        if self.context() < self.worth_it() || self.is_fresh(2) || !self.inbox.lock().unwrap().prompts.is_empty() {
            return;
        }
        let judge = Judge { model: Arc::clone(model), log: self.log.clone() };
        self.judging.spawn(judge.finished(compaction::state(&self.messages), self.session.last()));
    }

    fn judged(&mut self, judged: Result<anyhow::Result<bool>, tokio::task::JoinError>) {
        match judged {
            Ok(Ok(true)) => self.prepare("finished"),
            Ok(Err(error)) => self.judge_fails(&error),
            _ => {}
        }
    }

    fn judge_fails(&mut self, error: &anyhow::Error) {
        if !error.is::<TooSlow>() && !std::mem::replace(&mut self.judge_failed, true) {
            self.emit(Event::Warning(format!("Could not ask where to sum up the conversation: {error:#}")));
        }
    }

    /// Before a turn with `prompt`, the last message: use the summary for later if
    /// it is written, and this is a good time.
    async fn use_early(&mut self, prompt: Option<&str>) -> anyhow::Result<()> {
        if !self.is_fresh(2) || !self.pending.as_ref().is_some_and(Pending::is_ready) {
            return Ok(());
        }
        if self.is_forgotten() {
            self.use_pending(Why::Forgotten).await?;
            return Ok(());
        }
        let (Some(model), Some(prompt)) = (self.checkpoint_judge(), prompt) else { return Ok(()) };
        let judge = Judge { model: Arc::clone(model), log: self.log.clone() };
        let state = compaction::state(&self.messages[..self.messages.len() - 1]);
        let new = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Ok(()),
            new = judge.is_new_task(state, prompt, self.session.last()) => new,
        };
        match new {
            Ok(true) => {
                self.use_pending(Why::NewTask).await?;
            }
            Ok(false) => {}
            Err(error) => self.judge_fails(&error),
        }
        Ok(())
    }

    /// Use the summary for later, once it is written. `Nothing` when it failed.
    async fn use_pending(&mut self, why: Why) -> anyhow::Result<Compaction> {
        let Some(pending) = &mut self.pending else { return Ok(Compaction::Nothing) };
        if !pending.is_ready() {
            self.hooks.emit(Event::Compacting);
        }
        let written = tokio::select! {
            biased;
            // It is still written, for the next time.
            () = self.cancel.cancelled() => return Ok(Compaction::Aborted),
            written = &mut pending.task => written,
        };
        let (cut, id) = (pending.cut, pending.id);
        self.pending = None;
        let Ok(Ok(text)) = written else { return Ok(Compaction::Nothing) };
        self.replace(cut, &text, why, Some(id))?;
        Ok(Compaction::Done)
    }

    fn replace(&mut self, cut: usize, text: &str, why: Why, id: Option<Uuid>) -> anyhow::Result<()> {
        let before = self.context();
        let last = self.session.last();
        let message = compaction::replacement(text, &self.messages, cut, self.keep() / 5, &self.session.path);
        self.session.compact(&message, cut)?;
        Saved::remove(&self.session.path);
        self.messages.splice(..cut, [Arc::new(message)]);
        self.reported = None;
        self.share_state();
        let after = self.context();
        self.log.write("used", json!({"summary": id, "why": compaction::name(why), "before": before, "after": after,
            "after_message": last, "idle": self.replied.map(|at| since(at).as_secs())}));
        self.emit(Event::Compacted { before, after, why });
        Ok(())
    }

    /// Replace older messages with a summary: one written before, else a new one of
    /// all but the last `keep` tokens. One written before is used as it is when the
    /// reason is automatic; when asked for, only if little came since it, see [`Self::usable`].
    async fn compact(&mut self, keep: u64, why: Why) -> anyhow::Result<Compaction> {
        if self.usable(why) {
            match self.use_pending(why).await? {
                Compaction::Nothing => {}
                // What came since may be too much.
                Compaction::Done if why == Why::Full && self.is_full() => {}
                done => return Ok(done),
            }
        }
        self.pending = None;
        let cut = cut_point(&self.messages, keep);
        if !compaction::has_news(&self.messages[..cut]) {
            return Ok(Compaction::Nothing);
        }
        self.emit(Event::Compacting);
        let mut on_retry = |attempt, wait, error| self.emit(Event::Retry { attempt, wait, error });
        let written = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Ok(Compaction::Aborted),
            written = self.job(cut).run(PATIENT, &mut on_retry) => written,
        };
        self.replace(cut, &written?.0, why, None)?;
        Ok(Compaction::Done)
    }

    fn is_full(&self) -> bool {
        self.compact_at().is_some_and(|limit| self.context() > limit)
    }

    /// Make room when the context is nearly full. `false` when aborted.
    async fn make_room(&mut self) -> bool {
        if !self.is_full() || !self.may_compact {
            // At 85%, so that it is done by the time that it is needed.
            if self.compact_at().is_some_and(|limit| self.context() > limit / 20 * 17) {
                self.prepare("filling");
            }
            return true;
        }
        match self.compact(self.keep(), Why::Full).await {
            Ok(Compaction::Aborted) => return false,
            Ok(Compaction::Done) => {}
            Ok(Compaction::Nothing) => self.may_compact = false,
            Err(error) => {
                self.may_compact = false;
                self.emit(Event::Warning(format!("Could not sum up the conversation: {error:#}")));
            }
        }
        true
    }

    /// Sum up older messages if the model asked for that with its last calls.
    /// `false` when aborted.
    async fn compact_for_model(&mut self) -> bool {
        if !self.config.host.take_compact() {
            return true;
        }
        match self.compact(self.keep(), Why::Model).await {
            Ok(Compaction::Aborted) => return false,
            Ok(Compaction::Done) => {}
            Ok(Compaction::Nothing) => self.emit(Event::Warning("There is nothing to sum up yet.".into())),
            Err(error) => self.emit(Event::Warning(format!("Could not sum up the conversation: {error:#}"))),
        }
        true
    }

    /// Let tools and extensions know what changed, before they get an event of it.
    fn share_state(&self) {
        self.hooks.set_state(State {
            model: self.config.model_name.clone(),
            effort: self.inbox.lock().unwrap().effort,
            context: self.context(),
            limit: self.compact_at(),
            worth_it: self.worth_it(),
            trusted: self.config.trusted,
            cost: None,
        });
    }

    /// With `retry`, reply to what is already there instead of taking a prompt:
    /// a turn that failed or was stopped left its prompt, or the results of its
    /// calls, waiting for a reply.
    async fn turns(&mut self, retry: bool) -> anyhow::Result<Outcome> {
        // Left from a turn that was stopped.
        self.config.host.take_compact();
        let mut starting = true;
        let mut needs_reply = retry;
        // For the log: whether the provider still knew the conversation.
        let mut idle = self.replied.map(since);
        let mut habits = Habits::default();
        let (mut settle_prompt, mut used_tools) = (None, false);
        loop {
            if self.cancel.is_cancelled() {
                return Ok(Outcome::Aborted);
            }
            self.add_ran()?;
            if starting && retry && !self.awaiting_reply() {
                self.emit(Event::Warning("There is nothing to retry.".into()));
                return Ok(Outcome::Done);
            }
            // A retry adds nothing, so a prompt waiting still waits.
            let mut prompt = if starting && retry { None } else { self.inbox.lock().unwrap().take(starting) };
            if prompt.is_none() && !needs_reply {
                return Ok(Outcome::Done);
            }
            while let Some(waiting) = prompt {
                habits.prompted();
                if let Some(typed) = self.take_up(waiting, starting).await? {
                    used_tools = false;
                    settle_prompt = Some(typed);
                }
                if starting {
                    break;
                }
                prompt = self.inbox.lock().unwrap().take(false);
            }
            starting = false;
            if !self.make_room().await {
                return Ok(Outcome::Aborted);
            }
            let turn = match self.reply().await {
                Ok(Some(turn)) => turn,
                Ok(None) => return Ok(Outcome::Aborted),
                Err(error) if error.overflow && self.may_compact => {
                    // One written before may be too little.
                    self.may_compact = self.pending.is_some();
                    match self.compact(self.keep(), Why::Full).await? {
                        Compaction::Done => {
                            needs_reply = true;
                            continue;
                        }
                        Compaction::Aborted => return Ok(Outcome::Aborted),
                        Compaction::Nothing => return Err(error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            };
            let calls: Vec<ToolCall> = match &turn.message {
                Message::Assistant(message) => message.tool_calls().cloned().collect(),
                _ => Vec::new(),
            };
            let message = Arc::new(turn.message);
            let miss = self.push_reply(Arc::clone(&message), &turn.usage)?;
            let id = self.session.last().expect("the reply was saved");
            self.replied = Some(SystemTime::now());
            if let Some(idle) = idle.take().filter(|idle| idle.as_secs() >= 60) {
                self.log.write("resumed", json!({"idle": idle.as_secs(), "model": self.config.model_name,
                    "input": turn.usage.input_tokens, "cached": turn.usage.cached_input_tokens, "after": self.session.last()}));
            }
            self.reported = turn.usage.context_tokens().map(|tokens| (tokens, self.messages.len()));
            self.share_state();
            // The session has it with the reply.
            self.config.host.count(CallKind::Reply, &self.config.model_name, &turn.usage);
            self.emit(Event::Reply { id, message: Arc::clone(&message), usage: turn.usage, time: turn.time, miss });
            if turn.truncated {
                self.emit(Event::Warning("The reply hit the model's output limit.".into()));
            }
            needs_reply = !calls.is_empty();
            if !needs_reply {
                if let Some(prompt) = settle_prompt.take().filter(|_| !turn.truncated) {
                    self.before_settle(&prompt, &message, id, used_tools).await;
                }
                continue;
            }
            used_tools = true;
            if habits.stuck(&calls) {
                let content = calls.iter().map(|call| {
                    let mut result = call.result(vec![ToolResultContent::text("[Not run: the same call was made too often in a row]")]);
                    result.is_error = true;
                    UserContent::ToolResult(result)
                }).collect();
                self.push(Message::User { content })?;
                anyhow::bail!("Stopped: the model made the same call {STUCK} times in a row. Send a prompt to go on.");
            }
            let started = Instant::now();
            // Every call gets a result, even when aborted: providers reject a
            // history with an unanswered call.
            let mut results = self.run_tools(&calls, turn.truncated).await;
            let made = std::mem::take(&mut *self.made.lock().unwrap());
            let note = habits.ran(&calls, &made, started.elapsed());
            if let Some(last) = results.last_mut() {
                last.text.push_str(&note);
            }
            let shown: Vec<String> = results.iter().flat_map(|output| output.images.iter().cloned()).collect();
            let mut content: Vec<UserContent> = calls
                .iter()
                .zip(results)
                .map(|(call, output)| {
                    let mut result = call.result(vec![ToolResultContent::text(output.text)]);
                    result.is_error = output.is_error;
                    UserContent::ToolResult(result)
                })
                .collect();
            // After the results, as in pi: not every provider takes them within.
            content.extend(shown.iter().map(|name| images::part(name)));
            self.push_with(Message::User { content }, made)?;
            if self.config.host.take_exit() && !self.cancel.is_cancelled() {
                // An ending already asked for adds nothing to an exit.
                self.config.host.take_end();
                self.emit(Event::Exit);
                return Ok(Outcome::Done);
            }
            if let Some(reason) = self.config.host.take_end().filter(|_| !self.cancel.is_cancelled()) {
                anyhow::bail!(reason);
            }
            if self.cancel.is_cancelled() || !self.compact_for_model().await {
                return Ok(Outcome::Aborted);
            }
        }
    }

    /// Add a prompt to the conversation, as the first of a turn if it is `starting`.
    /// Gives its text if the user typed it.
    async fn take_up(&mut self, Waiting { kind, text, images, calls, .. }: Waiting, starting: bool) -> anyhow::Result<Option<String>> {
        let expanded = skills::expand(&self.config.cwd, self.config.trusted, &text).unwrap_or_else(|error| {
            self.emit(Event::Warning(format!("Could not use the skill: {error:#}")));
            None
        });
        if let Err(error) = self.push_with(Waiting::message(expanded.unwrap_or_else(|| text.clone()), &images), calls) {
            self.emit(Event::PromptsCancelled(vec![(kind, text)]));
            return Err(error);
        }
        let typed = (kind != PromptKind::Wake).then(|| text.clone());
        if typed.is_some() {
            self.config.host.prompted();
        }
        self.emit(Event::Prompt { kind, text });
        if starting {
            self.use_early(typed.as_deref()).await?;
        }
        Ok(typed)
    }

    async fn before_settle(&self, prompt: &str, reply: &Message, reply_id: Uuid, used_tools: bool) {
        let turn = Settling {
            prompt, reply, used_tools, tools: &self.caller.names, decisions: self.config.decisions.as_deref(),
            log: &self.log, reply_id,
        };
        let news = async {
            while self.inbox.lock().unwrap().prompts.is_empty() {
                self.news.notified().await;
            }
        };
        let suggestion = tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            () = news => None,
            suggestion = self.hooks.before_settle(turn) => suggestion,
        };
        if let Some(text) = suggestion {
            self.inbox.lock().unwrap().prompts.push_back(Waiting::new(PromptKind::Wake, text));
        }
    }

    /// One model reply, retried when that can help. `None` when aborted.
    async fn reply(&self) -> Result<Option<Turn>, ModelError> {
        let mut request = self.request(self.messages.clone());
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Ok(None),
            () = self.hooks.before_request(&mut request) => {}
        }
        let told = Told { host: &self.config.host, kind: CallKind::Reply, name: &self.config.model_name };
        let mut on_delta = |delta| self.emit(Event::Delta(delta));
        let mut on_retry = |attempt, wait, error| self.emit(Event::Retry { attempt, wait, error });
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Ok(None),
            result = compaction::call(&*self.config.model, request, PATIENT, &told, &mut on_delta, &mut on_retry) => result.map(Some),
        }
    }

    fn request(&self, messages: Vec<Arc<Message>>) -> Request {
        Request {
            system: self.config.system.clone(),
            messages,
            tools: self.specs.clone(),
            effort: self.inbox.lock().unwrap().effort,
            session_id: self.config.cache_of.as_ref().unwrap_or(&self.session.id).clone(),
        }
    }

    /// Run the calls of a reply together, as pi does. Results are in the order of `calls`.
    async fn run_tools(&self, calls: &[ToolCall], truncated: bool) -> Vec<ToolOutput> {
        join_all(calls.iter().map(|call| self.run_call(call, truncated))).await
    }

    /// Run a call of the model, for as long as it is worth waiting. After that
    /// it goes on in the background, as a job of [`Host`].
    async fn run_call(&self, call: &ToolCall, truncated: bool) -> ToolOutput {
        let host = &self.config.host;
        let started = Instant::now();
        let running = host.start_call(call);
        let this = Arc::clone(&running.call);
        // Until it is a job, it ends with the agent.
        let guard = this.stop.clone().drop_guard();
        let (tx, mut result) = oneshot::channel();
        tokio::spawn({
            let (caller, call, this, host) = (Arc::clone(&self.caller), call.clone(), Arc::clone(&this), host.clone());
            async move {
                let output = AssertUnwindSafe(caller.run_tool(&call, truncated, running)).catch_unwind().await;
                let output = output.unwrap_or_else(|payload| ToolOutput::error(format!("[The call crashed: {}]", extension::describe_crash(&*payload))));
                if let Err(output) = tx.send(output) {
                    host.job_ended(&this, output);
                }
            }
        });
        let crashed = |_| ToolOutput::error("[The call crashed]");
        let done = |output| {
            self.made.lock().unwrap().extend(this.take_made());
            output
        };
        let away = tokio::select! {
            biased;
            output = &mut result => return done(output.unwrap_or_else(crashed)),
            () = self.cancel.cancelled() => {
                this.stop.cancel();
                return done(result.await.unwrap_or_else(crashed));
            }
            away = self.called_away(&this) => away,
        };
        // Before the result is refused, as that is then the job's.
        let job = host.make_job(&this);
        result.close();
        // It may have ended just now.
        if let Ok(output) = result.try_recv() {
            return done(output);
        }
        guard.disarm();
        let why = match away {
            Away::Asked => "as you asked".into(),
            Away::News => "as a message came in, which follows".into(),
            Away::Long => format!("after {}", duration::human(started.elapsed())),
        };
        let waits = host.waits(&this).map(|about| format!(" It waits for {about}.")).unwrap_or_default();
        let output = ToolOutput::ok(format!(
            "[Not done yet: this goes on as background job {job}, {why}.{waits} You get its result by itself when it ends, \
             however long that takes, so do not wait, sleep or look for it, or do the same again. It may still change files. \
             Do what does not depend on it, or end your turn. jobs with stop={job} stops it.]"
        ));
        self.emit(Event::BecameJob { call: call.clone(), job, output: output.clone() });
        output
    }

    /// Wait until there is something better to do than to wait for `call`.
    async fn called_away(&self, call: &Call) -> Away {
        let Some(patience) = self.config.patience else { return std::future::pending().await };
        let news = async {
            loop {
                while self.inbox.lock().unwrap().news().is_none() {
                    self.news.notified().await;
                }
                tokio::time::sleep(GRACE).await;
                // The user may have taken it back.
                if self.inbox.lock().unwrap().news().is_some() {
                    break;
                }
            }
        };
        tokio::pin!(news);
        let mut asking = self.config.host.asking().subscribe();
        loop {
            // The user may take long to answer, and the call cannot go on before.
            let _ = asking.wait_for(|count| *count == 0).await;
            tokio::select! {
                () = call.background.cancelled() => return Away::Asked,
                () = &mut news => return Away::News,
                () = tokio::time::sleep(patience) => return Away::Long,
                Ok(_) = asking.wait_for(|count| *count > 0) => {}
            }
        }
    }
}

/// Why the model no longer waits for a call.
enum Away {
    Asked,
    News,
    Long,
}

/// Runs calls, also after the turn or the agent that they are from.
struct Caller {
    lua: lua::Runtime,
    tools: Vec<Arc<dyn Tool>>,
    /// The name of each tool.
    names: Vec<String>,
    mode: ToolMode,
    cwd: PathBuf,
    hooks: Hooks,
}

impl Caller {
    fn tool(&self, call: &ToolCall) -> Option<&Arc<dyn Tool>> {
        let index = self.names.iter().position(|name| name == call.function.name.as_str())?;
        self.tools.get(index)
    }

    async fn run_tool(&self, call: &ToolCall, truncated: bool, running: Running) -> ToolOutput {
        self.hooks.emit(Event::ToolStart(call.clone()));
        let this = &running.call;
        let output = running.during(async {
            let mut output = self.tool_output(call, truncated, this).await;
            this.say_why_stopped(&mut output);
            tokio::select! {
                biased;
                () = self.hooks.tool_result(call, &mut output) => {}
                () = this.stop.cancelled() => {}
            }
            output
        }).await;
        drop(running);
        self.hooks.emit(Event::ToolEnd { call: call.clone(), output: output.clone() });
        output
    }

    async fn tool_output(&self, call: &ToolCall, truncated: bool, this: &Call) -> ToolOutput {
        let (stop, in_script) = (&this.stop, this.in_script());
        if stop.is_cancelled() {
            return ToolOutput::error("[Cancelled before it ran]");
        }
        if truncated {
            // The arguments may be cut short yet still parse.
            return ToolOutput::error("Not run: the reply hit the output limit. Send a smaller call.");
        }
        let script = self.mode == ToolMode::Lua && !in_script;
        let is_script = script && lua::is_name(call.function.name.as_str());
        let tool = if script { None } else { self.tool(call) };
        if tool.is_none() && !is_script {
            return ToolOutput::error(format!("There is no tool named `{}`", call.function.name.as_str()));
        }
        if call.function.invalid_arguments.is_some() {
            return ToolOutput::error("The arguments are not a JSON object");
        }
        let changed = tokio::select! {
            biased;
            () = stop.cancelled() => return ToolOutput::error("[Cancelled before it ran]"),
            changed = self.hooks.tool_call(call, tool.map(Arc::as_ref)) => changed,
        };
        let changed = match changed {
            Ok(changed) => changed,
            Err(reason) => return ToolOutput::error(reason),
        };
        let call = changed.as_deref().unwrap_or(call);
        let Some(tool) = tool else { return self.run_scripts(call, this).await };
        let ctx = ToolCtx { cwd: self.cwd.clone(), env: self.hooks.host.env(), cancel: stop.clone(), whole: in_script, printed: this.printed.clone() };
        tool.run(call.function.arguments_value(), &ctx).await
    }

    /// Run the scripts of a call, together. Their calls are shown, and pass the extensions, like others.
    fn run_scripts<'a>(&'a self, script: &'a ToolCall, this: &'a Call) -> BoxFuture<'a, ToolOutput> {
        async move {
            let Some(codes) = lua::scripts(&script.function.arguments) else {
                return ToolOutput::error("Give a list of Lua scripts: {\"scripts\": [\"print(1)\", ...]}");
            };
            let many = codes.len() > 1;
            // One script that does not parse must not leave the others half applied:
            // a lone script is parsed before it runs anyway, in `Engine::start`.
            if many && let Err(text) = lua::syntax(&codes) {
                return ToolOutput::error(text);
            }
            // Of the calls of all scripts: how many were made, and how many ended.
            let (made, ended) = (&AtomicUsize::new(0), &AtomicUsize::new(0));
            let runs = codes.into_iter().zip(1..).map(|(code, number)| async move {
                let in_turn = &Mutex::new(lua::InTurn::default());
                // Closes what the script shows once it ends or is stopped.
                let screen = &tokio::sync::Mutex::new(Screen::new(self.hooks.host.clone()));
                let mut output = lua::run(json!({"code": code}), &self.tools, &self.cwd, &self.lua, &this.stop, false, move |mut calls| async move {
                    if calls.iter().any(|call| call.name == ui::NAME) {
                        let [call] = &mut calls[..] else {
                            return calls.iter().map(|_| ToolOutput::error("dialogs and panels cannot be used with parallel")).collect();
                        };
                        let step = async { screen.lock().await.run(call.arguments.take()).await };
                        return vec![tokio::select! {
                            biased;
                            () = this.stop.cancelled() => ToolOutput::error("[Cancelled]"),
                            output = step => output,
                        }];
                    }
                    let started = Instant::now();
                    let shown: Vec<ToolCall> = calls
                        .iter()
                        .map(|call| {
                            let name = call.name.as_str().try_into().expect("the name of a tool");
                            let count = made.fetch_add(1, Ordering::Relaxed) + 1;
                            ToolCall::from_wire(format!("{}/{count}", script.id), ToolFunction::new(name, call.arguments.clone()))
                        })
                        .collect();
                    let results = join_all(shown.iter().map(|call| self.run_tool(call, false, self.hooks.host.start_call(call)))).await;
                    in_turn.lock().unwrap().add(&calls, started.elapsed());
                    let mut lines = this.made.lock().unwrap();
                    for (call, output) in calls.iter_mut().zip(&results) {
                        if many {
                            call.source = format!("script {number}, {}", call.source);
                        }
                        lua::log(&mut lines, ended.fetch_add(1, Ordering::Relaxed) + 1, call, output);
                    }
                    drop(lines);
                    results
                }).await;
                if let Some(note) = in_turn.lock().unwrap().note() {
                    if !output.text.ends_with('\n') {
                        output.text.push('\n');
                    }
                    output.text += &note;
                }
                if let Some(note) = screen.lock().await.diagnostics() {
                    if !output.text.is_empty() && !output.text.ends_with('\n') {
                        output.text.push('\n');
                    }
                    output.text += &note;
                    output.text.push('\n');
                }
                output
            });
            lua::joined(join_all(runs).await)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{AssistantContent, AssistantMessage};

    #[test]
    fn a_cut_never_separates_a_call_from_its_result() {
        let call = ToolCall::from_wire("1", rig_core::message::ToolFunction::new("read".try_into().unwrap(), serde_json::json!({})));
        let result = call.result(vec![ToolResultContent::text("x".repeat(400))]);
        let messages: Vec<Arc<Message>> = [
            Message::user("a".repeat(400)),
            Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(call)])),
            Message::User { content: vec![UserContent::ToolResult(result)] },
            Message::assistant("done"),
        ]
        .map(Arc::new)
        .into();
        assert_eq!(cut_point(&messages, 0), 4);
        assert_eq!(cut_point(&messages, 10), 3);
        // The result fits but its call does not.
        assert_eq!(cut_point(&messages, 112), 3);
        assert_eq!(cut_point(&messages, 130), 1);
        assert_eq!(cut_point(&messages, 1000), 0);
        // A prompt still to be answered stays, whatever its size.
        assert_eq!(cut_point(&messages[..1], 0), 0);
    }

    fn lua_call(script: &str) -> Vec<ToolCall> {
        let arguments = json!({"scripts": [script]});
        vec![ToolCall::from_wire("1", ToolFunction::new(lua::NAME.try_into().unwrap(), arguments))]
    }

    #[test]
    fn the_model_is_told_of_a_repeated_call_until_it_is_stuck() {
        let (mut habits, calls) = (Habits::default(), lua_call("bash('a; b')"));
        for time in 1..STUCK {
            assert!(!habits.stuck(&calls));
            let note = habits.ran(&calls, &[], Duration::ZERO);
            assert_eq!(note.contains(&format!("same call {time} times")), time >= REPEATED, "{time}: {note}");
        }
        assert!(habits.stuck(&calls));
        assert!(!habits.stuck(&lua_call("bash('c; d')")));
        assert!(!habits.stuck(&calls));
        habits.prompted();
        assert!(!habits.stuck(&calls));
        assert_eq!(habits.times, 1);
    }

    #[test]
    fn a_call_that_waits_does_not_count_as_repeated() {
        let (mut habits, calls) = (Habits::default(), lua_call("bash('a; b')"));
        for _ in 0..STUCK * 2 {
            assert!(!habits.stuck(&calls));
            assert_eq!(habits.ran(&calls, &[], WAITS), "");
        }
    }

    #[test]
    fn single_quick_calls_in_a_row_bring_a_note_each_few_times() {
        let mut habits = Habits::default();
        let mut next = |made: &str, took| {
            let calls = lua_call("print(read('a'))");
            habits.prompted();
            habits.stuck(&calls);
            habits.ran(&calls, &[made.to_owned()], took)
        };
        for reply in 1..=SINGLE * 2 {
            assert_eq!(next("read a", Duration::ZERO).contains("one call each"), reply % SINGLE == 0);
        }
        // A change, or a long one, starts the count anew.
        for (made, took) in [("write a", Duration::ZERO), ("edit a", Duration::ZERO), ("read a", WAITS)] {
            for _ in 1..SINGLE {
                assert_eq!(next("read a", Duration::ZERO), "");
            }
            assert_eq!(next(made, took), "");
        }
    }
}
