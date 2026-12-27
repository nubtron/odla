//! The interactive terminal interface.

mod answers;
mod clipboard;
mod code;
mod dialog;
mod editor;
mod lua;
mod markdown;
mod menu;
mod pane;
mod picker;
mod printed;
mod reload;
mod screen;
mod shell;
mod status;
mod text;
mod trust;
mod view;

use std::collections::BTreeMap;
use std::io::{Stdout, Write, stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event as Input, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, poll, read,
};
use crossterm::{cursor, execute, terminal};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{Map, Value};
use odle_core::agent::{Agent, Command, Event, Outcome, PromptKind, Why};
use odle_core::message::{AssistantContent, Message, ToolCall, UserContent};
use odle_core::mcp::Server;
use odle_core::model::{Delta, Effort};
use odle_core::config::{Config, ModelConfig};
use odle_core::context;
use odle_core::dialog::{Input as DialogInput, Step};
use odle_core::extension::{JOBS, restart_others, woken};
use odle_core::session::{Session, TreeNode, branch_message, branch_summary, is_summary, ran};
use odle_core::skills;
use odle_core::tools::ToolOutput;
use odle_core::tools::tmux::{self, quote};
use odle_core::view::Place;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::{Asked, Setup, not_restored, open_page};
use answers::Answers;
use code::Code;
use editor::Editor;
use menu::Menu;
use pane::Pane;
use picker::{Choice, Picker};
use printed::{Item, Printed, Row};
use screen::Screen;
use status::Speed;
use text::{clean, wrap};
use trust::{Answer, Question};
use view::Panels;

const FRAME: Duration = Duration::from_millis(33);
/// How long the width must stay the same before everything is printed again, so
/// that dragging the border of a pane does it once.
const SETTLE: Duration = Duration::from_millis(100);
const SPIN: Duration = Duration::from_millis(120);
/// How long nothing has to happen before a restart that another odle asked for.
const QUIET: Duration = Duration::from_secs(1);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const OUTPUT_ROWS: usize = 5;
/// Of a command that the user ran, to see what it says.
const SHELL_ROWS: usize = 50;
const DIFF_ROWS: usize = 16;
const REPLAYED: usize = 40;
/// Characters kept of a line that is shown in a few rows at most.
const LINE_CHARS: usize = 4096;
const HELP: &str = "Enter sends or steers; Shift+Enter or Ctrl+J inserts a newline.\n\
Alt+Enter queues a follow-up; Alt+Up recalls pending steering.\n\
Shift+Tab cycles thinking; Ctrl+L selects a model. Esc stops the work. Ctrl+D exits.\n\
!<command> runs a command and shows the model its output; !!<command> does not show it.\n\
Esc Esc or /tree browses branches when idle; Alt+Enter there also sums up the one you leave.\n\
Ctrl+V pastes an image, as the path of a file that the model can look at.\n\
Ctrl+S stashes what you typed until you have sent something else; Ctrl+S or /unstash brings it back.\n\
/reply answers the last reply part by part, with each part quoted above its answer.\n\
/new (or /clear)  /resume  /compact  /reload [all|force]  /reload-quick [all|force]  /model [provider/model or role]  /effort <level>  /skills  /mcp  /trust  /quit\n\
/diff and /log show the uncommitted changes and the whole session, in a tmux popup.\n\
/<skill> <what to do> uses a skill. Tab completes a name after /.";

const NO_EFFORT: &str = "Odle sends this model no effort.";

pub enum Start {
    New,
    Open(Session, Vec<Message>),
    /// What the user asked for goes before what the session used.
    Pick(Asked),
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
        } else {
            execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        }
        Ok(guard)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let mut out = stdout().lock();
        if self.tmux {
            let _ = out.write_all(b"\x1b[>4;0m");
        } else {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, DisableBracketedPaste, cursor::Show);
        drop(out);
        let _ = terminal::disable_raw_mode();
        println!();
    }
}

type Inputs = mpsc::UnboundedReceiver<std::io::Result<Input>>;

/// Read what is typed on a thread of its own. Once the terminal is gone, crossterm
/// never returns from reading it, and here that must not keep a signal from ending
/// odle. Its `EventStream` reads on the thread that polls it.
fn read_inputs() -> Inputs {
    let (tx, inputs) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        loop {
            let input = read();
            let failed = input.is_err();
            if tx.send(input).is_err() || failed {
                break;
            }
        }
    });
    inputs
}

pub async fn run(mut setup: Setup, start: Start, prompt: Option<String>, draft: Option<String>) -> anyhow::Result<()> {
    let mut raw = RawMode::enter()?;
    let mut screen = Screen::new(stdout());
    let mut hangup = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let asks = setup.unanswered() && !crate::is_child();
    // Keys typed before the question can be seen are no answer to it.
    while asks && poll(Duration::ZERO)? {
        read()?;
    }
    let mut inputs = read_inputs();
    let mut problem = None;
    if asks {
        let answered = tokio::select! {
            answered = ask(&mut setup, &mut screen, &mut inputs) => answered,
            _ = hangup.recv() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
        };
        match answered {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => problem = Some(error),
        }
    }
    let mut app = App::new(setup, prompt.is_some())?;
    if let Some(error) = problem {
        app.note(&format!("{error:#}"), Style::new().fg(Color::Red));
    }
    app.show_context();
    match start {
        Start::New => {}
        Start::Open(session, history) => app.open(App::agent_config(&app.setup)?, session, history),
        Start::Pick(asked) => app.pick(asked)?,
    }
    if let Some(prompt) = prompt {
        app.send(PromptKind::Steering, prompt);
    }
    if let Some(draft) = draft {
        app.editor.set(&draft);
    }
    app.draw(&mut screen)?;
    let mut drawn = Instant::now();
    let mut dirty = false;
    while !app.quit {
        // Nothing wakes an idle session.
        let wait = if dirty { Some(FRAME) } else { app.working.map(|_| SPIN).or_else(|| app.moves()) };
        let next = wait.map(|wait| drawn + wait).into_iter().chain(app.reflow_at).min();
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Ok(input)) => app.input(input)?,
                // The terminal is gone.
                Some(Err(_)) | None => return Ok(()),
            },
            event = app.agent.next() => match event {
                Some(event) => app.event(event),
                None => anyhow::bail!("the agent stopped unexpectedly"),
            },
            () = until(next) => {
                app.draw(&mut screen)?;
                drawn = Instant::now();
                dirty = false;
                continue;
            }
            () = tokio::time::sleep(QUIET), if app.restart.is_some() || app.reload.is_some() => {
                if app.reload.is_some() {
                    // Nobody is typing, so a draft can go along.
                    let ready = app.is_idle();
                    app.try_reload(ready);
                } else if !app.can_restart() {
                    continue;
                }
                if app.reload.is_none() && let Some((binary, _)) = app.restart.take() {
                    raw = restart(raw, &mut app, &mut screen, &binary).await?;
                }
            }
            _ = hangup.recv() => return Ok(()),
            _ = terminate.recv() => break,
        }
        if let Some(Reload { source, quick, all, force, .. }) = app.build.take() {
            app.building = Some(Instant::now());
            app.draw(&mut screen)?;
            let install = reload::install(&source, quick);
            tokio::pin!(install);
            let installed = loop {
                tokio::select! {
                    result = &mut install => break Some(result),
                    input = inputs.recv() => match input {
                        Some(Ok(Input::Key(key))) if key.kind != KeyEventKind::Release &&
                            (key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') &&
                                key.modifiers.contains(KeyModifiers::CONTROL))) => break None,
                        Some(Ok(Input::Resize(..))) => app.draw(&mut screen)?,
                        Some(Ok(_)) => {},
                        Some(Err(_)) | None => return Ok(()),
                    },
                    () = tokio::time::sleep(SPIN) => app.draw(&mut screen)?,
                    () = until(app.reflow_at) => app.draw(&mut screen)?,
                    _ = hangup.recv() => return Ok(()),
                    _ = terminate.recv() => return Ok(()),
                }
            };
            app.building = None;
            match installed {
                Some(Ok(binary)) => {
                    if all {
                        let (told, missed) = restart_others(&binary).await;
                        app.note(&format!("{told} other sessions reload once they are free."), dim());
                        if missed > 0 {
                            app.note(&format!("{missed} did not answer; use /reload there."), Style::new().fg(Color::Yellow));
                        }
                    }
                    if force {
                        raw = restart(raw, &mut app, &mut screen, &binary).await?;
                    } else {
                        // What came in during the build, such as a trigger,
                        // may have started a turn.
                        app.restart = Some((binary, true));
                    }
                }
                Some(Err(error)) => app.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                None => app.note("Reload cancelled.", dim()),
            }
        }
        if std::mem::take(&mut app.paste_image) {
            match clipboard::image().await {
                Ok(Some(path)) => app.editor.paste(&format!("{} ", path.display())),
                Ok(None) => app.note("There is no image in the clipboard.", dim()),
                Err(error) => app.note(&format!("Could not get the clipboard's image: {error:#}"), Style::new().fg(Color::Red)),
            }
        }
        if let Some(server) = app.login.take() {
            let (page_tx, mut page) = mpsc::unbounded_channel::<String>();
            let (paste, mut pasted) = mpsc::unbounded_channel::<String>();
            let mut show = move |page: &str| drop(page_tx.send(page.to_owned()));
            let mut login = server.login(&mut show, Box::pin(async move { pasted.recv().await.unwrap_or_default() }));
            app.note(&format!("Signing in to {} · Esc to cancel", server.name), dim());
            let result = loop {
                app.draw(&mut screen)?;
                tokio::select! {
                    result = &mut login => break Some(result),
                    Some(page) = page.recv() => {
                        open_page(&page);
                        app.note(&format!("Sign in at this page:\n{page}\nIf the browser is on another computer, paste the address that it ends at here."), Style::new());
                    }
                    input = inputs.recv() => match input {
                        Some(Ok(Input::Key(key))) if key.kind != KeyEventKind::Release &&
                            (key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') &&
                                key.modifiers.contains(KeyModifiers::CONTROL))) => break None,
                        Some(Ok(Input::Paste(text))) => drop(paste.send(text)),
                        Some(Ok(_)) => {},
                        Some(Err(_)) | None => return Ok(()),
                    },
                    // It is drawn above.
                    () = until(app.reflow_at) => {}
                    _ = hangup.recv() => return Ok(()),
                    _ = terminate.recv() => return Ok(()),
                }
            };
            match result {
                Some(Ok(())) => app.note(&format!("Signed in to {}.", server.name), dim()),
                Some(Err(error)) => app.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                None => app.note("Not signed in.", dim()),
            }
        }
        dirty = true;
    }
    let done = app.take_done();
    screen.draw(terminal::size()?, &done, &[])?;
    drop(raw);
    if let Some(pane) = tmux::pane() {
        tmux::tidy(&pane, true).await;
    }
    // A session without a prompt has no file.
    if app.session.exists() {
        let name = Session::name(&app.setup.cwd, &app.session);
        // An id needs no quotes.
        let name = if name == app.session {
            String::from_utf8_lossy(&quote(name.as_os_str())).into_owned()
        } else {
            name.display().to_string()
        };
        let scout = if app.setup.shared.scout { " --scout" } else { "" };
        // On a line of its own, a triple click selects the command.
        println!("\x1b[2mTo resume this session:\x1b[0m\nodle{scout} --session {name}");
    }
    Ok(())
}

/// Go on with this session in `binary`. Returns only if that fails.
async fn restart(raw: RawMode, app: &mut App, screen: &mut Screen<Stdout>, binary: &Path) -> anyhow::Result<RawMode> {
    app.note("Odle installed. Reloading this session…", dim());
    // Only what is in the editor goes along.
    app.keep_answers();
    app.unstash();
    screen.draw(terminal::size()?, &app.take_done(), &[])?;
    drop(raw);
    app.setup.shared.host.close().await;
    app.setup.shared.mcp.close().await;
    let error = reload::exec(binary, &app.setup, &app.session, &app.editor.text());
    let raw = RawMode::enter()?;
    app.note(&format!("Could not reload {}: {error}", binary.display()), Style::new().fg(Color::Red));
    Ok(raw)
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

/// Wait until `at`, or for ever without one.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// A reload that was asked for.
struct Reload {
    /// The checkout to install.
    source: PathBuf,
    /// Whether with the quick build.
    quick: bool,
    /// Whether the other sessions are to follow.
    all: bool,
    /// Whether to stop the work rather than wait for it.
    force: bool,
    by_model: bool,
}

struct App {
    setup: Setup,
    pane: Pane,
    agent: Agent,
    session: PathBuf,
    /// A reload that waits until this session is free.
    reload: Option<Reload>,
    /// The one to build now.
    build: Option<Reload>,
    /// Since when the build of a reload runs.
    building: Option<Instant>,
    /// What was installed, to restart into once this one is free, and whether
    /// a draft goes along: not when another odle asked, unknown to the user.
    restart: Option<(PathBuf, bool)>,
    /// The MCP server to sign in to.
    login: Option<Arc<Server>>,
    paste_image: bool,
    editor: Editor,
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
    /// The one of an extension.
    dialog: Option<dialog::Open>,
    last_key: Option<Instant>,
    last_escape: Option<Instant>,
    /// There while a command's or skill's name is typed.
    menu: Option<Menu>,
    /// Lines to print on the next draw.
    done: Vec<Line<'static>>,
    printed: Printed,
    /// The width at the last draw, and when to print everything again for it.
    width: u16,
    reflow_at: Option<Instant>,
    /// The part of the reply that is not printed yet.
    reply: String,
    thought: String,
    running: Vec<ToolCall>,
    /// The command that the user runs, and whether the model is told.
    shell: Option<(String, bool)>,
    /// Prompts sent that the agent has not taken up yet.
    pending: Vec<(PromptKind, String)>,
    working: Option<Instant>,
    context: Option<(u64, Option<u64>)>,
    /// Of the replies since the session was opened, in dollars, when known.
    cost: Option<f64>,
    /// How much of the last request came from the provider's cache, in percent.
    cached: Option<u64>,
    speed: Speed,
    branch: Option<String>,
    /// What extensions show.
    statuses: BTreeMap<&'static str, String>,
    panels: Panels,
    quit_asked: bool,
    quit: bool,
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn width() -> usize {
    terminal::size().map_or(80, |(width, _)| width.max(1).into())
}

impl App {
    fn new(setup: Setup, works: bool) -> anyhow::Result<Self> {
        let session = setup.new_session();
        let path = session.path.clone();
        let pane = Pane::new(works);
        pane.session(&session);
        let agent = Agent::spawn(Self::agent_config(&setup)?, session, Vec::new());
        let branch = status::branch(&setup.cwd);
        Ok(Self {
            setup,
            pane,
            agent,
            session: path,
            reload: None,
            build: None,
            building: None,
            restart: None,
            login: None,
            paste_image: false,
            editor: Editor::new(),
            stash: None,
            picker: None,
            answers: None,
            leaving: None,
            asked: Asked::default(),
            question: None,
            dialog: None,
            last_key: None,
            last_escape: None,
            menu: None,
            done: Vec::new(),
            printed: Printed::default(),
            width: terminal::size()?.0,
            reflow_at: None,
            reply: String::new(),
            thought: String::new(),
            running: Vec::new(),
            shell: None,
            pending: Vec::new(),
            working: None,
            context: None,
            cost: None,
            cached: None,
            speed: Speed::default(),
            branch,
            statuses: BTreeMap::new(),
            panels: Panels::default(),
            quit_asked: false,
            quit: false,
        })
    }

    fn agent_config(setup: &Setup) -> anyhow::Result<odle_core::agent::Config> {
        let mut config = setup.agent_config()?;
        config.tools.push(Arc::new(reload::Reload));
        Ok(config)
    }

    fn open(&mut self, config: odle_core::agent::Config, session: Session, history: Vec<Message>) {
        // What extensions do belongs to the session that is left.
        self.setup.shared.host.stop();
        self.statuses.clear();
        self.panels.clear();
        self.dialog = None;
        self.replay(&history);
        self.session = session.path.clone();
        self.pane.session(&session);
        self.agent = Agent::spawn(config, session, history);
        self.context = None;
        self.cost = None;
        self.cached = None;
        self.speed = Speed::default();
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

    /// Say which instruction files and skills are in use.
    fn show_context(&mut self) {
        let files: Vec<String> = context::load(&self.setup.cwd, self.setup.trusted()).iter().map(|file| home_relative(&file.path)).collect();
        if !files.is_empty() {
            self.note(&format!("Instructions: {}", files.join(", ")), dim());
        }
        let skills = skills::load(&self.setup.cwd, self.setup.trusted());
        if !skills.found.is_empty() {
            self.note(&format!("Skills: {} (/skills lists them)", skills.found.len()), dim());
        }
        self.show_problems(&skills.problems);
        let left_out = trust::files(&self.setup);
        if !self.setup.trusted() && !left_out.is_empty() {
            self.note(&format!("Not used, as you do not trust this project: {left_out} (/trust changes that)"), Style::new().fg(Color::Yellow));
        }
        let servers: Vec<&str> = self.setup.shared.mcp.iter().map(|server| server.name.as_str()).collect();
        if !servers.is_empty() {
            self.note(&format!("MCP servers: {} (/mcp shows them)", servers.join(", ")), dim());
        }
        if !self.setup.shared.problems.is_empty() {
            self.note(&self.setup.shared.problems.join("\n"), Style::new().fg(Color::Yellow));
        }
    }

    fn show_problems(&mut self, problems: &[String]) {
        if !problems.is_empty() {
            self.note(&format!("Skills that cannot be used:\n{}", problems.join("\n")), Style::new().fg(Color::Yellow));
        }
    }

    fn list_servers(&mut self) {
        let shared = &self.setup.shared;
        if shared.mcp.is_empty() && shared.scout_mcp.is_empty() {
            return self.note(&format!("There are no MCP servers in {}", odle_core::paths::mcp().display()), dim());
        }
        let mut text = String::from("They start when they are used. /mcp login <server> signs in.");
        let own = shared.mcp.iter().map(|server| (server, ""));
        let scouts = shared.scout_mcp.iter().map(|server| (server, " · scouts only"));
        for (server, only) in own.chain(scouts) {
            let running = server.running().map(|tools| format!(" · running, {tools} tools")).unwrap_or_default();
            let signed_in = if server.is_signed_in() { " · signed in" } else { "" };
            text += &format!("\n{}  {}{signed_in}{running}{only}", server.name, server.place());
        }
        self.note(&text, dim());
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
            let mut picker = Picker::models(models, &self.setup.model.name, config.default_model());
            picker.paste(query);
            self.picker = Some(picker);
        }
        Ok(())
    }

    fn switch_model(&mut self, name: &str) -> anyhow::Result<()> {
        // Read again so edits to init.lua take effect without restarting Odle.
        let config = Config::load()?;
        let model = config.model(name)?;
        let effort = config.default_effort(&model);
        let setup = self.setup_with(model, &config, effort)?;
        let config = Self::agent_config(&setup)?;
        self.restart(config)?;
        self.setup = setup;
        self.context = None;
        self.cached = None;
        self.speed = Speed::default();
        Ok(())
    }

    /// Go on with the same conversation in an agent with `config`.
    fn restart(&mut self, config: odle_core::agent::Config) -> anyhow::Result<()> {
        let (session, history) = if self.session.exists() {
            Session::open(&self.session)?
        } else {
            (self.setup.new_session(), Vec::new())
        };
        self.session = session.path.clone();
        self.pane.session(&session);
        self.agent = Agent::spawn(config, session, history);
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

    fn add(&mut self, item: Item) {
        self.done.extend(self.printed.add(item, width()));
    }

    fn note(&mut self, text: &str, style: Style) {
        self.add(Item::Note(text.to_owned(), style));
    }

    fn add_tool(&mut self, call: &ToolCall, dot: Style, output: Vec<Row>) {
        self.add(Item::Tool { name: call.function.name.as_str().to_owned(), about: about(call), dot, output });
    }

    fn add_shell(&mut self, command: &str, tell: bool, dot: Style, output: &str) {
        let about = command.chars().take(LINE_CHARS).collect();
        self.add(Item::Tool { name: mark(tell).into(), about, dot, output: text_rows(output, SHELL_ROWS) });
    }

    fn print_prompt(&mut self, prompt: &str) {
        self.add(Item::Prompt(prompt.to_owned()));
    }

    /// Print the reply's finished blocks, or all of it.
    fn print_reply(&mut self, all: bool) {
        let end = if all { self.reply.len() } else { markdown::last_block(&self.reply) };
        let text: String = self.reply.drain(..end).collect();
        if !markdown::render(&text, width()).is_empty() {
            self.add(Item::Reply(text));
        }
    }

    fn replay(&mut self, history: &[Message]) {
        let skipped = history.len().saturating_sub(REPLAYED);
        if skipped > 0 {
            self.note(&format!("{skipped} earlier messages are not shown."), dim());
        }
        for (at, message) in history.iter().enumerate() {
            match message {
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
                                    self.note(told(woken), dim());
                                }
                                continue;
                            }
                            if let Some((command, output)) = ran(&text.text) {
                                self.editor.remember(&format!("!{command}"));
                                if at >= skipped {
                                    self.add_shell(command, true, Style::new(), output);
                                }
                                continue;
                            }
                            let prompt = skills::typed(&text.text);
                            self.editor.remember(prompt);
                            if at >= skipped {
                                self.print_prompt(prompt);
                            }
                        }
                    }
                }
                Message::Assistant(message) if at >= skipped => {
                    for part in &message.content {
                        match part {
                            AssistantContent::Text(text) => {
                                self.reply = clean(&text.text);
                                self.print_reply(true);
                            }
                            AssistantContent::ToolCall(call) => {
                                self.add_tool(call, Style::new(), Vec::new());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn take_done(&mut self) -> Vec<Line<'static>> {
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
        let mut done = self.take_done();
        if self.reflow_at.is_some_and(|at| at <= Instant::now()) {
            self.reflow_at = None;
            // Before that, there is nothing to gain from clearing the terminal.
            if !self.printed.is_empty() {
                screen.clear();
                done = self.printed.lines(size.0.max(1).into());
            }
        }
        screen.draw(size, &done, &self.live(size.0.max(1).into(), size.1.into()))?;
        Ok(())
    }

    /// How soon something of an extension looks different by itself.
    fn moves(&self) -> Option<Duration> {
        self.panels.moves().into_iter().chain(self.dialog.as_ref().and_then(|open| view::moves(&open.view))).min()
    }

    /// The rows below what is printed for good.
    fn live(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if !self.printed.is_empty() {
            lines.push(Line::default());
        }
        if !self.reply.is_empty() {
            lines.extend(markdown::render(&self.reply, width));
            lines.push(Line::default());
        }
        for call in &self.running {
            lines.extend(call_lines(call, width, Style::new().fg(Color::Yellow)));
        }
        if let Some((command, tell)) = &self.shell {
            lines.extend(about_lines(mark(*tell), command, width, Style::new().fg(Color::Yellow)));
            lines.push(Line::styled("  Running · Esc to stop it", dim()));
        }
        for (kind, prompt) in &self.pending {
            let label = match kind {
                PromptKind::Steering => "steering",
                PromptKind::FollowUp | PromptKind::Wake => "queued",
            };
            lines.extend(prompt_lines(&format!("[{label}] {prompt}"), width, dim()));
        }
        if let Some(since) = self.building.or(self.working) {
            let elapsed = since.elapsed();
            let frame = SPINNER[(elapsed.as_millis() / SPIN.as_millis()) as usize % SPINNER.len()];
            if self.building.is_some() {
                let text = format!("{frame} Reloading Odle · {}s · Esc to cancel", elapsed.as_secs());
                lines.push(cut(Line::styled(text, Style::new().fg(Color::Yellow)), width));
                return lines;
            }
            let mut text = format!("{frame} {}s · Esc to stop", elapsed.as_secs());
            if let Some(thought) = self.thought.lines().rev().find(|line| !line.trim().is_empty()) {
                text += &format!(" · {}", thought.trim().trim_matches('*'));
            }
            lines.push(cut(Line::styled(text, Style::new().fg(Color::Yellow)), width));
            lines.push(Line::default());
        }
        if self.reload.as_ref().is_some_and(|reload| !reload.by_model || self.working.is_none()) {
            lines.push(cut(Line::styled("Reloads when this session is free · Esc to cancel", dim()), width));
        } else if self.restart.is_some() && !self.can_restart() {
            lines.push(cut(Line::styled("New Odle installed · reloads when this session is free", dim()), width));
        }
        if self.leaving.is_some() {
            return lines;
        }
        if let Some(open) = &self.dialog {
            lines.extend(open.lines());
            return lines;
        }
        if let Some(picker) = &self.picker {
            lines.extend(picker.lines(width, height));
            return lines;
        }
        if let Some(answers) = &self.answers {
            lines.extend(answers.lines(width, height));
            return lines;
        }
        if let Some(question) = &self.question {
            lines.extend(question.lines(width));
            return lines;
        }
        let above = self.panels.lines(Place::Above, width, height);
        if !above.is_empty() {
            lines.extend(above);
            lines.push(Line::default());
        }
        let room = width.saturating_sub(2).max(1);
        for (at, line) in self.editor.lines(room as u16).into_iter().enumerate() {
            let mut spans = vec![Span::styled(if at == 0 { "› " } else { "  " }, Style::new().fg(Color::Cyan))];
            spans.extend(line.spans);
            lines.push(cut(Line::from(spans), width));
        }
        if let Some(menu) = &self.menu {
            // Leave room for the name being typed and the status.
            lines.extend(menu.lines(width, height.saturating_sub(3)));
        } else {
            // The menu needs the room while it is open.
            lines.extend(self.panels.lines(Place::Below, width, height));
        }
        lines.push(cut(self.status(), width));
        lines
    }

    fn status(&self) -> Line<'static> {
        if self.quit_asked {
            return Line::styled("Press Ctrl+C again to exit", dim());
        }
        let mut parts = vec![status::model(self.setup.model.short_name())];
        if !self.setup.efforts.is_empty() {
            parts.push(Span::styled(self.setup.effort.name(), dim()));
        }
        if self.stash.is_some() {
            parts.push(Span::styled("prompt stashed", dim()));
        }
        parts.extend(self.speed.span());
        match self.context {
            Some((used, Some(window))) => {
                parts.push(Span::styled(format!("{}/{}", status::tokens(used), status::tokens(window)), dim()));
            }
            Some((used, None)) => parts.push(Span::styled(status::tokens(used), dim())),
            None => {}
        }
        parts.extend(self.cached.map(|percent| Span::styled(format!("cache {percent}%"), dim())));
        // Before what may be cut off in a narrow pane.
        parts.extend(self.statuses.values().map(|text| Span::styled(text.clone(), dim())));
        let mut place = home_relative(&self.setup.cwd);
        if let Some(branch) = &self.branch {
            place += &format!(" ({})", clean(branch));
        }
        parts.push(Span::styled(place, dim()));
        let mut spans = status::bar(self.context, self.cost);
        for (at, part) in parts.into_iter().enumerate() {
            spans.push(if at == 0 { Span::raw(" ") } else { Span::styled(" · ", dim()) });
            spans.push(part);
        }
        Line::from(spans)
    }

    // What the agent does

    fn event(&mut self, event: Event) {
        match event {
            Event::Prompt { kind: PromptKind::Wake, text } => {
                self.start_working();
                self.note(woken(&text).map_or(text.as_str(), told), dim());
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
                self.thought.clear();
                self.reply.push_str(&clean(&text));
                self.print_reply(false);
            }
            Event::Delta(Delta::Reasoning(text)) => {
                self.speed.delta(&text);
                self.thought.push_str(&clean(&text));
            }
            Event::Delta(Delta::Arguments(json)) => self.speed.delta(&json),
            Event::Reply { usage, time, miss } => {
                self.speed.reply(&usage, time);
                if let Some(cost) = usage.cost {
                    *self.cost.get_or_insert_default() += cost.total;
                }
                self.thought.clear();
                self.print_reply(true);
                if let Some(used) = usage.context_tokens() {
                    self.context = Some((used, self.setup.context_window()));
                }
                self.cached = status::cached(&usage);
                if let Some(miss) = miss {
                    self.note(&status::missed(&miss), Style::new().fg(Color::Yellow));
                }
            }
            Event::Spent(cost) => *self.cost.get_or_insert_default() += cost,
            Event::ToolStart(call) => self.running.push(call),
            Event::ToolEnd { call, output } => {
                if call.function.name.as_str() == reload::TOOL_NAME && !output.is_error {
                    let quick = call.function.arguments["quick"] == true;
                    match reload::source(&self.setup.cwd) {
                        // What the user asked for stays.
                        Ok(_) if self.reload.as_ref().is_some_and(|reload| !reload.by_model) => {}
                        Ok(source) => self.reload = Some(Reload { source, quick, all: false, force: false, by_model: true }),
                        Err(error) => self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                    }
                }
                self.running.retain(|running| running.id != call.id);
                self.branch = status::branch(&self.setup.cwd);
                let color = if output.is_error { Color::Red } else { Color::Green };
                self.add_tool(&call, Style::new().fg(color), output_rows(&call, &output));
            }
            Event::ShellEnd { command, tell, output } => {
                self.shell = None;
                self.branch = status::branch(&self.setup.cwd);
                let color = if output.is_error { Color::Red } else { Color::Green };
                self.add_shell(&command, tell, Style::new().fg(color), &output.text);
            }
            Event::Retry { attempt, wait, error } => {
                self.speed.drop_reply();
                self.reply.clear();
                self.thought.clear();
                self.note(&format!("Trying again in {} s ({attempt}): {error}", wait.as_secs()), Style::new().fg(Color::Yellow));
            }
            Event::Compacting => {
                self.thought = format!("Summing up the {}", if self.leaving.is_some() { "branch" } else { "conversation" });
            }
            Event::Left { summary, waiting } => self.left(summary, waiting),
            Event::Compacted { before, after, why } => {
                self.thought.clear();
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
                if !self.is_free() {
                    self.note("Another session installed a new Odle. This one reloads once it is free.", dim());
                }
                self.restart = Some((binary, false));
            }
            Event::Status { extension, text: Some(text) } => drop(self.statuses.insert(extension, clean(&text))),
            Event::Status { extension, text: None } => drop(self.statuses.remove(extension)),
            Event::Dialog { id, step: Step::Open } => {
                let (width, height) = terminal::size().unwrap_or((80, 24));
                let area = dialog::area(width, height);
                self.dialog = Some(dialog::Open::new(id, area));
                self.agent.send(Command::Dialog { id, input: DialogInput::Resize(area) });
            }
            Event::Dialog { id, step } => if let Some(open) = self.dialog.as_mut().filter(|open| open.id == id) {
                match step {
                    Step::Show(view) => open.view = view,
                    _ => self.dialog = None,
                }
            },
            Event::Panel { extension, key, panel } => self.panels.set(extension, key, panel),
            Event::Idle(outcome) => {
                if self.leaving.take().is_some() {
                    self.unstash();
                }
                self.speed.drop_reply();
                self.print_reply(true);
                self.thought.clear();
                self.running.clear();
                if outcome != Outcome::Done && self.reload.take_if(|reload| reload.by_model).is_some() {
                    self.note("Reload request cancelled.", dim());
                }
                let result = match outcome {
                    // With these, there will be another reply.
                    Outcome::Done if self.setup.shared.host.has_jobs() || self.pane.is_awaited() => None,
                    Outcome::Done => Some(format!("done {}", self.session.display())),
                    Outcome::Aborted => {
                        self.note("Stopped.", Style::new().fg(Color::Yellow));
                        // The user takes over; there will be a result later.
                        None
                    }
                    Outcome::Failed(error) => {
                        self.note(&error, Style::new().fg(Color::Red));
                        Some(format!("failed {error}"))
                    }
                };
                self.working = (!self.pending.is_empty()).then(Instant::now);
                if self.working.is_none() {
                    // Give unused heap pages back to Linux while we wait for input.
                    #[cfg(all(target_os = "linux", target_env = "gnu"))]
                    // SAFETY: malloc_trim is thread-safe and zero requests no padding.
                    unsafe { libc::malloc_trim(0); }
                    self.pane.idle(result.as_deref());
                    if let Some(pane) = tmux::pane() {
                        tokio::spawn(async move { tmux::tidy(&pane, false).await });
                    }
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
                    let picking = self.picker.is_some() || self.answers.is_some();
                    self.interrupt();
                    if picking {
                        self.unstash();
                    }
                    self.update_menu();
                    return Ok(());
                }
                self.quit_asked = false;
                if let Some(open) = &mut self.dialog {
                    if let Some(press) = open.key(key, last_key) {
                        self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Key(press) });
                    }
                    return Ok(());
                }
                if self.leaving.is_some() {
                    if key.code == KeyCode::Esc {
                        self.stop();
                    }
                    return Ok(());
                }
                if self.picker.is_some() {
                    self.pick_key(key);
                    self.unstash();
                    self.update_menu();
                    return Ok(());
                }
                if self.answers.is_some() {
                    self.answers_key(key);
                    self.unstash();
                    self.update_menu();
                    return Ok(());
                }
                if self.question.is_some() {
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
                    KeyCode::Char('d') if control && self.editor.is_empty() => self.quit = true,
                    // With Alt too, as in pi's extension.
                    KeyCode::Char('s') if control => self.toggle_stash(),
                    KeyCode::Char('v') if control => self.paste_image = true,
                    KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
                        if let Err(error) = self.command("model") {
                            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
                        }
                    }
                    KeyCode::Enter if key.modifiers.is_empty() => self.submit(PromptKind::Steering),
                    KeyCode::Enter if key.modifiers == KeyModifiers::ALT => self.submit(PromptKind::FollowUp),
                    KeyCode::Up if key.modifiers == KeyModifiers::ALT => self.agent.send(Command::CancelSteering),
                    KeyCode::BackTab if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
                        self.next_effort();
                    }
                    KeyCode::Tab if key.modifiers == KeyModifiers::SHIFT => self.next_effort(),
                    _ => self.editor.key(key),
                }
                self.update_menu();
            }
            Input::Paste(text) => {
                self.last_escape = None;
                if let Some(open) = &self.dialog {
                    self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Paste(text) });
                } else if let Some(picker) = &mut self.picker {
                    picker.paste(&text);
                } else if let Some(answers) = &mut self.answers {
                    answers.paste(&text);
                } else if self.question.is_none() && self.leaving.is_none() {
                    self.editor.paste(&text);
                    self.update_menu();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Match the menu to what is in the editor.
    fn update_menu(&mut self) {
        match self.editor.naming() {
            Some(name) => self.menu.get_or_insert_with(|| Menu::new(&self.setup.cwd, self.setup.trusted(), self.agent.commands())).filter(name),
            None => self.menu = None,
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
            // Enter sends a name that is complete.
            KeyCode::Enter if menu.marked() == self.editor.naming() => return false,
            KeyCode::Tab | KeyCode::Enter => {
                let name = menu.marked().unwrap_or_default().to_owned();
                self.menu = None;
                self.editor.set(&format!("/{name} "));
                // These show something without an argument, so they need no second key.
                if matches!(name.as_str(), "model" | "mcp") {
                    match self.command(&name) {
                        // Empty list: leave /model ready for a full ID.
                        Ok(_) if name == "model" && self.picker.is_none() => {}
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
        if let Some(open) = self.dialog.take() {
            // It goes at once, whatever the extension does.
            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Closed });
        } else if self.picker.take().is_some() || self.answers.take().is_some() || self.question.take().is_some() {
        } else if !self.editor.is_empty() {
            self.editor.set("");
        } else if self.shell.is_some() {
            self.agent.send(Command::StopShell);
        } else if self.working.is_some() {
            self.stop();
        } else if self.quit_asked {
            self.quit = true;
        } else {
            self.quit_asked = true;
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
        if self.picker.is_none() && self.answers.is_none() && self.leaving.is_none() && self.editor.text().trim().is_empty() && let Some(text) = self.stash.take() {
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
        if let Some(command) = text.strip_prefix('!') {
            let (command, tell) = command.strip_prefix('!').map_or((command, true), |command| (command, false));
            let command = command.trim().to_owned();
            if !command.is_empty() {
                if self.shell.is_some() {
                    self.editor.set(&text);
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
        if self.working.is_none() {
            self.working = Some(Instant::now());
            self.branch = status::branch(&self.setup.cwd);
            self.pane.working();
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

    fn is_idle(&self) -> bool {
        self.working.is_none()
            && self.shell.is_none()
            && self.picker.is_none()
            && self.answers.is_none()
            && self.question.is_none()
            && self.dialog.is_none()
            && !self.setup.shared.host.is_busy()
    }

    /// Start the build of the reload that was asked for, if it can be now. It
    /// waits for the work, which may be in the middle of editing the checkout.
    /// `with_draft` is for when what is typed may go along.
    fn try_reload(&mut self, with_draft: bool) {
        let free = self.is_free();
        let stopped = self.working.is_none() && self.shell.is_none();
        if let Some(reload) = self.reload.take_if(|reload| free || (with_draft && !reload.by_model) || (reload.force && stopped)) {
            self.note(&format!("Building and installing Odle from {}", reload.source.display()), dim());
            self.build = Some(reload);
        }
    }

    /// Run a built-in command. `false` when there is none with that name.
    fn command(&mut self, command: &str) -> anyhow::Result<bool> {
        let (name, argument) = command.trim().split_once(char::is_whitespace).unwrap_or((command.trim(), ""));
        let name = if name == "clear" { "new" } else { name };
        let argument = argument.trim();
        if (self.working.is_some() || self.shell.is_some()) && matches!(name, "new" | "resume" | "tree" | "compact" | "model" | "mcp" | "trust") {
            anyhow::bail!("Stop the work first, with Esc.");
        }
        match name {
            "help" => self.note(HELP, dim()),
            "quit" | "exit" => self.quit = true,
            "new" => {
                self.open(Self::agent_config(&self.setup)?, self.setup.new_session(), Vec::new());
                self.note("New session.", dim());
                self.show_context();
            }
            "skills" => self.list_skills(),
            "mcp" => match argument.split_once(char::is_whitespace) {
                Some(("login", server)) => self.login = Some(Arc::clone(self.setup.shared.server(server.trim())?)),
                Some(("logout", server)) => {
                    let was = self.setup.shared.server(server.trim())?.logout()?;
                    self.note(if was { "Signed out." } else { "There was no sign-in." }, dim());
                }
                _ if argument.is_empty() => self.list_servers(),
                _ => anyhow::bail!("Use /mcp, /mcp login <server> or /mcp logout <server>."),
            },
            "trust" => self.question = Some(Question::new(&self.setup)),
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
            "jobs" => match argument.strip_prefix("stop").map(|number| number.trim().parse()) {
                Some(Ok(number)) => {
                    anyhow::ensure!(self.setup.shared.host.stop_job(number), "There is no job {number}.");
                    self.note(&format!("Stopping job {number}."), dim());
                }
                None if argument.is_empty() => self.note(&self.setup.shared.host.list_jobs(), dim()),
                _ => anyhow::bail!("Use /jobs or /jobs stop <number>."),
            },
            "diff" => self.pane.diff(&self.setup.cwd)?,
            "log" => self.pane.log(&self.setup.cwd, &self.session)?,
            "compact" => {
                self.agent.send(Command::Compact);
                self.start_working();
            }
            "reload" | "reload-quick" => {
                anyhow::ensure!(matches!(argument, "" | "all" | "force"), "Use /{name}, /{name} all or /{name} force.");
                let force = argument == "force";
                let source = reload::source(&self.setup.cwd)?;
                self.reload = Some(Reload { source, quick: name == "reload-quick", all: argument == "all", force, by_model: false });
                if force {
                    if self.shell.is_some() {
                        self.agent.send(Command::StopShell);
                    }
                    self.stop();
                }
                self.try_reload(false);
            }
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
        self.show_context();
    }

    fn answers_key(&mut self, key: KeyEvent) {
        let kind = match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => return self.keep_answers(),
            (KeyCode::Enter, KeyModifiers::NONE) => PromptKind::Steering,
            (KeyCode::Enter, KeyModifiers::ALT) => PromptKind::FollowUp,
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
                    Choice::Session(session) => {
                        Session::open(&session.path).and_then(|(session, history)| self.resume(session, history))
                    }
                    Choice::Model { name, .. } => self.switch_model(&name),
                    Choice::Node(node, _) => self.go_to(node, None),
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
        // What extensions do belongs to the branch that is left.
        self.setup.shared.host.stop();
        self.statuses.clear();
        self.panels.clear();
        self.dialog = None;
        self.context = None;
        self.editor = Editor::new();
        self.note("Continuing from the session tree.", dim());
        self.replay(&history);
        self.agent = Agent::spawn(config, session, history);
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
        self.thought.clear();
        self.pane.idle(Some(&format!("done {}", self.session.display())));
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

/// What to show of a message that [`woken`] took apart. The result of a job is
/// shown with its call, and that of a command in its pane.
fn told<'a>((name, text): (&'a str, &'a str)) -> &'a str {
    if ![JOBS, tmux::NAME].contains(&name) {
        return text;
    }
    let line = text.lines().next().unwrap_or_default();
    line.trim_end_matches(" Its result:").trim_end_matches(" Its output:").trim_end_matches(" Its screen:")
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

fn prompt_lines(prompt: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    let hang = [Span::raw("  ")];
    let mut lines = Vec::new();
    for (at, line) in clean(prompt).lines().enumerate() {
        let mark = Span::styled(if at == 0 { "› " } else { "  " }, Style::new().fg(Color::Cyan));
        // Quotes, as from /reply, stand back behind what the user says.
        let style = if line.starts_with('>') { dim() } else { style };
        lines.extend(wrap(&Line::from(vec![mark, Span::styled(line.to_owned(), style)]), width, &hang));
    }
    lines
}

fn call_lines(call: &ToolCall, width: usize, dot: Style) -> Vec<Line<'static>> {
    about_lines(call.function.name.as_str(), &about(call), width, dot)
}

/// What a command that the user runs starts with.
fn mark(tell: bool) -> &'static str {
    if tell { "!" } else { "!!" }
}

/// What a call does, as much of it as can be shown.
fn about(call: &ToolCall) -> String {
    let name = call.function.name.as_str();
    let arguments = &call.function.arguments;
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or_default();
    let about = match name {
        "bash" | "tmux_run" | "glob" | "agent" | "scout" => {
            let what = text(match name {
                "glob" => "pattern",
                "agent" | "scout" => "task",
                _ => "command",
            });
            match arguments.get("cwd").and_then(Value::as_str) {
                Some(cwd) => format!("{cwd}: {what}"),
                None => what.to_owned(),
            }
        }
        "trigger" => {
            let when = ["at", "wait_for", "watch"].map(text).concat();
            format!("{}: {when}", text("name"))
        }
        "trigger_delete" => text("name").to_owned(),
        "tmux_wait" => text("pane").to_owned(),
        "agent_send" => format!("{}: {}", text("to"), text("message")),
        "decide" => questions(arguments),
        "ask" => items(arguments, "text") + text("prompt"),
        "history" => arguments.get("what").map(|what| what.as_str().map_or_else(|| what.to_string(), str::to_owned)).unwrap_or_default(),
        "status" | "compact" => String::new(),
        "mcp" => match arguments.get("tool").and_then(Value::as_str) {
            Some(tool) => format!("{}.{tool} {}", text("server"), arguments.get("arguments").map(Value::to_string).unwrap_or_default()),
            None => format!("{} help {}", text("server"), text("help")),
        },
        "lua" => text("code").trim().to_owned(),
        "read" => match arguments.get("offset").and_then(Value::as_u64) {
            Some(offset) => format!("{}:{offset}", text("path")),
            None => text("path").to_owned(),
        },
        "write" => format!("{} ({} lines)", text("path"), text("content").lines().count()),
        "edit" => text("path").to_owned(),
        _ => call.function.arguments_json(),
    };
    about.chars().take(LINE_CHARS).collect()
}

fn about_lines(name: &str, about: &str, width: usize, dot: Style) -> Vec<Line<'static>> {
    let hang = [Span::raw("  ")];
    let mut lines = Vec::new();
    let mut colors = Code::new(name);
    for (at, line) in clean(about).lines().enumerate() {
        let mut spans = if at == 0 {
            vec![
                Span::styled("● ", dot),
                Span::styled(format!("{name} "), Style::new().add_modifier(Modifier::BOLD)),
            ]
        } else {
            vec![Span::raw("  ")]
        };
        match &mut colors {
            Some(colors) => spans.extend(colors.line(line)),
            None => spans.push(Span::raw(line.to_owned())),
        }
        lines.extend(wrap(&Line::from(spans), width, &hang));
        if lines.len() > OUTPUT_ROWS {
            lines.truncate(OUTPUT_ROWS);
            lines.push(Line::styled("  …", dim()));
            break;
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(vec![Span::styled("● ", dot), Span::raw(name.to_owned())]));
    }
    lines
}

/// What a decision model is asked, and about how many things.
fn questions(arguments: &Map<String, Value>) -> String {
    let asked = arguments.get("questions").and_then(Value::as_object).into_iter().flat_map(|questions| questions.values());
    let asked: Vec<&str> = asked.filter_map(|question| question.as_str().or(question["ask"].as_str())).collect();
    items(arguments, "state") + &asked.join(" ")
}

/// How many things a call with `each` is about.
fn items(arguments: &Map<String, Value>, key: &str) -> String {
    match (arguments.get("each"), arguments.get(key)) {
        (Some(Value::Bool(true)), Some(Value::Array(items))) => format!("{} items: ", items.len()),
        _ => String::new(),
    }
}

fn output_rows(call: &ToolCall, output: &ToolOutput) -> Vec<Row> {
    let name = call.function.name.as_str();
    if !output.is_error && name == "edit" {
        let edits = call.function.arguments.get("edits").and_then(Value::as_array);
        let mut lines = Vec::new();
        for edit in edits.into_iter().flatten() {
            for (key, sign, color) in [("old_text", '-', Color::Red), ("new_text", '+', Color::Green)] {
                let text = edit.get(key).and_then(Value::as_str).unwrap_or_default();
                for line in clean(text).lines() {
                    lines.push(row(format!("  {sign} {line}"), Style::new().fg(color), false));
                }
            }
        }
        let hidden = lines.len().saturating_sub(DIFF_ROWS);
        if hidden > 0 {
            lines.truncate(DIFF_ROWS);
            lines.push(row(format!("  … {hidden} more lines"), dim(), false));
        }
        return lines;
    }
    if !output.is_error && matches!(name, "read" | "write") {
        return Vec::new();
    }
    text_rows(&output.text, OUTPUT_ROWS)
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
        lines.push(row(format!("  … {hidden} earlier lines"), dim(), false));
    }
    for line in &shown[hidden..] {
        // A long line, such as minified code, gets two rows.
        lines.push(row(format!("  {line}"), dim(), true));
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
