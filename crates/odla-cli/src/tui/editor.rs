//! The prompt editor: a text area that grows, with the prompts sent before.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Widget;
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

use super::text::{buffer_lines, clean};

const MAX_ROWS: u16 = 10;
/// How many earlier prompts browsing reaches, and the most they may take.
const MAX_HISTORY: usize = 1000;
const MAX_HISTORY_BYTES: usize = 1024 * 1024;

pub struct Editor {
    area: TextArea<'static>,
    history: Vec<String>,
    /// The history entry shown, and what was typed before going there.
    browsing: Option<(usize, String)>,
}

fn area(text: &str) -> TextArea<'static> {
    let mut area = TextArea::new(text.split('\n').map(str::to_owned).collect());
    area.set_wrap_mode(WrapMode::WordOrGlyph);
    area.set_cursor_line_style(Style::new());
    area.set_cursor_style(Style::new().add_modifier(Modifier::REVERSED));
    area.move_cursor(CursorMove::Bottom);
    area.move_cursor(CursorMove::End);
    area
}

impl Editor {
    pub fn new() -> Self {
        Self { area: area(""), history: Vec::new(), browsing: None }
    }

    pub fn text(&self) -> String {
        self.area.lines().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.area.is_empty()
    }

    /// The name being typed after a `/` that starts the prompt, when the cursor
    /// is at its end. Not for an earlier prompt: there Up and Down go on.
    pub fn naming(&self) -> Option<&str> {
        let [line] = self.area.lines() else { return None };
        let name = line.strip_prefix('/')?;
        let at_end = self.area.cursor().1 == line.chars().count();
        (at_end && self.browsing.is_none() && !name.contains(char::is_whitespace)).then_some(name)
    }

    /// The one word being typed as the argument of a `/name word` prompt, when
    /// the cursor is at its end: what a command takes is offered there, where
    /// the name being typed no longer is.
    pub fn arguing(&self) -> Option<(&str, &str)> {
        let [line] = self.area.lines() else { return None };
        let rest = line.strip_prefix('/')?;
        let (name, argument) = rest.split_once(char::is_whitespace)?;
        let argument = argument.trim_start_matches(char::is_whitespace);
        let at_end = self.area.cursor().1 == line.chars().count();
        (at_end && self.browsing.is_none() && !argument.contains(char::is_whitespace)).then_some((name, argument))
    }

    pub fn set(&mut self, text: &str) {
        self.area = area(text);
        self.browsing = None;
    }

    pub fn paste(&mut self, text: &str) {
        self.area.insert_str(clean(text));
    }

    pub fn remember(&mut self, prompt: &str) {
        if self.history.last().is_none_or(|last| last != prompt) {
            self.history.push(prompt.to_owned());
            // Drop the oldest until both caps hold, so a long session's
            // history stays bounded however large its prompts were. One
            // prompt over the byte cap on its own goes too.
            let mut bytes = self.history.iter().map(|p| p.len()).sum::<usize>();
            let mut dropped = 0;
            while self.history.len() > MAX_HISTORY || bytes > MAX_HISTORY_BYTES {
                bytes -= self.history.remove(0).len();
                dropped += 1;
            }
            if let Some((at, _)) = &mut self.browsing {
                *at = at.saturating_sub(dropped);
            }
        }
    }

    /// Take what was typed, leaving the editor empty.
    pub fn submit(&mut self) -> Option<String> {
        let text = self.text();
        if text.trim().is_empty() {
            return None;
        }
        self.set("");
        self.remember(&text);
        Some(text)
    }

    pub fn newline(&mut self) {
        self.area.insert_newline();
    }

    pub fn key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // What this does is for the app.
            KeyCode::Enter => {}
            // The text area uses this for undo; shells delete the line.
            KeyCode::Char('u') if control => {
                self.area.delete_line_by_head();
            }
            KeyCode::Up if self.area.screen_cursor().row == 0 => self.browse(-1),
            KeyCode::Down if self.browsing.is_some() && self.area.cursor().0 + 1 == self.area.lines().len() => {
                self.browse(1);
            }
            _ => {
                self.area.input(key);
            }
        }
    }

    /// Press `key`, and return whether that moved the cursor.
    pub fn moves(&mut self, key: KeyEvent) -> bool {
        let before = self.area.cursor();
        self.key(key);
        self.area.cursor() != before
    }

    fn browse(&mut self, step: isize) {
        let (at, draft) = self.browsing.take().unwrap_or_else(|| (self.history.len(), self.text()));
        let Some(next) = at.checked_add_signed(step).filter(|_| !self.history.is_empty()) else {
            self.browsing = (at < self.history.len()).then_some((at, draft));
            return;
        };
        match self.history.get(next) {
            Some(prompt) => {
                self.area = area(prompt);
                self.browsing = Some((next, draft));
            }
            None => self.area = area(&draft),
        }
    }

    pub fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width.max(1), MAX_ROWS));
        (&self.area).render(buffer.area, &mut buffer);
        // The cursor is drawn as a styled cell, so its row is never dropped.
        buffer_lines(&buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(editor: &mut Editor, code: KeyCode) {
        editor.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn grows_with_its_text() {
        let mut editor = Editor::new();
        assert_eq!(editor.lines(10).len(), 1);
        editor.paste("one two three four");
        assert_eq!(editor.lines(10).len(), 2);
        editor.newline();
        assert_eq!(editor.lines(10).len(), 3);
        assert_eq!(editor.text(), "one two three four\n");
    }

    #[test]
    fn knows_when_a_name_is_typed() {
        let mut editor = Editor::new();
        for (text, name) in [("/", Some("")), ("/com", Some("com")), ("/com ", None), ("com", None), ("/a\nb", None)] {
            editor.set(text);
            assert_eq!(editor.naming(), name);
        }
        for (text, argument) in [("/", None), ("/com ", Some(("com", ""))), ("/com pen", Some(("com", "pen"))), ("/com pen ", None), ("/com  pen", Some(("com", "pen"))), ("com pen", None)] {
            editor.set(text);
            assert_eq!(editor.arguing(), argument);
        }
        editor.set("/com");
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.naming(), None);
        editor.set("/com");
        editor.submit();
        press(&mut editor, KeyCode::Up);
        assert_eq!((editor.text().as_str(), editor.naming()), ("/com", None));
    }

    #[test]
    fn walks_through_history_and_back_to_the_draft() {
        let mut editor = Editor::new();
        for prompt in ["first", "second"] {
            editor.paste(prompt);
            assert_eq!(editor.submit().as_deref(), Some(prompt));
        }
        editor.paste("draft");
        for (key, text) in [
            (KeyCode::Up, "second"),
            (KeyCode::Up, "first"),
            (KeyCode::Up, "first"),
            (KeyCode::Down, "second"),
            (KeyCode::Down, "draft"),
            (KeyCode::Down, "draft"),
        ] {
            press(&mut editor, key);
            assert_eq!(editor.text(), text);
        }
    }

    #[test]
    fn caps_history_at_the_latest_prompts() {
        let mut editor = Editor::new();
        for i in 0..(MAX_HISTORY + 5) {
            editor.remember(&format!("prompt {i}"));
        }
        assert_eq!(editor.history.len(), MAX_HISTORY);
        assert_eq!(editor.history[0], "prompt 5");
        assert_eq!(editor.history.last().unwrap(), &format!("prompt {}", MAX_HISTORY + 4));
    }

    #[test]
    fn keeps_history_within_a_byte_cap() {
        // Each prompt is 2048 bytes, so the byte cap holds 512 of them,
        // under the cap on how many.
        let mut editor = Editor::new();
        for i in 0..600 {
            editor.remember(&format!("{i:04}{}", "x".repeat(2044)));
        }
        assert_eq!(editor.history.len(), MAX_HISTORY_BYTES / 2048);
        assert!(editor.history[0].starts_with("0088"));
        // One prompt over the cap on its own is not kept either.
        editor.remember(&"y".repeat(MAX_HISTORY_BYTES + 1));
        assert!(editor.history.is_empty());
    }

    #[test]
    fn browsing_follows_its_entry_when_the_oldest_is_dropped() {
        let mut editor = Editor::new();
        for i in 0..MAX_HISTORY {
            editor.remember(&format!("prompt {i}"));
        }
        press(&mut editor, KeyCode::Up);
        press(&mut editor, KeyCode::Up);
        assert_eq!(editor.text(), format!("prompt {}", MAX_HISTORY - 2));
        editor.remember("newest");
        press(&mut editor, KeyCode::Up);
        assert_eq!(editor.text(), format!("prompt {}", MAX_HISTORY - 3));
        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.text(), format!("prompt {}", MAX_HISTORY - 2));
    }
}
