//! The interactive terminal interface.

mod answers;
pub mod approval;
mod clipboard;
mod chart;
mod code;
mod commands;
#[cfg(windows)]
mod console;
mod conversation;
mod dialog;
mod draw;
mod editor;
mod events;
#[cfg(windows)]
pub mod handover;
mod input;
mod keys;
mod logo;
mod look;
mod lua;
mod markdown;
mod menu;
mod open;
mod picker;
mod picture;
mod printed;
mod raw;
mod reload;
mod run;
mod screen;
mod shell;
mod sleep;
mod status;
mod text;
mod trust;
mod view;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crossterm::terminal;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use odla_core::agent::{Agent, PromptKind};
use odla_core::message::{Message, ToolCall};
use odla_core::dialog::Shown as DialogShown;
use odla_core::session::{Session, Summary, TreeNode};
use odla_core::settings::Settings;
use odla_core::view::View;
use tokio::sync::mpsc;

use crate::{Asked, Setup};
use answers::Answers;
use editor::Editor;
use keys::Keys;
use menu::Menu;
use picker::Picker;
use printed::Printed;
pub use printed::Shows;
pub use raw::WakeGuard;
pub use run::run;
use screen::Screen;
pub use sleep::{Woken, take_draft};
use sleep::Seen;
use status::Speed;
use approval::Approval;
use trust::Question;
use view::Panels;

const SPIN: Duration = Duration::from_millis(120);
/// The o of odla, rolling.
const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];
/// Of what a tool shows of its result, such as a diff.
const VIEW_ROWS: usize = 16;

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

/// A model switch waiting for the work to stop.
struct ModelSwitch {
    name: String,
    /// Who to tell how it went: an extension, or `None` for the user.
    tell: Option<mpsc::UnboundedSender<anyhow::Result<()>>>,
    /// Go on with the work stopped for it, on the new model.
    go_on: bool,
}

/// An action waiting for the work to stop, which it replaces or follows.
enum AfterStop {
    Model(ModelSwitch),
    New,
    Resume(Summary),
    GoTo(TreeNode),
    Leave(TreeNode),
    Retry,
    /// Restart with the trust that was just changed, and go on; `before` is
    /// what it was, to put back if the restart fails.
    TrustRestart { before: Option<bool> },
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
    /// An action waiting for the work to stop.
    after_stop: Option<AfterStop>,
    login: Option<run::SignIn>,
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

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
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
            after_stop: None,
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

    fn start_working(&mut self) {
        self.welcome = None;
        if self.working.is_none() {
            self.working = Some(Instant::now());
            self.branch = status::branch(&self.setup.cwd);
        }
    }

    /// Whether work or a `!` command runs, which several commands stop first.
    fn busy(&self) -> bool {
        self.working.is_some() || self.shell.is_some()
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
    fn the_front_panel_is_the_first_of_those_set() {
        assert_eq!(front_of(false, false, false, false, false, false), None);
        assert_eq!(front_of(true, true, true, true, true, true), Some(Front::Dialog));
        assert_eq!(front_of(false, true, true, true, true, true), Some(Front::Leaving));
        assert_eq!(front_of(false, false, true, true, true, true), Some(Front::Picker));
        assert_eq!(front_of(false, false, false, true, true, true), Some(Front::Answers));
        assert_eq!(front_of(false, false, false, false, true, true), Some(Front::Approval));
        assert_eq!(front_of(false, false, false, false, false, true), Some(Front::Question));
    }
}
