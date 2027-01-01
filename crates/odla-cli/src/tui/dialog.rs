//! The dialog of an extension: drawn in place of the prompt, and given all keys.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton as CButton, MouseEventKind};
use odla_core::dialog::{Area, Key, MouseButton, MouseKind, Press, Shown};
use odla_core::view::View;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::view;

/// How long nothing must be typed before keys are for a dialog that just opened.
/// Else what is meant for the prompt could answer it.
const PAUSE: Duration = Duration::from_millis(600);

pub struct Open {
    pub id: u64,
    pub view: View,
    /// What the extension was told last.
    pub area: Area,
    /// Whether the user can put it aside.
    pub parks: bool,
    ready: bool,
}

impl Open {
    pub fn new(id: u64, area: Area) -> Self {
        Self { id, view: View::default(), area, parks: false, ready: false }
    }

    /// What `key` is to the extension, if it is meant for the dialog. `last` is when
    /// the one before it was typed.
    pub fn key(&mut self, key: KeyEvent, last: Option<Instant>) -> Option<Press> {
        if self.accepts(last) { press(key) } else { None }
    }

    /// Whether mouse input may answer it yet, as in `key`: one meant for the
    /// terminal just before the dialog was shown does not.
    pub fn mouse(&mut self, last: Option<Instant>) -> bool {
        self.accepts(last)
    }

    fn accepts(&mut self, last: Option<Instant>) -> bool {
        self.ready |= last.is_none_or(|last| last.elapsed() >= PAUSE);
        // It cannot be an answer to what is not shown yet.
        self.ready && !self.view.0.is_empty()
    }

    pub fn lines(&self) -> Vec<Line<'static>> {
        let Area { width, height } = self.area;
        // What one answers with is last, and has to be in view whatever is above it.
        if let Some((last, above)) = self.view.0.split_last() {
            let last = view::lines(&View(vec![last.clone()]), width);
            if last.len() < height {
                let room = height - last.len();
                let mut lines = view::limited(view::lines_within(&View(above.to_vec()), width, room), room, width);
                lines.extend(last);
                return lines;
            }
        }
        view::limited(view::lines(&self.view, width), height, width)
    }

    /// What `lines`, as drawn by [`lines`](Open::lines), left out: the plain
    /// text of those rows, how many rows of the view are not among them, and
    /// how many lines were cut at the right edge instead of wrapping.
    pub fn snapshot(&self, lines: &[Line]) -> Shown {
        let width = self.area.width.max(1);
        let texts: Vec<String> = lines.iter().map(Line::to_string).collect();
        // The row that says how many are left out is drawn, but is not one of them.
        let marker = texts.iter().any(|line| line.starts_with(char::from_u32(0x2026).unwrap()));
        let total = view::lines(&self.view, width).len();
        let clipped_cols = view::parts(&self.view, width).into_iter().filter(|(line, wraps)| !wraps && line.width() > width).count();
        let clipped_rows = total.saturating_sub(texts.len() - usize::from(marker));
        let head = self.view.0.first().map_or(0, |first| view::lines(&View(vec![first.clone()]), width).len());
        Shown { lines: texts, head, clipped_rows, clipped_cols }
    }
}

/// Add `hint` to the first of `lines`, where it fits: a row of its own would move
/// what a script has at a place for the mouse.
pub fn hint(lines: &mut [Line<'static>], hint: String, width: usize) {
    if let Some(first) = lines.first_mut()
        && first.width() + hint.width() <= width
    {
        first.spans.push(Span::styled(hint, super::dim()));
    }
}

/// The room in a terminal of this size, whose first row stays free.
pub fn area(width: u16, height: u16) -> Area {
    Area { width: width.max(1).into(), height: usize::from(height).saturating_sub(1).max(1) }
}

/// What odla calls a crossterm mouse event.
pub fn kind(kind: MouseEventKind) -> Option<MouseKind> {
    let which = |button| match button {
        CButton::Left => MouseButton::Left,
        CButton::Middle => MouseButton::Middle,
        CButton::Right => MouseButton::Right,
    };
    Some(match kind {
        MouseEventKind::Down(button) => MouseKind::Down(which(button)),
        MouseEventKind::Up(button) => MouseKind::Up(which(button)),
        MouseEventKind::Drag(button) => MouseKind::Drag(which(button)),
        MouseEventKind::Moved => MouseKind::Move,
        MouseEventKind::ScrollUp => MouseKind::ScrollUp,
        MouseEventKind::ScrollDown => MouseKind::ScrollDown,
        MouseEventKind::ScrollLeft => MouseKind::ScrollLeft,
        MouseEventKind::ScrollRight => MouseKind::ScrollRight,
    })
}

/// Where (`column`, `row`) falls in a dialog drawn `rows` rows from `top` down,
/// as 0-based columns and rows in it. `None` outside those rows.
pub fn at(column: u16, row: u16, top: usize, rows: usize) -> Option<(usize, usize)> {
    let y = usize::from(row).checked_sub(top)?;
    (y < rows).then(|| (usize::from(column), y))
}

pub fn press(key: KeyEvent) -> Option<Press> {
    let code = match key.code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => Key::BackTab,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::F(number) => Key::F(number),
        _ => return None,
    };
    let with = |modifier| key.modifiers.contains(modifier);
    Some(Press { key: code, ctrl: with(KeyModifiers::CONTROL), alt: with(KeyModifiers::ALT), shift: with(KeyModifiers::SHIFT) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_being_typed_does_not_answer() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let long_ago = Instant::now().checked_sub(PAUSE);
        let mut open = Open::new(1, area(80, 24));
        assert_eq!(open.key(enter, None), None, "nothing is shown");
        let mut open = Open { view: "Sure?".into(), ..Open::new(1, area(80, 24)) };
        assert_eq!(open.key(enter, Some(Instant::now())), None);
        assert_eq!(open.key(enter, long_ago), Some(Key::Enter.into()));
        // From then on, one can type fast.
        assert_eq!(open.key(enter, Some(Instant::now())), Some(Key::Enter.into()));
    }

    #[test]
    fn a_dialog_stays_in_its_area() {
        let open = Open { view: "1\n2\n3\n4".into(), ..Open::new(1, area(20, 4)) };
        assert_eq!(open.lines().len(), 3);
    }

    #[test]
    fn the_end_of_a_long_dialog_is_in_view() {
        let view = View::from("1\n2\n3\n4").and("yes or no");
        let shown = |height| Open { view: view.clone(), ..Open::new(1, area(20, height)) }.lines().iter().map(Line::to_string).collect::<Vec<_>>();
        assert_eq!(shown(4), ["1", "… 3 more lines", "yes or no"]);
        assert_eq!(shown(9), ["1", "2", "3", "4", "yes or no"]);
    }

    #[test]
    fn a_mouse_event_in_the_dialog_as_drawn() {
        assert_eq!(at(3, 7, 5, 4), Some((3, 2)));
        assert_eq!(at(3, 4, 5, 4), None);
        assert_eq!(at(3, 9, 5, 4), None);
        assert_eq!(kind(MouseEventKind::Down(CButton::Left)), Some(MouseKind::Down(MouseButton::Left)));
        assert_eq!(kind(MouseEventKind::Drag(CButton::Right)), Some(MouseKind::Drag(MouseButton::Right)));
        assert_eq!(kind(MouseEventKind::Moved), Some(MouseKind::Move));
        assert_eq!(kind(MouseEventKind::ScrollDown), Some(MouseKind::ScrollDown));
        // Mouse input meant for the terminal just before it opened does not answer.
        let mut open = Open { view: "Sure?".into(), ..Open::new(1, area(80, 24)) };
        let recent = Instant::now().checked_sub(Duration::from_millis(10));
        assert!(!open.mouse(recent));
        assert!(open.mouse(None));
    }

    #[test]
    fn a_long_title_wraps_instead_of_being_cut() {
        let title = odla_core::view::Line(vec![odla_core::view::Span::new(
            "◆ a title that is much too long for a narrow dialog · from the agent's script",
            odla_core::view::Style::STRONG,
        )]);
        let open = Open { view: View::from(title), ..Open::new(1, area(30, 12)) };
        let lines: Vec<String> = open.lines().iter().map(Line::to_string).collect();
        assert!(lines.len() >= 2, "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= 30), "{lines:?}");
        assert_eq!(lines.concat().replace(' ', ""), "◆atitlethatismuchtoolongforanarrowdialog·fromtheagent'sscript");
        assert_eq!(open.snapshot(&open.lines()).clipped_cols, 0);
        // What is below it is not counted as the title.
        let open = Open { view: open.view.and("body"), ..Open::new(1, area(30, 12)) };
        assert_eq!(open.snapshot(&open.lines()).head, lines.len());
    }

    #[test]
    fn a_snapshot_says_what_was_cut() {
        let view = View::drawing(vec!["0123456789ABCDEF".into(), "x".into(), "y".into(), "z".into(), "w".into(), "v".into()]);
        let open = Open { view, ..Open::new(1, area(10, 4)) };
        let shown = open.snapshot(&open.lines());
        assert_eq!(shown.lines.len(), 3);
        assert!(shown.lines[0].starts_with("012345678") && shown.lines[1] == "x" && shown.lines[2].contains("4 more"), "{:?}", shown.lines);
        assert_eq!((shown.clipped_rows, shown.clipped_cols), (4, 1));
    }
}
