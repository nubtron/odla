//! Drawing inline: finished lines go to the terminal's own scrollback, and
//! only a few live rows below them are redrawn.
//!
//! ratatui's inline viewport has a fixed height and clears the screen when the
//! terminal gets narrower, so this does the placement itself.

use std::io::{self, Write};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

pub struct Screen<W: Write> {
    out: W,
    /// The width of each live row as printed. The cursor rests at the start of
    /// the last one.
    live: Vec<usize>,
    clear: bool,
}

impl<W: Write> Screen<W> {
    pub fn new(out: W) -> Self {
        Self { out, live: Vec::new(), clear: false }
    }

    /// Empty the terminal and its scrollback on the next draw. That also takes
    /// what was there before odle: a terminal cannot clear only a part.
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

        // Begin a synchronized update, so nothing half-drawn shows.
        let mut frame = String::from("\x1b[?2026h\r");
        if std::mem::take(&mut self.clear) {
            // The scrollback last: tmux saves the cleared rows to it.
            frame.push_str("\x1b[2J\x1b[H\x1b[3J");
        }
        // The terminal has rewrapped rows that no longer fit, so what was one
        // row may now be more.
        let above = self.live.split_last().map_or(0, |(_, rest)| {
            rest.iter().map(|used| used.div_ceil(width).max(1)).sum::<usize>()
        });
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
            }
        }
        if rows == 0 {
            frame.push_str("\x1b[J");
        }
        frame.push_str("\r\x1b[?2026l");
        self.live = live.iter().map(Line::width).collect();
        self.out.write_all(frame.as_bytes())?;
        self.out.flush()
    }
}

fn print(out: &mut String, line: &Line) {
    for span in &line.spans {
        let codes = codes(line.style.patch(span.style));
        if codes.is_empty() {
            out.push_str(&span.content);
        } else {
            out.push_str(&format!("\x1b[{codes}m{}\x1b[0m", span.content));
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
}
