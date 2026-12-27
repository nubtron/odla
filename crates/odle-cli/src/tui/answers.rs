//! The view of /reply: the last reply in parts, to answer them one by one. It
//! is drawn below what is printed, as odle gets no keys while tmux scrolls.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{cut, dim, editor::Editor, markdown, text::wrap};

/// Lines quoted of a part, such as a long code block: the model has it all.
const QUOTED: usize = 8;

struct Part {
    /// Markdown.
    text: String,
    /// Whether it is an item of a list.
    item: bool,
    answer: String,
}

pub struct Answers {
    parts: Vec<Part>,
    at: usize,
    /// The answer to the marked part.
    editor: Editor,
}

impl Answers {
    /// `None` when there is nothing to answer in `texts`.
    pub fn new<'a>(texts: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let parts: Vec<_> = texts
            .into_iter()
            .flat_map(markdown::blocks)
            .map(|(text, item)| Part { text: text.to_owned(), item, answer: String::new() })
            .collect();
        (!parts.is_empty()).then(|| Self { parts, at: 0, editor: Editor::new() })
    }

    fn go(&mut self, to: usize) {
        let to = to.min(self.parts.len() - 1);
        if to != self.at {
            self.parts[self.at].answer = self.editor.text();
            self.at = to;
            self.editor.set(&std::mem::take(&mut self.parts[to].answer));
        }
    }

    pub fn key(&mut self, key: KeyEvent) {
        let plain = key.modifiers.is_empty();
        match key.code {
            KeyCode::BackTab => self.go(self.at.saturating_sub(1)),
            KeyCode::Tab => self.go(self.at + 1),
            KeyCode::PageUp => self.go(self.at.saturating_sub(5)),
            KeyCode::PageDown => self.go(self.at + 5),
            // Within an answer of several rows first.
            KeyCode::Up if plain && !self.editor.moves(key) => self.go(self.at.saturating_sub(1)),
            KeyCode::Down if plain && !self.editor.moves(key) => self.go(self.at + 1),
            KeyCode::Up | KeyCode::Down if plain => {}
            _ => self.editor.key(key),
        }
    }

    pub fn newline(&mut self) {
        self.editor.newline();
    }

    pub fn paste(&mut self, text: &str) {
        self.editor.paste(text);
    }

    /// The answers, each below what it is about. Empty when there are none.
    pub fn prompt(mut self) -> String {
        self.parts[self.at].answer = self.editor.text();
        let mut out = Vec::new();
        for part in self.parts.iter().filter(|part| !part.answer.trim().is_empty()) {
            let mut quote: Vec<_> = part.text.lines().take(QUOTED).map(|line| format!("> {line}").trim_end().to_owned()).collect();
            if part.text.lines().nth(QUOTED).is_some() {
                quote.push("> …".into());
            }
            out.push(format!("{}\n\n{}", quote.join("\n"), part.answer.trim()));
        }
        out.join("\n\n")
    }

    /// `submit` is the key that sends the answers.
    pub fn lines(&self, width: usize, height: usize, submit: Option<&str>) -> Vec<Line<'static>> {
        let cyan = Style::new().fg(Color::Cyan);
        let mut lines = Vec::new();
        let mut marked = 0..0;
        for (at, part) in self.parts.iter().enumerate() {
            if at > 0 && !(part.item && self.parts[at - 1].item) {
                lines.push(Line::default());
            }
            let start = lines.len();
            let mark = if at == self.at { "▌ " } else { "  " };
            for mut line in markdown::render(&part.text, width.saturating_sub(2).max(1)) {
                line.spans.insert(0, Span::styled(mark, cyan));
                lines.push(cut(line, width));
            }
            if at == self.at {
                let rows = self.editor.lines(width.saturating_sub(4).max(1) as u16);
                for (row, mut line) in rows.into_iter().enumerate() {
                    line.spans.insert(0, Span::styled(if row == 0 { "▌ › " } else { "▌   " }, cyan));
                    lines.push(cut(line, width));
                }
                marked = start..lines.len();
            } else if !part.answer.trim().is_empty() {
                let bold = Style::new().add_modifier(Modifier::BOLD);
                for (row, line) in part.answer.trim().lines().enumerate() {
                    let line = vec![Span::styled(if row == 0 { "  › " } else { "    " }, cyan), Span::styled(line.to_owned(), bold)];
                    lines.extend(wrap(&Line::from(line), width, &[Span::raw("    ")]));
                }
            }
        }
        // One row for the title, and one that the screen keeps free.
        let rows = height.saturating_sub(2).max(1);
        // The marked part in the middle, or its end when it is too long.
        let above = rows.saturating_sub(marked.len()) / 2;
        let first = marked.start.saturating_sub(above).max(marked.end.saturating_sub(rows)).min(lines.len().saturating_sub(rows));
        let submit = submit.map(|key| format!(" · {key} sends all")).unwrap_or_default();
        let title = format!("Type an answer · ↑/↓ other parts{submit} · Esc moves them to the prompt");
        let mut shown = vec![cut(Line::styled(title, dim()), width)];
        shown.extend(lines.into_iter().skip(first).take(rows));
        shown
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;

    use super::*;

    fn press(answers: &mut Answers, code: KeyCode) {
        answers.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn text(answers: &Answers, height: usize) -> Vec<String> {
        answers.lines(40, height, None).iter().skip(1).map(|line| line.to_string().trim_end().to_owned()).collect()
    }

    #[test]
    fn quotes_what_is_answered() {
        let mut answers = Answers::new(["# Plan\n\nSome **text**\nhere.\n\n", "1. one\n2. two\n"]).unwrap();
        press(&mut answers, KeyCode::Down);
        answers.paste("yes\nbut");
        press(&mut answers, KeyCode::Down);
        press(&mut answers, KeyCode::Tab);
        answers.paste("no");
        press(&mut answers, KeyCode::Down);
        assert_eq!(
            text(&answers, 30),
            ["  Plan", "", "  Some text here.", "  › yes", "    but", "", "  1. one", "▌ 2. two", "▌ › no"]
        );
        // Through the rows of the first answer, and back to the end of it.
        for _ in 0..4 {
            press(&mut answers, KeyCode::Up);
        }
        press(&mut answers, KeyCode::Down);
        answers.paste("!");
        assert_eq!(answers.prompt(), "> Some **text**\n> here.\n\nyes\nbut!\n\n> 2. two\n\nno");
    }

    #[test]
    fn shows_the_marked_part_in_a_low_pane() {
        let source: String = (0..20).map(|at| format!("part {at}\n\n")).collect();
        let mut answers = Answers::new([source.as_str()]).unwrap();
        for at in 0..20 {
            let shown = text(&answers, 8);
            assert!(shown.len() == 6 && shown.contains(&format!("▌ part {at}")) && shown.contains(&"▌ ›".into()), "{shown:?}");
            press(&mut answers, KeyCode::Down);
        }
        let code = format!("```\n{}```", "x\n".repeat(30));
        let mut answers = Answers::new([code.as_str()]).unwrap();
        assert_eq!(text(&answers, 8).last().map(String::as_str), Some("▌ ›"));
        answers.paste("long");
        assert_eq!(answers.prompt(), format!("> ```\n{}> …\n\nlong", "> x\n".repeat(7)));
    }

    #[test]
    fn nothing_to_answer() {
        assert!(Answers::new(["", "\n---\n"]).is_none());
        assert_eq!(Answers::new(["one"]).unwrap().prompt(), "");
    }
}
