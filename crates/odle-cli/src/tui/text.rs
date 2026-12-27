//! Plain-text helpers: cleaning, wrapping and turning a buffer into lines.

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Text safe to print: no escape sequences or control characters, tabs as
/// spaces. Tool output and model text must pass through here.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('\x40'..='\x7e').contains(&c)) {},
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // Such as a character set choice: ESC ( B.
                Some(' '..='/') => while chars.next().is_some_and(|c| (' '..='/').contains(&c)) {},
                _ => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Break `line` into rows of at most `width` columns, at spaces when it can.
/// Rows after the first start with `hang`.
pub fn wrap(line: &Line, width: usize, hang: &[Span<'static>]) -> Vec<Line<'static>> {
    let width = width.max(1);
    let hang_width: usize = hang.iter().map(Span::width).sum();
    let (hang, hang_width) = if hang_width * 2 > width { (&[][..], 0) } else { (hang, hang_width) };
    let cells: Vec<(&str, Style, usize)> = line
        .spans
        .iter()
        .flat_map(|span| {
            let style = line.style.patch(span.style);
            span.content.graphemes(true).map(move |g| (g, style, g.width()))
        })
        .collect();
    let mut rows = Vec::new();
    let mut start = 0;
    loop {
        let first = rows.is_empty();
        let room = if first { width } else { width - hang_width };
        let mut used = 0;
        let mut end = start;
        while end < cells.len() && used + cells[end].2 <= room {
            used += cells[end].2;
            end += 1;
        }
        let mut next = end;
        if end < cells.len() {
            if cells[end].0 == " " {
                next = end + 1;
            } else if let Some(space) = (start + 1..end).rev().find(|at| cells[*at].0 == " ")
                // Breaking inside the indentation would leave an empty row.
                && cells[start..space].iter().any(|cell| cell.0 != " ")
            {
                end = space;
                next = space + 1;
            } else if end == start {
                // One character wider than the row.
                end += 1;
                next = end;
            }
        }
        let mut spans = if first { Vec::new() } else { hang.to_vec() };
        for (text, style, _) in &cells[start..end] {
            push(&mut spans, text, *style);
        }
        rows.push(Line::from(spans));
        start = next;
        if start >= cells.len() {
            return rows;
        }
    }
}

/// The start of `line`, at most `width` columns.
pub fn truncate(line: &Line, width: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0;
    for span in &line.spans {
        for text in span.content.graphemes(true) {
            used += text.width();
            if used > width {
                return Line::from(spans);
            }
            push(&mut spans, text, line.style.patch(span.style));
        }
    }
    Line::from(spans)
}

/// Add `text` to the last span when the style is the same.
pub fn push(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    match spans.last_mut() {
        Some(last) if last.style == style => last.content.to_mut().push_str(text),
        _ => spans.push(Span::styled(text.to_owned(), style)),
    }
}

/// The rows of `buffer` without trailing blanks, or blank rows at the end.
pub fn buffer_lines(buffer: &Buffer) -> Vec<Line<'static>> {
    let blank = |cell: &ratatui::buffer::Cell| cell.symbol() == " " && cell.style() == ratatui::buffer::Cell::EMPTY.style();
    let mut lines = Vec::new();
    for row in buffer.content.chunks(buffer.area.width.max(1) as usize) {
        let end = row.iter().rposition(|cell| !blank(cell)).map_or(0, |at| at + 1);
        let mut spans = Vec::new();
        let mut at = 0;
        while at < end {
            let symbol = row[at].symbol();
            // What has no color of its own takes that of the line.
            let style = row[at].style();
            let set = |color: Option<Color>| color.filter(|color| *color != Color::Reset);
            push(&mut spans, symbol, Style { fg: set(style.fg), bg: set(style.bg), ..style });
            at += symbol.width().max(1);
        }
        lines.push(Line::from(spans));
    }
    while lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, width: usize, hang: &str) -> Vec<String> {
        wrap(&Line::from(text.to_owned()), width, &[Span::raw(hang.to_owned())]).iter().map(Line::to_string).collect()
    }

    #[test]
    fn wraps_at_spaces_and_inside_long_words() {
        assert_eq!(rows("one two three", 8, ""), ["one two", "three"]);
        assert_eq!(rows("abcdefgh", 3, ""), ["abc", "def", "gh"]);
        assert_eq!(rows("- one two", 6, "  "), ["- one", "  two"]);
        assert_eq!(rows("    abcdef", 6, ""), ["    ab", "cdef"]);
        assert_eq!(rows("", 5, ""), [""]);
    }

    #[test]
    fn truncates_by_column() {
        assert_eq!(truncate(&Line::from("ab 日本"), 6).to_string(), "ab 日");
    }

    #[test]
    fn counts_wide_characters() {
        assert_eq!(rows("日本語", 4, ""), ["日本", "語"]);
        assert_eq!(rows("日", 1, ""), ["日"]);
    }

    #[test]
    fn removes_escape_sequences() {
        assert_eq!(clean("\x1b[31mred\x1b[0m\tx\r\ny\x07"), "red    x\ny");
        assert_eq!(clean("\x1b]0;title\x07a\x1b]8;;u\x1b\\b\x1b(Bc"), "abc");
        assert_eq!(clean("10%\r20%"), "10%\n20%");
    }
}
