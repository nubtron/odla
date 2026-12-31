//! Drawing inline: finished lines go to the terminal's own scrollback, and
//! only a few live rows below them are redrawn.
//!
//! ratatui's inline viewport has a fixed height and clears the screen when the
//! terminal gets narrower, so this does the placement itself.

use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use std::io::{self, Write};
use std::sync::Mutex;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

pub struct Screen<W: Write> {
    out: W,
    /// The width of each live row as printed. The cursor rests at the start of
    /// the last one.
    live: Vec<usize>,
    clear: bool,
    title: Option<String>,
    /// Terminal row (0-based) of the cursor after the last draw: the start of
    /// its last live row. `None` until one is known, see `resume_row`.
    row: Option<usize>,
    /// Height of the last draw, so a resize can say the row is unknown again.
    height: Option<u16>,
    /// Whether mouse capture is on.
    captured: bool,
}

/// The pages of all links so far.
static PAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Make what has this style a link. A style has no place for a page, but it is what
/// stays with a text that is cut or wrapped. So the number of the page goes where the
/// color of an underline would, which is not used otherwise.
pub fn link(style: Style, page: &str) -> Style {
    let safe = ["https://", "http://"].iter().any(|start| page.starts_with(start)) && page.bytes().all(|byte| byte.is_ascii_graphic());
    if !safe {
        return style;
    }
    let mut pages = PAGES.lock().unwrap();
    let at = pages.iter().position(|known| known == page).unwrap_or_else(|| {
        pages.push(page.to_owned());
        pages.len() - 1
    });
    style.underline_color(Color::from_u32(at as u32))
}

fn page(style: Style) -> Option<String> {
    let Some(Color::Rgb(high, middle, low)) = style.underline_color else { return None };
    PAGES.lock().unwrap().get(u32::from_be_bytes([0, high, middle, low]) as usize).cloned()
}

impl<W: Write> Screen<W> {
    pub fn new(out: W) -> Self {
        Self { out, live: Vec::new(), clear: false, title: None, row: None, height: None, captured: false }
    }

    /// The live rows, for [`Self::resume`].
    pub fn live(&self) -> &[usize] {
        &self.live
    }

    /// Go on where another process stopped.
    pub fn resume(&mut self, live: Vec<usize>) {
        self.live = live;
    }

    /// The cursor rests on this row where this process starts, asked before
    /// the thread that reads inputs starts: every draw after that moves it
    /// by rows it can count, so mouse input can be told from the top of the live
    /// rows. A draw that fills the screen says it again, at its last row.
    pub fn resume_row(&mut self, row: usize) {
        self.row = Some(row);
    }

    /// Where the cursor rests after the last draw, if that is known.
    pub fn cursor_row(&self) -> Option<usize> {
        self.row
    }

    /// Capture the mouse, or let the terminal have it back for selecting text
    /// and following links. Only a dialog asks for it, and only while it is open.
    pub fn mouse(&mut self, on: bool) -> io::Result<()> {
        if self.captured == on {
            return Ok(());
        }
        if on {
            execute!(self.out, EnableMouseCapture)?;
        } else {
            execute!(self.out, DisableMouseCapture)?;
        }
        self.captured = on;
        Ok(())
    }

    /// Set the title of the window. `None` puts back the one from before: the terminal
    /// keeps that, as it cannot be asked for it in all of them.
    pub fn title(&mut self, title: Option<&str>) -> io::Result<()> {
        if self.title.as_deref() == title {
            return Ok(());
        }
        match (&self.title, title) {
            (None, Some(new)) => write!(self.out, "\x1b[22;2t\x1b]2;{new}\x1b\\")?,
            (_, Some(new)) => write!(self.out, "\x1b]2;{new}\x1b\\")?,
            (_, None) => write!(self.out, "\x1b[23;2t")?,
        }
        self.title = title.map(str::to_owned);
        self.out.flush()
    }

    /// Empty the terminal and its scrollback on the next draw. That also takes
    /// what was there before odla: a terminal cannot clear only a part.
    pub fn clear(&mut self) {
        self.live.clear();
        self.clear = true;
    }

    /// Print `done` for good and replace the live rows. Lines must already fit
    /// in `width`.
    pub fn draw(&mut self, (width, height): (u16, u16), done: &[Line], live: &[Line]) -> io::Result<()> {
        let width = usize::from(width.max(1));
        // The top row stays free, so the live rows never scroll away.
        let room = usize::from(height).saturating_sub(1).max(1);
        let live = &live[live.len().saturating_sub(room)..];
        let bottom = usize::from(height.max(1)) - 1;
        let mut row = self.row;
        if self.height.is_some_and(|seen| seen != height) {
            row = None;
        }
        self.height = Some(height);
        let mut down = 0usize;

        // Begin a synchronized update, so nothing half-drawn shows.
        let mut frame = String::from("\x1b[?2026h\r");
        let cleared = std::mem::take(&mut self.clear);
        if cleared {
            row = Some(0);
            // The scrollback last: tmux saves the cleared rows to it.
            frame.push_str("\x1b[2J\x1b[H\x1b[3J");
        }
        // The terminal has rewrapped rows that no longer fit, so what was one
        // row may now be more.
        let above = self.live.split_last().map_or(0, |(_, rest)| {
            rest.iter().map(|used| used.div_ceil(width).max(1)).sum::<usize>()
        });
        if !cleared {
            row = row.map(|rest| rest.saturating_sub(above));
        }
        if above > 0 {
            frame.push_str(&format!("\x1b[{above}A"));
        }
        // Rows are cleared one at a time: clearing from the top left corner
        // makes tmux save the old rows to its scrollback.
        let rows = done.len() + live.len();
        for (at, line) in done.iter().chain(live).enumerate() {
            frame.push_str("\x1b[2K");
            if at + 1 == rows {
                frame.push_str("\x1b[J");
            }
            print(&mut frame, line);
            if at + 1 < rows || live.is_empty() {
                frame.push_str("\r\n");
                // A line wider than the terminal wraps onto more rows.
                down += line.width().div_ceil(width).max(1);
            }
        }
        if rows == 0 {
            frame.push_str("\x1b[J");
        }
        frame.push_str("\r\x1b[?2026l");
        self.row = match row {
            Some(rest) => Some((rest + down).min(bottom)),
            // Filling the screen pins the cursor to its last row, known or not.
            None if down >= bottom => Some(bottom),
            other => other,
        };
        self.live = live.iter().map(Line::width).collect();
        self.out.write_all(frame.as_bytes())?;
        self.out.flush()
    }
}

impl<W: Write> Drop for Screen<W> {
    fn drop(&mut self) {
        let _ = self.title(None);
    }
}

fn print(out: &mut String, line: &Line) {
    // The background of a line goes on to the edge, without spaces that would be copied
    // with it. First, as after a full row this would clear its last character.
    if line.style.bg.is_some() {
        out.push_str(&format!("\x1b[{}m\x1b[K\x1b[0m", codes(Style { bg: line.style.bg, ..Style::new() })));
    }
    for span in &line.spans {
        let style = line.style.patch(span.style);
        let page = page(style);
        if let Some(page) = &page {
            out.push_str(&format!("\x1b]8;;{page}\x1b\\"));
        }
        let codes = codes(style);
        if codes.is_empty() {
            out.push_str(&span.content);
        } else {
            out.push_str(&format!("\x1b[{codes}m{}\x1b[0m", span.content));
        }
        if page.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
    }
}

/// The terminal's own 16 colors, so its theme applies, and exact ones for the
/// status bar.
fn codes(style: Style) -> String {
    let mut codes = Vec::new();
    for (modifier, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if style.add_modifier.contains(modifier) {
            codes.push(code.to_owned());
        }
    }
    codes.extend(match style.fg {
        Some(Color::Red) => Some("31"),
        Some(Color::Green) => Some("32"),
        Some(Color::Yellow) => Some("33"),
        Some(Color::Blue) => Some("34"),
        Some(Color::Magenta) => Some("35"),
        Some(Color::Cyan) => Some("36"),
        Some(Color::DarkGray) => Some("90"),
        _ => None,
    }.map(str::to_owned));
    codes.extend(match style.bg {
        Some(Color::Red) => Some("41"),
        Some(Color::Green) => Some("42"),
        Some(Color::Yellow) => Some("43"),
        Some(Color::Blue) => Some("44"),
        Some(Color::Magenta) => Some("45"),
        Some(Color::Cyan) => Some("46"),
        Some(Color::DarkGray) => Some("100"),
        _ => None,
    }.map(str::to_owned));
    for (color, code) in [(style.fg, 38), (style.bg, 48)] {
        if let Some(Color::Rgb(red, green, blue)) = color {
            codes.push(format!("{code};2;{red};{green};{blue}"));
        }
    }
    codes.join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_over_rows_the_terminal_rewrapped() {
        let mut screen = Screen::new(Vec::new());
        let live = [Line::from("x".repeat(10)), Line::from(""), Line::from("end")];
        screen.draw((10, 20), &[], &live).unwrap();
        screen.out.clear();
        // 10 columns in 4 take 3 rows, and the empty row still takes one.
        screen.draw((4, 20), &[], &[]).unwrap();
        assert!(String::from_utf8_lossy(&screen.out).contains("\r\x1b[4A\x1b[J"));
    }

    #[test]
    fn links_stay_with_their_text() {
        let printed = |line: &Line| {
            let mut out = String::new();
            print(&mut out, line);
            out
        };
        let line = Line::from(vec!["see ".into(), ratatui::text::Span::styled("PR 1", link(Style::new(), "https://a.test/1"))]);
        assert_eq!(printed(&line), "see \x1b]8;;https://a.test/1\x1b\\PR 1\x1b]8;;\x1b\\");
        assert_eq!(printed(&super::super::text::truncate(&line, 6)), "see \x1b]8;;https://a.test/1\x1b\\PR\x1b]8;;\x1b\\");
        assert_ne!(link(Style::new(), "https://a.test/2"), link(Style::new(), "https://a.test/1"));
        for page in ["file:///etc/passwd", "https://a\x1b\\b", "https://a b"] {
            assert_eq!(link(Style::new(), page), Style::new());
        }
    }

    #[test]
    fn a_background_reaches_the_edge() {
        let mut out = String::new();
        print(&mut out, &Line::from("a").style(Style::new().bg(Color::Red)));
        assert_eq!(out, "\x1b[41m\x1b[K\x1b[0m\x1b[41ma\x1b[0m");
    }

    #[test]
    fn the_title_from_before_comes_back() {
        let mut out = Vec::new();
        let mut screen = Screen::new(&mut out);
        for title in ["a", "a", "b"] {
            screen.title(Some(title)).unwrap();
        }
        drop(screen);
        assert_eq!(String::from_utf8(out).unwrap(), "\x1b[22;2t\x1b]2;a\x1b\\\x1b]2;b\x1b\\\x1b[23;2t");
    }

    #[test]
    fn clears_once() {
        let mut screen = Screen::new(Vec::new());
        screen.draw((10, 20), &[], &[Line::from("a"), Line::from("b")]).unwrap();
        screen.clear();
        screen.draw((10, 20), &[], &[]).unwrap();
        screen.draw((10, 20), &[], &[]).unwrap();
        let out = String::from_utf8_lossy(&screen.out);
        assert_eq!(out.matches("\x1b[3J").count(), 1);
        // The cursor is at the top already.
        assert!(!out.contains("\x1b[1A"));
    }

    #[test]
    fn keeps_the_end_when_the_terminal_is_short() {
        let mut screen = Screen::new(Vec::new());
        let live: Vec<Line> = (0..9).map(|n| Line::from(n.to_string())).collect();
        screen.draw((10, 3), &[], &live).unwrap();
        assert!(String::from_utf8_lossy(&screen.out).contains("\x1b[2K7\r\n\x1b[2K\x1b[J8\r"));
    }

    #[test]
    fn the_cursor_row_is_tracked_over_draws() {
        let mut screen = Screen::new(Vec::new());
        screen.resume_row(10);
        let live = [Line::from("a"), Line::from("b"), Line::from("c")];
        screen.draw((10, 20), &[], &live).unwrap();
        // Down over the rows above the last one.
        assert_eq!(screen.cursor_row(), Some(12));
        // Redrawing moves up over them, then down the same again.
        screen.draw((10, 20), &[], &live).unwrap();
        assert_eq!(screen.cursor_row(), Some(12));
        // One row: up over both rows above it, and no way down.
        screen.draw((10, 20), &[], &live[..1]).unwrap();
        assert_eq!(screen.cursor_row(), Some(10));
        // A screenful pins it to the last row, and a new height loses it.
        let mut screen = Screen::new(Vec::new());
        screen.resume_row(5);
        let full: Vec<Line> = (0..19).map(|n| Line::from(n.to_string())).collect();
        screen.draw((10, 20), &[], &full).unwrap();
        assert_eq!(screen.cursor_row(), Some(19));
        screen.draw((10, 10), &[], &live[..1]).unwrap();
        assert_eq!(screen.cursor_row(), None);
        // More rows printed than the screen has pins it, known or not.
        let mut screen = Screen::new(Vec::new());
        let done: Vec<Line> = (0..10).map(|n| Line::from(n.to_string())).collect();
        screen.draw((10, 20), &done, &full).unwrap();
        assert_eq!(screen.cursor_row(), Some(19));
        // Clearing starts at the top.
        let mut screen = Screen::new(Vec::new());
        screen.resume_row(10);
        screen.clear();
        screen.draw((10, 20), &[], &live).unwrap();
        assert_eq!(screen.cursor_row(), Some(2));
    }
}
