//! What extensions and tools show, as data: a front end decides how to draw it.
//! So they need nothing of the interface, and the interface nothing of them.

use std::time::SystemTime;

use serde::Deserialize;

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
    /// How long ago this was, kept up to date in the same way. `coarse`
    /// drops the seconds from it, unless it is under a minute.
    Since { at: SystemTime, coarse: bool },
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
        Self { content: Content::Since { at: time, coarse: false }, style, link: None }
    }

    /// [`Self::since`], without seconds to count up by, unless under a minute.
    pub fn since_coarse(time: SystemTime, style: Style) -> Self {
        Self { content: Content::Since { at: time, coarse: true }, style, link: None }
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
    Chart(Chart),
    /// How something ended, to be seen from afar.
    Banner { mood: Mood, title: String, text: String },
}

/// Named as the styles that scripts use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mood {
    Good,
    Warn,
    Bad,
    Accent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartKind {
    Line,
    Scatter,
    /// A row for each series, with a bar for its last value.
    Bar,
    /// A row for each series, with all its values and the last one as a number.
    Spark,
}

/// Values to draw, in whatever way fits the width there is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chart {
    pub kind: ChartKind,
    pub series: Vec<Series>,
    /// What the axes are.
    pub x: String,
    pub y: String,
    /// The rows of a line or scatter chart, with its axes.
    pub height: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    pub name: String,
    pub points: Vec<(f64, f64)>,
}

/// [`Series::new`] lets in no value that differs from itself.
impl Eq for Series {}

impl Series {
    /// More would not be seen, as a pane rarely has 200 columns, of two dots each.
    const MAX: usize = 400;

    /// Leaves out what is no number, and of very many points all but the lows and highs.
    pub fn new(name: impl Into<String>, mut points: Vec<(f64, f64)>) -> Self {
        points.retain(|(x, y)| x.is_finite() && y.is_finite());
        if points.len() > Self::MAX {
            let part = points.len().div_ceil(Self::MAX / 2);
            points = points.chunks(part).flat_map(|part| {
                let by = |a: &&(f64, f64), b: &&(f64, f64)| a.1.total_cmp(&b.1);
                let (low, high) = (part.iter().min_by(by), part.iter().max_by(by));
                let mut both: Vec<_> = low.into_iter().chain(high).copied().collect();
                both.sort_by(|a, b| a.0.total_cmp(&b.0));
                both
            }).collect();
        }
        Self { name: name.into(), points }
    }

    pub fn last(&self) -> Option<f64> {
        self.points.last().map(|point| point.1)
    }
}

impl Chart {
    pub fn new(kind: ChartKind, series: Vec<Series>) -> Result<Self, String> {
        let most = if matches!(kind, ChartKind::Line | ChartKind::Scatter) { 8 } else { 50 };
        if series.len() > most {
            return Err(format!("this chart can have {most} series, not {}", series.len()));
        }
        if series.iter().all(|series| series.points.is_empty()) {
            return Err("the chart has no values".into());
        }
        Ok(Self { kind, series, x: String::new(), y: String::new(), height: 12 })
    }

    /// The lowest and highest x, and the same of y.
    pub fn bounds(&self) -> [(f64, f64); 2] {
        let all = || self.series.iter().flat_map(|series| &series.points);
        let of = |values: &mut dyn Iterator<Item = f64>| values.fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| (low.min(value), high.max(value)));
        [of(&mut all().map(|point| point.0)), of(&mut all().map(|point| point.1))]
    }

    /// A line for each series, where nothing can be drawn.
    fn plain(&self) -> impl Iterator<Item = String> {
        self.series.iter().map(|series| {
            let Some(last) = series.last() else { return format!("{}: no values", series.name) };
            if series.points.len() == 1 {
                return format!("{}: {}", series.name, number(last, last));
            }
            let (low, high) = series.points.iter().fold((last, last), |(low, high), point| (low.min(point.1), high.max(point.1)));
            let show = |value| number(value, high - low);
            format!("{}: {} to {}, last {}", series.name, show(low), show(high), show(last))
        })
    }
}

/// `value` with as many decimals as tell values apart that differ by a part of `range`.
pub fn number(value: f64, range: f64) -> String {
    let range = range.abs();
    for (from, size, unit) in [(1e9, 1e9, "G"), (1e6, 1e6, "M"), (1e4, 1e3, "k")] {
        if range >= from {
            let text = format!("{:.1}", value / size);
            return format!("{}{unit}", text.trim_end_matches(".0"));
        }
    }
    let decimals = if range > 0.0 { (2.0 - range.log10().floor()).clamp(0.0, 6.0) as usize } else { 2 };
    let text = format!("{value:.decimals$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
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
                Block::Chart(_) => {}
                Block::Banner { title, text, .. } => [title, text].into_iter().for_each(&mut cut),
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
            Block::Banner { title, text, .. } => title.len() + text.len(),
            Block::Lines { lines, .. } => lines.iter().map(line).sum(),
            Block::Fields { title, rows, .. } => title.iter().map(line).sum::<usize>() + rows.iter().map(|field| line(&field.label) + line(&field.value)).sum::<usize>(),
            Block::Chart(chart) => chart.x.len() + chart.y.len() + chart.series.iter().map(|series| size_of::<Series>() + series.name.len() + size_of_val(&series.points[..])).sum::<usize>(),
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
                Content::Since { .. } => String::new(),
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
                Block::Chart(chart) => lines.extend(chart.plain()),
                Block::Banner { title, text, .. } => lines.extend(std::iter::once(title.as_str()).chain(text.lines()).map(str::to_owned)),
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

impl From<Chart> for View {
    fn from(chart: Chart) -> Self {
        Self(vec![Block::Chart(chart)])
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
    fn a_long_series_keeps_its_peaks() {
        let points = (0..10_000).map(|x| (f64::from(x), if x == 5003 { 99.0 } else { f64::from(x % 7) })).chain([(1e5, f64::NAN)]);
        let series = Series::new("a", points.collect());
        assert!(series.points.len() <= Series::MAX && series.points.contains(&(5003.0, 99.0)));
        assert!(series.points.is_sorted_by(|a, b| a.0 <= b.0));
        let chart = Chart::new(ChartKind::Line, vec![series]).unwrap();
        assert_eq!(chart.bounds()[1], (0.0, 99.0));
        assert!(View::from(chart).plain().starts_with("a: 0 to 99, last "));
        assert!(Chart::new(ChartKind::Line, vec![Series::new("a", vec![(f64::NAN, 1.0)])]).is_err());
    }

    #[test]
    fn numbers_are_as_exact_as_their_range() {
        let shown = [(5.0, 5.0), (0.125, 0.5), (1000.25, 0.5), (2_500_000.0, 5e6), (15_000.0, 2e4), (0.0, 0.0)].map(|(value, range)| number(value, range));
        assert_eq!(shown, ["5", "0.125", "1000.25", "2.5M", "15k", "0"]);
    }

    #[test]
    fn only_what_moves_has_to_be_drawn_again() {
        assert_eq!(View::from("still").and(View::markdown("still")).moving().count(), 0);
        let line = Line(vec![Span::spinner(Style::WARN), " ci ".into(), Span::since(SystemTime::UNIX_EPOCH, Style::DIM)]);
        assert_eq!(View::drawing(vec![line]).moving().count(), 2);
    }
}
