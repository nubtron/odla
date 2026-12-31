//! Markdown as styled, wrapped terminal lines.

use pulldown_cmark::{HeadingLevel, Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::code::Code;
use super::look::{BLUE, CORAL};
use super::screen;
use super::text::wrap;

/// Columns narrower than this are not worth lining up.
const MIN_COLUMN: usize = 4;
/// Columns this wide are readable, even when they break a long path or fill many lines.
const GOOD_COLUMN: usize = 16;
/// A cell of this many lines in a narrower column is a strip of a word or two a line.
const TALL_CELL: usize = 7;

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// Where the last top-level block of `text` starts. More text can still
/// change that block, but not the ones before it.
///
/// A last line without a letter yet does not start one: a lone `|` or `2` looks
/// like a paragraph, but may become the next row of a table or item of a list.
pub fn last_block(text: &str) -> usize {
    let mut depth = 0;
    let (mut before, mut last) = (0, 0);
    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match event {
            Event::Start(_) => {
                if depth == 0 {
                    (before, last) = (last, range.start);
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ if depth == 0 => (before, last) = (last, range.start),
            _ => {}
        }
    }
    let open = &text[last..];
    if open.contains(|c: char| c == '\n' || c.is_alphabetic()) { last } else { before }
}

/// The source of each part of `text` that one may want to answer, and whether it
/// is an item of a list: the top-level blocks, but the items of a list apart.
pub fn blocks(text: &str) -> Vec<(&str, bool)> {
    let mut depth = 0;
    let mut list = false;
    let mut blocks = Vec::new();
    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    list = matches!(tag, Tag::List(_));
                }
                if depth == usize::from(list) {
                    blocks.push((text[range].trim_end(), list));
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    blocks
}

pub fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    render_beside(text, width, false)
}

/// With a `gutter`, everything stands two columns in, but the bullets of a list
/// stand in those two, so that its text lines up with the rest.
pub fn render_beside(text: &str, width: usize, gutter: bool) -> Vec<Line<'static>> {
    let mut out = Renderer { width, gutter, ..Renderer::default() };
    for event in Parser::new_ext(text, options()) {
        out.event(event);
    }
    out.flush();
    out.lines
}

/// Lines rendered for a text that only grows, such as a streaming reply.
///
/// The finished blocks before the open last one (see [`last_block`]) are
/// rendered once at a given width and kept; only the open block is rendered
/// again, so drawing a long text again after each new part does not cost a
/// whole new rendering of it. Only the last `rows` lines are returned,
/// which is all a screen that tall shows; the kept lines stay whole for a
/// taller one. Clear it when the text is replaced by another.
#[derive(Default)]
pub struct Growing {
    /// Bytes of the text rendered in `lines`.
    upto: usize,
    width: usize,
    pub gutter: bool,
    lines: Vec<Line<'static>>,
}

impl Growing {
    pub fn clear(&mut self) {
        *self = Growing { gutter: self.gutter, ..Growing::default() };
    }

    pub fn render(&mut self, text: &str, width: usize, rows: usize) -> Vec<Line<'static>> {
        let rows = rows.max(1);
        // A link reference definition can be anywhere and changes how links
        // elsewhere render, so a text with one is rendered whole instead.
        if text.lines().any(|line| line.trim_start().starts_with('[') && line.contains("]:")) {
            self.clear();
            let mut lines = render_beside(text, width, self.gutter);
            if lines.len() > rows {
                lines.drain(..lines.len() - rows);
            }
            return lines;
        }
        if width != self.width || self.upto > text.len() {
            self.upto = 0;
            self.width = width;
            self.lines.clear();
        }
        let split = self.upto + last_block(&text[self.upto..]);
        if self.upto < split {
            let done = render_beside(&text[self.upto..split], width, self.gutter);
            extend(&mut self.lines, done);
            self.upto = split;
        }
        let tail = if split < text.len() { render_beside(&text[split..], width, self.gutter) } else { Vec::new() };
        let seam = !tail.is_empty() && self.lines.last().is_some_and(|line| line.width() > 0);
        let keep = rows.saturating_sub(tail.len() + usize::from(seam));
        let from = self.lines.len().saturating_sub(keep);
        let mut lines: Vec<Line<'static>> = self.lines[from..].to_vec();
        if seam && (keep > 0 || rows == tail.len() + 1) {
            lines.push(Line::default());
        }
        lines.extend(tail);
        if lines.len() > rows {
            lines.drain(..lines.len() - rows);
        }
        lines
    }
}

/// Put the next block's lines after `lines`, with the blank line that a
/// whole rendering puts between blocks.
fn extend(lines: &mut Vec<Line<'static>>, more: Vec<Line<'static>>) {
    if more.is_empty() {
        return;
    }
    if lines.last().is_some_and(|line| line.width() > 0) {
        lines.push(Line::default());
    }
    lines.extend(more);
}

#[derive(Default)]
struct Renderer {
    width: usize,
    /// See [`render_beside`].
    gutter: bool,
    lines: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    styles: Vec<Style>,
    /// The next number of each open list, or `None` for bullets.
    lists: Vec<Option<u64>>,
    /// The marker width of each open list item.
    indents: Vec<usize>,
    /// The marker of an item whose first line is not out yet.
    marker: Option<String>,
    quotes: usize,
    code: bool,
    /// Set in a block of a language with colours.
    colors: Option<Code>,
    link: Option<String>,
    table: Vec<Vec<Line<'static>>>,
    alignments: Vec<Alignment>,
}

const BULLET: &str = "• ";
/// For the bullet of a task that is done.
const DONE: &str = "✓ ";

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

impl Renderer {
    fn style(&self) -> Style {
        self.styles.iter().fold(Style::new(), |all, style| all.patch(*style))
    }

    fn text(&mut self, text: &str) {
        let style = self.style();
        self.spans.push(Span::styled(text.to_owned(), style));
    }

    /// Start a block, after an empty line unless it is inside a list. The first
    /// block of a list item goes on the line of its marker; flush before those
    /// that cannot, such as a table.
    fn block(&mut self) {
        if self.marker.is_some() && self.spans.is_empty() {
            return;
        }
        self.flush();
        if self.lists.is_empty() && self.lines.last().is_some_and(|line| line.width() > 0) {
            self.lines.push(Line::default());
        }
    }

    /// What rows in the open quotes and list items start with.
    fn hang(&self) -> Vec<Span<'static>> {
        let bullet = self.quotes == 0 && self.indents.first() == Some(&BULLET.chars().count());
        let lead = if self.gutter && !bullet { "  " } else { "" };
        vec![Span::styled(format!("{lead}{}", "│ ".repeat(self.quotes)), dim()), Span::raw(" ".repeat(self.indents.iter().sum()))]
    }

    fn flush(&mut self) {
        if self.spans.is_empty() && self.marker.is_none() {
            return;
        }
        let hang = self.hang();
        let mut first = hang.clone();
        if let Some(marker) = self.marker.take() {
            let outer = self.indents.iter().rev().skip(1).sum();
            first[1] = Span::raw(" ".repeat(outer));
            let color = if marker == DONE { Color::Green } else { CORAL };
            first.push(Span::styled(marker, Style::new().fg(color)));
        }
        first.append(&mut self.spans);
        self.lines.extend(wrap(&Line::from(first), self.width, &hang));
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) if self.code => {
                for line in text.lines() {
                    match &mut self.colors {
                        Some(colors) => {
                            self.spans.push(Span::raw("  "));
                            self.spans.extend(colors.line(line));
                        }
                        None => self.spans.push(Span::raw(format!("  {line}"))),
                    }
                    self.flush();
                }
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => self.text(&text.replace('\n', " ")),
            Event::Code(code) => {
                let style = self.style().fg(BLUE);
                self.spans.push(Span::styled(code.into_string(), style));
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.flush();
                self.block();
                let lead = if self.gutter { "  " } else { "" };
                self.lines.push(Line::styled(format!("{lead}{}", "─".repeat(self.width.saturating_sub(lead.len()).min(40))), dim()));
            }
            Event::TaskListMarker(done) => {
                let mark = if done { DONE } else { "☐ " };
                match &mut self.marker {
                    Some(marker) if marker == BULLET => *marker = mark.into(),
                    _ => self.text(mark),
                }
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.block(),
            Tag::Heading { level, .. } => {
                self.block();
                self.styles.push(Style::new().fg(Color::Magenta).add_modifier(match level {
                    HeadingLevel::H1 => Modifier::BOLD | Modifier::UNDERLINED,
                    HeadingLevel::H2 => Modifier::BOLD,
                    _ => Modifier::empty(),
                }));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.block();
                self.quotes += 1;
            }
            Tag::CodeBlock(kind) => {
                self.block();
                self.code = true;
                if let CodeBlockKind::Fenced(language) = kind && !language.is_empty() {
                    let name = language.split([' ', ',']).next().unwrap_or_default();
                    self.colors = Code::new(name);
                    self.spans.push(Span::styled(format!("  {language}"), dim()));
                    self.flush();
                }
            }
            Tag::List(first) => {
                self.block();
                self.lists.push(first);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => BULLET.into(),
                };
                self.indents.push(marker.chars().count());
                self.marker = Some(marker);
            }
            Tag::Table(alignments) => {
                self.flush();
                self.block();
                self.alignments = alignments;
            }
            Tag::TableHead | Tag::TableRow => self.table.push(Vec::new()),
            Tag::Emphasis => self.styles.push(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(Style::new().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.styles.push(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.styles.push(screen::link(Style::new().fg(Color::Blue).add_modifier(Modifier::UNDERLINED), &dest_url));
                self.link = Some(dest_url.into_string());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.flush(),
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.flush();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quotes -= 1;
            }
            TagEnd::CodeBlock => {
                self.code = false;
                self.colors = None;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush();
                self.indents.pop();
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.spans);
                if let Some(row) = self.table.last_mut() {
                    row.push(Line::from(cell));
                }
            }
            TagEnd::Table => self.finish_table(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link | TagEnd::Image => {
                self.styles.pop();
                let shown = self.spans.last().map(|span| span.content.to_string());
                if let Some(url) = self.link.take().filter(|url| Some(url) != shown.as_ref()) {
                    self.spans.push(Span::styled(format!(" ({url})"), dim()));
                }
            }
            _ => {}
        }
    }

    fn finish_table(&mut self) {
        let mut table = std::mem::take(&mut self.table);
        for cell in table.iter_mut().take(1).flatten() {
            for span in &mut cell.spans {
                span.style = span.style.add_modifier(Modifier::BOLD);
            }
        }
        let hang = self.hang();
        let columns = table.iter().map(Vec::len).max().unwrap_or(0);
        let natural: Vec<usize> = (0..columns)
            .map(|at| table.iter().filter_map(|row| row.get(at)).map(Line::width).max().unwrap_or(0))
            .collect();
        let taken = hang.iter().map(Span::width).sum::<usize>() + 3 * columns.saturating_sub(1);
        let widths = column_widths(&natural, self.width.saturating_sub(taken)).filter(|widths| !cramped(&table, widths));
        let Some(widths) = widths else {
            return self.records(&table);
        };
        let rule: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
        let mut rule_line = hang.clone();
        rule_line.push(Span::styled(rule.join("─┼─"), dim()));
        // Without rules it would not show where a row of several lines ends.
        let wraps = widths != natural;
        for (number, row) in table.iter().enumerate() {
            let cells: Vec<_> = row.iter().zip(&widths).map(|(cell, width)| wrap(cell, *width, &[])).collect();
            for at in 0..cells.iter().map(Vec::len).max().unwrap_or(0) {
                let mut spans = hang.clone();
                for (column, cell) in cells.iter().enumerate() {
                    if column > 0 {
                        spans.push(Span::styled(" │ ", dim()));
                    }
                    let line = cell.get(at).cloned().unwrap_or_default();
                    let room = widths[column].saturating_sub(line.width());
                    let before = match self.alignments.get(column) {
                        Some(Alignment::Right) => room,
                        Some(Alignment::Center) => room / 2,
                        _ => 0,
                    };
                    spans.push(Span::raw(" ".repeat(before)));
                    spans.extend(line.spans);
                    if column + 1 < cells.len() {
                        spans.push(Span::raw(" ".repeat(room - before)));
                    }
                }
                self.lines.push(Line::from(spans));
            }
            if number == 0 || (wraps && number + 1 < table.len()) {
                self.lines.push(Line::from(rule_line.clone()));
            }
        }
    }

    /// A table too wide for columns: each row as lines of `header: value`.
    fn records(&mut self, table: &[Vec<Line<'static>>]) {
        let Some((header, rows)) = table.split_first() else { return };
        let hang = self.hang();
        let mut below = hang.clone();
        below.push(Span::raw("  "));
        let mut rule = hang.clone();
        let room = self.width.saturating_sub(hang.iter().map(Span::width).sum());
        rule.push(Span::styled("─".repeat(room.min(40)), dim()));
        // One without rows still shows what its columns are.
        let blank = [vec![Line::default(); header.len()]];
        let empty = rows.is_empty();
        for (number, row) in if empty { &blank } else { rows }.iter().enumerate() {
            if number > 0 {
                self.lines.push(Line::from(rule.clone()));
            }
            for (name, value) in header.iter().zip(row) {
                if value.width() == 0 && !empty {
                    continue;
                }
                let mut spans = hang.clone();
                spans.extend(name.spans.iter().cloned());
                if name.width() > 0 {
                    spans.push(Span::styled(": ", Style::new().add_modifier(Modifier::BOLD)));
                }
                spans.extend(value.spans.iter().cloned());
                self.lines.extend(wrap(&Line::from(spans), self.width, &below));
            }
        }
    }
}

/// Whether too many rows are hard to read in columns of these widths: at least
/// a third, and more than one, so that a single odd cell does not decide.
fn cramped(table: &[Vec<Line>], widths: &[usize]) -> bool {
    let hard = |cell: &Line, width: usize| {
        width < GOOD_COLUMN
            && (cell.to_string().split(' ').any(|word| Span::raw(word).width() > width)
                || wrap(cell, width, &[]).len() >= TALL_CELL)
    };
    let rows = table.iter().filter(|row| row.iter().zip(widths).any(|(cell, width)| hard(cell, *width))).count();
    rows >= table.len().div_ceil(3).max(2)
}

/// Widths for columns that would like to be `natural` wide, in `room` columns
/// together: narrow ones keep their width, wide ones share the rest. `None`
/// when that leaves them too narrow to read.
fn column_widths(natural: &[usize], room: usize) -> Option<Vec<usize>> {
    let total = |most: usize| natural.iter().map(|width| *width.min(&most)).sum::<usize>();
    if total(usize::MAX) <= room {
        return Some(natural.to_vec());
    }
    let most = (MIN_COLUMN..=room).rev().find(|most| total(*most) <= room)?;
    let mut left = room - total(most);
    Some(
        natural
            .iter()
            .map(|width| {
                let extra = usize::from(*width > most && left > 0);
                left -= extra;
                *width.min(&most) + extra
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str, width: usize) -> String {
        render(text, width).iter().map(|line| line.to_string().trim_end().to_owned() + "\n").collect()
    }

    #[test]
    fn renders_blocks() {
        let text = "# Title\nSome **bold** `code`\ntext.\n\n- one\n- two\n  1. in\n\n```rust\nfn x() {}\n\n  y\n```\n> quote";
        assert_eq!(
            plain(text, 60),
            "Title\n\nSome bold code text.\n\n• one\n• two\n  1. in\n\n  rust\n  fn x() {}\n\n    y\n\n│ quote\n"
        );
    }

    #[test]
    fn code_blocks_have_colours() {
        let source = "```lua\nx = [[a\n\nb]]\n```\n\n```\nend\n```";
        assert_eq!(plain(source, 60), "  lua\n  x = [[a\n\n  b]]\n\n  end\n");
        let color = |text: &str| {
            let lines = render(source, 60);
            lines.iter().flat_map(|line| line.spans.clone()).find(|span| span.content.contains(text)).and_then(|span| span.style.fg)
        };
        assert_eq!(color("b]]"), Some(Color::Green));
        assert_eq!(color("end"), None);
        let lines = render("```sh\nls $x\n```", 60);
        assert_eq!(lines[1].spans.last().and_then(|span| span.style.fg), Some(Color::Yellow));
    }

    #[test]
    fn links_open_on_a_click_and_show_where_to() {
        let lines = render("see [a/b#1](https://a.test/1)", 60);
        assert_eq!(lines[0].to_string(), "see a/b#1 (https://a.test/1)");
        let link = screen::link(Style::new().fg(Color::Blue).add_modifier(Modifier::UNDERLINED), "https://a.test/1");
        assert_eq!(lines[0].spans.iter().find(|span| span.content == "a/b#1").map(|span| span.style), Some(link));
    }

    #[test]
    fn tasks_have_a_mark_for_a_bullet() {
        assert_eq!(plain("- [x] one\n- [ ] two\n- three\n\n1. [x] four", 40), "✓ one\n☐ two\n• three\n\n1. ✓ four\n");
    }

    #[test]
    fn list_items_hang() {
        assert_eq!(plain("- aaa bbb ccc", 9), "• aaa bbb\n  ccc\n");
    }

    #[test]
    fn the_first_block_of_an_item_follows_its_marker() {
        assert_eq!(plain("- one\n\n  more\n\n- two\n\n  1. in\n\n  2. on", 40), "• one\n  more\n• two\n  1. in\n  2. on\n");
        assert_eq!(plain("- # Title\n- ```\n  code\n  ```\n-\n- end", 40), "• Title\n•   code\n•\n• end\n");
        assert_eq!(plain("- > quote\n- | a |\n  |---|\n  | b |", 40), "•\n│   quote\n•\n  a\n  ─\n  b\n");
    }

    #[test]
    fn tables_line_up() {
        let text = "| a | bbbb |\n|---|---|\n| cc | d |";
        assert_eq!(plain(text, 40), "a  │ bbbb\n───┼─────\ncc │ d\n");
    }

    #[test]
    fn tables_too_wide_for_columns_become_records() {
        let text = "| Name | Where |  |\n|---|---|---|\n| **one** | somewhere/far | x |\n| two |  | elsewhere y |";
        assert_eq!(plain(text, 60).lines().count(), 4);
        assert_eq!(
            plain(text, 22),
            "Name: one\nWhere: somewhere/far\nx\n──────────────────────\nName: two\nelsewhere y\n"
        );
        assert_eq!(
            plain(&format!("> {}", text.replace('\n', "\n> ")), 20),
            "│ Name: one\n│ Where:\n│   somewhere/far\n│ x\n│ ──────────────────\n│ Name: two\n│ elsewhere y\n"
        );
        // One cell that breaks does not decide for all rows.
        let odd = "| a | b |\n|---|---|\n| incomprehensibilities | c |\n| d | e |\n| f | g |";
        assert!(plain(odd, 12).contains("─┼─"));
        assert_eq!(plain("| aaaa | bbbb |\n|---|---|", 8), "aaaa:\nbbbb:\n");
        for width in 1..40 {
            assert!(render(text, width).iter().all(|line| line.width() <= width), "{width}");
        }
    }

    #[test]
    fn wide_tables_wrap_in_their_cells() {
        let text = "| a | b |\n|---|---|\n| cc | one two three |\n| d | **four** five |";
        assert_eq!(
            plain(text, 13),
            "a  │ b\n───┼─────────\ncc │ one two\n   │ three\n───┼─────────\nd  │ four\n   │ five\n"
        );
        for width in 1..40 {
            assert!(render(text, width).iter().all(|line| line.width() <= width), "{width}");
        }
    }

    #[test]
    fn tables_keep_their_indent_and_alignment() {
        let text = "- x\n\n  | aaaa | bbbb | c |\n  |---:|:---:|---|\n  | 1 | 22 | d |";
        assert_eq!(plain(text, 40), "• x\n  aaaa │ bbbb │ c\n  ─────┼──────┼──\n     1 │  22  │ d\n");
        assert_eq!(plain("> | a |\n> |---|\n> | b |", 40), "│ a\n│ ─\n│ b\n");
    }

    #[test]
    fn blocks_stay_whole_while_they_arrive() {
        for text in ["| a | b |\n|---|---|\n| c | d |\n| 1 | 2 |", "a | b\n--|--\nc | d", "1. one\n\n2. two\n\n10. ten", "- a\n\n- b"] {
            for (end, _) in text.char_indices() {
                assert_eq!(last_block(&text[..end]), 0, "{:?}", &text[..end]);
            }
        }
        assert_eq!(last_block("one\n\ntw"), 5);
    }

    #[test]
    fn splits_into_blocks_and_items() {
        let text = "# Title\n\none\ntwo\n\n2. a\n   - in\n3. b\n\n---\n\n> - quote\n\n```\nx\n\ny\n```\n";
        assert_eq!(
            blocks(text),
            [("# Title", false), ("one\ntwo", false), ("2. a\n   - in", true), ("3. b", true), ("> - quote", false), ("```\nx\n\ny\n```", false)]
        );
    }

    #[test]
    fn only_the_last_block_is_open() {
        let text = "one\n\n```\na\n\nb";
        assert_eq!(&text[last_block(text)..], "```\na\n\nb");
        assert_eq!(last_block("just this"), 0);
        assert_eq!(last_block(""), 0);
    }

    #[test]
    fn growing_render_is_render_as_it_arrives() {
        let texts = [
            "# Title\n\nSome **bold** `code` text and a [link](https://a.test/1) here.\n\n- one\n- two\n  1. in\n\n1. first\n2. second\n\n> quote\n> more\n\n---\n\n```rust\nfn x() {}\n\n  y\n```\n\ntail end",
            "| a | bbbb |\n|---|---|\n| cc | d |\n\npara after a table",
            "Setext\n======\n\none\ntwo\n\n- [x] done\n- [ ] open\n\nend",
            "see [foo][bar] and [bar].\n\n[bar]: https://a.test/1\n\ntail end",
            "[bar]: https://a.test/1\n\nsee [foo][bar] and [bar].\n\ntail end",
            "a | b\n--|--\nc | d\n\ntail",
            "1. one\n\n2. two\n\n10. ten\n\ntail",
        ];
        for text in texts {
            for width in [40, 20, 9] {
                let mut growing = Growing::default();
                for (end, _) in text.char_indices() {
                    assert_eq!(growing.render(&text[..end], width, usize::MAX), render(&text[..end], width), "width {width} at {:?}", &text[..end]);
                }
                assert_eq!(growing.render(text, width, usize::MAX), render(text, width), "width {width} whole");
                assert_eq!(growing.render(text, width + 7, usize::MAX), render(text, width + 7), "width {width} changed");
            }
        }
        let mut growing = Growing::default();
        growing.render("one\n\ntwo\n\nthree", 40, usize::MAX);
        growing.clear();
        assert_eq!(growing.render("other\n\ntext here now", 40, usize::MAX), render("other\n\ntext here now", 40));
    }

    #[test]
    fn growing_render_keeps_only_the_last_rows() {
        let text = "# Title\n\nSome **bold** text here.\n\n- one\n- two\n\n```rust\nfn x() {}\n```\n\ntail end";
        for rows in [1, 2, 5] {
            let mut growing = Growing::default();
            for (end, _) in text.char_indices().chain([(text.len(), ' ')]) {
                let whole = render(&text[..end], 40);
                let shown = growing.render(&text[..end], 40, rows);
                assert_eq!(shown.as_slice(), &whole[whole.len().saturating_sub(rows)..], "rows {rows} at {:?}", &text[..end]);
            }
        }
    }
}
