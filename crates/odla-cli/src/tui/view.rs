//! Draws what extensions show. They say what, and this how: in the width there is,
//! with nothing in it that could upset the terminal.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use odla_core::duration;
use odla_core::view::{self, Block, Content, Mood, Panel, Place, View};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::code::Code;
use super::text::{clean, wrap};
use super::{SPIN, SPINNER, chart, cut, dim, markdown, screen};

/// The most rows of one panel.
const ROWS: usize = 10;

pub fn lines(view: &View, width: usize) -> Vec<Line<'static>> {
    let fit = |(line, wraps)| if wraps { wrap(&line, width, &[]) } else { vec![cut(line, width)] };
    parts(view, width).into_iter().flat_map(fit).collect()
}

/// [`lines`] in at most `most` rows, where a Fields block cuts its own rows
/// whole fields at a time, and a chart is drawn lower, instead of leaving the cut to whoever cuts the result.
pub fn lines_within(view: &View, width: usize, most: usize) -> Vec<Line<'static>> {
    let now = SystemTime::now();
    let mut out = Vec::new();
    let mut room = most;
    for block in &view.0 {
        let got = match block {
            Block::Fields { title, back, rows } => fields(title.as_ref(), *back, rows, width, now, room),
            Block::Chart(chart) => chart::lines(chart, width, room),
            Block::Banner { mood, title, text } => banner(*mood, title, text, width, room),
            _ => block_parts(block, width, now).into_iter().flat_map(|(line, wraps)| if wraps { wrap(&line, width, &[]) } else { vec![cut(line, width)] }).collect(),
        };
        room = room.saturating_sub(got.len());
        out.extend(got);
    }
    out
}

/// The lines as they are, each with whether it wraps or is cut off where it does not fit.
pub fn parts(view: &View, width: usize) -> Vec<(Line<'static>, bool)> {
    let now = SystemTime::now();
    view.0.iter().flat_map(|block| block_parts(block, width, now)).collect()
}

fn block_parts(block: &Block, width: usize, now: SystemTime) -> Vec<(Line<'static>, bool)> {
    match block {
        Block::Lines { lines, wraps } => lines.iter().map(|line| (ratatui_line(line, now), *wraps)).collect(),
        Block::Code { language, text } => {
            let mut colors = Code::new(language);
            clean(text).lines().map(|line| {
                let spans = colors.as_mut().map_or_else(|| vec![Span::raw(line.to_owned())], |colors| colors.line(line));
                (Line::from(spans), true)
            }).collect()
        }
        Block::Markdown(text) => markdown::render(&clean(text), width).into_iter().map(|line| (line, false)).collect(),
        // Already laid out for this width, so there is nothing left to wrap.
        Block::Fields { title, back, rows } => fields(title.as_ref(), *back, rows, width, now, usize::MAX).into_iter().map(|line| (line, false)).collect(),
        Block::Chart(chart) => chart::lines(chart, width, usize::MAX).into_iter().map(|line| (line, false)).collect(),
        Block::Banner { mood, title, text } => banner(*mood, title, text, width, usize::MAX).into_iter().map(|line| (line, false)).collect(),
    }
}

fn ratatui_line(line: &view::Line, now: SystemTime) -> Line<'static> {
    Line::from_iter(line.0.iter().map(|part| span(part, now)))
}

/// A Fields block in `width`, at most `most` rows: labels beside values while
/// they fit and above them when they do not, every continuation hanging under
/// its value, and `back` behind every row, to the edge of the pane.
fn fields(title: Option<&view::Line>, back: view::Color, rows: &[view::Field], width: usize, now: SystemTime, most: usize) -> Vec<Line<'static>> {
    if most == 0 {
        return Vec::new();
    }
    let width = width.max(1);
    let back = color(back).map(|back| Style::new().bg(back));
    let head: Vec<Line<'static>> = title.map_or_else(Vec::new, |title| wrap(&ratatui_line(title, now), width, &[]).into_iter().map(|line| on_back(line, back)).collect());
    let labels: Vec<Line<'static>> = rows.iter().map(|field| ratatui_line(&field.label, now)).collect();
    let gutter = labels.iter().map(Line::width).max().unwrap_or(0);
    // Beside its label a value needs room to read; under it, less is wasted.
    let stacked = gutter > 0 && gutter > width / 3;
    let mut body: Vec<Vec<Line<'static>>> = Vec::with_capacity(rows.len());
    for (field, label) in rows.iter().zip(labels) {
        let value = ratatui_line(&field.value, now);
        let mut got = Vec::new();
        if stacked {
            if label.width() > 0 {
                got.push(on_back(cut(label, width), back));
            }
            // The indent is in the value itself: `wrap` hangs only the rows after the first.
            let mut spans = vec![Span::raw("  ")];
            spans.extend(value.spans);
            got.extend(wrap(&Line::from(spans), width, &[Span::raw("  ")]).into_iter().map(|line| on_back(line, back)));
        } else {
            let label_width = label.width();
            let mut spans = label.spans;
            spans.push(Span::raw(" ".repeat(gutter - label_width + 1)));
            spans.extend(value.spans);
            let mut line = Line::from(spans);
            if let Some(style) = back {
                line = line.patch_style(style);
            }
            let hang = [Span::raw(" ".repeat(gutter + 1))];
            got.extend(wrap(&line, width, &hang).into_iter().map(|line| on_back(line, back)));
        }
        body.push(got);
    }
    let whole = head.len() + body.iter().map(Vec::len).sum::<usize>();
    if whole <= most {
        return head.into_iter().chain(body.into_iter().flatten()).collect();
    }
    // Cut whole fields, not a field in the middle, and say how many lines went.
    let keep = most.saturating_sub(1);
    let mut kept: Vec<Line<'static>> = head.into_iter().take(keep).collect();
    for field in &body {
        if kept.len() + field.len() > keep {
            break;
        }
        kept.extend(field.iter().cloned());
    }
    let omitted = whole - kept.len();
    kept.push(on_back(cut(Line::styled(format!("… {omitted} more lines"), dim()), width), back));
    kept
}

const TICK: [&str; 5] = ["     ██", "    ██ ", "██ ██  ", " ███   ", "  █    "];
const EXCLAMATION: [&str; 5] = ["  ██   ", "  ██   ", "  ██   ", "       ", "  ██   "];
const LETTER_I: [&str; 5] = ["  ██   ", "       ", "  ██   ", "  ██   ", "  ██   "];

/// A big sign with the text beside it, on a colour to the edge of the pane. Where there
/// is no room for the sign, a small one goes before the title.
fn banner(mood: Mood, title: &str, text: &str, width: usize, most: usize) -> Vec<Line<'static>> {
    // Colours of its own, as text on those of a theme may not be readable.
    let (sign, small, back, front) = match mood {
        Mood::Good => (TICK, "✓", Color::Rgb(22, 110, 55), Color::White),
        Mood::Warn => (EXCLAMATION, "!", Color::Rgb(225, 170, 0), Color::Black),
        Mood::Bad => (EXCLAMATION, "!", Color::Rgb(175, 25, 35), Color::White),
        Mood::Accent => (LETTER_I, "i", Color::Rgb(25, 90, 160), Color::White),
    };
    let style = Style::new().fg(front).bg(back);
    let mut title = clean(title).lines().map(|line| Line::styled(line.to_owned(), Modifier::BOLD)).collect::<Vec<_>>();
    let text = clean(text).lines().map(|line| Line::from(line.to_owned())).collect::<Vec<_>>();
    let wrapped = |gutter: usize, title: &[Line<'static>]| {
        title.iter().chain(&text).flat_map(|line| wrap(line, width.saturating_sub(gutter + 1).max(1), &[])).collect::<Vec<_>>()
    };
    // The big sign takes 11 columns and 5 rows. It earns them only in a pane wide
    // enough that the text beside it still reads in whole lines, and short enough
    // to sit within the sign. Otherwise the text wraps again and again beside a
    // sign it has outgrown, splitting long words such as paths, and the small
    // sign gives the words the whole width instead.
    let big = most >= sign.len() && width >= 60 && wrapped(11, &title).len() <= sign.len();
    let gutter = if big { 11 } else { 1 };
    if !big {
        let small = Span::styled(format!("{small} "), Modifier::BOLD);
        if title.is_empty() {
            title.push(Line::from(small));
        } else {
            title[0].spans.insert(0, small);
        }
    }
    let rows = limited(wrapped(gutter, &title), most, width.saturating_sub(gutter));
    let sign: &[&str] = if big { &sign } else { &[] };
    // A few lines are in the middle of the sign.
    let above = sign.len().saturating_sub(rows.len()) / 2;
    (0..sign.len().max(above + rows.len())).map(|at| {
        let sign = sign.get(at).map_or(String::new(), |row| format!("  {row}"));
        let mut line = Line::from(format!("{sign:gutter$}"));
        line.spans.extend(at.checked_sub(above).and_then(|at| rows.get(at)).into_iter().flat_map(|row| row.clone().patch_style(row.style).spans));
        line.spans.push(Span::raw(" ".repeat(width.saturating_sub(line.width()))));
        // Also over the dim line that says what was left out.
        for span in &mut line.spans {
            span.style = span.style.patch(style);
        }
        cut(line, width)
    }).collect()
}

fn on_back(line: Line<'static>, back: Option<Style>) -> Line<'static> {
    match back {
        Some(back) => line.patch_style(back),
        None => line,
    }
}

/// For the status bar, where what has no style is dim.
pub fn status(line: &view::Line) -> impl Iterator<Item = Span<'static>> {
    let now = SystemTime::now();
    line.0.iter().map(move |part| {
        let drawn = span(part, now);
        if part.style == view::Style::PLAIN { drawn.patch_style(dim()) } else { drawn }
    })
}

fn span(span: &view::Span, now: SystemTime) -> Span<'static> {
    let text = match &span.content {
        // A break would move all rows below it.
        Content::Text(text) => clean(text).replace('\n', " "),
        Content::Spinner => {
            let time = now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
            SPINNER[(time.as_millis() / SPIN.as_millis()) as usize % SPINNER.len()].into()
        }
        Content::Since { at, coarse } => {
            let elapsed = now.duration_since(*at).unwrap_or_default();
            if *coarse { duration::human_coarse(elapsed) } else { duration::human(elapsed) }
        }
    };
    let style = style(span.style);
    Span::styled(text, span.link.as_deref().map_or(style, |page| screen::link(style, page)))
}

fn style(from: view::Style) -> Style {
    let mut style = Style { fg: color(from.color), bg: color(from.back), ..Style::new() };
    for (on, modifier) in [(from.bold, Modifier::BOLD), (from.underlined, Modifier::UNDERLINED), (from.reversed, Modifier::REVERSED)] {
        if on {
            style = style.add_modifier(modifier);
        }
    }
    style
}

pub(crate) fn color(from: view::Color) -> Option<Color> {
    Some(match from {
        view::Color::Default => return None,
        view::Color::Gray => Color::DarkGray,
        view::Color::Red => Color::Red,
        view::Color::Green => Color::Green,
        view::Color::Yellow => Color::Yellow,
        view::Color::Blue => Color::Blue,
        view::Color::Magenta => Color::Magenta,
        view::Color::Cyan => Color::Cyan,
        view::Color::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
    })
}

/// What extensions show near the prompt, in the order of their names and keys.
#[derive(Default)]
pub struct Panels(BTreeMap<(&'static str, String), Panel>);

impl Panels {
    pub fn set(&mut self, extension: &'static str, key: String, panel: Option<Panel>) {
        match panel {
            Some(panel) => drop(self.0.insert((extension, key), panel)),
            None => drop(self.0.remove(&(extension, key))),
        }
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Those at `place`, in a third of `height` at most: the prompt has to stay in view.
    pub fn lines(&self, place: Place, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let most = (height / 3).max(1);
        let rows = ROWS.min(most);
        for panel in self.0.values().filter(|panel| panel.place == place) {
            out.extend(limited(lines_within(&panel.view, width, rows), rows, width));
        }
        limited(out, most, width)
    }

    /// How soon they look different without being set again.
    pub fn moves(&self) -> Option<Duration> {
        self.0.values().filter_map(|panel| moves(&panel.view)).min()
    }
}

pub fn moves(view: &View) -> Option<Duration> {
    view.moving().filter_map(turns).min()
}

/// How soon this looks different by itself.
pub fn turns(content: &Content) -> Option<Duration> {
    match content {
        Content::Text(_) => None,
        Content::Spinner => Some(SPIN),
        Content::Since { at, coarse } => Some(ages(SystemTime::now().duration_since(*at).unwrap_or_default(), *coarse)),
    }
}

/// How soon an age that is now `elapsed` is written differently.
fn ages(elapsed: Duration, coarse: bool) -> Duration {
    const MINUTE: Duration = Duration::from_secs(60);
    if coarse && elapsed >= MINUTE {
        return MINUTE - Duration::new(elapsed.as_secs() % 60, elapsed.subsec_nanos());
    }
    Duration::from_secs(1)
}

/// The first of `lines`, at most `most` with the one that says how many are left out.
pub fn limited(mut lines: Vec<Line<'static>>, most: usize, width: usize) -> Vec<Line<'static>> {
    if lines.len() > most {
        let more = lines.len() - (most - 1);
        lines.truncate(most - 1);
        lines.push(cut(Line::styled(format!("… {more} more lines"), dim()), width));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::to_string).collect()
    }

    fn panel(place: Place, view: impl Into<View>) -> Option<Panel> {
        Some(Panel { place, view: view.into() })
    }

    #[test]
    fn drawings_are_cut_and_text_wraps() {
        let drawing = View::drawing(vec!["┌──────┐".into(), "└──────┘".into()]);
        assert_eq!(text(&lines(&drawing.and("one two"), 5)), ["┌───…", "└───…", "one", "two"]);
    }

    #[test]
    fn nothing_in_a_view_reaches_the_terminal_raw() {
        let view = View::drawing(vec!["a\x1b[2Jb\nc".into()]).and(View::code("sh", "ls\x1b[H")).and(View::markdown("x\x1b[1Ay"));
        assert_eq!(text(&lines(&view, 20)), ["ab c", "ls", "xy"]);
    }

    #[test]
    fn a_coarse_age_waits_for_the_next_minute() {
        let secs = Duration::from_secs_f64;
        assert_eq!([0.0, 59.5, 60.0, 90.5, 3_719.0].map(|elapsed| ages(secs(elapsed), true)), [1.0, 1.0, 60.0, 29.5, 1.0].map(secs));
        assert_eq!(ages(secs(90.5), false), secs(1.0));
    }

    #[test]
    fn plain_text_in_the_status_bar_is_dim() {
        let line = view::Line(vec!["PR ".into(), view::Span::new("ok", view::Style::GOOD)]);
        let colors: Vec<_> = status(&line).map(|span| span.style.fg).collect();
        assert_eq!(colors, [dim().fg, Some(Color::Green)]);
    }

    fn recap() -> View {
        View::card(Some(view::Line::styled("RECAP", view::Style::STRONG)), view::Color::Rgb(10, 20, 30), vec![
            view::Field::new("Goal", "one two three four"),
            view::Field::new("Now", "short"),
        ])
    }

    #[test]
    fn fields_hang_under_the_value_and_carry_their_background() {
        let shown = lines(&recap(), 20);
        assert_eq!(text(&shown), ["RECAP", "Goal one two three", "     four", "Now  short"]);
        assert!(shown.iter().all(|line| line.style.bg == Some(Color::Rgb(10, 20, 30))));
    }

    #[test]
    fn fields_stack_the_label_above_the_value_in_a_narrow_pane() {
        assert_eq!(text(&lines(&recap(), 11)), ["RECAP", "Goal", "  one two", "  three", "  four", "Now", "  short"]);
    }

    #[test]
    fn a_panel_cuts_fields_whole_and_says_how_many_lines_went() {
        let rows = (0..12).map(|at| view::Field::new("k", format!("v{at}"))).collect();
        let view = View::card(Some("RECAP".into()), view::Color::Default, rows);
        assert_eq!(lines(&view, 20).len(), 13);
        let mut panels = Panels::default();
        panels.set("recap", "a".into(), panel(Place::Above, view));
        let shown = panels.lines(Place::Above, 20, 30);
        assert_eq!(shown.len(), 10);
        assert_eq!(text(&shown)[0], "RECAP");
        assert_eq!(text(&shown)[1], "k v0");
        assert_eq!(text(&shown)[8], "k v7");
        assert_eq!(text(&shown)[9], "… 4 more lines");
    }

    #[test]
    fn a_banner_fills_the_width_and_keeps_its_title() {
        let view = View(vec![Block::Banner { mood: Mood::Bad, title: "CI failed".into(), text: "lint\ntest".into() }]);
        let shown = lines_within(&view, 80, 10);
        assert_eq!(shown.len(), 5);
        assert!(shown.iter().all(|line| line.width() == 80 && line.spans.iter().all(|span| span.style.bg.is_some())));
        let shown = text(&shown);
        assert_eq!([shown[0].trim(), shown[1].trim(), shown[4].trim()], ["██", "██     CI failed", "██"]);
        // Without room for the sign.
        for (width, most) in [(20, 10), (40, 3)] {
            let shown = text(&lines_within(&view, width, most));
            assert_eq!((shown.len(), shown[0].trim()), (3, "! CI failed"));
        }
    }

    #[test]
    fn a_banner_in_a_narrow_pane_keeps_its_words_whole() {
        let view = View(vec![Block::Banner { mood: Mood::Accent, title: "Install finished".into(), text: "installed /Users/enricodonnici/.cargo/bin/odla mtime 1798670703 marker 1798670580".into() }]);
        let shown = text(&lines_within(&view, 46, 10));
        assert_eq!(shown[0].trim(), "i Install finished");
        assert!(shown.iter().any(|line| line.contains("/Users/enricodonnici/.cargo/bin/odla")));
        assert!(shown.iter().all(|line| !line.contains("██")));
    }

    #[test]
    fn panels_are_replaced_by_key_and_leave_room() {
        let mut panels = Panels::default();
        panels.set("ci", "b".into(), panel(Place::Above, "old"));
        panels.set("ci", "b".into(), panel(Place::Above, "new"));
        panels.set("ci", "a".into(), panel(Place::Above, "first"));
        panels.set("recap", "a".into(), panel(Place::Below, "1\n2\n3\n4\n5"));
        assert_eq!(text(&panels.lines(Place::Above, 20, 30)), ["first", "new"]);
        assert_eq!(text(&panels.lines(Place::Below, 20, 9)), ["1", "2", "… 3 more lines"]);
        panels.set("ci", "a".into(), None);
        assert_eq!(text(&panels.lines(Place::Above, 20, 30)), ["new"]);
    }

    #[test]
    fn a_coarse_since_shows_seconds_only_under_a_minute() {
        let at = |seconds| SystemTime::now() - Duration::from_secs(seconds);
        let coarse = View::from(view::Line(vec![view::Span::since_coarse(at(65), view::Style::DIM)]));
        assert_eq!(text(&lines(&coarse, 20)), ["1m"]);
        let coarse = View::from(view::Line(vec![view::Span::since_coarse(at(45), view::Style::DIM)]));
        assert_eq!(text(&lines(&coarse, 20)), ["45s"]);
        let precise = View::from(view::Line(vec![view::Span::since(at(65), view::Style::DIM)]));
        assert_eq!(text(&lines(&precise, 20)), ["1m 05s"]);
    }

    #[test]
    fn only_what_moves_wakes_an_idle_session() {
        let mut panels = Panels::default();
        panels.set("a", String::new(), panel(Place::Above, "still"));
        assert_eq!(panels.moves(), None);
        let since = view::Span::since(SystemTime::now(), view::Style::DIM);
        panels.set("b", String::new(), panel(Place::Above, view::Line(vec![since])));
        assert_eq!(panels.moves(), Some(Duration::from_secs(1)));
        panels.set("c", String::new(), panel(Place::Above, view::Line(vec![view::Span::spinner(view::Style::WARN)])));
        assert_eq!(panels.moves(), Some(SPIN));
        assert_eq!([5, 65, 3720].map(|seconds| duration::human(Duration::from_secs(seconds))), ["5s", "1m 05s", "1h 02m"]);
    }
}
