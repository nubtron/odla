//! Draws what extensions show. They say what, and this how: in the width there is,
//! with nothing in it that could upset the terminal.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use odle_core::view::{self, Block, Content, Panel, Place, View};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::code::Code;
use super::text::{clean, wrap};
use super::{SPIN, SPINNER, cut, dim, markdown, screen};

/// The most rows of one panel.
const ROWS: usize = 10;

pub fn lines(view: &View, width: usize) -> Vec<Line<'static>> {
    let fit = |(line, wraps)| if wraps { wrap(&line, width, &[]) } else { vec![cut(line, width)] };
    parts(view, width).into_iter().flat_map(fit).collect()
}

/// The lines as they are, each with whether it wraps or is cut off where it does not fit.
pub fn parts(view: &View, width: usize) -> Vec<(Line<'static>, bool)> {
    let now = SystemTime::now();
    let mut out = Vec::new();
    for block in &view.0 {
        match block {
            Block::Lines { lines, wraps } => {
                out.extend(lines.iter().map(|line| (Line::from_iter(line.0.iter().map(|part| span(part, now))), *wraps)));
            }
            Block::Code { language, text } => {
                let mut colors = Code::new(language);
                for line in clean(text).lines() {
                    let spans = colors.as_mut().map_or_else(|| vec![Span::raw(line.to_owned())], |colors| colors.line(line));
                    out.push((Line::from(spans), true));
                }
            }
            Block::Markdown(text) => out.extend(markdown::render(&clean(text), width).into_iter().map(|line| (line, false))),
        }
    }
    out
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
        Content::Since(start) => lasted(now.duration_since(*start).unwrap_or_default()),
    };
    let style = style(span.style);
    Span::styled(text, span.link.as_deref().map_or(style, |page| screen::link(style, page)))
}

fn lasted(time: Duration) -> String {
    match time.as_secs() {
        seconds @ ..60 => format!("{seconds}s"),
        seconds @ ..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        seconds => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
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

fn color(from: view::Color) -> Option<Color> {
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
        for panel in self.0.values().filter(|panel| panel.place == place) {
            out.extend(limited(lines(&panel.view, width), ROWS, width));
        }
        limited(out, (height / 3).max(1), width)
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
        Content::Since(_) => Some(Duration::from_secs(1)),
    }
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
    fn plain_text_in_the_status_bar_is_dim() {
        let line = view::Line(vec!["PR ".into(), view::Span::new("ok", view::Style::GOOD)]);
        let colors: Vec<_> = status(&line).map(|span| span.style.fg).collect();
        assert_eq!(colors, [dim().fg, Some(Color::Green)]);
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
    fn only_what_moves_wakes_an_idle_session() {
        let mut panels = Panels::default();
        panels.set("a", String::new(), panel(Place::Above, "still"));
        assert_eq!(panels.moves(), None);
        let since = view::Span::since(SystemTime::now(), view::Style::DIM);
        panels.set("b", String::new(), panel(Place::Above, view::Line(vec![since])));
        assert_eq!(panels.moves(), Some(Duration::from_secs(1)));
        panels.set("c", String::new(), panel(Place::Above, view::Line(vec![view::Span::spinner(view::Style::WARN)])));
        assert_eq!(panels.moves(), Some(SPIN));
        assert_eq!([5, 65, 3720].map(|seconds| lasted(Duration::from_secs(seconds))), ["5s", "1m 05s", "1h 02m"]);
    }
}
