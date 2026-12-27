//! The question about settings that run commands, get keys or forbid something, when they
//! changed: at the start, and before a command that reads them again.

use std::io::stdout;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, poll};
use crossterm::terminal;
use ratatui::text::{Line, Span};
use odle_core::approval::{self, Change, Pending};
use odle_core::dialog::Choices;

use super::{Input, RawMode, Screen, cut, dialog, dim, read, text, view};

const ABOUT: &str = "These settings changed. They run commands as you, get your keys, or limit what agents may do:";

pub struct Approval {
    pending: Pending,
    labels: Choices,
}

impl Approval {
    /// `None` if there is nothing to ask. A file that cannot be read is reported by what uses it.
    pub fn new() -> Option<Self> {
        let pending = approval::pending().ok().filter(|pending| !pending.changes.is_empty())?;
        // The first is what Enter does.
        let labels = Choices::list(vec!["Not now: go on with what was approved", "Use them"]);
        Some(Self { pending, labels })
    }

    /// All of it, as the end of a long command counts too. To be printed, as it may not fit.
    pub fn changes(&self) -> Vec<String> {
        [ABOUT.into()].into_iter().chain(self.pending.changes.iter().flat_map(Change::lines).map(|line| format!("  {line}"))).collect()
    }

    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let keys = Line::styled("Up and Down choose, Enter confirms. If you did not change them, look at who did.", dim());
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

/// Ask before the settings are used. `false` is to exit instead. This comes before all
/// else, so it can wait for keys itself, and a signal just ends odle.
pub fn at_start() -> anyhow::Result<bool> {
    let Some(mut asked) = Approval::new() else {
        // The first time, or something is gone or forbids more.
        if let Err(error) = approval::pending().map_or(Ok(()), |pending| pending.approve()) {
            eprintln!("warning: {error:#}");
        }
        return Ok(true);
    };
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
        let new = if changes == shown { Vec::new() } else { changes.iter().flat_map(|line| wrapped(line, width)).collect() };
        shown = changes;
        screen.draw(size, &new, &asked.lines(width))?;
        if !poll(Duration::from_secs(1))? {
            // Another odle may have got the answer, or the files may have changed again.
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

fn wrapped(line: &str, width: usize) -> Vec<Line<'static>> {
    text::wrap(&Line::raw(text::clean(line)), width, &[Span::raw("    ")])
}
