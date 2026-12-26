//! What was printed for good, kept to print it again when the width changes: the
//! terminal cannot wrap text again that was wrapped here.

use std::collections::VecDeque;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{about_lines, cut, dim, markdown, prompt_lines, text::{clean, wrap}};

/// Bytes to keep, as many sessions are open at once.
const KEPT: usize = 256 * 1024;

/// A line of a tool's output.
pub struct Row {
    pub line: Line<'static>,
    /// Whether a line that does not fit gets a second row, or is cut off.
    pub wraps: bool,
}

pub enum Item {
    Prompt(String),
    /// Markdown.
    Reply(String),
    Note(String, Style),
    /// Lines that are cut off where they do not fit.
    List(Vec<Line<'static>>),
    Tool { name: String, about: String, dot: Style, output: Vec<Row> },
}

impl Item {
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        match self {
            Self::Prompt(text) => prompt_lines(text, width, Style::new().add_modifier(Modifier::BOLD)),
            Self::Reply(text) => markdown::render(text, width),
            Self::Note(text, style) => {
                clean(text).lines().flat_map(|line| wrap(&Line::styled(line.to_owned(), *style), width, &[])).collect()
            }
            Self::List(lines) => lines.iter().map(|line| cut(line.clone(), width)).collect(),
            Self::Tool { name, about, dot, output } => {
                let mut lines = about_lines(name, about, width, *dot);
                for row in output {
                    if row.wraps {
                        lines.extend(wrap(&row.line, width, &[Span::raw("  ")]).into_iter().take(2));
                    } else {
                        lines.push(cut(row.line.clone(), width));
                    }
                }
                lines
            }
        }
    }

    /// About how many bytes it holds.
    fn size(&self) -> usize {
        let line = |line: &Line| size_of::<Row>() + line.spans.iter().map(|span| size_of::<Span>() + span.content.len()).sum::<usize>();
        size_of::<Self>()
            + match self {
                Self::Prompt(text) | Self::Reply(text) | Self::Note(text, _) => text.len(),
                Self::List(lines) => lines.iter().map(line).sum(),
                Self::Tool { name, about, output, .. } => {
                    name.len() + about.len() + output.iter().map(|row| line(&row.line)).sum::<usize>()
                }
            }
    }
}

#[derive(Default)]
pub struct Printed {
    items: VecDeque<Item>,
    size: usize,
    dropped: bool,
}

impl Printed {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Keep `item`, and return the lines to print for it.
    pub fn add(&mut self, item: Item, width: usize) -> Vec<Line<'static>> {
        let lines = spaced(self.items.back(), &item, width);
        self.size += item.size();
        self.items.push_back(item);
        while self.size > KEPT && self.items.len() > 1 {
            self.size -= self.items.pop_front().map_or(0, |item| item.size());
            self.dropped = true;
        }
        lines
    }

    /// The last reply in Markdown, in the pieces it was printed in. Notes may
    /// have come between them.
    pub fn last_reply(&self) -> Vec<&str> {
        let mut pieces = Vec::new();
        for item in self.items.iter().rev() {
            match item {
                Item::Reply(text) => pieces.push(text.as_str()),
                Item::Note(..) => {}
                _ if pieces.is_empty() => {}
                _ => break,
            }
        }
        pieces.reverse();
        pieces
    }

    /// Everything kept, for another width.
    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if self.dropped {
            lines.push(cut(Line::styled("Earlier output is not shown. /log has the whole session.", dim()), width));
            lines.push(Line::default());
        }
        let mut before = None;
        for item in &self.items {
            lines.extend(spaced(before, item, width));
            before = Some(item);
        }
        lines
    }
}

/// The lines of `item`, after an empty one unless it is a tool that follows another.
fn spaced(before: Option<&Item>, item: &Item, width: usize) -> Vec<Line<'static>> {
    let mut lines = item.lines(width);
    let tools = matches!((before, item), (Some(Item::Tool { .. }), Item::Tool { .. }));
    if before.is_some() && !tools {
        lines.insert(0, Line::default());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::to_string).collect()
    }

    fn tool(output: &str) -> Item {
        let row = |wraps| Row { line: Line::from(format!("  {output}")), wraps };
        Item::Tool { name: "bash".into(), about: "ls".into(), dot: Style::new(), output: vec![row(true), row(false)] }
    }

    #[test]
    fn wraps_again_at_another_width() {
        let mut printed = Printed::default();
        let mut wide = printed.add(Item::Reply("- one two three".into()), 40);
        wide.extend(printed.add(tool("aaa bbb ccc ddd"), 40));
        wide.extend(printed.add(tool("x"), 40));
        assert_eq!(text(&printed.lines(40)), text(&wide));
        assert_eq!(
            text(&printed.lines(9)),
            ["• one two", "  three", "", "● bash ls", "  aaa bbb", "  ccc ddd", "  aaa bb…", "● bash ls", "  x", "  x"]
        );
        assert_eq!(text(&printed.lines(40)), text(&wide));
    }

    #[test]
    fn finds_the_last_reply() {
        let mut printed = Printed::default();
        assert!(printed.last_reply().is_empty());
        for item in [
            Item::Reply("old".into()),
            tool("x"),
            Item::Reply("one".into()),
            Item::Note("note".into(), Style::new()),
            Item::Reply("two".into()),
            tool("x"),
            Item::Prompt("next".into()),
        ] {
            printed.add(item, 40);
        }
        assert_eq!(printed.last_reply(), ["one", "two"]);
    }

    #[test]
    fn keeps_a_limited_amount() {
        let mut printed = Printed::default();
        for at in 0..100 {
            printed.add(Item::Note(format!("{at} {}", "x".repeat(KEPT / 10)), Style::new()), 80);
        }
        assert!(printed.size <= KEPT && printed.items.len() > 5);
        let lines = text(&printed.lines(KEPT));
        assert!(lines[0].starts_with("Earlier output"));
        assert!(lines.last().is_some_and(|line| line.starts_with("99 ")));
        // One that is larger than that is still kept.
        printed.add(Item::Prompt("x".repeat(2 * KEPT)), 80);
        assert_eq!(printed.items.len(), 1);
    }
}
