//! What was printed for good, kept to print it again when the width changes, as the
//! terminal cannot wrap text again that was wrapped here, and to hide or show what
//! tools gave.

use std::collections::VecDeque;

use odle_core::view::View;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{VIEW_ROWS, about_lines, cut, dim, markdown, prompt_lines, text::{clean, wrap}, view};

/// Bytes to keep, as many sessions are open at once.
const KEPT: usize = 256 * 1024;

/// A line of a tool's output.
pub struct Row {
    pub line: Line<'static>,
    /// Whether a line that does not fit gets a second row, or is cut off.
    pub wraps: bool,
}

/// What a call gave.
pub enum Output {
    /// The end of its text.
    Rows(Vec<Row>),
    View(View),
}

pub enum Item {
    Prompt(String),
    /// Markdown, and what an extension shows instead.
    Reply { text: String, shown: Option<String> },
    Note(String, Style),
    /// Lines that are cut off where they do not fit.
    List(Vec<Line<'static>>),
    Tool { name: String, about: View, dot: Style, output: Output, by_user: bool },
}

impl Item {
    /// With `hide`, without what the model's calls gave.
    fn lines(&self, width: usize, hide: bool) -> Vec<Line<'static>> {
        match self {
            Self::Prompt(text) => prompt_lines(text, width, Style::new().add_modifier(Modifier::BOLD)),
            Self::Reply { text, shown } => markdown::render(shown.as_ref().unwrap_or(text), width),
            Self::Note(text, style) => {
                clean(text).lines().flat_map(|line| wrap(&Line::styled(line.to_owned(), *style), width, &[])).collect()
            }
            Self::List(lines) => lines.iter().map(|line| cut(line.clone(), width)).collect(),
            Self::Tool { name, about, dot, output, by_user } => {
                let mut lines = about_lines(name, about, width, *dot);
                // The user ran a command to see what it says.
                if hide && !by_user {
                    return lines;
                }
                match output {
                    Output::Rows(rows) => for row in rows {
                        if row.wraps {
                            lines.extend(wrap(&row.line, width, &[Span::raw("  ")]).into_iter().take(2));
                        } else {
                            lines.push(cut(row.line.clone(), width));
                        }
                    },
                    Output::View(shown) => {
                        let room = width.saturating_sub(2).max(1);
                        for mut line in view::limited(view::lines(shown, room), VIEW_ROWS, room) {
                            line.spans.insert(0, Span::raw("  "));
                            lines.push(cut(line, width));
                        }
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
                Self::Prompt(text) | Self::Note(text, _) => text.len(),
                Self::Reply { text, shown } => text.len() + shown.as_ref().map_or(0, String::len),
                Self::List(lines) => lines.iter().map(line).sum(),
                Self::Tool { name, about, output, .. } => {
                    name.len() + about.size() + match output {
                        Output::Rows(rows) => rows.iter().map(|row| line(&row.line)).sum(),
                        Output::View(view) => view.size(),
                    }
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
    pub fn add(&mut self, item: Item, width: usize, hide: bool) -> Vec<Line<'static>> {
        let lines = spaced(self.items.back(), &item, width, hide);
        self.size += item.size();
        self.items.push_back(item);
        while self.size > KEPT && self.items.len() > 1 {
            self.size -= self.items.pop_front().map_or(0, |item| item.size());
            self.dropped = true;
        }
        lines
    }

    /// The last reply in Markdown, as the model wrote it, in the pieces it was
    /// printed in. Notes may have come between them.
    pub fn last_reply(&self) -> Vec<&str> {
        let mut pieces = Vec::new();
        for item in self.items.iter().rev() {
            match item {
                Item::Reply { text, .. } => pieces.push(text.as_str()),
                Item::Note(..) => {}
                _ if pieces.is_empty() => {}
                _ => break,
            }
        }
        pieces.reverse();
        pieces
    }

    /// Everything kept, for another width or with other things shown.
    pub fn lines(&self, width: usize, hide: bool) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if self.dropped {
            lines.push(cut(Line::styled("Earlier output is not shown. /log has the whole session.", dim()), width));
            lines.push(Line::default());
        }
        let mut before = None;
        for item in &self.items {
            lines.extend(spaced(before, item, width, hide));
            before = Some(item);
        }
        lines
    }
}

/// The lines of `item`, after an empty one unless it is a tool that follows another.
fn spaced(before: Option<&Item>, item: &Item, width: usize, hide: bool) -> Vec<Line<'static>> {
    let mut lines = item.lines(width, hide);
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

    fn reply(text: &str) -> Item {
        Item::Reply { text: text.into(), shown: None }
    }

    fn tool(output: &str) -> Item {
        let row = |wraps| Row { line: Line::from(format!("  {output}")), wraps };
        Item::Tool { name: "bash".into(), about: "ls".into(), dot: Style::new(), output: Output::Rows(vec![row(true), row(false)]), by_user: false }
    }

    #[test]
    fn wraps_again_at_another_width() {
        let mut printed = Printed::default();
        let mut wide = printed.add(reply("- one two three"), 40, false);
        wide.extend(printed.add(tool("aaa bbb ccc ddd"), 40, false));
        wide.extend(printed.add(tool("x"), 40, false));
        assert_eq!(text(&printed.lines(40, false)), text(&wide));
        assert_eq!(
            text(&printed.lines(9, false)),
            ["• one two", "  three", "", "● bash ls", "  aaa bbb", "  ccc ddd", "  aaa bb…", "● bash ls", "  x", "  x"]
        );
        assert_eq!(text(&printed.lines(40, false)), text(&wide));
    }

    #[test]
    fn a_tool_can_show_a_call_and_its_result_in_its_own_way() {
        use odle_core::view::Style as Look;
        let item = |about: View, output| Item::Tool { name: "deploy".into(), about, dot: Style::new(), output, by_user: false };
        let drawing = || View::drawing(vec!["┌─────────┐".into(), "└─────────┘".into()]);
        let shown = item(View::from("to production"), Output::View(View::text("done\nin 3 s", Look::GOOD)));
        assert_eq!(text(&shown.lines(14, false)), ["● deploy to", "  production", "  done", "  in 3 s"]);
        assert_eq!(text(&item(drawing(), Output::View(View::default())).lines(10, false)), ["● deploy", "  ┌──────…", "  └──────…"]);
        assert_eq!(text(&item(View::default(), Output::View(drawing())).lines(20, false)), ["● deploy", "  ┌─────────┐", "  └─────────┘"]);
        let long = Output::View(View::from("x\n".repeat(50)));
        assert_eq!(text(&item(View::default(), long).lines(20, false)).last().unwrap(), "  … 35 more lines");
    }

    #[test]
    fn hides_only_what_the_calls_of_the_model_gave() {
        let mut printed = Printed::default();
        let item = |name: &str, by_user| Item::Tool {
            name: name.into(),
            about: "ls".into(),
            dot: Style::new(),
            output: Output::View(View::from("out")),
            by_user,
        };
        let mut hidden = printed.add(item("bash", false), 40, true);
        hidden.extend(printed.add(item("!", true), 40, true));
        assert_eq!(text(&hidden), ["● bash ls", "● ! ls", "  out"]);
        assert_eq!(text(&printed.lines(40, true)), text(&hidden));
        // They are still there.
        assert_eq!(text(&printed.lines(40, false)), ["● bash ls", "  out", "● ! ls", "  out"]);
    }

    #[test]
    fn finds_the_last_reply() {
        let mut printed = Printed::default();
        assert!(printed.last_reply().is_empty());
        for item in [
            reply("old"),
            tool("x"),
            Item::Reply { text: "one".into(), shown: Some("ONE".into()) },
            Item::Note("note".into(), Style::new()),
            reply("two"),
            tool("x"),
            Item::Prompt("next".into()),
        ] {
            printed.add(item, 40, false);
        }
        assert_eq!(printed.last_reply(), ["one", "two"]);
        let lines = text(&printed.lines(40, false));
        assert!(lines.contains(&"ONE".into()) && !lines.contains(&"one".into()));
    }

    #[test]
    fn keeps_a_limited_amount() {
        let mut printed = Printed::default();
        for at in 0..100 {
            printed.add(Item::Note(format!("{at} {}", "x".repeat(KEPT / 10)), Style::new()), 80, false);
        }
        assert!(printed.size <= KEPT && printed.items.len() > 5);
        let lines = text(&printed.lines(KEPT, false));
        assert!(lines[0].starts_with("Earlier output"));
        assert!(lines.last().is_some_and(|line| line.starts_with("99 ")));
        // One that is larger than that is still kept.
        printed.add(Item::Prompt("x".repeat(2 * KEPT)), 80, false);
        assert_eq!(printed.items.len(), 1);
    }
}
