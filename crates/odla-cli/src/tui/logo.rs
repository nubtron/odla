//! Spines: the Odles ("the needles" in Ladin) above the name of the agent.

use ratatui::style::Color;
use ratatui::text::{Line, Span};

const SNOW: Color = Color::Rgb(255, 241, 217);
const PROMPT: &str = "╶──────────────────╴❯";

pub fn lines(width: usize) -> Vec<Line<'static>> {
    if width < PROMPT.chars().count() {
        return vec![Line::styled(&"odla"[..width.min(4)], SNOW)];
    }
    vec![
        ridge("          ╱╲"),
        ridge("       ╱╲╱  ╲╱╲"),
        ridge("  ╱╲╱╲╱   ╷  ╷ ╲╱╲"),
        Line::styled("╭───╮ ╭───┤  │ ╭───╮", SNOW),
        Line::styled("│   │ │   │  │ │   │", SNOW),
        Line::styled("╰───╯ ╰───╯  ╰ ╰───┘", SNOW),
        Line::styled(PROMPT, Color::Rgb(120, 207, 213)),
    ]
}

fn ridge(row: &'static str) -> Line<'static> {
    row.chars().map(|c| match c {
        '╱' => Span::styled("╱", Color::Rgb(255, 202, 121)),
        '╲' => Span::styled("╲", Color::Rgb(255, 133, 94)),
        '╷' => Span::styled("╷", SNOW),
        _ => Span::raw(" "),
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_width() {
        for width in 0..60 {
            assert!(lines(width).iter().all(|line| line.width() <= width), "at {width}");
        }
        assert_eq!(lines(21).len(), 7);
        assert_eq!(lines(20)[0].to_string(), "odla");
    }
}
