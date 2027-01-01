//! The interactive terminal interface.

mod answers;
pub mod approval;
mod clipboard;
mod chart;
mod code;
#[cfg(windows)]
mod console;
mod dialog;
mod editor;
#[cfg(windows)]
pub mod handover;
mod keys;
mod logo;
mod look;
mod lua;
mod markdown;
mod menu;
mod picker;
mod printed;
mod reload;
mod screen;
mod shell;
mod sleep;
mod status;
mod text;
mod trust;
mod view;

use std::collections::BTreeMap;
use std::io::{Stdout, Write, stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event as Input, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEvent,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, poll, read,
};
use crossterm::{cursor, execute, terminal};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::agent::{Agent, Command, Event, Outcome, PromptKind, Why};
use odla_core::message::{AssistantContent, AssistantMessage, Message, ToolCall, UserContent};
use odla_core::mcp::Server;
use odla_core::model::{Delta, Effort};
use odla_core::config::{Config, ModelConfig};
use odla_core::context;
use odla_core::dialog::{Input as DialogInput, Shown as DialogShown, Step, WaitReason};
use odla_core::duration;
use odla_core::extension::{JOBS, ShownReply, is_child, restart_others, startup_wait, woken};
use odla_core::session::{InUse, Session, TreeNode, branch_message, branch_summary, is_summary, ran};
use odla_core::settings::Settings;
use odla_core::skills;
use odla_core::sys::Signals;
use odla_core::tools::ToolOutput;
use odla_core::view::{Place, View};
use tokio::sync::mpsc;

use crate::{Asked, Setup, context_window, model_infos, not_restored, open_page};
use answers::Answers;
use editor::Editor;
use keys::{Action, Binding, Keys};
use look::{BLUE, CORAL, GOLD};
use menu::Menu;
use picker::{Choice, Picker, ServerAction, ServerRow};
use printed::{Item, Output, Printed, Row};
pub use printed::Shows;
use screen::Screen;
pub use sleep::{Woken, take_draft};
use sleep::Seen;
use status::Speed;
use text::{clean, wrap};
use approval::Approval;
use trust::{Answer, Question};
use view::Panels;

const FRAME: Duration = Duration::from_millis(33);
/// How long the width must stay the same before everything is printed again, so
/// that dragging the border of a pane does it once.
const SETTLE: Duration = Duration::from_millis(100);
/// How often to look whether keys are still listened for.
#[cfg(windows)]
const LISTEN: Duration = Duration::from_millis(250);
const SPIN: Duration = Duration::from_millis(120);
/// How long nothing has to happen before a restart that another odla asked for.
const QUIET: Duration = Duration::from_secs(1);
/// The o of odla, rolling.
const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];
/// How many of them show calls that run at the same time; more are a number.
const SPINNERS: usize = 8;
/// How long the last finished call stays in compact view, grey, when no
/// other call is running.
const RECENT: Duration = Duration::from_secs(10);
const RECENT_FADE: Duration = Duration::from_millis(150);
const OUTPUT_ROWS: usize = 5;
/// Of a command that the user ran, to see what it says.
const SHELL_ROWS: usize = 50;
/// Of what a tool shows of its result, such as a diff.
const VIEW_ROWS: usize = 16;
/// Characters kept of a line that is shown in a few rows at most.
const LINE_CHARS: usize = 4096;

const NO_EFFORT: &str = "Odla sends this model no effort.";

pub enum Start {
    New,
    Open(Box<Session>, Vec<Message>),
    /// What the user asked for goes before what the session used.
    Pick(Asked),
}

/// What this process was until now.
pub enum Before {
    Nothing,
    /// Reloaded, and whether another odla asked for it: such a reload says nothing.
    Reload(bool),
    /// Asleep, and whether woken only for a new size: wrap again, then sleep again.
    Asleep(Seen, bool),
}

/// Puts the terminal back, also when the program panics.
struct RawMode {
    tmux: bool,
}

impl RawMode {
    fn enter() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self { tmux: std::env::var_os("TMUX").is_some() };
        let mut out = stdout().lock();
        execute!(out, EnableBracketedPaste, cursor::Hide)?;
        // Request distinct modified Enter keys without waiting for a terminal
        // response. Older terminals ignore this; Ctrl+J still works there.
        if guard.tmux {
            out.write_all(b"\x1b[>4;1m")?;
            out.flush()?;
        } else if cfg!(unix) {
            // On Windows crossterm refuses this. Keys come with all their modifiers there.
            execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        }
        Ok(guard)
    }
}

impl RawMode {
    /// What `enter` turned on, off again.
    fn restore(tmux: bool) {
        let mut out = stdout().lock();
        if tmux {
            let _ = out.write_all(b"\x1b[>4;0m");
        } else if cfg!(unix) {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, DisableBracketedPaste, DisableMouseCapture, cursor::Show);
        drop(out);
        let _ = terminal::disable_raw_mode();
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        Self::restore(self.tmux);
        println!();
    }
}

/// A woken odla starts in the terminal its sleeping self left: cursor hidden and
/// bracketed paste on, as the ghost waited. If it ends before the interface
/// starts and puts the terminal back itself, this does it instead.
pub struct WakeGuard {
    tmux: bool,
    armed: bool,
}

impl WakeGuard {
    pub fn new() -> Self {
        Self { tmux: std::env::var_os("TMUX").is_some(), armed: true }
    }

    /// The interface has the terminal now, and puts it back itself.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        if self.armed {
            RawMode::restore(self.tmux);
            println!();
        }
    }
}

type Inputs = mpsc::UnboundedReceiver<std::io::Result<Input>>;

/// Read what is typed on a thread of its own. Once the terminal is gone, crossterm
/// never returns from reading it, and here that must not keep a signal from ending
/// odla. Its `EventStream` reads on the thread that polls it.
fn read_inputs() -> (Inputs, std::thread::JoinHandle<()>) {
    let (tx, inputs) = mpsc::unbounded_channel();
    let reader = std::thread::spawn(move || {
        #[cfg(windows)]
        let mut console = console::Console::default();
        loop {
            // Ends once nobody listens: an odla that waits for the next one must not
            // take its keys.
            #[cfg(windows)]
            while matches!(poll(LISTEN), Ok(false)) {
                if tx.is_closed() {
                    return;
                }
            }
            #[cfg(windows)]
            let input = console.next();
            #[cfg(unix)]
            let input = read().map(|input| [input]);
            let sent = match input {
                Ok(inputs) => inputs.into_iter().all(|input| tx.send(Ok(input)).is_ok()),
                Err(error) => tx.send(Err(error)).is_ok_and(|()| false),
            };
            if !sent {
                break;
            }
        }
    });
    (inputs, reader)
}

pub async fn run(mut setup: Setup, start: Start, prompt: Option<String>, draft: Option<String>, before: Before) -> anyhow::Result<()> {
    let mut raw = RawMode::enter()?;
    let mut screen = Screen::new(stdout());
    // Before the thread that reads inputs starts: it owns crossterm's reader
    // after that, and this asks the terminal itself. Where the cursor rests
    // says where mouse input in a dialog falls, see `Screen::draw`.
    if let Ok((_, row)) = cursor::position() {
        screen.resume_row(usize::from(row));
    }
    let mut signals = Signals::new()?;
    let asks = setup.unanswered() && !is_child();
    // Keys typed before the question can be seen are no answer to it.
    while asks && poll(Duration::ZERO)? {
        read()?;
    }
    let (mut inputs, reader) = read_inputs();
    let mut problem = None;
    if asks {
        let cwd = setup.cwd.clone();
        let session = match &start { Start::Open(session, _) => Some(session.id.as_str()), _ => None };
        let pane = setup.shared.panes.as_ref().map(|panes| panes.workspace().current_pane().to_owned());
        let answered = startup_wait(&cwd, session, pane.as_deref(), WaitReason::Trust, async {
            tokio::select! {
                answered = ask(&mut setup, &mut screen, &mut inputs) => answered,
                _ = &mut signals.hangup => Ok(false),
                _ = &mut signals.terminate => Ok(false),
            }
        }).await;
        match answered {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => problem = Some(error),
        }
    }
    let mut app = App::new(setup)?;
    if let Some(error) = problem {
        app.note(&format!("{error:#}"), Style::new().fg(Color::Red));
    }
    // After a reload the terminal still has it, and an agent that another one started
    // has nobody to greet.
    if matches!((&start, &before), (Start::New, Before::Nothing)) && !is_child() {
        app.logo(prompt.is_none() && draft.is_none());
    }
    let by_other = matches!(before, Before::Reload(true));
    app.show_context(!matches!(before, Before::Asleep(..)), !by_other);
    // What is noted above is not the replay's. A process that replaces this one
    // in the same terminal, as a reload does, drops the replay and keeps these:
    // the terminal still has the history, printed by the process before it.
    let noted = app.done.len();
    match start {
        Start::New => {}
        Start::Open(session, history) => {
            // Names for the pane ids the replay mentions, gathered now, so showing them does not ask the workspace while drawing.
            let mut ids = Vec::new();
            for message in &history {
                if let Message::Assistant(assistant) = message {
                    ids.extend(odla_core::extension::pane_ids(&reply_markdown(assistant)));
                }
            }
            app.agent.pane_names(&ids).await;
            app.open(App::agent_config(&app.setup)?, *session, history);
        }
        Start::Pick(asked) => app.pick(asked)?,
    }
    let resized = matches!(before, Before::Asleep(_, true));
    match before {
        Before::Nothing => {}
        Before::Reload(by_other) => {
            app.done.drain(noted..);
            if !by_other {
                app.note("Reloaded Odla.", dim());
            }
            #[cfg(unix)]
            if let Some((build, quick)) = reload::without_ghost(&app.setup.cwd) {
                app.reload = Some(Reload { build, quick, all: false, force: false, by_model: false, only_ghost: true });
            }
        }
        Before::Asleep(Seen { width, live }, _) => {
            // All of it is there, unless it has to be wrapped again for another width.
            app.take_done();
            app.width = width;
            screen.resume(live);
            // What is wrong since sleeping is not on the terminal yet.
            if !app.setup.shared.problems.is_empty() {
                let problems = app.setup.shared.problems.join("\n");
                app.note(&problems, Style::new().fg(Color::Yellow));
            }
            if let Some(waiting) = approval::waiting() {
                app.add(Item::Changes(waiting));
            }
        }
    }
    if let Some(prompt) = prompt {
        app.send(PromptKind::Steering, prompt);
    }
    if let Some(draft) = draft {
        app.editor.set(&draft);
    }
    app.draw(&mut screen)?;
    if resized {
        // Woken only to wrap again for the new size. Once that is drawn, sleep again,
        // unless a key or a message arrived meanwhile, which sleep() does instead.
        if app.reflow_at.is_some() {
            until(app.reflow_at).await;
            app.draw(&mut screen)?;
        }
        // sleep() stays awake if a key or an event arrived meanwhile; one of those may
        // be from starting, so try again while it is still free to sleep.
        for _ in 0..3 {
            if !app.can_sleep() || app.sleep(&raw, &mut screen, &mut inputs).await.is_err() {
                break;
            }
        }
    }
    let mut drawn = Instant::now();
    let mut dirty = false;
    while !app.quit {
        let wait = if dirty { Some(FRAME) } else { app.working.map(|_| SPIN).or_else(|| app.moves()) };
        let next = wait.map(|wait| drawn + wait).into_iter().chain(app.reflow_at).chain(app.recent_at).chain(app.jobs_at).min();
        // All that happens is drawn.
        let sleep = app.setup.sleep_after.filter(|_| !dirty && app.can_sleep()).map(|after| drawn + after);
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Ok(input)) => app.input(input)?,
                // The terminal is gone.
                Some(Err(_)) | None => return Ok(()),
            },
            event = app.agent.next() => match event {
                Some(event) => {
                    // Names for the pane ids this reply mentions, gathered now, so showing it does not ask the workspace while drawing.
                    if let Event::Reply { message, .. } = &event
                        && let Message::Assistant(assistant) = message.as_ref()
                    {
                        let text = reply_markdown(assistant);
                        app.agent.pane_names(&odla_core::extension::pane_ids(&text)).await;
                    }
                    app.event(event)
                }
                None => anyhow::bail!("the agent stopped unexpectedly"),
            },
            () = until(next) => {
                app.draw(&mut screen)?;
                drawn = Instant::now();
                dirty = false;
                continue;
            }
            () = until(sleep) => app.sleepy = Some(false),
            () = tokio::time::sleep(QUIET), if app.restart.is_some() || app.reload.is_some() => {
                if app.reload.is_some() {
                    // Nobody is typing, so a draft can go along.
                    let ready = app.is_idle();
                    app.try_reload(ready);
                } else if !app.can_restart() {
                    continue;
                }
                if app.reload.is_none() && let Some((binary, asked)) = app.restart.take() {
                    match restart(raw, &mut app, &mut screen, &binary, asked).await? {
                        Some(still) => raw = still,
                        None => return handed_over(inputs, reader),
                    }
                }
            }
            _ = &mut signals.hangup => return Ok(()),
            _ = &mut signals.terminate => break,
        }
        if let Some(Reload { build, quick, all, force, only_ghost, .. }) = app.build.take() {
            app.building = Some(Instant::now());
            app.draw(&mut screen)?;
            let installed = wait_install(&mut app, &mut screen, &mut inputs, &mut signals, &build, quick).await?;
            app.building = None;
            match installed {
                Waited::Gone => return Ok(()),
                Waited::Cancelled => app.note("Reload cancelled.", dim()),
                Waited::Done(Ok(_)) if only_ghost => {}
                Waited::Done(Ok(binary)) => {
                    if all {
                        let (told, missed) = restart_others(&binary).await;
                        app.note(&format!("{told} other sessions reload once they are free."), dim());
                        if missed > 0 {
                            app.note(&format!("{missed} did not answer; use /reload there."), Style::new().fg(Color::Yellow));
                        }
                    }
                    if force {
                        match restart(raw, &mut app, &mut screen, &binary, true).await? {
                            Some(still) => raw = still,
                            None => return handed_over(inputs, reader),
                        }
                    } else {
                        // What came in during the build, such as a trigger,
                        // may have started a turn.
                        app.restart = Some((binary, true));
                    }
                }
                Waited::Done(Err(error)) => app.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
            }
        }
        if let Some(asked) = app.sleepy.take()
            && let Err(error) = app.sleep(&raw, &mut screen, &mut inputs).await
            && asked
        {
            app.note(&format!("Not now: {error:#}."), Style::new().fg(Color::Yellow));
        }
        if std::mem::take(&mut app.paste_image) {
            match clipboard::image().await {
                Ok(Some(path)) => app.editor.paste(&format!("{} ", path.display())),
                Ok(None) => app.note("There is no image in the clipboard.", dim()),
                Err(error) => app.note(&format!("Could not get the clipboard's image: {error:#}"), Style::new().fg(Color::Red)),
            }
        }
        if let Some(server) = app.login.take() {
            match sign_in(&mut app, &mut screen, &mut inputs, &mut signals, &server).await? {
                Waited::Gone => return Ok(()),
                Waited::Done(Ok(())) => app.note(&format!("Signed in to {}.", server.name), dim()),
                Waited::Done(Err(error)) => app.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                Waited::Cancelled => app.note("Not signed in.", dim()),
            }
        }
        dirty = true;
    }
    let done = app.take_done();
    screen.draw(terminal::size()?, &done, &[])?;
    drop(raw);
    // A session without a prompt has no file.
    if app.session.exists() {
        let name = Session::name(&app.setup.cwd, &app.session);
        // An id needs no quotes.
        let name = if name == app.session {
            String::from_utf8_lossy(&odla_core::tools::shell_quote(name.as_os_str())).into_owned()
        } else {
            name.display().to_string()
        };
        let more: String = app.setup.shared.arguments().map(|argument| format!(" {argument}")).collect();
        // On a line of its own, a triple click selects the command.
        println!("\x1b[2mTo resume this session:\x1b[0m\n{}{more} --session {name}", env!("CARGO_PKG_NAME"));
    }
    Ok(())
}

/// Build and install a reload, drawn while it runs, until it is done or the
/// user cancels it with Esc or Ctrl+C. Nothing else is listened to: what
/// comes in meanwhile waits, as it did in the loop this was.
async fn wait_install(
    app: &mut App,
    screen: &mut Screen<Stdout>,
    inputs: &mut Inputs,
    signals: &mut Signals,
    build: &reload::Build,
    quick: bool,
) -> anyhow::Result<Waited<anyhow::Result<PathBuf>>> {
    let install = reload::install(build, quick);
    tokio::pin!(install);
    Ok(loop {
        tokio::select! {
            result = &mut install => break Waited::Done(result),
            input = inputs.recv() => match input {
                Some(Ok(Input::Key(key))) if cancels(&key) => break Waited::Cancelled,
                Some(Ok(Input::Resize(..))) => app.draw(screen)?,
                Some(Ok(_)) => {},
                Some(Err(_)) | None => break Waited::Gone,
            },
            () = tokio::time::sleep(SPIN) => app.draw(screen)?,
            () = until(app.reflow_at) => app.draw(screen)?,
            _ = &mut signals.hangup => break Waited::Gone,
            _ = &mut signals.terminate => break Waited::Gone,
        }
    })
}

/// Sign in to a server, opening each page it gives and taking the address it
/// ends at from what is pasted, until it is done or cancelled as above.
async fn sign_in(
    app: &mut App,
    screen: &mut Screen<Stdout>,
    inputs: &mut Inputs,
    signals: &mut Signals,
    server: &Arc<Server>,
) -> anyhow::Result<Waited<anyhow::Result<()>>> {
    let (page_tx, mut page) = mpsc::unbounded_channel::<String>();
    let (paste, mut pasted) = mpsc::unbounded_channel::<String>();
    let mut show = move |page: &str| drop(page_tx.send(page.to_owned()));
    let mut login = server.login(&mut show, Box::pin(async move { pasted.recv().await.unwrap_or_default() }));
    app.note(&format!("Signing in to {}", server.name), dim());
    Ok(loop {
        app.draw(screen)?;
        tokio::select! {
            result = &mut login => break Waited::Done(result),
            Some(page) = page.recv() => {
                open_page(&page);
                app.note(&format!("Sign in at this page:\n{page}\nIf the browser is on another computer, paste the address that it ends at here."), Style::new());
            }
            input = inputs.recv() => match input {
                Some(Ok(Input::Key(key))) if cancels(&key) => break Waited::Cancelled,
                Some(Ok(Input::Paste(text))) => drop(paste.send(text)),
                Some(Ok(_)) => {},
                Some(Err(_)) | None => break Waited::Gone,
            },
            // It is drawn above.
            () = until(app.reflow_at.into_iter().chain(app.recent_at).chain(app.jobs_at).min()) => {}
            _ = &mut signals.hangup => break Waited::Gone,
            _ = &mut signals.terminate => break Waited::Gone,
        }
    })
}

/// Once this is over, `main` starts the next odla. It is the one to get the keys.
fn handed_over(inputs: Inputs, reader: std::thread::JoinHandle<()>) -> anyhow::Result<()> {
    drop(inputs);
    let _ = reader.join();
    Ok(())
}

/// Go on with this session in `binary`. Returns if that fails, and on Windows with `None`
/// when all here has to end first.
async fn restart(raw: RawMode, app: &mut App, screen: &mut Screen<Stdout>, binary: &Path, announce: bool) -> anyhow::Result<Option<RawMode>> {
    if announce {
        app.note("Odla installed. Reloading this session…", dim());
    }
    // Only what is in the editor goes along.
    app.keep_answers();
    app.unstash();
    #[cfg(windows)]
    {
        // Nothing is closed yet, so this odla can still go on.
        if !binary.is_file() {
            app.note(&format!("Could not reload {}: it is not there", binary.display()), Style::new().fg(Color::Red));
            return Ok(Some(raw));
        }
        let mut arguments = reload::arguments(&app.setup, &app.session);
        arguments.extend(reload::reloaded(!announce).map(Into::into));
        let draft = (!app.editor.is_empty()).then(|| app.editor.text());
        handover::set(handover::Next { binary: binary.into(), cwd: app.setup.cwd.clone(), arguments, draft });
        screen.draw(terminal::size()?, &app.take_done(), &[])?;
        screen.title(None)?;
        return Ok(None);
    }
    #[cfg(unix)]
    exec(raw, app, screen, binary, announce).await
}

#[cfg(unix)]
async fn exec(raw: RawMode, app: &mut App, screen: &mut Screen<Stdout>, binary: &Path, announce: bool) -> anyhow::Result<Option<RawMode>> {
    // Carried in a file with no name, made before anything is closed, so failing
    // to carry it leaves this odla running instead of failing at the `exec`.
    let draft = if app.editor.is_empty() {
        None
    } else {
        match sleep::draft_file(&app.editor.text()) {
            Ok(file) => Some(file),
            Err(error) => {
                app.note(&format!("Could not reload {}: {error}", binary.display()), dim());
                return Ok(Some(raw));
            }
        }
    };
    screen.draw(terminal::size()?, &app.take_done(), &[])?;
    // The new process would take ours for the one from before.
    screen.title(None)?;
    drop(raw);
    app.setup.shared.host.close().await;
    app.setup.shared.mcp.close().await;
    let error = reload::exec(binary, &app.setup, &app.session, draft.as_ref(), !announce);
    let raw = RawMode::enter()?;
    app.note(&format!("Could not reload {}: {error}", binary.display()), Style::new().fg(Color::Red));
    Ok(Some(raw))
}

/// Ask whether to trust the project. `false` is to exit instead.
async fn ask(setup: &mut Setup, screen: &mut Screen<Stdout>, inputs: &mut Inputs) -> anyhow::Result<bool> {
    let mut question = Question::new(setup);
    loop {
        let size = terminal::size()?;
        screen.draw(size, &[], &question.lines(size.0.max(1).into()))?;
        match inputs.recv().await {
            Some(Ok(Input::Key(key))) if key.kind != KeyEventKind::Release => {
                if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('c' | 'd')) {
                    screen.draw(size, &[], &[])?;
                    return Ok(false);
                }
                if !matches!(question.key(key, setup)?, Answer::Wait) {
                    return Ok(true);
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return Ok(false),
        }
    }
}

/// How a wait that a key can end turned out. `Gone` is the terminal or a
/// signal, where the caller returns at once, as each wait did on the spot.
enum Waited<T> {
    Done(T),
    Cancelled,
    Gone,
}

/// Whether `key` ends such a wait: Esc, or Ctrl+C, on press and repeat.
fn cancels(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && (key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)))
}

/// Wait until `at`, or for ever without one.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// A reload that was asked for.
struct Reload {
    build: reload::Build,
    /// Whether with the quick build.
    quick: bool,
    /// Whether the other sessions are to follow.
    all: bool,
    /// Whether to stop the work rather than wait for it.
    force: bool,
    by_model: bool,
    /// Whether this odla is new already, and only `odla-ghost` is missing.
    only_ghost: bool,
}

/// Which of the overlays that take the prompt is in front, in the order they
/// take the screen and the keys: an extension's dialog first, then leaving
/// for the tree, then the pickers and questions of our own. Several can be
/// set at once (a dialog opens over a question), and this says which is
/// shown and answers; the others wait underneath. The menu is not one of
/// these: it sits under the editor, and blocks nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    Dialog,
    Leaving,
    Picker,
    Answers,
    Approval,
    Question,
}

fn front_of(dialog: bool, leaving: bool, picker: bool, answers: bool, approval: bool, question: bool) -> Option<Front> {
    if dialog {
        Some(Front::Dialog)
    } else if leaving {
        Some(Front::Leaving)
    } else if picker {
        Some(Front::Picker)
    } else if answers {
        Some(Front::Answers)
    } else if approval {
        Some(Front::Approval)
    } else if question {
        Some(Front::Question)
    } else {
        None
    }
}

struct App {
    setup: Setup,
    keys: Keys,
    agent: Agent,
    session: PathBuf,
    /// A reload that waits until this session is free.
    reload: Option<Reload>,
    /// The one to build now.
    build: Option<Reload>,
    /// Since when the build of a reload runs.
    building: Option<Instant>,
    /// What was installed, to restart into once this one is free, and whether
    /// a draft goes along: not when another odla asked, unknown to the user.
    restart: Option<(PathBuf, bool)>,
    /// The model that an extension wants, once the work is done, and who to tell.
    model: Option<(String, mpsc::UnboundedSender<anyhow::Result<()>>)>,
    /// The MCP server to sign in to.
    login: Option<Arc<Server>>,
    paste_image: bool,
    /// To sleep now, and whether the user asked for that.
    sleepy: Option<bool>,
    asleep: bool,
    editor: Editor,
    /// A few session titles, dropped when the first prompt is sent, not while it is typed.
    welcome: Option<OnceLock<Vec<(String, String)>>>,
    /// A prompt put aside while something else is sent first.
    stash: Option<String>,
    picker: Option<Picker>,
    /// Open for /reply.
    answers: Option<Answers>,
    /// Where to go in the tree once the branch that is left is summed up. Until
    /// then, keys only stop that.
    leaving: Option<TreeNode>,
    /// For the session that is picked.
    asked: Asked,
    /// Open for /trust.
    question: Option<Question>,
    /// With the command that waits for the answer.
    approval: Option<(Approval, String)>,
    /// The one of an extension.
    dialog: Option<dialog::Open>,
    /// Those put aside, the last one first to come back.
    parked: Vec<dialog::Open>,
    /// Show the last of those above the prompt: until something is sent, as it may be
    /// what the user writes about. Then it is a line, to leave room for the reply.
    peek: bool,
    /// First row of the dialog as last drawn, and rows of it drawn: where a
    /// mouse input falls in it, if both are known.
    dialog_top: Option<usize>,
    dialog_rows: usize,
    /// What the dialog was last drawn as, told to whoever holds it.
    dialog_shown: Option<DialogShown>,
    last_key: Option<Instant>,
    last_escape: Option<Instant>,
    /// There while a command's or skill's name is typed.
    menu: Option<Menu>,
    /// Lines to print on the next draw.
    done: Vec<Line<'static>>,
    printed: Printed,
    /// How many of the last messages to repaint when a session is opened.
    replayed_messages: usize,
    /// The width at the last draw, and when to print everything again, for it or for
    /// what is shown of the work.
    width: u16,
    reflow_at: Option<Instant>,
    /// The part of the reply that is not printed yet.
    reply: String,
    /// `reply` rendered up to its last finished block, kept so that drawing
    /// it again while it streams does not render the whole of it again.
    reply_shown: markdown::Growing,
    /// When the agent last said something before its calls.
    noted: Instant,
    /// The part of what the model thinks that is not printed yet.
    thought: String,
    /// What else it does, next to the spinner.
    doing: Option<&'static str>,
    /// The model has begun writing this call, but the tool is not running yet.
    tool_input: Option<String>,
    /// Each with what is shown of it.
    running: Vec<(ToolCall, View, Instant)>,
    /// The last call that finished, with its name and when: shown grey in
    /// compact view while no other call runs, for RECENT.
    recent: Option<(String, View, Instant)>,
    /// When the recent call as drawn will dim or disappear.
    recent_at: Option<Instant>,
    /// When the waiting-for-jobs line is drawn again, to count up.
    jobs_at: Option<Instant>,
    /// The command that the user runs, and whether the model is told.
    shell: Option<(String, bool)>,
    /// Prompts sent that the agent has not taken up yet.
    pending: Vec<(PromptKind, String)>,
    working: Option<Instant>,
    context: Option<(u64, Option<u64>)>,
    /// How much of the last request came from the provider's cache, in percent.
    cached: Option<u64>,
    speed: Speed,
    branch: Option<String>,
    /// What extensions show.
    statuses: BTreeMap<&'static str, odla_core::view::Line>,
    /// What an extension wants the window to be called, and which one.
    title: Option<(&'static str, String)>,
    panels: Panels,
    quit_asked: bool,
    quit: bool,
}

/// One for each of the calls with these `ids`, which stands still if it is `held` up, and
/// one while the model writes. A script that waits for its calls, which are named after
/// it, has none.
fn spinners(frame: &'static str, ids: &[String], held: &[String]) -> Vec<Span<'static>> {
    let is_script = |id: &str| ids.iter().any(|other| other.strip_prefix(id).is_some_and(|rest| rest.starts_with('/')));
    let calls: Vec<_> = ids.iter().filter(|id| !is_script(id)).collect();
    let yellow = Style::new().fg(Color::Yellow);
    if calls.is_empty() {
        return vec![Span::styled(frame, yellow)];
    }
    let mut spans: Vec<_> = calls.iter().take(SPINNERS)
        .map(|id| if held.contains(id) { Span::styled(SPINNER[0], dim()) } else { Span::styled(frame, yellow) })
        .collect();
    if calls.len() > SPINNERS {
        spans.push(Span::styled(format!(" +{}", calls.len() - SPINNERS), yellow));
    }
    spans
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Style and deadline for this frame. Use faint rather than guessing the terminal's background.
fn recent_frame(finished: Instant, now: Instant) -> Option<(Style, Instant)> {
    let end = finished + RECENT;
    let fade = end - RECENT_FADE;
    if now < fade {
        Some((dim(), fade))
    } else if now < end {
        Some((dim().add_modifier(Modifier::DIM), end))
    } else {
        None
    }
}

/// The same tint for every span, keeping other styles like bold and links.
fn tint(mut lines: Vec<Line<'static>>, style: Style) -> Vec<Line<'static>> {
    for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
        span.style = span.style.patch(style);
    }
    lines
}

fn width() -> usize {
    terminal::size().map_or(80, |(width, _)| width.max(1).into())
}

impl App {
    fn new(mut setup: Setup) -> anyhow::Result<Self> {
        let suggested = setup.shared.extensions.iter().flat_map(|extension| extension.keys()).copied();
        let settings = Settings::load();
        let (keys, problems) = Keys::new(&settings.keys, suggested);
        setup.shared.problems.extend(problems);
        let replayed_messages = match settings.replayed_messages() {
            Ok(replayed) => replayed,
            Err(error) => {
                setup.shared.problems.push(format!("{error:#}"));
                odla_core::settings::REPLAYED_MESSAGES
            }
        };
        let session = setup.new_session();
        let path = session.path.clone();
        let agent = Agent::spawn(Self::agent_config(&setup)?, session, Vec::new());
        let branch = status::branch(&setup.cwd);
        Ok(Self {
            setup,
            keys,
            agent,
            session: path,
            reload: None,
            build: None,
            building: None,
            restart: None,
            model: None,
            login: None,
            paste_image: false,
            sleepy: None,
            asleep: false,
            editor: Editor::new(),
            welcome: None,
            stash: None,
            picker: None,
            answers: None,
            leaving: None,
            asked: Asked::default(),
            question: None,
            approval: None,
            dialog: None,
            parked: Vec::new(),
            peek: false,
            dialog_top: None,
            dialog_rows: 0,
            dialog_shown: None,
            last_key: None,
            last_escape: None,
            menu: None,
            done: Vec::new(),
            printed: Printed::default(),
            replayed_messages,
            width: terminal::size()?.0,
            reflow_at: None,
            reply: String::new(),
            reply_shown: markdown::Growing::default(),
            noted: Instant::now(),
            thought: String::new(),
            doing: None,
            tool_input: None,
            running: Vec::new(),
            recent: None,
            recent_at: None,
            jobs_at: None,
            shell: None,
            pending: Vec::new(),
            working: None,
            context: None,
            cached: None,
            speed: Speed::default(),
            branch,
            statuses: BTreeMap::new(),
            title: None,
            panels: Panels::default(),
            quit_asked: false,
            quit: false,
        })
    }

    fn agent_config(setup: &Setup) -> anyhow::Result<odla_core::agent::Config> {
        let mut config = setup.agent_config()?;
        config.tools.push(Arc::new(reload::Reload));
        Ok(config)
    }

    fn open(&mut self, config: odla_core::agent::Config, session: Session, history: Vec<Message>) {
        // What extensions do belongs to the session that is left.
        self.model = None;
        self.setup.shared.host.stop();
        self.statuses.clear();
        self.reply_shown.clear();
        self.title = None;
        self.panels.clear();
        self.dialog = None;
        self.parked.clear();
        self.recent = None;
        self.session = session.path.clone();
        self.agent = Agent::spawn_replaying(config, session, history, |agent, session, history| self.replay(agent, session, history));
        self.context = self.saved_context();
        self.cached = None;
        self.speed = Speed::default();
    }

    /// What the agent knows of the context before its first reply.
    fn saved_context(&self) -> Option<(u64, Option<u64>)> {
        let tokens = self.setup.shared.host.state().context;
        (tokens > 0).then(|| (tokens, self.setup.context_window()))
    }

    /// Open a session with the model and effort it used, or if that cannot be,
    /// with those there are now.
    fn resume(&mut self, session: Session, history: Vec<Message>) -> anyhow::Result<()> {
        let asked = std::mem::take(&mut self.asked);
        let Some(used) = session.used.clone() else {
            self.open(Self::agent_config(&self.setup)?, session, history);
            return Ok(());
        };
        let restored = Config::load().and_then(|config| {
            let (model, effort) = asked.or(Some(&used), &config)?;
            let setup = self.setup_with(model, &config, effort)?;
            Ok((Self::agent_config(&setup)?, setup))
        });
        match restored {
            Ok((config, setup)) => {
                self.setup = setup;
                self.open(config, session, history);
            }
            Err(error) => {
                self.open(Self::agent_config(&self.setup)?, session, history);
                self.note(&not_restored(&used, &error), Style::new().fg(Color::Yellow));
            }
        }
        Ok(())
    }

    /// The same with another model.
    fn setup_with(&self, model: ModelConfig, config: &Config, effort: Effort) -> anyhow::Result<Setup> {
        Setup::new(model, config, effort, self.setup.cwd.clone(), self.setup.shared.clone(), self.setup.trust)
    }

    /// Show counts at startup; /context names the files and servers behind them.
    fn show_context(&mut self, problems: bool, workspace: bool) {
        let files = context::load(&self.setup.cwd, self.setup.trusted());
        let skills = skills::load(&self.setup.cwd, self.setup.trusted());
        let counts = [("Instructions", files.len()), ("Skills", skills.found.len()), ("MCP", self.setup.shared.mcp.iter().count())];
        let counts = counts.into_iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{name}: {n}")).collect::<Vec<_>>().join(" · ");
        if workspace {
            self.add(Item::Workspace {
                path: clean(&home_relative(&self.setup.cwd)).replace('\n', " "),
                branch: self.branch.as_deref().map(clean), counts,
            });
        }
        self.show_problems(&skills.problems);
        let left_out = trust::files(&self.setup);
        if !self.setup.trusted() && !left_out.is_empty() {
            self.note(&format!("Not used, as you do not trust this project: {left_out} (/trust changes that)"), Style::new().fg(Color::Yellow));
        }
        if problems && !self.setup.shared.problems.is_empty() {
            self.note(&self.setup.shared.problems.join("\n"), Style::new().fg(Color::Yellow));
        }
        if problems && let Some(waiting) = approval::waiting() {
            self.add(Item::Changes(waiting));
        }
    }

    fn list_context(&mut self) {
        let files = context::load(&self.setup.cwd, self.setup.trusted());
        let servers = self.setup.shared.mcp.iter().map(|server| server.name.as_str()).collect::<Vec<_>>();
        let mut lines = vec![Line::styled(format!("Instructions: {}", files.len()), Color::Cyan)];
        lines.extend(files.iter().map(|file| Line::raw(format!("  {}", clean(&home_relative(&file.path))))));
        let count = skills::load(&self.setup.cwd, self.setup.trusted()).found.len();
        lines.push(Line::styled(format!("Skills: {count}  /skills"), dim()));
        lines.push(Line::styled(format!("MCP servers: {}  /mcp", servers.len()), dim()));
        if !servers.is_empty() {
            lines.push(Line::raw(format!("  {}", clean(&servers.join(", ")))));
        }
        self.add(Item::List(lines));
    }

    fn show_problems(&mut self, problems: &[String]) {
        if !problems.is_empty() {
            self.note(&format!("Skills that cannot be used:\n{}", problems.join("\n")), Style::new().fg(Color::Yellow));
        }
    }

    /// The MCP servers as a list to search, like /model.
    fn pick_servers(&mut self) {
        let shared = &self.setup.shared;
        if shared.mcp.is_empty() && shared.other_mcp.is_empty() {
            return self.note(&format!("There are no MCP servers in {}", odla_core::paths::mcp().display()), dim());
        }
        let rows: Vec<ServerRow> = shared.mcp.iter().chain(shared.other_mcp.iter()).map(|server| self.server_row(server)).collect();
        self.picker = Some(Picker::servers(rows));
    }

    fn server_row(&self, server: &Arc<Server>) -> ServerRow {
        // The same Arc is in one of the two maps, which says whether this agent gets it.
        let not_for = self.setup.shared.other_mcp.iter().any(|other| Arc::ptr_eq(other, server));
        ServerRow {
            name: server.name.clone(),
            about: server.config.description.as_deref().map(|about| clean(about).split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default(),
            place: clean(&server.place()),
            signed_in: server.is_signed_in(),
            running: server.running(),
            not_for: if not_for { server.config.exclude_agents.clone() } else { Vec::new() },
            needs_sign_in: server.needs_sign_in(),
            failed: server.last_error(),
        }
    }

    /// What the Details of one server in /mcp shows.
    fn server_details(&self, server: &Arc<Server>, row: &ServerRow) -> String {
        let mut text = format!("{}  {}", server.name, server.place());
        if let Some(about) = &server.config.description {
            text += &format!("\n{}", clean(about));
        }
        if !row.not_for.is_empty() {
            text += &format!("\nNot for {}. /mcp login {} signs in for the agents that get it.", row.not_for.join(", "), server.name);
        }
        if row.needs_sign_in {
            text += &format!("\nSign in with /mcp login {}.", server.name);
        } else if row.signed_in {
            text += "\nSigned in.";
        }
        match &row.running {
            Some(tools) => text += &format!("\nRunning, {tools} tools."),
            None => text += "\nIt starts when one of its tools is used, and stops after ten minutes without use.",
        }
        if row.running.is_none()
            && let Some(failed) = &row.failed
        {
            text += &format!("\nIts last start failed: {}", clean(failed));
        }
        text += &format!("\nA call may take {} s.", server.config.timeout().as_secs());
        text
    }

    /// What was chosen for a server in /mcp.
    fn server_action(&mut self, row: &ServerRow, action: ServerAction) -> anyhow::Result<()> {
        let server = Arc::clone(self.setup.shared.server(&row.name)?);
        match action {
            ServerAction::SignIn => self.login = Some(server),
            ServerAction::SignOut => {
                let was = server.logout()?;
                self.note(if was { "Signed out." } else { "There was no sign-in." }, dim());
            }
            ServerAction::Tools => match server.tool_list() {
                Some(tools) => {
                    let mut text = format!("{}: {} tools", server.name, tools.len());
                    for (name, about) in &tools {
                        text += &format!("\n  {name}{}", if about.is_empty() { String::new() } else { format!(": {about}") });
                    }
                    self.note(&text, dim());
                }
                None => self.note(&format!("{} is not running now. It starts when one of its tools is used.", server.name), dim()),
            },
            ServerAction::Details => self.note(&self.server_details(&server, row), dim()),
        }
        Ok(())
    }

    fn list_skills(&mut self) {
        let skills = skills::load(&self.setup.cwd, self.setup.trusted());
        let mut lines = Vec::new();
        for skill in &skills.found {
            let name = Span::styled(format!("/{}", clean(&skill.name)), Style::new().add_modifier(Modifier::BOLD));
            let about = Span::styled(format!("  {}", clean(&skill.description)), dim());
            lines.push(Line::from(vec![name, about]));
        }
        if lines.is_empty() {
            self.note("There are no skills here. They go in .agents/skills or .claude/skills, here or in your home directory.", dim());
        } else {
            self.add(Item::List(lines));
        }
        self.show_problems(&skills.problems);
    }

    /// `query` is what to search for from the start.
    fn pick_model(&mut self, query: &str) -> anyhow::Result<()> {
        let config = Config::load()?;
        let models = config.selectable_models();
        if models.is_empty() {
            self.note("Set selectable_models in init.lua, or use /model <provider/model>.", dim());
        } else {
            // One that is not valid says why when it is chosen.
            let configs: Vec<_> = models.iter().map(|name| config.model(name).ok()).collect();
            let mut infos = model_infos(configs.iter().flatten()).into_iter();
            let windows: Vec<_> = configs.iter().map(|model| context_window(model.as_ref()?, infos.next().flatten().as_ref())).collect();
            let host = &self.setup.shared.host;
            let colors: Vec<_> = models.iter().map(|name| host.provider_color(name.split('/').next().unwrap_or(name))).collect();
            let mut picker = Picker::models(models, &windows, &colors, &self.setup.model.name, config.default_model());
            picker.paste(query);
            self.picker = Some(picker);
        }
        Ok(())
    }

    fn switch_model(&mut self, name: &str) -> anyhow::Result<()> {
        // Read again so edits to init.lua take effect without restarting Odla.
        let config = Config::load()?;
        let model = config.model(name)?;
        let effort = config.default_effort(&model);
        let setup = self.setup_with(model, &config, effort)?;
        let config = Self::agent_config(&setup)?;
        self.restart(config)?;
        self.setup = setup;
        self.context = self.saved_context();
        self.cached = None;
        self.speed = Speed::default();
        Ok(())
    }

    /// Switch to the model that an extension asked for, unless there is work, which
    /// that would stop.
    fn try_model(&mut self) {
        if self.working.is_none() && self.shell.is_none() && let Some((name, done)) = self.model.take() {
            // Without a receiver, the extension no longer waits for it.
            if !done.is_closed() {
                let _ = done.send(self.switch_model(&name));
            }
        }
    }

    /// Go on with the same conversation in an agent with `config`.
    fn restart(&mut self, config: odla_core::agent::Config) -> anyhow::Result<()> {
        let (session, history) = if Session::has_header(&self.session) {
            Session::open(&self.session)?
        } else if self.session.exists() {
            (Session::fresh_at(&self.session, &self.setup.cwd), Vec::new())
        } else {
            (self.setup.new_session(), Vec::new())
        };
        self.session = session.path.clone();
        self.agent = Agent::spawn(config, session, history);
        if let Some(reason) = match self.front() {
            Some(Front::Approval) => Some(WaitReason::Approval),
            Some(Front::Question) => Some(WaitReason::Trust),
            _ => None,
        } {
            self.agent.send(Command::UserWait(Some(reason)));
        }
        Ok(())
    }

    fn pick(&mut self, asked: Asked) -> anyhow::Result<()> {
        self.asked = asked;
        let sessions = Session::list(&self.setup.cwd)?;
        if sessions.is_empty() {
            self.note("There are no saved sessions in this directory.", dim());
        } else {
            self.picker = Some(Picker::sessions(sessions));
        }
        Ok(())
    }

    // Printing

    fn logo(&mut self, welcome: bool) {
        self.add(Item::Logo { big: self.setup.logo == odla_core::config::Logo::Big });
        self.welcome = welcome.then(OnceLock::new);
    }

    fn welcome(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let Some(recent) = &self.welcome else { return Vec::new() };
        let pair = |mut left: Line<'static>, right: &str| {
            let room = width.saturating_sub(right.len() + 2);
            if room == 0 { return cut(left, width); }
            left = cut(left, room);
            left.spans.push(Span::styled(format!("{right:>space$}", space = width - left.width()), dim()));
            left
        };
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut rows = vec![Line::default(), pair(Line::from(Span::styled("Recent sessions", bold)), "/resume")];
        if height >= 29 {
            let recent = recent.get_or_init(|| {
                let sessions = Session::recent(&self.setup.cwd).unwrap_or_default();
                sessions.into_iter().map(|session| {
                    let title = clean(&session.title).split_whitespace().collect::<Vec<_>>().join(" ");
                    (title.chars().take(100).collect(), picker::age(session.modified))
                }).collect()
            });
            for (i, (title, age)) in recent.iter().enumerate() {
                let link = if i + 1 == recent.len() { "╰─ " } else if i == 0 { "╭─ " } else { "├─ " };
                rows.push(pair(Line::from(vec![Span::styled(link, BLUE), Span::raw(title.clone())]), age));
            }
            rows.push(Line::default());
            rows.push(Line::styled("Shortcuts", bold));
        }
        rows.push(pair(Line::from("Choose a model"), "/model"));
        if let Some(key) = self.keys.of(Action::NextEffort) {
            rows.push(pair(Line::from("Change effort"), &key));
        }
        rows.push(pair(Line::from("Browse commands"), "/help"));
        rows
    }

    fn add(&mut self, item: Item) {
        self.done.extend(self.printed.add(item, width(), self.setup.shared.shows));
    }

    fn note(&mut self, text: &str, style: Style) {
        self.add(Item::Note(text.to_owned(), style));
    }

    fn retry(&mut self, wait: Duration, attempt: u32, error: &str) {
        let text = format!("Trying again in {} ({attempt}): {error}", crate::length(wait));
        self.add(Item::Retry { text, error: error.to_owned(), more: 0, told: false });
    }

    fn separator(&mut self, text: &str) {
        self.add(Item::Separator(text.to_owned()));
    }

    fn add_tool(&mut self, call: &ToolCall, dot: Style, output: Output, error: bool) {
        let about = self.agent.show(call).shortened(LINE_CHARS);
        let name = odla_core::tools::lua::shown(call.function.name.as_str()).to_owned();
        // A failed call stays in compact view, so the grey of the last finished
        // call is not needed for it, and would only show it twice.
        self.recent = if error { None } else { Some((name.clone(), about.clone(), Instant::now())) };
        // A call in a script is told by its id, `<script>/<number>`.
        let in_script = call.id.to_string().contains('/');
        self.printed.worked(self.noted.elapsed());
        self.add(Item::Tool { name, about, dot, output, by_user: false, error, in_script, more: 0, told: false });
    }

    fn add_shell(&mut self, command: &str, tell: bool, dot: Style, output: &str, error: bool) {
        let about = View::code("sh", command).shortened(LINE_CHARS);
        // The user's own command stays shown in compact view, so it needs no
        // grey recent row; a failed command stays by itself too.
        self.recent = None;
        self.add(Item::Tool {
            name: mark(tell).into(), about, dot, output: Output::Rows(text_rows(output, SHELL_ROWS)), by_user: true, error, in_script: false, more: 0, told: false,
        });
    }

    fn print_prompt(&mut self, prompt: &str) {
        self.add(Item::Prompt(prompt.to_owned(), duration::clock(std::time::SystemTime::now())));
    }

    fn add_reply(&mut self, text: String, shown: Option<String>, more: bool) {
        let shown = shown.map(|shown| clean(&shown));
        if !markdown::render(shown.as_ref().unwrap_or(&text), width()).is_empty() {
            if more {
                self.noted = Instant::now();
            }
            self.add(Item::Reply { text, shown, more, work: Default::default() });
        } else if shown.is_some() {
            // An extension can hide a reply, but /reply still quotes the original.
            self.add(Item::Reply { text, shown: Some(String::new()), more, work: Default::default() });
        }
    }

    /// Keep the finished blocks of the thinking, or all of it, also while it is hidden.
    fn print_thought(&mut self, all: bool) {
        let end = if all { self.thought.len() } else { markdown::last_block(&self.thought) };
        let text: String = self.thought.drain(..end).collect();
        if !text.trim().is_empty() {
            self.add(Item::Thought(text));
        }
    }

    fn replay(&mut self, agent: &Agent, session: &Session, history: &[Arc<Message>]) {
        // Calls that failed, from their results: they stay shown in compact view.
        let failed: Vec<String> = history.iter().flat_map(|message| match message.as_ref() {
            Message::User { content } => content.iter().filter_map(|part| match part {
                UserContent::ToolResult(result) if result.is_error => Some(result.call.to_string()),
                _ => None,
            }).collect::<Vec<_>>(),
            _ => Vec::new(),
        }).collect();
        let skipped = history.len().saturating_sub(self.replayed_messages);
        if skipped > 0 {
            self.note(&format!("{skipped} earlier messages are not shown."), dim());
        }
        let mut noted = None;
        for (at, (id, message)) in session.ids().iter().copied().zip(history).enumerate() {
            match message.as_ref() {
                Message::User { content } => {
                    for part in content {
                        if let UserContent::Text(text) = part {
                            if branch_summary(&text.text).is_some() {
                                self.note("The branch you left was summed up.", dim());
                                continue;
                            }
                            if is_summary(&text.text) {
                                self.note("Earlier messages were summed up.", dim());
                                // What follows in it is quoted for the model.
                                break;
                            }
                            if let Some(woken) = woken(&text.text) {
                                if at >= skipped {
                                    match report_of(&text.text) {
                                        Some(report) => self.add(report),
                                        None => self.note(self.agent.wake_preview(woken), dim()),
                                    }
                                }
                                continue;
                            }
                            if let Some((command, output)) = ran(&text.text) {
                                self.editor.remember(&format!("!{command}"));
                                if at >= skipped {
                                    // Whether it failed is not in what was saved of it.
                                    self.add_shell(command, true, Style::new(), output, false);
                                }
                                continue;
                            }
                            let prompt = skills::typed(&text.text);
                            self.editor.remember(prompt);
                            if at >= skipped {
                                self.add(Item::Prompt(prompt.to_owned(), odla_core::session::time(id).and_then(duration::clock)));
                            }
                        }
                    }
                }
                Message::Assistant(message) if at >= skipped => {
                    for part in &message.content {
                        if let AssistantContent::Reasoning(reasoning) = part {
                            self.thought = clean(&reasoning.text);
                            self.print_thought(true);
                        }
                    }
                    let text = reply_markdown(message);
                    let shown = agent.show_reply(ShownReply {
                        markdown: &text, id, has_tool_calls: message.tool_calls().next().is_some(),
                        replay_before: Some(&history[..at]),
                    });
                    if !text.is_empty() {
                        noted = odla_core::session::time(id);
                    }
                    self.add_reply(text, shown, message.tool_calls().next().is_some());
                    // The next message has what the calls gave, and was made when they ended.
                    let ended = session.ids().get(at + 1).and_then(|id| odla_core::session::time(*id));
                    if let (Some(noted), Some(ended)) = (noted, ended) && message.tool_calls().next().is_some() {
                        self.printed.worked(ended.duration_since(noted).unwrap_or_default());
                    }
                    for call in message.tool_calls() {
                        let error = failed.iter().any(|id| *id == call.id.to_string());
                        let dot = if error { Style::new().fg(Color::Red) } else { Style::new() };
                        let name = odla_core::tools::lua::shown(call.function.name.as_str()).to_owned();
                        let about = agent.show(call).shortened(LINE_CHARS);
                        self.add(Item::Tool { name, about, dot, output: Output::Rows(Vec::new()), by_user: false, error, in_script: false, more: 0, told: false });
                    }
                }
                _ => {}
            }
        }
        // A call from the history is not the last finished one, though add_tool
        // and add_shell stamped it as if it had just ended. In compact view it
        // would show again, grey, for RECENT after a reload or a switch.
        self.recent = None;
    }

    /// What to print for good, with the last step: nothing more is added to it.
    fn take_done(&mut self) -> Vec<Line<'static>> {
        self.done.extend(self.printed.release(width(), self.setup.shared.shows));
        std::mem::take(&mut self.done)
    }

    fn draw(&mut self, screen: &mut Screen<Stdout>) -> anyhow::Result<()> {
        let size = terminal::size()?;
        if size.0 != self.width {
            self.width = size.0;
            self.reflow_at = Some(Instant::now() + SETTLE);
        }
        if let Some(open) = &mut self.dialog {
            let area = dialog::area(size.0, size.1);
            if open.area != area {
                open.area = area;
                self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Resize(area) });
            }
        }
        let mut done = if self.working.is_some() { std::mem::take(&mut self.done) } else { self.take_done() };
        if self.reflow_at.is_some_and(|at| at <= Instant::now()) {
            self.reflow_at = None;
            // Before that, there is nothing to gain from clearing the terminal.
            if !self.printed.is_empty() {
                screen.clear();
                done = self.printed.lines(size.0.max(1).into(), self.setup.shared.shows);
            }
        }
        screen.title(self.title.as_ref().map(|(_, title)| title.as_str()))?;
        let live = self.live(size.0.max(1).into(), size.1.into());
        screen.mouse(self.dialog.is_some())?;
        screen.draw(size, &done, &live)?;
        // Where the dialog starts on the terminal, for mouse input in it: the
        // cursor rests at the last live row, and the dialog is the last of them
        // (or the last rows that fit, when what is above it takes the rest).
        let room = usize::from(size.1).saturating_sub(1).max(1);
        let drawn = live.len().min(room);
        self.dialog_top = match (self.dialog.as_ref(), screen.cursor_row()) {
            (Some(_), Some(last)) if drawn > 0 => {
                let shown = self.dialog_rows.min(drawn);
                Some((last + 1).saturating_sub(drawn) + drawn - shown)
            }
            _ => None,
        };
        self.dialog_rows = if self.dialog.is_some() { self.dialog_rows.min(drawn) } else { 0 };
        if let Some(open) = &self.dialog
            && let Some(mut shown) = self.dialog_shown.clone()
        {
            // Rows above the dialog that took the rest of the screen are
            // not drawn either, as with mouse input in it.
            let hidden = shown.lines.len() - shown.lines.len().min(drawn);
            if hidden > 0 {
                shown.lines.drain(..hidden);
                shown.head = shown.head.saturating_sub(hidden);
                shown.clipped_rows += hidden;
            }
            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Shown(shown) });
        }
        Ok(())
    }

    /// How soon something of an extension looks different by itself.
    fn moves(&self) -> Option<Duration> {
        let statuses = self.statuses.values().flat_map(|line| &line.0).filter_map(|span| view::turns(&span.content));
        let dialog = self.dialog.as_ref().or(self.parked.last().filter(|_| self.peek)).and_then(|open| view::moves(&open.view));
        statuses.chain(self.panels.moves()).chain(dialog).min()
    }

    /// The rows below what is printed for good.
    fn live(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let compact = self.setup.shared.shows.compact;
        if self.working.is_some() {
            lines.extend(self.printed.held_lines(width, self.setup.shared.shows));
        }
        if !self.reply.is_empty() {
            self.reply_shown.gutter = printed::has_gutter(width);
            lines.extend(self.reply_shown.render(&self.reply, width, height));
        }
        let thinks = self.setup.shared.shows.thinking && !compact;
        if thinks && !self.thought.trim().is_empty() {
            lines.extend(thought_lines(&self.thought, width));
        }
        for (call, about, since) in &self.running {
            let mut call_lines = about_lines(odla_core::tools::lua::shown(call.function.name.as_str()), about, width, Style::new().fg(GOLD), self.setup.shared.shows.results);
            // How long this call has run, at the end of its last line when it fits there: several at once, as parallel calls and calls in a script are, each get theirs. On a full line it goes on its own row, not past the edge.
            let ran = odla_core::duration::human(since.elapsed());
            if let Some(last) = call_lines.last_mut()
                && last.width() + 1 + ran.len() <= width
            {
                last.spans.push(Span::styled(format!(" {ran}"), dim()));
            } else {
                call_lines.push(Line::styled(format!("  {ran}"), dim()));
            }
            lines.extend(call_lines);
        }
        if let Some((command, tell)) = &self.shell {
            lines.extend(about_lines(mark(*tell), &View::code("sh", command.as_str()).shortened(LINE_CHARS), width, Style::new().fg(GOLD), self.setup.shared.shows.results));
            lines.push(Line::styled("  Running", dim()));
        }
        self.recent_at = None;
        if compact && !self.asleep && self.running.is_empty() && self.shell.is_none()
            && let Some((name, about, finished)) = &self.recent
            && let Some((style, next)) = recent_frame(*finished, Instant::now())
        {
            lines.extend(tint(about_lines(name, about, width, dim(), self.setup.shared.shows.results), style));
            // Keep the deadline of what was actually drawn, even if the write runs past it.
            self.recent_at = Some(next);
        }
        for (kind, prompt) in &self.pending {
            let label = match kind {
                PromptKind::Steering => "⎈",
                PromptKind::FollowUp | PromptKind::Wake => "⏳",
            };
            lines.extend(prompt_lines(&format!("{label} {prompt}"), width, dim(), dim(), &[Span::raw("  ")]));
        }
        // The turn is over but a job goes on and will wake the agent: say so,
        // where the idle prompt alone would look like nothing is left to come.
        self.jobs_at = None;
        if !self.asleep && self.working.is_none() && self.shell.is_none()
            && !matches!(self.front(), Some(Front::Dialog | Front::Picker | Front::Answers | Front::Approval | Front::Question))
            && self.setup.shared.host.has_jobs()
        {
            // A call in a script resolves to the script's job, so a job is
            // shown once, by its number, not once per part.
            let mut shown: Vec<u32> = Vec::new();
            for call in self.setup.shared.host.calls() {
                let Some(number) = call.job else { continue };
                if shown.contains(&number) { continue; }
                shown.push(number);
                let text = format!("Waiting for background job {number} · {} · {}", duration::human(call.since.elapsed()), call.about);
                lines.push(cut(Line::styled(text, dim()), width));
            }
            self.jobs_at = Some(Instant::now() + Duration::from_secs(1));
        }
        if let Some(since) = self.building.or(self.working) {
            let elapsed = since.elapsed();
            let frame = SPINNER[(elapsed.as_millis() / SPIN.as_millis()) as usize % SPINNER.len()];
            if self.building.is_some() {
                let text = format!("{frame} Reloading Odla · {}", duration::human(elapsed));
                lines.push(cut(Line::styled(text, Style::new().fg(Color::Yellow)), width));
                return lines;
            }
            let yellow = Style::new().fg(GOLD);
            let ids: Vec<String> = self.running.iter().map(|(call, _, _)| call.id.to_string()).collect();
            let mut spans = spinners(frame, &ids, &self.setup.shared.host.held_up());
            spans.push(Span::styled(format!(" {}", duration::human(elapsed)), yellow));
            if let Some(name) = &self.tool_input {
                spans.push(Span::styled(format!(" · Tool input: {name}"), yellow));
            }
            if let Some(speed) = self.speed.span() {
                spans.extend([Span::styled(" · ", yellow), speed]);
            }
            // It is not needed twice.
            let thought = self.thought.lines().rev().find(|line| !thinks && !line.trim().is_empty());
            if let Some(thought) = self.doing.or(thought).filter(|_| !compact) {
                spans.push(Span::styled(format!(" · {}", thought.trim().trim_matches('*')), yellow));
            }
            lines.push(cut(Line::from(spans), width));
        }
        if self.reload.as_ref().is_some_and(|reload| !reload.by_model || self.working.is_none()) {
            lines.push(cut(Line::styled("Reloads when this session is free", dim()), width));
        } else if self.restart.is_some() && !self.can_restart() {
            lines.push(cut(Line::styled("New Odla installed · reloads when this session is free", dim()), width));
        }
        match self.front() {
            Some(Front::Leaving) => return lines,
            Some(Front::Dialog) => {
                if let Some(open) = &self.dialog {
                    let mut shown = open.lines();
                    self.dialog_rows = shown.len();
                    self.dialog_shown = Some(open.snapshot(&shown));
                    if open.parks && let Some(key) = self.keys.of(Action::ParkDialog) {
                        dialog::hint(&mut shown, format!(" · {key} to chat"), width);
                    }
                    lines.extend(shown);
                }
                return lines;
            }
            Some(Front::Picker) => {
                if let Some(picker) = &self.picker {
                    lines.extend(picker.lines(width, height));
                }
                return lines;
            }
            Some(Front::Answers) => {
                if let Some(answers) = &self.answers {
                    lines.extend(answers.lines(width, height, self.keys.of(Action::Submit).as_deref()));
                }
                return lines;
            }
            Some(Front::Approval) => {
                if let Some((approval, _)) = &self.approval {
                    lines.extend(approval.lines(width));
                }
                return lines;
            }
            Some(Front::Question) => {
                if let Some(question) = &self.question {
                    lines.extend(question.lines(width));
                }
                return lines;
            }
            None => {}
        }
        if width >= 32 && height >= 23 && self.working.is_none() {
            lines.extend(self.welcome(width, height));
        }
        lines.extend(self.panels.lines(Place::Above, width, height));
        let room = width.saturating_sub(2).max(1);
        let editor = self.editor.lines(room as u16);
        // On very short screens give the editor priority over the panels and the fuller status.
        let below = if let Some(menu) = &self.menu {
            menu.lines(width, height.saturating_sub(editor.len() + 2))
        } else {
            self.panels.lines(Place::Below, width, height)
        };
        // Short screens shed the status's descriptive parts (window, place, cost): see status().
        let short = height < editor.len() + below.len() + 6;
        lines.extend(self.parked_lines(width, height.saturating_sub(editor.len() + below.len() + 2)));
        for (at, line) in editor.into_iter().enumerate() {
            let mut spans = vec![Span::styled(if at == 0 { "› " } else { "  " }, GOLD)];
            spans.extend(line.spans);
            if at == 0 && self.editor.is_empty() {
                let hint = if self.working.is_some() { "Steer odla…" } else { "Ask odla…" };
                spans.push(Span::styled(hint, dim()));
                let used: usize = spans.iter().map(Span::width).sum();
                if width >= used + 8 {
                    spans.push(Span::styled(format!("{:>space$}", "/help", space = width - used), dim()));
                }
            }
            lines.push(cut(Line::from(spans), width));
        }
        lines.extend(below);
        lines.push(cut(self.status(width, short), width));
        lines
    }

    /// The dialogs put aside. One in view keeps its first rows where the prompt needs
    /// room: it is covered, not told of another size, so nothing in it moves.
    fn parked_lines(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        let key = self.keys.of(Action::ParkDialog).unwrap_or_default();
        let mut lines = Vec::new();
        for (at, open) in self.parked.iter().enumerate() {
            let last = at + 1 == self.parked.len();
            let mut shown = open.lines();
            if last && self.peek {
                let room = room.saturating_sub(lines.len());
                if room > 0 {
                    dialog::hint(&mut shown, format!(" · {key} goes back"), width);
                    lines.extend(tint(view::limited(shown, room, width), dim()));
                }
            } else if let Some(mut first) = shown.into_iter().next() {
                if last {
                    first.spans.insert(0, Span::raw(format!("{key} goes back to ")));
                }
                lines.extend(tint(vec![cut(first, width)], dim()));
            }
        }
        lines
    }

    /// Put the dialog in front aside, or bring back the last one.
    fn park(&mut self) {
        let (id, parked) = if let Some(open) = self.dialog.take_if(|open| open.parks) {
            let id = open.id;
            self.parked.push(open);
            self.peek = true;
            (id, true)
        } else if self.dialog.is_none() && let Some(open) = self.parked.pop() {
            let id = open.id;
            self.dialog = Some(open);
            (id, false)
        } else {
            return;
        };
        self.dialog_shown = None;
        self.agent.send(Command::ParkDialog { id, parked });
    }

    /// Whether stopping the turn would close a dialog that was put aside, with the
    /// answers so far. Then the keys that stop go back to it first.
    fn stop_closes_parked(&self) -> bool {
        self.working.is_some() && self.parked.last().is_some_and(|open| self.setup.shared.host.dialog_in_turn(open.id))
    }

    // On a short screen (`short`) the descriptive parts — window, place and cost — give way,
    // keeping the model, effort, context share and anything that needs attention.
    fn status(&self, width: usize, short: bool) -> Line<'static> {
        if self.quit_asked {
            return Line::styled("Press Ctrl+C again to exit", dim());
        }
        let effort = (!self.setup.efforts.is_empty()).then_some(self.setup.effort);
        let cost = self.setup.shared.host.state().cost;
        let usage = status::usage(self.context, if short { None } else { cost });
        let color = self.setup.shared.host.provider_color(&self.setup.model.provider).and_then(view::color);
        let window = if short { None } else { self.setup.context_window() };
        let mut spans = status::model(self.setup.model.short_name(), window, effort, color);
        let usage_width: usize = usage.iter().map(Span::width).sum();
        let room_for_label = usage_width + 2 < width;
        let width = if room_for_label { width - usage_width - 2 } else { width };

        let mut parts = Vec::new();
        if self.asleep {
            parts.push(vec![Span::styled("asleep", dim())]);
        }
        if self.stash.is_some() {
            parts.push(vec![Span::styled("prompt stashed", dim())]);
        }
        if self.setup.shared.shows.thinking {
            parts.push(vec![Span::styled("thinking shown", dim())]);
        }
        // Extensions are asked last and kept longest: in a narrow pane the
        // plainer parts (the view toggles) give way before what they report,
        // such as how many jobs run, is cut off at the end of the bar.
        let mine: Vec<Vec<Span<'static>>> = self.statuses.values().map(|line| view::status(line).collect()).collect();
        let separator = || Span::styled(" · ", dim());
        let joined = |parts: &[Vec<Span<'static>>]| parts.iter().flat_map(|part| [separator()].into_iter().chain(part.iter().cloned())).collect::<Vec<Span<'static>>>();
        let width_of = |parts: &[Vec<Span<'static>>]| parts.iter().map(|part| 3 + part.iter().map(Span::width).sum::<usize>()).sum::<usize>();
        let left: usize = spans.iter().map(Span::width).sum();
        while left + width_of(&parts) + width_of(&mine) > width && parts.pop().is_some() {}
        let taken = left + width_of(&parts) + width_of(&mine);
        if !short {
            let branch = self.branch.as_deref().map(clean);
            let room = width.saturating_sub(taken + 3);
            let place: Vec<Span> = status::place(&clean(&home_relative(&self.setup.cwd)), branch.as_deref(), room);
            if place.iter().map(Span::width).sum::<usize>() <= room && !place.is_empty() {
                spans.push(separator());
                spans.extend(place);
            }
        }
        spans.extend(joined(&parts));
        spans.extend(joined(&mine));
        let mut line = cut(Line::from(spans), width);
        if room_for_label {
            line.spans.push(Span::raw(" ".repeat(width + 2 - line.width())));
            line.spans.extend(usage);
        }
        line
    }

    // What the agent does

    fn event(&mut self, event: Event) {
        match event {
            Event::Prompt { kind: PromptKind::Wake, text } => {
                self.start_working();
                // Work that was not a call of this agent coming back is a report, printed as one: an agent or job reporting is a call finishing, not a message in the chat.
                match report_of(&text) {
                    Some(report) => self.add(report),
                    None => self.note(woken(&text).map_or(text.as_str(), |wake| self.agent.wake_preview(wake)), dim()),
                }
            }
            Event::Prompt { kind, text } => {
                self.remove_pending(kind, &text);
                self.print_prompt(&text);
            }
            Event::PromptsCancelled(prompts) => {
                let mut draft = Vec::new();
                for (kind, text) in prompts {
                    if let Some((_, text)) = woken(&text) {
                        self.note(&format!("The model was not told: {text}"), Style::new().fg(Color::Yellow));
                        continue;
                    }
                    self.remove_pending(kind, &text);
                    draft.push(text);
                }
                let text = self.editor.text();
                if !text.is_empty() {
                    draft.push(text);
                }
                self.editor.set(&draft.join("\n"));
                self.update_menu();
            }
            Event::Delta(Delta::Text(text)) => {
                self.speed.delta(&text);
                if !text.is_empty() {
                    self.doing = None;
                    self.print_thought(true);
                }
                // Leave this in the live area until the whole message can be transformed.
                self.reply.push_str(&clean(&text));
            }
            Event::Delta(Delta::Reasoning(text)) => {
                self.speed.delta(&text);
                if !text.trim().is_empty() {
                    self.doing = None;
                }
                self.thought.push_str(&clean(&text));
                self.print_thought(false);
            }
            Event::Delta(Delta::ToolInput(name)) => self.tool_input = Some(clean(&name)),
            Event::Delta(Delta::Arguments(json)) => self.speed.delta(&json),
            Event::Reply { id, message, usage, time, miss } => {
                self.tool_input = None;
                self.speed.reply(&usage, time);
                self.doing = None;
                self.reply = String::new();
                self.reply_shown.clear();
                self.print_thought(true);
                if let Message::Assistant(message) = message.as_ref() {
                    let text = reply_markdown(message);
                    let shown = self.agent.show_reply(ShownReply {
                        markdown: &text, id, has_tool_calls: message.tool_calls().next().is_some(),
                        replay_before: None,
                    });
                    self.add_reply(text, shown, message.tool_calls().next().is_some());
                }
                if let Some(used) = usage.context_tokens() {
                    self.context = Some((used, self.setup.context_window()));
                }
                self.cached = status::cached(&usage);
                if let Some(miss) = miss {
                    self.note(&status::missed(&miss), Style::new().fg(Color::Yellow));
                }
            }
            // The bar has the cost from the host.
            Event::Used { .. } => {}
            Event::ToolStart(call) => {
                let about = self.agent.show(&call).shortened(LINE_CHARS);
                self.running.push((call, about, Instant::now()));
            }
            Event::BecameJob { call, output, .. } => {
                self.running.retain(|(running, _, _)| running.id != call.id);
                let error = output.is_error;
                let color = if error { Color::Red } else { Color::Green };
                self.add_tool(&call, Style::new().fg(color), shown(output), error);
            }
            Event::ToolEnd { call, output } => {
                if call.function.name.as_str() == reload::TOOL_NAME && !output.is_error {
                    let quick = call.function.arguments.get("quick").is_some_and(|value| value.as_bool() == Some(true));
                    match reload::build(&self.setup.cwd) {
                        // What the user asked for stays.
                        Ok(_) if self.reload.as_ref().is_some_and(|reload| !reload.by_model) => {}
                        Ok(build) => self.reload = Some(Reload { build, quick, all: false, force: false, by_model: true, only_ghost: false }),
                        Err(error) => self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                    }
                }
                self.running.retain(|(running, _, _)| running.id != call.id);
                self.branch = status::branch(&self.setup.cwd);
                let error = output.is_error;
                let color = if error { Color::Red } else { Color::Green };
                self.add_tool(&call, Style::new().fg(color), shown(output), error);
            }
            Event::ShellEnd { command, tell, output } => {
                self.shell = None;
                self.branch = status::branch(&self.setup.cwd);
                let error = output.is_error;
                let color = if error { Color::Red } else { Color::Green };
                self.add_shell(&command, tell, Style::new().fg(color), &output.text, error);
                self.try_model();
            }
            Event::Retry { attempt, wait, error } => {
                self.tool_input = None;
                self.speed.drop_reply();
                self.reply.clear();
                self.reply_shown.clear();
                self.thought.clear();
                self.doing = None;
                self.retry(wait, attempt, &error);
            }
            Event::Compacting => {
                self.doing = Some(if self.leaving.is_some() { "Summing up the branch" } else { "Summing up the conversation" });
            }
            Event::Left { summary, waiting } => self.left(summary, waiting),
            Event::Compacted { before, after, why } => {
                self.doing = None;
                self.context = Some((after, self.setup.context_window()));
                let size = |tokens: u64| if tokens < 1000 { "<1k".into() } else { format!("{}k", tokens / 1000) };
                let why = match why {
                    Why::Full | Why::Asked => "",
                    Why::Model => " as the model asked",
                    Why::Forgotten => " after a long break",
                    Why::NewTask => " for a new task",
                };
                self.note(&format!("Summed up the conversation{why}: {} → {} tokens.", size(before), size(after)), dim());
            }
            Event::Warning(text) => self.note(&text, Style::new().fg(Color::Yellow)),
            Event::Note(text) => self.note(&text, dim()),
            Event::Restart(binary) => {
                if self.restart.is_none() && !self.is_free() {
                    self.note("Another session installed a new Odla. This one reloads once it is free.", dim());
                }
                self.restart = Some((binary, false));
            }
            Event::SetModel { name, done } => {
                self.model = Some((name, done));
                self.try_model();
            }
            Event::Status { extension, text: Some(text) } => drop(self.statuses.insert(extension, text)),
            Event::Status { extension, text: None } => drop(self.statuses.remove(extension)),
            Event::Title { extension, title: Some(title) } => self.title = Some((extension, clean(&title).replace('\n', " "))),
            Event::Title { extension, title: None } => drop(self.title.take_if(|(from, _)| *from == extension)),
            Event::Dialog { id, step: Step::Open } => {
                let (width, height) = terminal::size().unwrap_or((80, 24));
                let area = dialog::area(width, height);
                // It came just as this one was brought back, so that stays aside.
                self.parked.extend(self.dialog.take());
                self.dialog = Some(dialog::Open::new(id, area));
                self.dialog_shown = None;
                self.agent.send(Command::Dialog { id, input: DialogInput::Resize(area) });
            }
            Event::Dialog { id, step: Step::Close } => {
                self.parked.retain(|open| open.id != id);
                if self.dialog.take_if(|open| open.id == id).is_some() {
                    self.dialog_shown = None;
                }
            }
            Event::Dialog { id, step } => if let Some(open) = self.dialog.iter_mut().chain(&mut self.parked).find(|open| open.id == id) {
                match step {
                    Step::Show(view) => open.view = view,
                    Step::Parkable => open.parks = true,
                    // Done when the key was pressed.
                    Step::Open | Step::Parked(_) | Step::Close => {}
                }
            },
            Event::Panel { extension, key, panel } => self.panels.set(extension, key, panel),
            Event::Exit => self.quit = true,
            Event::Idle(outcome) => {
                if self.leaving.take().is_some() {
                    self.unstash();
                }
                self.speed.drop_reply();
                self.print_thought(true);
                let partial = std::mem::take(&mut self.reply);
                self.reply_shown.clear();
                self.tool_input = None;
                self.add_reply(partial, None, false);
                self.doing = None;
                self.running.clear();
                if outcome != Outcome::Done && self.reload.take_if(|reload| reload.by_model).is_some() {
                    self.note("Reload request cancelled.", dim());
                }
                match outcome {
                    Outcome::Done => {}
                    Outcome::Aborted => self.note("Stopped.", Style::new().fg(Color::Yellow)),
                    Outcome::Failed(error) => self.note(&error, Style::new().fg(Color::Red)),
                }
                self.working = (!self.pending.is_empty()).then(Instant::now);
                self.try_model();
                if self.working.is_none() {
                    self.setup.shared.host.foreground_idle();
                    // Give unused heap pages back to Linux while we wait for input.
                    #[cfg(all(target_os = "linux", target_env = "gnu"))]
                    // SAFETY: malloc_trim is thread-safe and zero requests no padding.
                    unsafe { libc::malloc_trim(0); }
                    if (!self.editor.is_empty() || self.stash.is_some()) && self.reload.take_if(|reload| reload.by_model).is_some() {
                        self.note("Reload skipped to keep your draft. Use /reload or /reload-quick when ready.", dim());
                    }
                    self.try_reload(false);
                }
            }
        }
    }

    fn remove_pending(&mut self, kind: PromptKind, text: &str) {
        if let Some(at) = self.pending.iter().position(|(mode, prompt)| *mode == kind && prompt == text) {
            self.pending.remove(at);
        }
    }

    // What the user does

    fn input(&mut self, input: Input) -> anyhow::Result<()> {
        match input {
            Input::Key(key) if key.kind != KeyEventKind::Release => {
                let previous_escape = self.last_escape.take();
                let last_key = self.last_key.replace(Instant::now());
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                if control && key.code == KeyCode::Char('c') {
                    let picking = matches!(self.front(), Some(Front::Picker | Front::Answers));
                    self.interrupt();
                    if picking {
                        self.unstash();
                    }
                    self.update_menu();
                    return Ok(());
                }
                self.quit_asked = false;
                let front = self.front();
                match front {
                    Some(Front::Dialog) => {
                        if self.dialog.as_ref().is_some_and(|open| open.parks)
                            && matches!(self.keys.find(key), Some(Binding::Action(Action::ParkDialog)))
                        {
                            self.park();
                        } else if let Some(open) = &mut self.dialog
                            && let Some(press) = open.key(key, last_key)
                        {
                            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Key(press) });
                        }
                        return Ok(());
                    }
                    Some(Front::Leaving) => {
                        if key.code == KeyCode::Esc {
                            self.stop();
                        }
                        return Ok(());
                    }
                    _ => {}
                }
                // The keys that only change what is shown work also while a
                // prompt of ours waits for an answer, a picker or /reply
                // included: they redraw what is behind it and touch nothing
                // it owns. A dialog of an extension still gets every key.
                if let Some(Binding::Action(action @ (Action::ToggleResults | Action::ToggleThinking | Action::ToggleCompact))) = self.keys.find(key).cloned() {
                    self.act(action);
                    return Ok(());
                }
                if front == Some(Front::Picker) {
                    self.pick_key(key);
                    self.unstash();
                    self.update_menu();
                    return Ok(());
                }
                if front == Some(Front::Answers) {
                    self.answers_key(key);
                    self.unstash();
                    self.update_menu();
                    return Ok(());
                }
                if front == Some(Front::Approval) {
                    self.approval_key(key);
                    return Ok(());
                }
                if front == Some(Front::Question) {
                    self.trust_key(key);
                    return Ok(());
                }
                if self.menu_key(key) {
                    return Ok(());
                }
                match key.code {
                    // One by the model goes with its turn.
                    KeyCode::Esc if self.reload.as_ref().is_some_and(|reload| !reload.by_model || self.working.is_none()) => {
                        self.reload = None;
                        self.note("Reload cancelled.", dim());
                    }
                    KeyCode::Esc if self.shell.is_some() => self.agent.send(Command::StopShell),
                    KeyCode::Esc if self.stop_closes_parked() => self.park(),
                    KeyCode::Esc if self.working.is_none() && self.editor.is_empty() => {
                        if previous_escape.is_some_and(|at| at.elapsed() < Duration::from_millis(500)) {
                            if let Err(error) = self.command("tree") {
                                self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
                            }
                        } else {
                            self.last_escape = Some(Instant::now());
                        }
                    }
                    KeyCode::Esc => self.stop(),
                    _ => match self.keys.find(key).cloned() {
                        // Then it is an ordinary key of the editor, which deletes.
                        Some(Binding::Action(Action::Exit)) if !self.editor.is_empty() => self.editor.key(key),
                        Some(Binding::Action(action)) => self.act(action),
                        Some(Binding::Run(command)) => {
                            self.submit_text(PromptKind::Steering, command);
                            self.unstash();
                        }
                        None => self.editor.key(key),
                    },
                }
                self.update_menu();
            }
            Input::Paste(text) => {
                self.last_escape = None;
                match self.front() {
                    Some(Front::Dialog) => {
                        if let Some(open) = &self.dialog {
                            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Paste(text) });
                        }
                    }
                    Some(Front::Picker) => {
                        if let Some(picker) = &mut self.picker {
                            picker.paste(&text);
                        }
                    }
                    Some(Front::Answers) => {
                        if let Some(answers) = &mut self.answers {
                            answers.paste(&text);
                        }
                    }
                    Some(Front::Approval | Front::Question | Front::Leaving) => {}
                    None => {
                        self.editor.paste(&text);
                        self.update_menu();
                    }
                }
            }
            Input::Mouse(mouse) => {
                if let Some(event) = self.mouse(mouse)
                    && let Some(open) = &self.dialog {
                    self.agent.send(Command::Dialog { id: open.id, input: event });
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Mouse input in the dialog as last drawn, told as a [`DialogInput`] tells it.
    fn mouse(&mut self, mouse: MouseEvent) -> Option<DialogInput> {
        let kind = dialog::kind(mouse.kind)?;
        let (x, y) = dialog::at(mouse.column, mouse.row, self.dialog_top?, self.dialog_rows)?;
        let last = self.last_key;
        let Some(open) = &mut self.dialog else { return None };
        if !open.mouse(last) {
            return None;
        }
        Some(DialogInput::Mouse { kind, x, y })
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Submit => self.submit(PromptKind::Steering),
            Action::FollowUp => self.submit(PromptKind::FollowUp),
            Action::Newline => self.editor.newline(),
            Action::Recall => self.agent.send(Command::CancelSteering),
            Action::NextEffort => self.next_effort(),
            Action::Stash => self.toggle_stash(),
            Action::PasteImage => self.paste_image = true,
            Action::ToggleResults => {
                self.setup.shared.shows.results ^= true;
                self.setup.sync_fork_arguments();
                self.reflow_at = Some(Instant::now());
            }
            Action::ToggleThinking => {
                self.setup.shared.shows.thinking ^= true;
                self.setup.sync_fork_arguments();
                self.reflow_at = Some(Instant::now());
            }
            Action::ToggleCompact => {
                self.setup.shared.shows.compact ^= true;
                self.setup.sync_fork_arguments();
                self.setup.shared.host.set_compact_view(self.setup.shared.shows.compact);
                self.reflow_at = Some(Instant::now());
            }
            Action::ParkDialog => self.park(),
            Action::Exit => self.quit = true,
        }
    }

    /// Match the menu to what is in the editor.
    fn update_menu(&mut self) {
        match self.editor.naming() {
            Some(name) => self.menu.get_or_insert_with(|| Menu::new(&self.setup.cwd, self.setup.trusted(), self.agent.commands())).filter(name),
            None => match self.editor.arguing().map(|(name, argument)| (name.to_owned(), argument.to_owned())) {
                // The commands whose arguments are worth offering by name, with what each takes.
                Some((ref command, ref argument)) if matches!(command.as_str(), "reload" | "reload-quick" | "effort" | "jobs") => {
                    let items = match command.as_str() {
                        "effort" => self.setup.efforts.iter().map(|effort| (effort.name().to_owned(), if *effort == self.setup.effort { "the level in use".to_owned() } else { String::new() })).collect(),
                        "jobs" => vec![("stop".to_owned(), "Stop a background job, then its number".to_owned())],
                        _ => [("all", "Build once, then reload every open session, each once it is free"), ("force", "Stop this session's work at once instead of waiting until it is free")].into_iter().map(|(name, about)| (name.to_owned(), about.to_owned())).collect(),
                    };
                    self.menu.get_or_insert_with(|| Menu::new(&self.setup.cwd, self.setup.trusted(), self.agent.commands())).filter_argument(command, argument, items)
                }
                _ => self.menu = None,
            },
        }
    }

    /// Let an open menu use `key`. `false` when the key is not for it.
    fn menu_key(&mut self, key: KeyEvent) -> bool {
        let Some(menu) = self.menu.as_mut().filter(|menu| menu.is_open() && key.modifiers.is_empty()) else {
            return false;
        };
        match key.code {
            KeyCode::Up => menu.up(),
            KeyCode::Down => menu.down(),
            KeyCode::Esc => menu.close(),
            // Enter sends a name, or an argument, that is complete.
            KeyCode::Enter if menu.marked() == self.editor.naming() => return false,
            KeyCode::Enter if self.editor.arguing().is_some_and(|(_, typed)| menu.marked() == Some(typed)) => return false,
            KeyCode::Tab | KeyCode::Enter => {
                let name = menu.marked().unwrap_or_default().to_owned();
                let command = menu.for_command().map(str::to_owned);
                self.menu = None;
                // `stop` is followed by a number that is still to type.
                self.editor.set(&match command.as_deref() {
                    Some("jobs") => format!("/jobs {name} "),
                    Some(command) => format!("/{command} {name}"),
                    None => format!("/{name} "),
                });
                // These show something without an argument, so they need no second key.
                if matches!(name.as_str(), "model" | "mcp") {
                    match self.command(&name) {
                        // Empty list: leave /model ready for a full ID.
                        Ok(_) if name == "model" && !matches!(self.front(), Some(Front::Picker | Front::Approval)) => {}
                        Ok(_) => self.editor.set(""),
                        Err(error) => self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                    }
                    self.unstash();
                }
            }
            _ => return false,
        }
        true
    }

    fn interrupt(&mut self) {
        match self.front() {
            Some(Front::Dialog) => {
                // It goes at once, whatever the extension does.
                if let Some(open) = self.dialog.take() {
                    self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Closed });
                }
            }
            Some(Front::Picker) => drop(self.picker.take()),
            Some(Front::Answers) => drop(self.answers.take()),
            Some(Front::Approval) => {
                drop(self.approval.take());
                self.agent.send(Command::UserWait(None));
            }
            Some(Front::Question) => {
                drop(self.question.take());
                self.agent.send(Command::UserWait(None));
            }
            // Leaving is not interrupted here: Ctrl+C falls through to the
            // editor and the work under it, as it did before.
            Some(Front::Leaving) | None => {
                if !self.editor.is_empty() {
                    self.editor.set("");
                } else if self.shell.is_some() {
                    self.agent.send(Command::StopShell);
                } else if self.stop_closes_parked() {
                    self.park();
                } else if self.working.is_some() {
                    self.stop();
                } else if self.quit_asked {
                    self.quit = true;
                } else {
                    self.quit_asked = true;
                }
            }
        }
    }

    /// Stop the work, and give back the prompts it had not taken up.
    fn stop(&mut self) {
        if self.working.is_none() {
            return;
        }
        self.agent.send(Command::Abort);
    }

    fn set_effort(&mut self, effort: Effort) {
        self.setup.effort = effort;
        self.setup.sync_fork_arguments();
        self.agent.send(Command::SetEffort(effort));
    }

    /// The next level that the model takes, and after the highest the lowest.
    fn next_effort(&mut self) {
        let levels = &self.setup.efforts;
        match levels.iter().find(|level| **level > self.setup.effort).or(levels.first()) {
            Some(level) => self.set_effort(*level),
            None => self.note(NO_EFFORT, dim()),
        }
    }

    /// Put aside what is typed, or bring it back when nothing is.
    fn toggle_stash(&mut self) {
        let text = self.editor.text();
        if text.trim().is_empty() {
            if self.stash.is_none() {
                self.note("There is no prompt to stash.", dim());
            }
            self.unstash();
        } else if self.stash.is_some() {
            self.note("A prompt is already stashed. It comes back once you send this one.", Style::new().fg(Color::Yellow));
        } else {
            self.stash = Some(text);
            self.editor.set("");
        }
    }

    /// Bring back the stashed prompt, unless that would replace another. While
    /// a picker or /reply is open it waits, as those may put a prompt in the editor.
    fn unstash(&mut self) {
        if !matches!(self.front(), Some(Front::Picker | Front::Answers | Front::Leaving)) && self.editor.text().trim().is_empty() && let Some(text) = self.stash.take() {
            self.editor.set(&text);
        }
    }

    fn submit(&mut self, kind: PromptKind) {
        if let Some(text) = self.editor.submit() {
            self.submit_text(kind, text);
            self.unstash();
        }
    }

    fn submit_text(&mut self, kind: PromptKind, text: String) {
        self.welcome = None;
        self.peek = false;
        if let Some(command) = text.strip_prefix('!') {
            let (command, tell) = command.strip_prefix('!').map_or((command, true), |command| (command, false));
            let command = command.trim().to_owned();
            if !command.is_empty() {
                if self.shell.is_some() {
                    // With a key for the command, there may be a draft.
                    if self.editor.is_empty() {
                        self.editor.set(&text);
                    }
                    return self.note("Another command is running. Esc stops it.", Style::new().fg(Color::Yellow));
                }
                self.shell = Some((command.clone(), tell));
                return self.agent.send(Command::Shell { command, tell });
            }
        }
        if let Some(command) = text.strip_prefix('/')
            // A path such as /etc/hosts is not a command.
            && !command.split_whitespace().next().unwrap_or_default().contains('/')
        {
            match self.command(command) {
                Ok(true) => return,
                Ok(false) if skills::is_call(&self.setup.cwd, self.setup.trusted(), &text) => {}
                Ok(false) => {
                    let name = command.split_whitespace().next().unwrap_or_default();
                    return self.note(&format!("There is no command or skill /{name}. Try /help."), Style::new().fg(Color::Red));
                }
                Err(error) => return self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
            }
        }
        self.send(kind, text);
    }

    fn send(&mut self, kind: PromptKind, text: String) {
        self.start_working();
        self.pending.push((kind, text.clone()));
        self.agent.send(match kind {
            PromptKind::Steering => Command::Prompt(text),
            PromptKind::FollowUp | PromptKind::Wake => Command::Queue(text),
        });
    }

    fn start_working(&mut self) {
        self.welcome = None;
        if self.working.is_none() {
            self.working = Some(Instant::now());
            self.branch = status::branch(&self.setup.cwd);
        }
    }

    /// Whether a restart loses nothing: no work, draft or choice. A stashed
    /// prompt can wait there for long, so it goes along instead.
    fn is_free(&self) -> bool {
        self.editor.is_empty() && self.is_idle()
    }

    fn can_restart(&self) -> bool {
        self.is_free() || (self.restart.as_ref().is_some_and(|(_, draft)| *draft) && self.is_idle())
    }

    /// The overlay in front, by `front_of`. Leaving is in it, although it
    /// does not by itself stop the session being idle: the summarising it
    /// waits for does, through `working`.
    fn front(&self) -> Option<Front> {
        front_of(
            self.dialog.is_some(),
            self.leaving.is_some(),
            self.picker.is_some(),
            self.answers.is_some(),
            self.approval.is_some(),
            self.question.is_some(),
        )
    }

    fn is_idle(&self) -> bool {
        self.working.is_none()
            && self.shell.is_none()
            && self.parked.is_empty()
            && !matches!(self.front(), Some(Front::Dialog | Front::Picker | Front::Answers | Front::Approval | Front::Question))
            && !self.setup.shared.host.is_busy()
    }

    /// Start the build of the reload that was asked for, if it can be now. It
    /// waits for the work, which may be in the middle of editing the checkout.
    /// `with_draft` is for when what is typed may go along.
    fn try_reload(&mut self, with_draft: bool) {
        let free = self.is_free();
        let stopped = self.working.is_none() && self.shell.is_none();
        if let Some(reload) = self.reload.take_if(|reload| free || (with_draft && !reload.by_model) || (reload.force && stopped)) {
            self.note(&format!("Building and installing Odla from {}", reload.build.source.display()), dim());
            self.build = Some(reload);
        }
    }

    /// Run a built-in command. `false` when there is none with that name.
    fn command(&mut self, command: &str) -> anyhow::Result<bool> {
        // These read the settings again, which the user may just have changed.
        if matches!(command.split_whitespace().next(), Some("reload" | "reload-quick" | "model")) && let Some(approval) = Approval::new() {
            self.add(Item::Changes(approval.changes()));
            self.approval = Some((approval, command.to_owned()));
            self.agent.send(Command::UserWait(Some(WaitReason::Approval)));
            return Ok(true);
        }
        self.run_command(command)
    }

    fn approval_key(&mut self, key: KeyEvent) {
        let Some(answer) = self.approval.as_mut().and_then(|(approval, _)| approval.key(key)) else { return };
        let Some((_, command)) = self.approval.take() else { return };
        self.agent.send(Command::UserWait(None));
        if let Err(error) = answer.and_then(|()| self.run_command(&command)) {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
    }

    /// The token count, cache and speed of the last reply, as they were in the status bar.
    fn stats(&self) -> String {
        let mut parts = Vec::new();
        if let Some((used, _)) = self.context {
            parts.push(format!("{} tokens", status::tokens(used)));
        }
        if let Some(percent) = self.cached {
            parts.push(format!("cache {percent}%"));
        }
        if let Some(speed) = self.speed.text() {
            parts.push(speed);
        }
        if parts.is_empty() { "No stats yet.".into() } else { parts.join(" \u{00b7} ") }
    }

    fn run_command(&mut self, command: &str) -> anyhow::Result<bool> {
        let (name, argument) = command.trim().split_once(char::is_whitespace).unwrap_or((command.trim(), ""));
        let name = if name == "clear" { "new" } else { name };
        let argument = argument.trim();
        if (self.working.is_some() || self.shell.is_some()) && matches!(name, "new" | "resume" | "tree" | "compact" | "retry" | "model" | "mcp" | "trust") {
            anyhow::bail!("Stop the work first, with Esc.");
        }
        match name {
            "help" => {
                // Headings in cyan, what is named in bold and what it does in the
                // terminal's own foreground: in one grey the sections and the
                // keys could not be told from the explanations.
                let heading = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
                let named = Style::new().add_modifier(Modifier::BOLD);
                let row = |name: &str, about: &str| {
                    Line::from(vec![Span::raw("  "), Span::styled(name.to_owned(), named), Span::raw(format!("  {about}"))])
                };
                let mut lines = vec![Line::styled("Keys", heading)];
                lines.extend(self.keys.bindings().iter().map(|(key, about)| row(key, about)));
                lines.push(row("Esc", "stops the work"));
                lines.push(row("Esc Esc or /tree", "browses branches when idle; Alt+Enter there also sums up the one you leave"));
                lines.push(Line::default());
                lines.push(Line::styled("Typing", heading));
                lines.push(row("!<command>", "runs a command and shows the model its output; !!<command> does not show it"));
                lines.push(row("/<skill> <what to do>", "uses a skill"));
                lines.push(row("Tab", "completes a name after /"));
                lines.push(Line::default());
                lines.push(Line::styled("Commands", heading));
                for (name, about) in menu::COMMANDS {
                    let about = if *name == "reply" {
                        "Answer the last reply part by part, with each part quoted above its answer"
                    } else {
                        about
                    };
                    lines.push(row(&format!("/{name}"), about));
                }
                let commands = self.agent.commands();
                if !commands.is_empty() {
                    lines.push(Line::default());
                    lines.push(Line::styled("Commands from extensions", heading));
                    for command in commands {
                        lines.push(row(&format!("/{}", command.name), command.about));
                    }
                }
                self.add(Item::List(lines));
            }
            "quit" | "exit" => self.quit = true,
            "new" => {
                self.open(Self::agent_config(&self.setup)?, self.setup.new_session(), Vec::new());
                self.separator("New session.");
                self.logo(true);
                self.show_context(true, true);
            }
            "context" => self.list_context(),
            "skills" => self.list_skills(),
            "mcp" => match argument.split_once(char::is_whitespace) {
                Some(("login", server)) => self.login = Some(Arc::clone(self.setup.shared.server(server.trim())?)),
                Some(("logout", server)) => {
                    let was = self.setup.shared.server(server.trim())?.logout()?;
                    self.note(if was { "Signed out." } else { "There was no sign-in." }, dim());
                }
                _ if argument.is_empty() => self.pick_servers(),
                // One server name on its own opens what can be done with it.
                _ => {
                    let server = Arc::clone(self.setup.shared.server(argument)?);
                    let row = self.server_row(&server);
                    self.picker = Some(Picker::server_actions(&row));
                }
            },
            "trust" => {
                self.question = Some(Question::new(&self.setup));
                self.agent.send(Command::UserWait(Some(WaitReason::Trust)));
            }
            "resume" => self.pick(Asked::default())?,
            "tree" => {
                let nodes = if self.session.exists() { Session::tree(&self.session)? } else { Vec::new() };
                if nodes.is_empty() {
                    self.note("No messages in this session yet.", dim());
                } else {
                    self.picker = Some(Picker::tree(nodes));
                }
            }
            "reply" => {
                self.answers = Answers::new(self.printed.last_reply());
                if self.answers.is_none() {
                    self.note("There is no reply to answer yet.", dim());
                }
            }
            "stats" => {
                anyhow::ensure!(argument.is_empty(), "Use /stats alone.");
                self.note(&self.stats(), dim());
            }
            "jobs" => match argument.strip_prefix("stop").map(|number| number.trim().parse()) {
                Some(Ok(number)) => {
                    anyhow::ensure!(self.setup.shared.host.stop_job(number), "There is no background job {number}.");
                    self.note(&format!("Stopping background job {number}."), dim());
                }
                None if argument.is_empty() => self.note(&self.setup.shared.host.list_jobs(), dim()),
                _ => anyhow::bail!("Use /jobs or /jobs stop <number>."),
            },
            "compact" => {
                self.agent.send(Command::Compact);
                self.start_working();
            }
            "retry" => {
                anyhow::ensure!(argument.is_empty(), "Use /retry alone.");
                self.agent.send(Command::Retry);
                self.start_working();
            }
            "reload" | "reload-quick" => {
                anyhow::ensure!(matches!(argument, "" | "all" | "force"), "Use /{name}, /{name} all or /{name} force.");
                let force = argument == "force";
                let build = reload::build(&self.setup.cwd)?;
                self.reload = Some(Reload { build, quick: name == "reload-quick", all: argument == "all", force, by_model: false, only_ghost: false });
                if force {
                    if self.shell.is_some() {
                        self.agent.send(Command::StopShell);
                    }
                    self.stop();
                }
                self.try_reload(false);
            }
            "sleep" => self.sleepy = Some(true),
            // Neither an ID nor a role: search for it, as pi does.
            "model" if argument.is_empty() || Config::load()?.model(argument).is_err() => self.pick_model(argument)?,
            "model" => self.switch_model(argument)?,
            // Sending any command brings it back.
            "unstash" => {
                if self.stash.is_none() {
                    self.note("There is no stashed prompt.", dim());
                }
            }
            "effort" => {
                let levels = &self.setup.efforts;
                anyhow::ensure!(!levels.is_empty(), NO_EFFORT);
                let effort = argument.parse().ok().filter(|effort| levels.contains(effort));
                self.set_effort(effort.ok_or_else(|| anyhow::anyhow!("Use /effort {}.", Effort::list(levels)))?);
            }
            _ if self.agent.commands().iter().any(|command| command.name == name) => {
                self.agent.send(Command::Run { name: name.into(), arguments: argument.into() });
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn trust_key(&mut self, key: KeyEvent) {
        let Some(question) = &mut self.question else { return };
        let before = self.setup.trust;
        let result = question.key(key, &mut self.setup);
        if matches!(result, Ok(Answer::Wait)) {
            return;
        }
        self.question = None;
        self.agent.send(Command::UserWait(None));
        if let Err(error) = &result {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
        if self.setup.trust == before {
            return;
        }
        // The system prompt has the instructions and skills.
        if let Err(error) = Self::agent_config(&self.setup).and_then(|config| self.restart(config)) {
            self.setup.trust = before;
            return self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
        self.note(if self.setup.trusted() { "This project is trusted." } else { "This project is not trusted." }, dim());
        self.show_context(true, true);
    }

    fn answers_key(&mut self, key: KeyEvent) {
        if (key.code, key.modifiers) == (KeyCode::Esc, KeyModifiers::NONE) {
            return self.keep_answers();
        }
        let kind = match self.keys.find(key) {
            Some(Binding::Action(Action::Submit)) => PromptKind::Steering,
            Some(Binding::Action(Action::FollowUp)) => PromptKind::FollowUp,
            Some(Binding::Action(Action::Newline)) => return self.answers.iter_mut().for_each(Answers::newline),
            _ => return self.answers.iter_mut().for_each(|answers| answers.key(key)),
        };
        let prompt = self.answers.take().map(Answers::prompt).unwrap_or_default();
        if !prompt.is_empty() {
            self.editor.remember(&prompt);
            self.send(kind, prompt);
        }
    }

    /// Close /reply, with what was answered in the editor.
    fn keep_answers(&mut self) {
        let prompt = self.answers.take().map(Answers::prompt).unwrap_or_default();
        if !prompt.is_empty() {
            // Recalled prompts may have come there meanwhile.
            let text = self.editor.text();
            self.editor.set(&if text.is_empty() { prompt } else { format!("{prompt}\n\n{text}") });
        }
    }

    fn pick_key(&mut self, key: KeyEvent) {
        let Some(picker) = &mut self.picker else { return };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => self.picker = None,
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some(choice) = picker.selected() else { return };
                self.picker = None;
                let result = match choice {
                    Choice::Session(chosen) => match Session::open(&chosen.path) {
                        Err(error) if error.is::<InUse>() => {
                            self.picker = Some(Picker::in_use(chosen));
                            Ok(())
                        }
                        opened => opened.and_then(|(session, history)| self.resume(session, history)),
                    },
                    Choice::Leave => Ok(()),
                    Choice::Fork(session) => Session::copy(&session.path, &self.setup.cwd)
                        .and_then(|copy| Session::open(&copy))
                        .and_then(|(session, history)| self.resume(session, history)),
                    Choice::Model { name, .. } => self.switch_model(&name),
                    Choice::Node(node, _) => self.go_to(node, None),
                    Choice::Server(row) => {
                        self.picker = Some(Picker::server_actions(&row));
                        Ok(())
                    }
                    Choice::ServerAction(row, action, _) => self.server_action(&row, action),
                };
                if let Err(error) = result {
                    self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
                }
            }
            (KeyCode::Enter, KeyModifiers::ALT) => {
                let Some(Choice::Node(node, _)) = picker.selected() else { return };
                self.picker = None;
                // An extension may have started it while the tree was open.
                if self.working.is_some() {
                    return self.note("Stop the work first, with Esc.", Style::new().fg(Color::Red));
                }
                self.leaving = Some(node.clone());
                self.agent.send(Command::Leave(node));
                self.start_working();
            }
            _ => picker.key(key),
        }
    }

    /// Go on from `node` of the tree, with the summary of the branch that is left.
    fn go_to(&mut self, node: TreeNode, summary: Option<&str>) -> anyhow::Result<()> {
        let config = Self::agent_config(&self.setup)?;
        let (mut session, mut history) = node.select(&self.session)?;
        if let Some(summary) = summary {
            let message = branch_message(summary);
            session.append(&message)?;
            history.push(message);
        }
        self.editor = Editor::new();
        self.note("Continuing from the session tree.", dim());
        self.open(config, session, history);
        if let Some(prompt) = node.prompt {
            self.editor.set(&prompt);
            self.update_menu();
        }
        Ok(())
    }

    /// The branch to leave is summed up, and its agent has ended.
    fn left(&mut self, summary: Option<String>, waiting: Vec<String>) {
        let Some(node) = self.leaving.take() else { return };
        self.working = None;
        self.doing = None;
        self.setup.shared.host.foreground_idle();
        if summary.is_none() {
            self.note("There was nothing to sum up.", dim());
        }
        if let Err(error) = self.go_to(node, summary.as_deref()) {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
            // Stay, but that takes an agent too.
            if let Err(error) = Self::agent_config(&self.setup).and_then(|config| self.restart(config)) {
                self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
            }
        }
        for text in waiting {
            self.agent.send(Command::Wake(text));
        }
        self.unstash();
        self.try_reload(false);
    }
}

/// The first row of `line`, marked when there is more.
fn cut(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let mut row = text::truncate(&line, width.saturating_sub(1));
    row.spans.push(Span::styled("…", dim()));
    row
}

fn prompt_lines(prompt: &str, width: usize, style: Style, quoted: Style, hang: &[Span<'static>]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for line in clean(prompt).lines() {
        // Quotes, as from /reply, stand back behind what the user says.
        let style = if line.starts_with('>') { quoted } else { style };
        lines.extend(wrap(&Line::styled(line.to_owned(), style), width, hang));
    }
    lines
}

/// Each separate text part starts a new block. Thinking and calls are not Markdown here.
fn reply_markdown(message: &AssistantMessage) -> String {
    let mut markdown = String::new();
    for part in &message.content {
        if let AssistantContent::Text(text) = part {
            if !markdown.is_empty() {
                markdown.push_str("\n\n");
            }
            markdown.push_str(&clean(&text.text));
        }
    }
    markdown
}

/// What the model thinks, to tell apart from what it says.
fn thought_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut lines = markdown::render_beside(text, width, printed::has_gutter(width));
    for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
        span.style = span.style.patch(dim().add_modifier(Modifier::ITALIC));
    }
    lines
}

/// What a command that the user runs starts with.
fn mark(tell: bool) -> &'static str {
    if tell { "!" } else { "!!" }
}

/// A call: its name, and what the tool shows of it.
fn about_lines(name: &str, about: &View, width: usize, dot: Style, results: bool) -> Vec<Line<'static>> {
    // What follows a tool row is aligned with the name.
    let hang = [Span::raw("  ")];
    let mut lines = Vec::new();
    let mut parts = view::parts(about, width.saturating_sub(2).max(1));
    // A failure has a mark of its own, not only a color. A call that went well is quiet.
    let failed = dot.fg == Some(Color::Red);
    let mark = match name.starts_with('!') {
        true => Span::styled("› ", if failed { dot } else { dot.fg(GOLD) }),
        false if failed => Span::styled("✗ ", dot.fg(CORAL)),
        false => Span::styled("▸ ", if dot.fg == Some(GOLD) { dot } else { dim() }),
    };
    // A drawing has to stay in one piece, so it goes below the name.
    let drawn = parts.iter().any(|(_, wraps)| !wraps);
    if parts.is_empty() || drawn {
        parts.insert(0, (Line::default(), true));
    }
    let most = if drawn { VIEW_ROWS } else { OUTPUT_ROWS };
    for (at, (mut line, wraps)) in parts.into_iter().enumerate() {
        if at == 0 {
            // Names stand in a column, as in the concept: padded to six, with a space after a longer one. A user's own command ("!" or "!!") is not padded.
            let field = if name.starts_with('!') || name.len() >= 6 { format!("{name} ") } else { format!("{name:<6}") };
            let name = Span::styled(if line.spans.is_empty() { name.to_owned() } else { field }, if dot == dim() { dot } else { dot.fg(BLUE) });
            line.spans.splice(0..0, [mark.clone(), name]);
        } else {
            line.spans.insert(0, hang[0].clone());
        }
        if wraps {
            lines.extend(wrap(&line, width, &hang));
        } else {
            lines.push(cut(line, width));
        }
        if lines.len() > most {
            lines.truncate(most);
            // Hidden results hide even the …: nothing stands in for what is not there.
            if results {
                lines.push(Line::styled("  …", dim()));
            }
            break;
        }
    }
    lines
}

/// Work that was not a call of this agent, coming back as a report: an agent or a command in a pane, an agent reporting to the one that started it, or a call of this agent that went on in the background. What it was told with is its head, as one sentence, and what it gave is its body. A wake that is only a note is none of these.
fn report_of(text: &str) -> Option<Item> {
    let (from, text) = woken(text)?;
    let report = |head: &str, body: &str, markdown: bool, error: bool| Item::Report {
        head: head.trim().to_owned(),
        dot: Style::new().fg(if error { Color::Red } else { Color::Green }),
        text: body.trim().to_owned(), markdown, error,
    };
    if from == "panes" {
        let (head, body) = text.split_once("\n\n")?;
        let kind = head.strip_prefix("The ")?.split_once(" in the pane ")?.0;
        let head = head.trim_end_matches(" Its output:").trim_end_matches(" It said:");
        let error = head.ends_with("was quit before it had a reply")
            || head.split("ended with exit code ").nth(1).is_some_and(|code| code.trim_end_matches('.').parse::<i32>().is_ok_and(|code| code != 0));
        return Some(report(head, body, kind != "command", error));
    }
    if from == "agents" {
        let (head, body) = match text.split_once("\n\nIts reply so far:\n\n") {
            Some((head, body)) => (head, body),
            None => text.split_once("\n\n")?,
        };
        let head = head.replace('\n', " ");
        let error = head.contains(") failed:");
        let head = head.trim_end_matches(" Its reply:").trim_end_matches(" Its reply so far:");
        return Some(report(head, body, true, error));
    }
    if from == JOBS {
        let (head, body) = text.split_once("\n\n")?;
        let error = head.contains(") failed after ");
        return Some(report(head.trim_end_matches(" Its result:"), body, false, error));
    }
    None
}

/// What to show of a result.
fn shown(output: ToolOutput) -> Output {
    match output.view {
        Some(view) => Output::View(view.shortened(VIEW_ROWS * LINE_CHARS)),
        None => Output::Rows(text_rows(&output.text, OUTPUT_ROWS)),
    }
}

fn row(text: String, style: Style, wraps: bool) -> Row {
    Row { line: Line::styled(text.chars().take(LINE_CHARS).collect::<String>(), style), wraps }
}

/// The last lines of `text`, at most `most`.
fn text_rows(text: &str, most: usize) -> Vec<Row> {
    let text = clean(text);
    let shown: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let hidden = shown.len().saturating_sub(most);
    let mut lines = Vec::new();
    if hidden > 0 {
        lines.push(row(format!(" … {hidden} earlier lines"), dim(), false));
    }
    for line in &shown[hidden..] {
        // A long line, such as minified code, gets two rows.
        lines.push(row(format!(" {line}"), dim(), true));
    }
    lines
}

fn home_relative(path: &Path) -> String {
    match std::env::var_os("HOME").and_then(|home| path.strip_prefix(home).ok().map(Path::to_owned)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_markdown_contains_all_and_only_the_assistants_text() {
        let call = ToolCall::from_wire("call_1", odla_core::message::ToolFunction::new("bash".try_into().unwrap(), serde_json::json!({"command":"ignored"})));
        let message = AssistantMessage::new(vec![
            AssistantContent::text("First #8."),
            AssistantContent::ToolCall(call),
            AssistantContent::text("In owner/repo.\x1b[0m"),
        ]);
        assert_eq!(reply_markdown(&message), "First #8.\n\nIn owner/repo.");
    }

    #[test]
    fn a_finished_call_dims_just_before_it_expires() {
        let finished = Instant::now();
        let end = finished + RECENT;
        let fade = end - RECENT_FADE;
        let faint = dim().add_modifier(Modifier::DIM);
        assert_eq!(recent_frame(finished, fade - Duration::from_millis(1)), Some((dim(), fade)));
        assert_eq!(recent_frame(finished, fade), Some((faint, end)));
        assert_eq!(recent_frame(finished, end), None);
        assert_eq!(recent_frame(finished, end + FRAME), None);
    }

    #[test]
    fn a_fading_call_is_tinted_without_losing_its_styles() {
        let faint = dim().add_modifier(Modifier::DIM);
        let lines = tint(vec![Line::from(vec![
            Span::styled("● bash", Style::new().add_modifier(Modifier::BOLD)),
            Span::styled("ls", Style::new().fg(Color::Cyan)),
        ])], faint);
        assert_eq!(lines[0].spans[0].style, faint.add_modifier(Modifier::BOLD));
        assert_eq!(lines[0].spans[1].style, faint);
    }

    #[test]
    fn there_is_a_spinner_for_each_call_and_it_stops_while_that_waits() {
        let shown = |ids: &[&str], held: &[&str]| {
            let [ids, held] = [ids, held].map(|ids| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>());
            Line::from(spinners("◑", &ids, &held)).to_string()
        };
        assert_eq!(shown(&[], &[]), "◑");
        // The script `a` waits for two calls, `ab` has none yet.
        assert_eq!(shown(&["a", "a/1", "a/2", "ab"], &["a/2"]), "◑◐◑");
        assert_eq!(shown(&["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"], &["9"]), "◑◑◑◑◑◑◑◑ +2");
    }

    #[test]
    fn the_front_panel_is_the_first_of_those_set() {
        assert_eq!(front_of(false, false, false, false, false, false), None);
        assert_eq!(front_of(true, true, true, true, true, true), Some(Front::Dialog));
        assert_eq!(front_of(false, true, true, true, true, true), Some(Front::Leaving));
        assert_eq!(front_of(false, false, true, true, true, true), Some(Front::Picker));
        assert_eq!(front_of(false, false, false, true, true, true), Some(Front::Answers));
        assert_eq!(front_of(false, false, false, false, true, true), Some(Front::Approval));
        assert_eq!(front_of(false, false, false, false, false, true), Some(Front::Question));
    }

    #[test]
    fn esc_and_ctrl_c_cancel_a_wait_but_a_release_does_not() {
        assert!(cancels(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(cancels(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!cancels(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)));
        assert!(!cancels(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        let mut release = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(!cancels(&release));
    }
}
