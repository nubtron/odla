//! Compiled-in extensions. To add one, implement [`Extension`] in a module here
//! and list it in [`BUILT_IN`], or in [`local`] in a fork; nothing is loaded from
//! elsewhere.
//!
//! One extension serves all sessions of the process, and lives as long as it.
//! What it does for a session goes through that session's [`Host`].

pub(crate) mod agents;
#[cfg(debug_assertions)]
mod answered;
mod continuations;
mod exit;
mod host;
mod local;
mod loop_guard;
mod pane_names;
pub mod panes;
mod pr_guard;
mod provider_colors;
mod recap;
mod redact;
pub mod terminal;
mod tmux;
mod topic;
pub mod triggers;
mod worktree_guard;

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, PanicHookInfo};
use std::path::Path;
use std::sync::{Arc, Once, OnceLock};

use async_trait::async_trait;
use tokio::sync::mpsc;
use uuid::Uuid;

pub use agents::{Activity, Agents, Asking, Claim, Claimed, Delivery, Peer, forked_from, is_child, parent_session, restart_others, started_by_another, startup_wait};
pub(crate) use host::{Held, hold};
pub use host::{Host, JOBS, ModelCall, RoleModel, RunningCall, State as SessionState, Waiting, woken};
pub use provider_colors::ProviderColors;
pub(crate) use provider_colors::hex as parse_color;
pub use redact::Redact;
pub(crate) use host::{Call, Running, State, from, go_to_background};

use crate::agent::Event;
use crate::decision::DecisionModel;
use crate::dialog::WaitReason;
use crate::mcp::auth::McpSignIn;
use crate::message::{Message, ToolCall};
use crate::model::{Effort, ModelError, Request, Turn};
use crate::settings::Settings;
use crate::tools::{Tool, ToolOutput};
use crate::view::Color;

// Where the panic on this thread happened, as the hook saw it: the payload of a
// panic alone does not say it. Set by the hook, taken by whoever catches it.
thread_local! {
    static PANICKED_AT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The hook that was there before [`ensure_panic_hook`], still called.
type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;
static REPLACED_HOOK: OnceLock<Hook> = OnceLock::new();

/// Note where a panic happens, once for the process, so a caught one can be
/// reported with its file and line. The old hook still runs: a panic nobody
/// catches looks as it did.
pub(crate) fn ensure_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = REPLACED_HOOK.set(std::panic::take_hook());
        std::panic::set_hook(Box::new(|info| {
            if let Some(at) = info.location() {
                let at = format!("{}:{}", at.file(), at.line());
                let _ = PANICKED_AT.try_with(|cell| *cell.borrow_mut() = Some(at));
            }
            if let Some(hook) = REPLACED_HOOK.get() {
                hook(info);
            }
        }));
    });
}

fn clear_panic() {
    let _ = PANICKED_AT.try_with(|cell| *cell.borrow_mut() = None);
}

/// What a panic payload says, with where it happened, bounded: it goes to the
/// model or the user, and a panic can carry a long text.
pub(crate) fn describe_crash(payload: &(dyn Any + Send)) -> String {
    let mut text = if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        String::from("an unknown panic")
    };
    if text.is_empty() {
        text = String::from("an unknown panic");
    }
    const MAX: usize = 240;
    if text.chars().count() > MAX {
        text = format!("{}…", text.chars().take(MAX).collect::<String>());
    }
    let at = PANICKED_AT.try_with(|cell| cell.borrow_mut().take()).ok().flatten();
    match at {
        Some(at) => format!("{text} ({at})"),
        None => text,
    }
}

/// A hook that crashed: tell the user once per extension, and say what happened
/// to the caller, who gives it the load the hook's answer would have carried.
fn crashed(host: &Host, extension: &dyn Extension, hook: &str, payload: Box<dyn Any + Send>) -> String {
    let what = describe_crash(&*payload);
    host.note_crash(extension.name(), hook, &what);
    what
}

/// Run a hook with a net under it. `Err` is what the panic said.
pub(crate) fn guard<R>(host: &Host, extension: &dyn Extension, hook: &str, run: impl FnOnce() -> R) -> Result<R, String> {
    ensure_panic_hook();
    clear_panic();
    match std::panic::catch_unwind(AssertUnwindSafe(run)) {
        Ok(done) => Ok(done),
        Err(payload) => Err(crashed(host, extension, hook, payload)),
    }
}

/// [`guard`] for a hook that is awaited, which is how the agent looks at calls.
/// Polling it by hand, rather than `catch_unwind` on the future: a hook's
/// future is a boxed trait object, which is not `UnwindSafe`, but polling
/// it is only a closure, which [`AssertUnwindSafe`] covers.
pub(crate) async fn guard_async<R>(host: &Host, extension: &dyn Extension, hook: &str, future: impl Future<Output = R>) -> Result<R, String> {
    ensure_panic_hook();
    clear_panic();
    let mut future = Box::pin(future);
    futures::future::poll_fn(|cx| match std::panic::catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
        Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
        Ok(std::task::Poll::Ready(done)) => std::task::Poll::Ready(Ok(done)),
        Err(payload) => std::task::Poll::Ready(Err(crashed(host, extension, hook, payload))),
    })
    .await
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// Skip the call and give the model this reason.
    Block(String),
    /// Run it with this instead. Extensions after this one see the new call.
    Change(Box<ToolCall>),
}

/// A command that the user types after `/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub about: &'static str,
}

/// A saved assistant message being rendered in the interface.
#[derive(Clone, Copy, Debug)]
pub struct ShownReply<'a> {
    /// The message text as Markdown, with any changes by earlier extensions.
    pub markdown: &'a str,
    /// The entry in this session's file, both live and on replay.
    pub id: Uuid,
    /// The message requests tools, rather than just answering with text.
    pub has_tool_calls: bool,
    /// On replay, the earlier messages on the selected branch, in order,
    /// including those not shown. Compacted history appears as a summary.
    /// `None` when showing a live reply.
    pub replay_before: Option<&'a [Arc<Message>]>,
}

/// The last reply to a user prompt, just before the agent becomes idle.
#[derive(Clone, Copy)]
pub struct Settling<'a> {
    pub prompt: &'a str,
    pub reply: &'a Message,
    pub used_tools: bool,
    pub tools: &'a [String],
    pub decisions: Option<&'a DecisionModel>,
    pub(crate) log: &'a crate::compaction::Log,
    pub(crate) reply_id: Uuid,
}

/// All methods do nothing unless implemented.
///
/// While a session runs, Odla calls these hooks under a guard: a panic in one is caught, told
/// to the user once per extension, and that hook is skipped for this call.
/// In [`Self::tool_call`] and [`Self::user_command`] the call is refused
/// instead, so a crashed guard cannot let through what it was to refuse.
/// Work an extension spawns with [`Host::spawn`] is not guarded that way.
///
/// The agent runs on one thread, along with the interface. So work that takes
/// long goes to [`Host::spawn`], and what blocks to `tokio::task::spawn_blocking`.
///
/// It is [`Any`] for [`Host::extension`].
#[async_trait]
pub trait Extension: Any + Send + Sync {
    /// Also the name of its settings in `init.lua`.
    fn name(&self) -> &'static str;

    /// Asked for once by each agent.
    fn tools(&self, _host: &Host) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    fn commands(&self) -> &'static [CommandSpec] {
        &[]
    }

    /// Run one of [`Self::commands`]. The user sees what it returns. The agent
    /// does not wait for it.
    async fn command(&self, _name: &str, _arguments: &str, _host: &Host) -> anyhow::Result<String> {
        Ok(String::new())
    }

    /// Keys to suggest, in the form of `keys` in `init.lua`, such as
    /// `("alt+r", "/recap")` for one of [`Self::commands`]. They work in the prompt,
    /// unless the user or odla itself uses the key for something else.
    fn keys(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// A session is opened, a new one or an old one. This comes once until it is left,
    /// for which there is [`Host::when_left`].
    fn session_start(&self, _session_id: &str, _cwd: &Path, _host: &Host) {}

    /// Another agent goes on with the session, as after a change of the model. What the
    /// last one was told and had not taken up is lost.
    fn agent_replaced(&self, _host: &Host) {}

    /// See all that the agent does, each part of a reply included. This is not
    /// async so that it cannot make the agent wait.
    fn on_event(&self, _event: &Event, _host: &Host) {}

    /// See what is sent to a model, as all extensions left it: the next request of the
    /// conversation, a summary, `ask`, or what an extension asks. Only questions to
    /// decision models do not come here. Like [`Self::on_event`], this must be quick.
    fn model_called(&self, _call: &ModelCall, _request: &Request, _host: &Host) {}

    /// The end of that call: the whole reply with what it took, or why there is none.
    /// It does not come for a call that is stopped, as by the user. What was spent in
    /// all is easier to get from [`Event::Used`], which comes after this.
    fn model_replied(&self, _call: &ModelCall, _result: &Result<Turn, ModelError>, _host: &Host) {}

    /// Other Markdown to show for a completed assistant message, such as with links
    /// added. Extensions after this one get that. The session and model keep the original.
    ///
    /// Called before the message goes into scrollback, also on replay. The host already
    /// belongs to the session being shown. The interface waits for this, so be quick.
    fn show_reply(&self, _reply: ShownReply<'_>, _host: &Host) -> Option<String> {
        None
    }

    /// A shorter display of a prompt from this extension. The model sees it in full.
    fn wake_preview<'a>(&self, text: &'a str) -> &'a str {
        text
    }

    /// The front end has finished processing a turn and has no prompts pending.
    fn foreground_idle(&self, _host: &Host) {}

    /// Why the session must stay awake, if this extension still needs it.
    async fn before_sleep(&self, _host: &Host) -> anyhow::Result<()> {
        Ok(())
    }

    /// The colour `provider` (the part before `/` in a model name) is shown in,
    /// such as in the status bar and the list of models. The first extension to
    /// give one wins; `None` leaves it to the interface.
    fn provider_color(&self, _provider: &str) -> Option<Color> {
        None
    }

    /// A human-readable name for the terminal pane `pane` (such as `%5`), where a
    /// bare id would mean little: its window, what runs there, or the task of
    /// the agent in it. The first extension to give one wins; `None` leaves the
    /// id as it is. The interface asks while it draws, so this must be quick:
    /// answer from what has been gathered, as [`pane_names`](Extension::pane_names)
    /// gathers it, not by asking the workspace here. The session and the model
    /// keep the id; only the showing gains the name.
    fn pane_name(&self, _pane: &str, _host: &Host) -> Option<String> {
        None
    }

    /// Gather the names of `panes` now, for each one this extension can name. What is shown mentions an id (`%5`), so only those are looked at, and only when mentioned. Remember what is found, for [`pane_name`](Extension::pane_name) to answer from while drawing; leave a pane with no name yet unremembered, so a later ask may find one.
    async fn pane_names(&self, _panes: &[String], _host: &Host) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    // The agent waits for these, one extension after another, until the user
    // stops the work.

    /// Change a request before it is sent. The saved history is unaffected.
    async fn before_request(&self, _request: &mut Request) {}

    /// The first extension to block a call wins.
    /// This can ask the user, with [`Host::ask`] or [`Host::dialog`].
    /// The tool is the registered implementation, when there is one. Lua itself
    /// and MCP calls made by extensions have no registered tool here.
    async fn tool_call(&self, _call: &ToolCall, _tool: Option<&dyn Tool>, _host: &Host) -> Decision {
        Decision::Allow
    }

    async fn tool_result(&self, _call: &ToolCall, _output: &mut ToolOutput, _host: &Host) {}

    /// Suggest one more step before going idle. The first suggestion wins. A new
    /// prompt or cancellation cuts this short, and the suggestion is not judged again.
    async fn before_settle(&self, _turn: Settling<'_>, _host: &Host) -> Option<String> {
        None
    }

    /// The user runs `command` with `!`. An error is shown instead of running it. The
    /// agent does not wait for this, but the command does, until the user stops it.
    async fn user_command(&self, _command: &str, _host: &Host) -> Result<(), String> {
        Ok(())
    }

    /// A sign-in to a server is waiting for its answer from a browser. Offered
    /// once, with the server and the page to open. Take `sign_in.answer()` to
    /// carry it — to a browser on another computer, say, through a helper —
    /// and send the address it ends at, whole or from the path. The first to
    /// take it wins; the listener on this computer and a paste race it. This
    /// must be quick: spawn the carrying, as at `session_start`.
    fn mcp_sign_in(&self, _sign_in: &mut McpSignIn, _host: &Host) {}
}

/// Makes an extension from its settings. `None` when it has no use here.
type Load = fn(&Loader) -> anyhow::Result<Option<Arc<dyn Extension>>>;

const BUILT_IN: &[(&str, Load)] = &[
    (agents::NAME, agents::load),
    (triggers::NAME, triggers::load),
    (continuations::NAME, continuations::load),
    (loop_guard::NAME, loop_guard::load),
    (topic::NAME, topic::load),
    (recap::NAME, recap::load),
    (pr_guard::NAME, pr_guard::load),
    (worktree_guard::NAME, worktree_guard::load),
    (provider_colors::NAME, provider_colors::load),
    (redact::NAME, redact::load),
    (pane_names::NAME, pane_names::load),
    (exit::NAME, exit::load),
];
/// A stand-in that answers sign-ins from a socket, for the tests in `odla-cli`.
#[cfg(debug_assertions)]
const TEST_HOOKS: &[(&str, Load)] = &[(answered::NAME, answered::load)];
#[cfg(not(debug_assertions))]
const TEST_HOOKS: &[(&str, Load)] = &[];

/// Those that forbid something. When the file with the settings cannot be read, they
/// are on, and see to it that nothing gets past them.
pub(crate) const STRICT: &[&str] = &[pr_guard::NAME];

/// What an extension can go by when it is made.
pub struct Loader<'a> {
    settings: &'a Settings,
    name: &'static str,
    /// Whether the session goes on between prompts, so that something can still
    /// happen after a reply.
    pub interactive: bool,
    /// The type of agent that this odla is, such as `scout`, or one of `agents` in
    /// `init.lua`. `None` for an ordinary one.
    pub agent: Option<&'a str>,
    /// The types of agents there are, `main` included.
    pub types: &'a [&'a str],
}

impl Loader<'_> {
    /// The extension's own settings. Those not in the file have their defaults.
    pub fn settings<T: serde::de::DeserializeOwned + Default>(&self) -> anyhow::Result<T> {
        self.settings.of(self.name)
    }

    /// Whether this extension is set at all, as opposed to left at its default.
    pub fn is_set(&self) -> bool {
        self.settings.extension_set(self.name)
    }
}

const TERMINAL_WORKSPACES: &[(&str, terminal::Detect)] = &[(tmux::NAME, tmux::detect)];

fn terminal_workspaces() -> impl Iterator<Item = (&'static str, terminal::Detect)> {
    local::TERMINAL_WORKSPACES.iter().chain(TERMINAL_WORKSPACES).copied()
}

fn process_running(pid: u32) -> bool {
    crate::sys::is_alive(pid)
}

/// Use the selected workspace adapter, or detect the first enabled one.
pub async fn detect_terminal_workspace(settings: &Settings) -> anyhow::Result<Option<Arc<dyn terminal::TerminalWorkspace>>> {
    let selected = settings.terminal_workspace()?;
    if selected == "none" {
        return Ok(None);
    }
    anyhow::ensure!(
        selected == "auto" || terminal_workspaces().any(|(name, _)| name == selected),
        "init.lua: unknown terminal_workspace `{selected}`",
    );
    for (name, detect) in terminal_workspaces() {
        if (selected == "auto" || name == selected)
            && settings.enabled(name, false)
            && let Some(workspace) = detect(settings).await
        {
            return Ok(Some(workspace));
        }
    }
    Ok(None)
}

/// Load the extensions shared by all front ends.
pub fn load(settings: &Settings, interactive: bool, agent: Option<&str>, types: &[&str]) -> (Vec<Arc<dyn Extension>>, Vec<String>) {
    let mut found = Vec::new();
    let names = BUILT_IN.iter().chain(local::LOCAL).chain(TEST_HOOKS).map(|(name, _)| *name);
    let mut problems = settings.problems(names.chain(terminal_workspaces().map(|(name, _)| name)));
    for (name, load) in BUILT_IN.iter().chain(local::LOCAL).chain(TEST_HOOKS) {
        if !settings.enabled(name, STRICT.contains(name)) {
            continue;
        }
        match load(&Loader { settings, name, interactive, agent, types }) {
            Ok(extension) => found.extend(extension),
            Err(error) => problems.push(format!("The extension {name} is off: {error:#}")),
        }
    }
    (found, problems)
}

/// Each has a host with its name.
pub(crate) type Loaded = [(Arc<dyn Extension>, Host)];

tokio::task_local! {
    /// Set while an extension looks at a call or its result. A call that it makes for
    /// that would be looked at in turn, without an end.
    static LOOKING: ();
}

/// The call to run, if it is another one, or why it may not run.
async fn tool_call(all: &Loaded, call: &ToolCall, tool: Option<&dyn Tool>) -> Result<Option<Box<ToolCall>>, String> {
    let mut changed: Option<Box<ToolCall>> = None;
    for (extension, host) in all {
        // A crash here blocks the call: letting it through could be the one
        // call a guarding extension exists to refuse.
        let decision = match guard_async(host, &**extension, "tool_call", LOOKING.scope((), extension.tool_call(changed.as_deref().unwrap_or(call), tool, host))).await {
            Ok(decision) => decision,
            Err(what) => return Err(format!("The extension {} crashed while looking at this call: {what}", extension.name())),
        };
        match decision {
            Decision::Allow => {}
            Decision::Block(reason) => return Err(reason),
            Decision::Change(call) => changed = Some(call),
        }
    }
    Ok(changed)
}

async fn tool_result(all: &Loaded, call: &ToolCall, output: &mut ToolOutput) {
    for (extension, host) in all {
        // What the hook changed before it crashed stays changed; the result
        // itself is the tool's, and goes on to the next extension.
        let _ = guard_async(host, &**extension, "tool_result", LOOKING.scope((), extension.tool_result(call, output, host))).await;
    }
}

/// See [`Extension::show_reply`]. `None` when no extension changes it. A pane
/// id that an extension names with [`Extension::pane_name`] is shown with its
/// name, after the extensions have had their say, so that no extension has to
/// rewrite a reply to do it.
pub(crate) fn show_reply(all: &Loaded, reply: ShownReply<'_>) -> Option<String> {
    if reply.markdown.trim().is_empty() {
        return None;
    }
    let mut shown: Option<String> = None;
    for (extension, host) in all {
        let changed = guard(host, &**extension, "show_reply", || extension.show_reply(ShownReply { markdown: shown.as_deref().unwrap_or(reply.markdown), ..reply }, host));
        if let Ok(Some(changed)) = changed {
            shown = Some(changed);
        }
    }
    let Some((_, host)) = all.first() else { return shown };
    let base = shown.as_deref().unwrap_or(reply.markdown);
    let named = expand_pane_names(base, |pane| host.pane_name(pane));
    if named != base { Some(named) } else { shown }
}

/// The pane ids mentioned in `markdown`, each once, in the order seen. A `%` that is part of a word or of a number, as in `100%`, is not an id, as in [`expand_pane_names`].
pub fn pane_ids(markdown: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut prev: Option<char> = None;
    let mut rest = markdown;
    while let Some(c) = rest.chars().next() {
        if c == '%' && prev.is_none_or(|p| !(p.is_alphanumeric() || p == '%' || p == '_')) {
            let digits = rest[1..].bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 {
                let pane = &rest[..digits + 1];
                if !ids.iter().any(|id: &String| id == pane) {
                    ids.push(pane.to_owned());
                }
                // As when the id is shown with its name, so a following `%` starts an id.
                prev = Some(')');
                rest = &rest[digits + 1..];
                continue;
            }
        }
        prev = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    ids
}

/// `markdown` with each pane id that `name` names shown as `name (%id)`: the id
/// stays, so that it can still be copied into a command. A `%` that is part of
/// a word or of a number, as in `100%`, is not an id.
pub(crate) fn expand_pane_names(markdown: &str, name: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut prev: Option<char> = None;
    let mut rest = markdown;
    while let Some(c) = rest.chars().next() {
        if c == '%' && prev.is_none_or(|p| !(p.is_alphanumeric() || p == '%' || p == '_')) {
            let digits = rest[1..].bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 {
                let pane = &rest[..digits + 1];
                if let Some(label) = name(pane).filter(|label| !label.is_empty() && label != pane) {
                    out.push_str(&label);
                    out.push_str(" (");
                    out.push_str(pane);
                    out.push(')');
                    prev = Some(')');
                    rest = &rest[digits + 1..];
                    continue;
                }
            }
        }
        out.push(c);
        prev = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// The extensions of one agent, and the way for its events to the front end.
#[derive(Clone)]
pub(crate) struct Hooks {
    pub all: Arc<Loaded>,
    pub host: Host,
    events: mpsc::UnboundedSender<Event>,
}

impl Hooks {
    pub fn new(extensions: &[Arc<dyn Extension>], host: &Host, events: mpsc::UnboundedSender<Event>) -> Self {
        let all: Arc<Loaded> = extensions.iter().map(|one| (Arc::clone(one), host.named(one.name()))).collect();
        host.watched_by(Arc::downgrade(&all));
        Self { all, host: host.clone(), events }
    }

    pub fn emit(&self, event: Event) {
        for (extension, host) in &*self.all {
            let _ = guard(host, &**extension, "on_event", || extension.on_event(&event, host));
        }
        let _ = self.events.send(event);
    }

    /// The cost stays as it is.
    pub fn set_state(&self, state: State) {
        self.host.change_state(&self.events, |old| *old = State { cost: old.cost, ..state });
    }

    pub fn set_effort(&self, effort: Effort) {
        self.host.change_state(&self.events, |state| state.effort = effort);
    }

    pub fn front_end_wait(&self, reason: Option<WaitReason>) {
        self.host.front_end_wait(&self.events, reason);
    }

    pub fn tools(&self) -> impl Iterator<Item = Arc<dyn Tool>> {
        self.all.iter().flat_map(|(extension, host)| guard(host, &**extension, "tools", || extension.tools(host)).unwrap_or_default().into_iter()).collect::<Vec<_>>().into_iter()
    }

    pub fn commands(&self) -> Vec<CommandSpec> {
        self.all.iter().flat_map(|(extension, host)| guard(host, &**extension, "commands", || extension.commands()).unwrap_or_default().iter().copied()).collect()
    }

    pub fn session_start(&self, session_id: &str, cwd: &Path) {
        let Some(is_new) = self.host.starts(&self.events, session_id) else { return };
        for (extension, host) in &*self.all {
            if is_new {
                let _ = guard(host, &**extension, "session_start", || extension.session_start(session_id, cwd, host));
            } else {
                let _ = guard(host, &**extension, "agent_replaced", || extension.agent_replaced(host));
            }
        }
    }

    pub fn command(&self, name: String, arguments: String) {
        let found = self.all.iter().find(|(extension, host)| guard(host, &**extension, "commands", || extension.commands()).is_ok_and(|specs| specs.iter().any(|spec| spec.name == name)));
        let Some((extension, host)) = found.cloned() else {
            return self.emit(Event::Warning(format!("There is no command /{name}.")));
        };
        host.clone().spawn(async move {
            // Through the host, as the command may have changed the model, and so the agent.
            match guard_async(&host, &*extension, "command", extension.command(&name, &arguments, &host)).await {
                Ok(Ok(text)) if text.is_empty() => {}
                Ok(Ok(text)) => host.tell(Event::Note(text)),
                Ok(Err(error)) => host.tell(Event::Warning(format!("{error:#}"))),
                Err(what) => host.tell(Event::Warning(format!("The extension {} crashed in /{name}: {what}", extension.name()))),
            }
        });
    }

    pub async fn before_request(&self, request: &mut Request) {
        for (extension, host) in &*self.all {
            let _ = guard_async(host, &**extension, "before_request", extension.before_request(request)).await;
        }
    }

    pub async fn before_settle(&self, turn: Settling<'_>) -> Option<String> {
        for (extension, host) in &*self.all {
            if let Ok(Some(text)) = guard_async(host, &**extension, "before_settle", extension.before_settle(turn, host)).await {
                return Some(from(extension.name(), &text));
            }
        }
        None
    }

    /// See [`tool_call`].
    pub async fn tool_call(&self, call: &ToolCall, tool: Option<&dyn Tool>) -> Result<Option<Box<ToolCall>>, String> {
        tool_call(&self.all, call, tool).await
    }

    pub async fn tool_result(&self, call: &ToolCall, output: &mut ToolOutput) {
        tool_result(&self.all, call, output).await;
    }

    pub async fn user_command(&self, command: &str) -> Result<(), String> {
        for (extension, host) in &*self.all {
            // A crash refuses the command, as a hook that meant to refuse it would.
            match guard_async(host, &**extension, "user_command", extension.user_command(command, host)).await {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => return Err(reason),
                Err(what) => return Err(format!("The extension {} crashed while looking at this command: {what}", extension.name())),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{expand_pane_names, pane_ids};
    use std::collections::BTreeMap;

    #[test]
    fn a_named_pane_is_shown_with_its_name_and_its_id() {
        let names = BTreeMap::from([("%113".to_owned(), "intel-quota".to_owned())]);
        let name = |pane: &str| names.get(pane).cloned();
        assert_eq!(expand_pane_names("in %113, not %9", name), "in intel-quota (%113), not %9");
        // A `%` that is part of a number or a word is not an id.
        assert_eq!(expand_pane_names("100% and a%113 and %%113 and (%113)", name), "100% and a%113 and %%113 and (intel-quota (%113))");
        // The ids to gather for that text are the ones expansion would name, each once.
        assert_eq!(pane_ids("100% and a%113 and %%113 and (%113) and %9 again %9"), ["%113", "%9"]);
    }
}
