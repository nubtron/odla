//! What extensions and tools show, as data: a front end decides how to draw it.
//! So they need nothing of the interface, and the interface nothing of them.

use std::time::SystemTime;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    /// The terminal's own.
    #[default]
    Default,
    Gray,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub color: Color,
    pub back: Color,
    pub bold: bool,
    pub underlined: bool,
    /// Text and background swapped, as for what is selected.
    pub reversed: bool,
}

impl Style {
    pub const PLAIN: Self = Self { color: Color::Default, back: Color::Default, bold: false, underlined: false, reversed: false };
    pub const DIM: Self = Self::of(Color::Gray);
    pub const GOOD: Self = Self::of(Color::Green);
    pub const WARN: Self = Self::of(Color::Yellow);
    pub const BAD: Self = Self::of(Color::Red);
    pub const ACCENT: Self = Self::of(Color::Cyan);
    pub const STRONG: Self = Self { bold: true, ..Self::PLAIN };
    pub const SELECTED: Self = Self { reversed: true, ..Self::PLAIN };

    pub const fn of(color: Color) -> Self {
        Self { color, ..Self::PLAIN }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    /// Turns for as long as it is shown. The front end does that, so that nobody
    /// has to send a view again for it.
    Spinner,
    /// How long ago this was, kept up to date in the same way.
    Since(SystemTime),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub content: Content,
    pub style: Style,
    /// The web page that a click opens, in a terminal that can do that.
    pub link: Option<String>,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self { content: Content::Text(text.into()), style, link: None }
    }

    pub fn spinner(style: Style) -> Self {
        Self { content: Content::Spinner, style, link: None }
    }

    pub fn since(time: SystemTime, style: Style) -> Self {
        Self { content: Content::Since(time), style, link: None }
    }

    /// Make it a link to `page`, which starts with `https://` or `http://`.
    pub fn link(self, page: impl Into<String>) -> Self {
        Self { link: Some(page.into()), ..self }
    }
}

impl<T: Into<String>> From<T> for Span {
    fn from(text: T) -> Self {
        Self::new(text, Style::PLAIN)
    }
}

/// One line: a line break in a span starts no other.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line(pub Vec<Span>);

impl Line {
    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self(vec![Span::new(text, style)])
    }
}

impl<T: Into<Span>> From<T> for Line {
    fn from(span: T) -> Self {
        Self(vec![span.into()])
    }
}

/// One labelled row of [`Block::Fields`]: the front end sets `value` beside
/// `label`, or under it when there is no room beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub label: Line,
    pub value: Line,
}

impl Field {
    pub fn new(label: impl Into<Line>, value: impl Into<Line>) -> Self {
        Self { label: label.into(), value: value.into() }
    }
}

impl From<(Line, Line)> for Field {
    fn from((label, value): (Line, Line)) -> Self {
        Self { label, value }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// A line that does not fit goes on in the next row, or is cut off.
    Lines { lines: Vec<Line>, wraps: bool },
    /// In the colours of `language`, if the front end knows it.
    Code { language: String, text: String },
    Markdown(String),
    /// Labelled rows under an optional title, on `back`. The front end lays them
    /// out for the width it has, with a value hanging under its own start, so a
    /// wrapped row stays inside whatever marks the block.
    Fields { title: Option<Line>, back: Color, rows: Vec<Field> },
}

/// Blocks below each other.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View(pub Vec<Block>);

/// Where a panel is, seen from the prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Above,
    Below,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Panel {
    pub place: Place,
    pub view: View,
}

impl View {
    /// Lines that wrap.
    pub fn text(text: &str, style: Style) -> Self {
        Self::lines(text.lines().map(|line| Line::styled(line, style)).collect(), true)
    }

    /// Lines that are cut off, as for a drawing or a table.
    pub fn drawing(lines: Vec<Line>) -> Self {
        Self::lines(lines, false)
    }

    pub fn markdown(text: impl Into<String>) -> Self {
        Self(vec![Block::Markdown(text.into())])
    }

    pub fn code(language: impl Into<String>, text: impl Into<String>) -> Self {
        Self(vec![Block::Code { language: language.into(), text: text.into() }])
    }

    /// Labelled rows under `title`, with `back` behind every row: the front end
    /// puts each label beside its value when both fit, above it when the pane
    /// is narrow, and the background to the edge of the pane.
    pub fn card(title: Option<Line>, back: Color, rows: Vec<Field>) -> Self {
        Self(vec![Block::Fields { title, back, rows }])
    }

    /// Labelled rows with no title and no background.
    pub fn fields(rows: Vec<Field>) -> Self {
        Self::card(None, Color::Default, rows)
    }

    fn lines(lines: Vec<Line>, wraps: bool) -> Self {
        Self(vec![Block::Lines { lines, wraps }])
    }

    /// This, and `below` it.
    pub fn and(mut self, below: impl Into<Self>) -> Self {
        self.0.extend(below.into().0);
        self
    }

    /// At most `chars` characters of it, as nobody reads all of a long one.
    pub fn shortened(mut self, chars: usize) -> Self {
        let mut left = chars;
        let mut cut = |text: &mut String| match text.char_indices().nth(left) {
            Some((at, _)) => {
                text.truncate(at);
                left = 0;
            }
            None => left -= text.chars().count(),
        };
        for block in &mut self.0 {
            match block {
                Block::Code { text, .. } | Block::Markdown(text) => cut(text),
                Block::Lines { lines, .. } => for line in lines.iter_mut() {
                    for span in &mut line.0 {
                        if let Content::Text(text) = &mut span.content {
                            cut(text);
                        }
                    }
                },
                Block::Fields { title, rows, .. } => {
                    let lines = title.iter_mut().chain(rows.iter_mut().flat_map(|field| [&mut field.label, &mut field.value]));
                    for line in lines {
                        for span in &mut line.0 {
                            if let Content::Text(text) = &mut span.content {
                                cut(text);
                            }
                        }
                    }
                }
            }
        }
        self
    }

    /// About how many bytes it holds.
    pub fn size(&self) -> usize {
        let span = |span: &Span| {
            let text = if let Content::Text(text) = &span.content { text.len() } else { 0 };
            size_of::<Span>() + text + span.link.as_ref().map_or(0, String::len)
        };
        let line = |line: &Line| size_of::<Line>() + line.0.iter().map(span).sum::<usize>();
        self.0.iter().map(|block| size_of::<Block>() + match block {
            Block::Code { text, .. } | Block::Markdown(text) => text.len(),
            Block::Lines { lines, .. } => lines.iter().map(line).sum(),
            Block::Fields { title, rows, .. } => title.iter().map(line).sum::<usize>() + rows.iter().map(|field| line(&field.label) + line(&field.value)).sum::<usize>(),
        }).sum()
    }

    /// The contents that change by themselves, for a front end to draw in time.
    pub fn moving(&self) -> impl Iterator<Item = &Content> {
        self.all_lines().into_iter().flat_map(|line| &line.0).map(|span| &span.content).filter(|content| !matches!(content, Content::Text(_)))
    }

    /// All of it as plain text, one line after another: what a call is doing, said in the words its user sees it in. A spinner is `◐`, and how long ago something was is left out, as it is only known while it is drawn.
    pub fn plain(&self) -> String {
        fn text(line: &Line) -> String {
            line.0.iter().map(|span| match &span.content {
                Content::Text(text) => text.clone(),
                Content::Spinner => "\u{25d0}".to_owned(),
                Content::Since(_) => String::new(),
            }).collect()
        }
        let mut lines = Vec::new();
        for block in &self.0 {
            match block {
                Block::Lines { lines: in_block, .. } => lines.extend(in_block.iter().map(text)),
                Block::Code { text, .. } | Block::Markdown(text) => lines.extend(text.lines().map(str::to_owned)),
                Block::Fields { title, rows, .. } => {
                    lines.extend(title.iter().map(text));
                    lines.extend(rows.iter().flat_map(|field| [&field.label, &field.value]).map(text));
                }
            }
        }
        lines.join("\n")
    }

    /// Every line in order, whatever block it is in.
    fn all_lines(&self) -> Vec<&Line> {
        let mut lines = Vec::new();
        for block in &self.0 {
            match block {
                Block::Lines { lines: in_block, .. } => lines.extend(in_block),
                Block::Fields { title, rows, .. } => {
                    lines.extend(title.iter());
                    lines.extend(rows.iter().flat_map(|field| [&field.label, &field.value]));
                }
                _ => {}
            }
        }
        lines
    }
}

impl From<&str> for View {
    fn from(text: &str) -> Self {
        Self::text(text, Style::PLAIN)
    }
}

impl From<String> for View {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl From<Line> for View {
    fn from(line: Line) -> Self {
        Self::lines(vec![line], true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_go_below_each_other() {
        let view = View::from("a\nb").and(View::markdown("**c**")).and(Line::styled("d", Style::BAD));
        assert_eq!(view.0.len(), 3);
        assert!(matches!(&view.0[0], Block::Lines { lines, wraps: true } if lines.len() == 2));
    }

    #[test]
    fn long_views_are_shortened() {
        let view = View::from("éé").and(View::code("sh", "abc")).and("rest").shortened(4);
        assert_eq!(view, View::from("éé").and(View::code("sh", "ab")).and(Line::from("")));
    }

    #[test]
    fn fields_carry_a_title_and_what_moves_in_them() {
        let view = View::card(Some("head".into()), Color::Gray, vec![Field::new("Goal", Line(vec![Span::spinner(Style::WARN)]))]);
        assert!(matches!(&view.0[0], Block::Fields { back: Color::Gray, rows, .. } if rows.len() == 1));
        assert_eq!(view.moving().count(), 1);
        let cut = View::fields(vec![Field::new("Goal", "rest")]).shortened(6);
        assert_eq!(cut, View::fields(vec![Field::new("Goal", "re")]));
        assert!(cut.size() < View::fields(vec![Field::new("Goal", "rest")]).size());
    }

    #[test]
    fn a_view_as_plain_text() {
        let view = View::from("a\nb").and(View::code("sh", "ls x")).and(View::card(Some("head".into()), Color::Gray, vec![Field::new("Goal", Line(vec![Span::spinner(Style::WARN), " x".into()]))]));
        assert_eq!(view.plain(), "a\nb\nls x\nhead\nGoal\n\u{25d0} x");
    }

    #[test]
    fn only_what_moves_has_to_be_drawn_again() {
        assert_eq!(View::from("still").and(View::markdown("still")).moving().count(), 0);
        let line = Line(vec![Span::spinner(Style::WARN), " ci ".into(), Span::since(SystemTime::UNIX_EPOCH, Style::DIM)]);
        assert_eq!(View::drawing(vec![line]).moving().count(), 2);
    }
}
