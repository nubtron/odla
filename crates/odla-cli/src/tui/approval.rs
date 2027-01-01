//! The question about settings that run commands, get keys or forbid something, when they
//! changed: at the start, and before a command that reads them again.

use std::io::stdout;
use std::path::Path;
use std::time::Duration;

use crossterm::event::{Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, poll, read};
use crossterm::terminal;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::approval::{self, Pending};
use odla_core::dialog::{Choices, WaitReason};
use odla_core::extension::startup_wait;
use odla_core::paths;

use super::raw::RawMode;
use super::{Screen, cut, dialog, dim, home_relative, text, view};

const TITLE: &str = "Some settings changed since you approved them";
const ABOUT: &str = "These can run commands as you, get your keys, or limit what agents may do. If you did not change them, look at who did.";

pub struct Approval {
    pending: Pending,
    labels: Choices,
}

impl Approval {
    /// `None` if there is nothing to ask. A file that cannot be read is reported by what uses it.
    pub fn new() -> Option<Self> {
        let pending = approval::pending().ok().filter(|pending| !pending.changes.is_empty())?;
        // The first is what Enter does.
        let labels = Choices::list(vec!["Not now, keep the old ones", "Use the new ones"]);
        Some(Self { pending, labels })
    }

    /// All of it, as the end of a long command counts too. To be printed, as it may not fit.
    pub fn changes(&self) -> Vec<Line<'static>> {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut lines = vec![Line::styled(TITLE, bold.fg(Color::Yellow)), Line::styled(ABOUT, dim())];
        lines.extend(diff(&self.pending));
        lines
    }

    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let keys = Line::styled("Up and Down choose, Enter confirms, Esc decides later", dim());
        view::lines(&self.labels.view(), width).into_iter().chain([keys]).map(|line| cut(line, width)).collect()
    }

    /// `None` is no answer yet. An error means that it could not be saved, so the old ones stay.
    pub fn key(&mut self, key: KeyEvent) -> Option<anyhow::Result<()>> {
        if !key.modifiers.is_empty() {
            return None;
        }
        if key.code == KeyCode::Esc {
            return Some(Ok(()));
        }
        let at = self.labels.key(dialog::press(key)?)?;
        Some(if at == 1 { self.pending.approve() } else { Ok(()) })
    }
}

/// What is still waiting to be approved, as a diff to keep, or `None` when there is nothing.
pub fn waiting() -> Option<Vec<Line<'static>>> {
    let asked = Approval::new()?;
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut lines = vec![Line::styled("Changed, and not used until you approve it in a new odla or with /reload:", bold.fg(Color::Yellow))];
    lines.extend(diff(&asked.pending));
    Some(lines)
}

/// The changes in `pending`, under the file each is in.
fn diff(pending: &Pending) -> Vec<Line<'static>> {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    // A break in a name would look like a line of its own.
    let clean = |text: &str| text::clean(text).replace('\n', " ");
    let mut lines = Vec::new();
    let mut file = "";
    for change in &pending.changes {
        if change.file() != file {
            file = change.file();
            lines.extend([Line::default(), Line::styled(home_relative(&paths::home().join(file)), bold)]);
        }
        for one in change.differences() {
            lines.push(Line::raw(format!("  {}", clean(&one.name))));
            for (mark, color, side) in [("-", Color::Red, one.was), ("+", Color::Green, one.is)] {
                lines.extend(side.iter().map(|value| Line::styled(format!("    {mark} {}", clean(value)), Style::new().fg(color))));
            }
        }
    }
    lines
}

/// Ask before the settings are used. `false` is to exit instead. This comes before all
/// else, so it can wait for keys itself, and a signal just ends odla.
pub async fn at_start(presence: Option<(&Path, Option<&str>, Option<&str>)>) -> anyhow::Result<bool> {
    let Some(asked) = Approval::new() else {
        // The first time, or something is gone or forbids more.
        if let Err(error) = approval::pending().map_or(Ok(()), |pending| pending.approve()) {
            eprintln!("warning: {error:#}");
        }
        return Ok(true);
    };
    // This reads the terminal before the normal input thread starts. Peers must
    // still be able to ask who is there while it waits on the terminal.
    let answer = async { tokio::task::spawn_blocking(move || ask(asked)).await? };
    match presence {
        Some((cwd, session, pane)) => startup_wait(cwd, session, pane, WaitReason::Approval, answer).await,
        None => answer.await,
    }
}

fn ask(mut asked: Approval) -> anyhow::Result<bool> {
    let _raw = RawMode::enter()?;
    let mut screen = Screen::new(stdout());
    // Keys typed before the question can be seen are no answer to it.
    while poll(Duration::ZERO)? {
        read()?;
    }
    let mut shown = Vec::new();
    loop {
        let size = terminal::size()?;
        let width = usize::from(size.0.max(1));
        let changes = asked.changes();
        let new = if changes == shown { Vec::new() } else { wrapped(&changes, width).into_iter().chain([Line::default()]).collect() };
        shown = changes;
        screen.draw(size, &new, &asked.lines(width))?;
        if !poll(Duration::from_secs(1))? {
            // Another odla may have got the answer, or the files may have changed again.
            match Approval::new() {
                None => break,
                Some(now) if now.changes() != shown => asked = now,
                Some(_) => {}
            }
            continue;
        }
        let Input::Key(key) = read()? else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('c' | 'd')) {
            screen.draw(size, &[], &[])?;
            return Ok(false);
        }
        if let Some(answer) = asked.key(key) {
            answer?;
            break;
        }
    }
    screen.draw(terminal::size()?, &[], &[])?;
    Ok(true)
}

/// The rows of `lines`. What goes on in the next one stays below its value.
pub fn wrapped(lines: &[Line], width: usize) -> Vec<Line<'static>> {
    let hang = |line: &Line| if line.to_string().starts_with(' ') { "      " } else { "" };
    lines.iter().flat_map(|line| text::wrap(line, width, &[Span::raw(hang(line))])).collect()
}
