//! The dialog of an extension: drawn in place of the prompt, and given all keys.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use odla_core::dialog::{Area, Key, Press};
use odla_core::view::View;
use ratatui::text::Line;

use super::view;

/// How long nothing must be typed before keys are for a dialog that just opened.
/// Else what is meant for the prompt could answer it.
const PAUSE: Duration = Duration::from_millis(600);

pub struct Open {
    pub id: u64,
    pub view: View,
    /// What the extension was told last.
    pub area: Area,
    ready: bool,
}

impl Open {
    pub fn new(id: u64, area: Area) -> Self {
        Self { id, view: View::default(), area, ready: false }
    }

    /// What `key` is to the extension, if it is meant for the dialog. `last` is when
    /// the one before it was typed.
    pub fn key(&mut self, key: KeyEvent, last: Option<Instant>) -> Option<Press> {
        if self.accepts(last) { press(key) } else { None }
    }

    /// Whether a click may answer it yet, as in `key`: one meant for the
    /// terminal just before the dialog was shown does not.
    pub fn click(&mut self, last: Option<Instant>) -> bool {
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
}

/// The room in a terminal of this size, whose first row stays free.
pub fn area(width: u16, height: u16) -> Area {
    Area { width: width.max(1).into(), height: usize::from(height).saturating_sub(1).max(1) }
}

/// A click at (`column`, `row`) in a dialog drawn `rows` rows from `top` down,
/// as 0-based columns and rows in it. `None` outside those rows.
pub fn click(column: u16, row: u16, top: usize, rows: usize) -> Option<(usize, usize)> {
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
    fn a_click_in_the_dialog_as_drawn() {
        assert_eq!(click(3, 7, 5, 4), Some((3, 2)));
        assert_eq!(click(3, 4, 5, 4), None);
        assert_eq!(click(3, 9, 5, 4), None);
        // A click meant for the terminal just before it opened does not answer.
        let mut open = Open { view: "Sure?".into(), ..Open::new(1, area(80, 24)) };
        let recent = Instant::now().checked_sub(Duration::from_millis(10));
        assert!(!open.click(recent));
        assert!(open.click(None));
    }
}
