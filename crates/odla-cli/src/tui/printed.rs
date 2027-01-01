//! What was printed for good, kept to print it again when the width changes, as the
//! terminal cannot wrap text again that was wrapped here, and to show more or less
//! of the work.

use std::collections::VecDeque;
use std::time::Duration;

use odla_core::duration;
use odla_core::view::View;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::look::{BAND, BLUE, GOLD, HAZE, SNOW};
use super::conversation::{about_lines, prompt_lines, thought_lines};
use super::{VIEW_ROWS, approval, cut, dim, logo, markdown, text::{clean, wrap}, view};

/// Bytes to keep, as many sessions are open at once.
const KEPT: usize = 256 * 1024;
/// A longer message before calls is not a note about them, and is shown whole.
const NOTE_CHARS: usize = 500;
/// From this width on a step also says which tools it used.
const TOOLS_WIDTH: usize = 70;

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

/// What is shown of the work, besides the calls.
#[derive(Clone, Copy, Debug)]
pub struct Shows {
    /// What the model's calls gave.
    pub results: bool,
    pub thinking: bool,
    /// The chat, with only the calls that are running: no other finished
    /// item is shown, other than a call that failed and a note that warns
    /// or reports an error. Those calls are not printed items, so they are
    /// drawn live instead.
    pub compact: bool,
}

impl Default for Shows {
    fn default() -> Self {
        // Compact view is the default: the chat, and only the calls that run.
        Self { results: false, thinking: false, compact: true }
    }
}

/// The calls that followed a message of the agent.
#[derive(Default)]
pub struct Work {
    /// Each tool, and how often it was used.
    calls: Vec<(String, u32)>,
    /// Whether calls of a script were counted since the last script: then they
    /// say more than the script itself, which is not counted.
    in_script: bool,
    time: Option<Duration>,
}

impl Work {
    fn count(&mut self, name: &str, in_script: bool) {
        let counted = std::mem::replace(&mut self.in_script, in_script);
        if counted && !in_script && name == "lua" {
            return;
        }
        match self.calls.iter_mut().find(|(known, _)| known == name) {
            Some((_, times)) => *times += 1,
            None => self.calls.push((name.to_owned(), 1)),
        }
    }
}

pub enum Item {
    /// Drawn again each time, as it takes no room that way.
    Logo { big: bool },
    Workspace { path: String, branch: Option<String>, counts: String },
    Prompt(String, Option<String>),
    /// Markdown, and what an extension shows instead.
    /// When calls follow it (`more`), it is a step: one line in compact view, with
    /// the `work` it led to.
    Reply { text: String, shown: Option<String>, more: bool, work: Work },
    /// Markdown that the model thought.
    Thought(String),
    /// A note of the interface.
    Note(String, Style),
    /// Trying again after a failure, in the words of `error`. Consecutive
    /// ones for the same error are one item: `more` counts the hidden ones,
    /// shown as `(and n more)`, and `told` whether that line was printed
    /// live already. A 429 retried five times is one line, not five dumps
    /// of the same words.
    Retry { text: String, error: String, more: u32, told: bool },
    /// A rule with words in it, where a new session begins. Shown also in
    /// compact view, so what was before stays apart from what comes after.
    Separator(String),
    /// Lines that are cut off where they do not fit. Shown also in compact
    /// view, as a list is often the answer to a command.
    List(Vec<Line<'static>>),
    /// Settings to approve, all of which has to be seen. Shown also in
    /// compact view, as the choices under it refer to this diff.
    Changes(Vec<Line<'static>>),
    /// Whether what it gave is an error: shown also in compact view.
    /// `in_script` is a call a script made, told by its id (`<script>/<number>`).
    /// Consecutive ones alike are one item: `more` counts the hidden ones,
    /// shown as `(and n more)`, and `told` whether that line was printed live
    /// already. A script polling for progress (say a dialog refreshed by
    /// `ui.next(timeout)`) would otherwise leave a row per poll behind it.
    Tool {
        name: String, about: View, dot: Style, output: Output, by_user: bool, error: bool, in_script: bool, more: u32, told: bool,
    },
    /// Work that was not a call of this agent coming back: an agent or a command in a pane, or a call in the background. Its head is the sentence it was told with, and what it gave goes under it as a call's result is shown: hidden with the results, and shown in compact view when it failed. It stays in compact view otherwise, with its head: it is often the answer this turn was waiting for, and its body is in the session it came from.
    Report { head: String, dot: Style, text: String, markdown: bool, error: bool },
}

impl Item {
    /// Whether it is one line in compact view, that waits for its calls.
    fn is_step(&self) -> bool {
        matches!(self, Self::Reply { text, shown, more: true, .. } if headline(shown.as_ref().unwrap_or(text)).is_some())
    }

    fn is_shown(&self, shows: Shows) -> bool {
        if matches!(self, Self::Reply { shown: Some(shown), .. } if shown.is_empty()) {
            return false;
        }
        // In compact view only what it exists to hide is hidden: the
        // thinking, and the calls of the model that finished without
        // failing, with what they gave. The user's own commands stay, with
        // what they gave, as they ran them to see it. Everything else
        // stays -- notes of any colour, lists, settings to approve -- as it
        // is often the answer to a command or the feedback on a key. Naming
        // each kind that stays has meant hunting down the ones hidden by
        // mistake, one by one.
        if shows.compact {
            return !matches!(self, Self::Thought(_) | Self::Tool { error: false, by_user: false, .. });
        }
        shows.thinking || !matches!(self, Self::Thought(_))
    }

    fn lines(&self, width: usize, shows: Shows) -> Vec<Line<'static>> {
        match self {
            Self::Logo { big } => logo::lines(width, *big),
            Self::Workspace { path, branch, counts } => {
                let mut place = Line::from(Span::styled(path.clone(), Style::new().add_modifier(Modifier::BOLD)));
                if let Some(branch) = branch {
                    place.spans.push(Span::styled(format!("  {branch}"), BLUE));
                }
                if counts.is_empty() {
                    return vec![cut(place, width)];
                }
                if place.width() + 2 + counts.chars().count() <= width {
                    place.spans.push(Span::styled(format!("{counts:>room$}", room = width - place.width()), dim()));
                    vec![place]
                } else {
                    let mut lines = vec![cut(place, width)];
                    lines.extend(wrap(&Line::styled(counts.clone(), dim()), width, &[]));
                    lines
                }
            }
            Self::Prompt(text, clock) => prompt_band(text, clock.as_deref(), width),
            Self::Reply { text, shown, more, work } => {
                let text = shown.as_ref().unwrap_or(text);
                if *more && shows.compact && let Some(note) = headline(text) {
                    return vec![step_line(&note, work, width)];
                }
                let mut lines = markdown::render_beside(text, width, has_gutter(width));
                // The mark takes the place of the gutter; a list has its bullets there.
                if *more && let Some(span) = lines.first_mut().and_then(|line| line.spans.first_mut())
                    && let Some(rest) = span.content.strip_prefix("  ").map(str::to_owned)
                {
                    span.content = rest.into();
                    lines[0].spans.insert(0, Span::styled("· ", GOLD));
                }
                lines
            }
            Self::Thought(text) => thought_lines(text, width),
            Self::Note(text, style) => {
                clean(text).lines().flat_map(|line| wrap(&Line::styled(line.to_owned(), *style), width, &[])).collect()
            }
            Self::Retry { text, more, .. } => {
                let style = Style::new().fg(Color::Yellow);
                let mut lines: Vec<Line<'static>> = wrap(&Line::from(vec![Span::styled("↻ ", style), Span::styled(text.clone(), style)]), width, &[Span::raw("  ")]);
                if *more > 0 {
                    lines.push(more_line(*more));
                }
                lines
            }
            Self::Separator(text) => {
                let text = clean(text);
                let label = format!(" {text} ");
                let label_width = label.chars().count();
                if width <= label_width {
                    vec![cut(Line::styled(text, Style::new().add_modifier(Modifier::BOLD)), width)]
                } else {
                    let rest = width - label_width;
                    vec![Line::from(vec![
                        Span::styled("─".repeat(rest / 2), dim()),
                        Span::styled(label, Style::new().add_modifier(Modifier::BOLD)),
                        Span::styled("─".repeat(rest - rest / 2), dim()),
                    ])]
                }
            }
            // A wrapped row goes on under the indent the row starts with.
            Self::List(lines) => lines.iter().flat_map(|line| {
                let indent = line.to_string().chars().take_while(|c| *c == ' ').count();
                wrap(line, width, &[Span::raw(" ".repeat(indent))])
            }).collect(),
            Self::Changes(lines) => approval::wrapped(lines, width),
            Self::Report { head, dot, text, markdown, error } => {
                let head = clean(head).replace('\n', " ");
                let mut lines = wrap(&Line::from(vec![Span::styled(if *error { "✗ " } else { "◌ " }, *dot), Span::styled(head, Style::default())]), width, &[Span::raw("  ")]);
                // Hidden with the results, as a call's are; a failed report's body is the error, so it shows in compact view too.
                if !shows.results && !(*error && shows.compact) {
                    return lines;
                }
                let room = width.saturating_sub(2).max(1);
                let body: Vec<Line<'static>> = if *markdown {
                    markdown::render(text, room).into_iter().map(|mut line| { line.spans.insert(0, Span::raw("  ")); line }).collect()
                } else {
                    clean(text).lines().flat_map(|line| wrap(&Line::styled(format!("  {line}"), dim()), width, &[Span::raw("  ")])).collect()
                };
                let hidden = body.len().saturating_sub(VIEW_ROWS);
                lines.extend(body.into_iter().take(VIEW_ROWS).map(|line| cut(line, width)));
                if hidden > 0 {
                    lines.push(Line::styled(format!("  \u{2026} {hidden} more lines"), dim()));
                }
                lines
            }
            Self::Tool { name, about, dot, output, by_user, error, more, .. } => {
                let mut lines = about_lines(name, about, width, *dot, shows.results);
                // The user ran a command to see what it says. A failed call
                // shows what it gave in compact view, where results are hidden:
                // what it gave is the error.
                if !shows.results && !by_user && !(*error && shows.compact) {
                    if *more > 0 {
                        lines.push(more_line(*more));
                    }
                    return lines;
                }
                match output {
                    Output::Rows(rows) => for row in rows {
                        let mut line = row.line.clone();
                        line.spans.insert(0, Span::raw(" "));
                        if row.wraps {
                            lines.extend(wrap(&line, width, &[Span::raw("  ")]).into_iter().take(2));
                        } else {
                            lines.push(cut(line, width));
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
                if *more > 0 {
                    lines.push(more_line(*more));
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
                Self::Logo { .. } => 0,
                Self::Workspace { path, branch, counts } => path.len() + branch.as_ref().map_or(0, String::len) + counts.len(),
                Self::Prompt(text, clock) => text.len() + clock.as_ref().map_or(0, String::len),
                Self::Thought(text) | Self::Note(text, ..) | Self::Separator(text) => text.len(),
                Self::Retry { text, error, .. } => text.len() + error.len(),
                Self::Reply { text, shown, .. } => text.len() + shown.as_ref().map_or(0, String::len),
                Self::List(lines) | Self::Changes(lines) => lines.iter().map(line).sum(),
                Self::Report { head, text, .. } => head.len() + text.len(),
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
    /// Whether the last step is not printed yet, as its calls go on: what is printed
    /// cannot change. Until then [`Self::held_lines`] has it.
    held: bool,
}

impl Printed {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Keep `item`, and return the lines to print for it: none if it is not shown.
    pub fn add(&mut self, item: Item, width: usize, shows: Shows) -> Vec<Line<'static>> {
        if let Item::Tool { name, by_user: false, in_script, .. } = &item
            && let Some(work) = self.work()
        {
            work.count(name, *in_script);
        }
        // A retry of the failure just retried adds nothing: it is counted
        // on that item, and its `(and n more)` line printed when the run
        // of retries ends, before whatever comes next. The same for a call
        // a script makes again and again in a row, alike: a script polling
        // for progress would otherwise leave a row per poll.
        if let Item::Retry { error, .. } = &item
            && let Some(Item::Retry { error: last, more, .. }) = self.items.back_mut()
            && *last == *error
        {
            *more += 1;
            return Vec::new();
        }
        if let Item::Tool { name, about, error, by_user: false, in_script: true, .. } = &item
            && let Some(Item::Tool {
                name: last_name, about: last_about, error: last_error, by_user: false, in_script: true, more, ..
            }) = self.items.back_mut()
            && *last_name == *name && *last_about == *about && *last_error == *error
        {
            *more += 1;
            return Vec::new();
        }
        let mut lines = match self.items.back_mut() {
            Some(Item::Retry { more, told, .. } | Item::Tool { more, told, .. }) if *more > 0 && !*told => {
                *told = true;
                vec![more_line(*more)]
            }
            _ => Vec::new(),
        };
        if item.is_shown(shows) {
            lines.extend(self.release(width, shows));
            self.held = shows.compact && item.is_step();
        }
        if item.is_shown(shows) && !self.held {
            lines.extend(spaced(self.items.iter().rev().find(|item| item.is_shown(shows)), &item, width, shows));
        }
        self.size += item.size();
        self.items.push_back(item);
        while self.size > KEPT && self.items.len() > 1 {
            // What is hidden must not take the room of what can be seen.
            let hidden = self.items.iter().position(|item| !item.is_shown(shows));
            self.size -= self.items.remove(hidden.unwrap_or(0)).map_or(0, |item| item.size());
            self.dropped |= hidden.is_none();
        }
        lines
    }

    /// The work of the last step, unless something ended it.
    fn work(&mut self) -> Option<&mut Work> {
        for item in self.items.iter_mut().rev() {
            match item {
                Item::Reply { more: true, shown, .. } if shown.as_ref().is_some_and(String::is_empty) => {}
                Item::Reply { more, work, .. } => return more.then_some(work),
                Item::Prompt(..) | Item::Separator(_) | Item::Report { .. } => return None,
                _ => {}
            }
        }
        None
    }

    /// How long the calls since the last step have taken.
    pub fn worked(&mut self, time: Duration) {
        if let Some(work) = self.work() {
            work.time = Some(time);
        }
    }

    /// Where the step is that is not printed yet.
    fn held_at(&self, shows: Shows) -> Option<usize> {
        let held = self.held && shows.compact;
        held.then(|| self.items.iter().rposition(|item| item.is_step() && item.is_shown(shows))).flatten()
    }

    /// The step whose calls go on, to draw below what is printed.
    pub fn held_lines(&self, width: usize, shows: Shows) -> Vec<Line<'static>> {
        let Some(at) = self.held_at(shows) else { return Vec::new() };
        spaced(self.items.iter().take(at).rev().find(|item| item.is_shown(shows)), &self.items[at], width, shows)
    }

    /// The same step, to print now that nothing is added to it.
    pub fn release(&mut self, width: usize, shows: Shows) -> Vec<Line<'static>> {
        let lines = self.held_lines(width, shows);
        self.held = false;
        lines
    }

    /// The last reply in Markdown, as the model wrote it, in the pieces it was
    /// printed in. Notes may have come between them.
    pub fn last_reply(&self) -> Vec<&str> {
        let mut pieces = Vec::new();
        for item in self.items.iter().rev() {
            match item {
                Item::Reply { text, .. } => pieces.push(text.as_str()),
                Item::Separator(..) => break,
                Item::Note(..) | Item::Thought(_) => {}
                _ if pieces.is_empty() => {}
                _ => break,
            }
        }
        pieces.reverse();
        pieces
    }

    /// Everything kept, for another width or with other things shown, but for a step
    /// that is not printed yet.
    pub fn lines(&self, width: usize, shows: Shows) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if self.dropped && !shows.compact {
            lines.push(cut(Line::styled("Earlier output is not shown. /log has the whole session.", dim()), width));
            lines.push(Line::default());
        }
        let mut before = None;
        let held = self.held_at(shows);
        for (_, item) in self.items.iter().enumerate().filter(|(at, item)| Some(*at) != held && item.is_shown(shows)) {
            lines.extend(spaced(before, item, width, shows));
            before = Some(item);
        }
        lines
    }
}

/// How many more of the same failure there were, under the first one.
fn more_line(more: u32) -> Line<'static> {
    Line::styled(format!("  (and {more} more)"), dim())
}

/// What the user said, on a band across the pane, with the time at its edge.
fn prompt_band(text: &str, clock: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let clock = clock.filter(|clock| width >= clock.len() + 15);
    let room = width.saturating_sub(2 + clock.map_or(0, |clock| clock.len() + 1)).max(1);
    let mut rows = prompt_lines(text, room, Style::new().fg(SNOW).add_modifier(Modifier::BOLD), Style::new().fg(HAZE), &[]);
    if rows.is_empty() {
        rows.push(Line::default());
    }
    rows.into_iter().enumerate().map(|(at, mut row)| {
        row.spans.insert(0, Span::styled(if at == 0 { "› " } else { "  " }, GOLD));
        if at == 0 && let Some(clock) = clock {
            row.spans.push(Span::styled(format!("{clock:>space$}", space = width - row.width()), HAZE));
        }
        cut(row, width).style(Style::new().bg(BAND))
    }).collect()
}

/// What the agent says before its calls as plain words, if it is one short paragraph:
/// a list, code or a longer text is worth its rows.
fn headline(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') || text.chars().count() > NOTE_CHARS
        || markdown::blocks(text).iter().any(|(_, item)| *item) || text.starts_with(['#', '>', '|']) || text.starts_with("```")
    {
        return None;
    }
    let lines = markdown::render(text, usize::MAX);
    let [line] = &lines[..] else { return None };
    let line = line.to_string();
    Some(line.trim_end_matches([':', '.']).to_owned()).filter(|line| !line.is_empty())
}

/// As many whole sentences or clauses of `note` as fit in `room`, or its start.
fn shortened(note: &str, room: usize) -> Line<'static> {
    let whole = Line::raw(note.to_owned());
    if whole.width() <= room {
        return whole;
    }
    let (mut end, mut open, mut before) = (0, 0usize, ' ');
    for (at, c) in note.char_indices() {
        match c {
            '(' => open += 1,
            ')' => open = open.saturating_sub(1),
            _ => {}
        }
        // Not after the second colon of a path in code.
        let ends = [". ", "; ", ": ", ", ", " — "].iter().any(|mark| note[at..].starts_with(mark));
        if ends && open == 0 && before != ':' {
            if Span::raw(&note[..at]).width() > room {
                break;
            }
            end = at;
        }
        before = c;
    }
    let part = Line::raw(note[..end].to_owned());
    // Less than this says too little of a longer note.
    if part.width() >= (room * 2 / 5).min(24) { part } else { cut(whole, room) }
}

/// A step of the agent: what it said, and at the edge the tools it used and the time.
/// The words win where there is no room for both.
fn step_line(note: &str, work: &Work, width: usize) -> Line<'static> {
    let time = work.time.map(duration::human).unwrap_or_default();
    let tools = work.calls.iter().map(|(name, times)| if *times > 1 { format!("{name} {times}") } else { name.clone() });
    let edge = match (width >= TOOLS_WIDTH, time.is_empty()) {
        (true, false) => format!("{}  {time:>6}", tools.collect::<Vec<_>>().join("  ")),
        _ => time,
    };
    // A script can use many tools.
    let edge = if edge.chars().count() * 2 > width { String::new() } else { edge };
    let taken = if edge.is_empty() { 2 } else { edge.chars().count() + 4 };
    let mut line = shortened(note, width.saturating_sub(taken).max(1));
    line.spans.insert(0, Span::styled("· ", GOLD));
    if !edge.is_empty() {
        line.spans.push(Span::styled(format!("{edge:>space$}", space = width - line.width()), dim()));
    }
    cut(line, width)
}

/// Whether text stands two columns in: not in a sliver of a pane.
pub fn has_gutter(width: usize) -> bool {
    width >= 20
}

/// Leave a line between turns and before the answer, not between steps of one turn.
fn spaced(before: Option<&Item>, item: &Item, width: usize, shows: Shows) -> Vec<Line<'static>> {
    let mut lines = item.lines(width, shows);
    let step = |item: &Item| matches!(item, Item::Prompt(..) | Item::Tool { .. } | Item::Thought(_) | Item::Reply { .. });
    if let Some(prev) = before && !matches!(prev, Item::Logo { .. })
        && (matches!(item, Item::Prompt(..) | Item::Reply { more: false, .. }) || !step(prev) || !step(item))
    {
        lines.insert(0, Line::default());
    }
    lines
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    const HIDDEN: Shows = Shows { results: false, thinking: false, compact: false };
    const SHOWN: Shows = Shows { results: true, thinking: false, compact: false };

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::to_string).collect()
    }

    fn reply(text: &str) -> Item {
        Item::Reply { text: text.into(), shown: None, more: false, work: Work::default() }
    }

    fn tool(output: &str) -> Item {
        let row = |wraps| Row { line: Line::from(format!(" {output}")), wraps };
        Item::Tool {
            name: "bash".into(), about: "ls".into(), dot: Style::new(), output: Output::Rows(vec![row(true), row(false)]), by_user: false, error: false, in_script: false, more: 0, told: false,
        }
    }

    #[test]
    fn turn_times_stay_at_the_edge_and_steps_stay_together() {
        let mut printed = Printed::default();
        printed.add(Item::Prompt("hi".into(), Some("10:24".into())), 20, SHOWN);
        printed.add(tool("x"), 20, HIDDEN);
        printed.add(tool("y"), 20, HIDDEN);
        printed.add(reply("done"), 20, HIDDEN);
        let lines = text(&printed.lines(20, HIDDEN));
        assert_eq!(lines, ["› hi           10:24", "▸ bash  ls", "▸ bash  ls", "", "  done"]);
        assert_eq!(text(&printed.lines(9, HIDDEN))[0], "› hi");
    }

    #[test]
    fn an_agent_message_starts_with_a_mark() {
        // In compact view the call between two messages is hidden, so
        // without the mark they would read as one message.
        let compact = Shows { results: false, thinking: false, compact: true };
        let more = |text: &str| Item::Reply { text: text.into(), shown: None, more: true, work: Work::default() };
        let mut printed = Printed::default();
        printed.add(more("- one\n- still one"), 40, compact);
        printed.add(tool("x"), 40, compact);
        printed.add(more("two"), 40, compact);
        printed.add(reply("done"), 40, compact);
        assert_eq!(text(&printed.lines(40, compact)), ["• one", "• still one", "· two", "", "  done"]);
    }

    #[test]
    fn a_prompt_wraps_under_its_mark() {
        let item = Item::Prompt("one two three four five\n> quoted words here now".into(), None);
        assert_eq!(text(&item.lines(20, SHOWN)), ["› one two three four", "  five", "  > quoted words", "  here now"]);
    }

    #[test]
    fn wraps_again_at_another_width() {
        let mut printed = Printed::default();
        let mut wide = printed.add(reply("- one two three"), 40, SHOWN);
        wide.extend(printed.add(tool("aaa bbb ccc ddd"), 40, SHOWN));
        wide.extend(printed.add(tool("x"), 40, SHOWN));
        assert_eq!(text(&printed.lines(40, SHOWN)), text(&wide));
        assert_eq!(
            text(&printed.lines(9, SHOWN)),
            ["• one two", "  three", "▸ bash ", "  ls", "  aaa bbb", "  ccc ddd", "  aaa bb…", "▸ bash ", "  ls", "  x", "  x"]
        );
        assert_eq!(text(&printed.lines(40, SHOWN)), text(&wide));
    }

    #[test]
    fn a_list_wraps_under_its_indent() {
        let item = Item::List(vec![
            Line::styled("Skills:", Style::new().add_modifier(Modifier::BOLD)),
            Line::raw("  one two three four"),
            Line::raw("  abcdefghij"),
        ]);
        assert_eq!(text(&item.lines(9, SHOWN)), ["Skills:", "  one two", "  three", "  four", "  abcdefg", "  hij"]);
    }

    #[test]
    fn a_tool_can_show_a_call_and_its_result_in_its_own_way() {
        use odla_core::view::Style as Look;
        let item = |about: View, output| Item::Tool {
            name: "deploy".into(), about, dot: Style::new(), output, by_user: false, error: false, in_script: false, more: 0, told: false,
        };
        let drawing = || View::drawing(vec!["┌─────────┐".into(), "└─────────┘".into()]);
        let shown = item(View::from("to production"), Output::View(View::text("done\nin 3 s", Look::GOOD)));
        assert_eq!(text(&shown.lines(14, SHOWN)), ["▸ deploy to", "  production", "  done", "  in 3 s"]);
        assert_eq!(text(&item(drawing(), Output::View(View::default())).lines(10, SHOWN)), ["▸ deploy", "  ┌──────…", "  └──────…"]);
        assert_eq!(text(&item(View::default(), Output::View(drawing())).lines(20, SHOWN)), ["▸ deploy", "  ┌─────────┐", "  └─────────┘"]);
        let long = Output::View(View::from("x\n".repeat(50)));
        assert_eq!(text(&item(View::default(), long).lines(20, SHOWN)).last().unwrap(), "  … 35 more lines");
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
            error: false,
            in_script: false,
            more: 0,
            told: false,
        };
        let mut hidden = printed.add(item("bash", false), 40, HIDDEN);
        hidden.extend(printed.add(item("!", true), 40, HIDDEN));
        assert_eq!(text(&hidden), ["▸ bash  ls", "› ! ls", "  out"]);
        assert_eq!(text(&printed.lines(40, HIDDEN)), text(&hidden));
        // They are still there.
        assert_eq!(text(&printed.lines(40, SHOWN)), ["▸ bash  ls", "  out", "› ! ls", "  out"]);
    }

    #[test]
    fn compact_shows_the_user_s_own_commands_and_what_they_gave() {
        let compact = Shows { results: false, thinking: false, compact: true };
        let item = |name: &str| Item::Tool {
            name: name.into(),
            about: "ls".into(),
            dot: Style::new(),
            output: Output::Rows(vec![Row { line: Line::from(" /tmp"), wraps: false }]),
            by_user: true,
            error: false,
            in_script: false,
            more: 0,
            told: false,
        };
        let mut printed = Printed::default();
        assert_eq!(text(&printed.add(item("!"), 40, compact)), ["› ! ls", "  /tmp"]);
        assert_eq!(text(&printed.add(item("!!"), 40, compact)), ["› !! ls", "  /tmp"]);
        // The chat stays apart from the rest, with no finished call of the
        // model: only the user's own commands, with what they gave.
        assert!(printed.add(tool("x"), 40, compact).is_empty());
        assert_eq!(text(&printed.lines(40, compact)), ["› ! ls", "  /tmp", "› !! ls", "  /tmp"]);
    }

    #[test]
    fn a_hidden_result_hides_even_the_ellipsis_of_a_long_call() {
        let item = Item::Tool {
            name: "bash".into(), about: View::from("x\n".repeat(50)), dot: Style::new(), output: Output::Rows(vec![]), by_user: false, error: false, in_script: false, more: 0, told: false,
        };
        assert_eq!(text(&item.lines(20, SHOWN)).last().unwrap(), "  …");
        assert_ne!(text(&item.lines(20, HIDDEN)).last().unwrap(), "  …");
    }

    #[test]
    fn compact_shows_the_chat_but_no_finished_calls() {
        let compact = Shows { compact: true, ..SHOWN };
        let mut printed = Printed::default();
        // The chat is shown, as it streams and finished.
        assert_eq!(text(&printed.add(reply("done"), 40, compact)), ["  done"]);
        assert_eq!(text(&printed.add(Item::Prompt("hi".into(), None), 40, compact)), ["", "› hi"]);
        assert!(printed.add(tool("x"), 40, compact).is_empty());
        assert!(printed.add(Item::Thought("soon".into()), 40, compact).is_empty());
        // A note stays, in any colour: it may be the only answer a command gave.
        assert_eq!(text(&printed.add(Item::Note("noted".into(), Style::new()), 40, compact)), ["", "noted"]);
        // Not even the note that earlier output is gone.
        printed.dropped = true;
        assert_eq!(text(&printed.lines(40, compact)), ["  done", "", "› hi", "", "noted"]);
        // The rest is still there, once compact is off.
        let lines = text(&printed.lines(40, SHOWN));
        assert!(lines[0].starts_with("Earlier output"));
        assert_eq!(lines[2..], ["  done", "", "› hi", "▸ bash  ls", "  x", "  x", "", "noted"]);
    }

    #[test]
    fn compact_shows_errors_but_not_the_rest() {
        // Compact, with results hidden, as it starts.
        let compact = Shows { results: false, thinking: false, compact: true };
        let failed = |output: &str| Item::Tool {
            name: "bash".into(),
            about: "false".into(),
            dot: Style::new(),
            output: Output::Rows(vec![Row { line: Line::from(format!(" {output}")), wraps: false }]),
            by_user: false,
            error: true,
            in_script: false,
            more: 0,
            told: false,
        };
        let mut printed = Printed::default();
        // What a failed call gave is the error, so it is shown there too.
        assert_eq!(text(&printed.add(failed("exit status: 1"), 40, compact)), ["▸ bash  false", "  exit status: 1"]);
        // Notes stay whatever their colour: colour is not importance, and a
        // dim or plain one may be the only sign-in page or answer shown.
        assert_eq!(text(&printed.add(Item::Note("could not sum up".into(), Style::new().fg(Color::Red)), 40, compact)), ["", "could not sum up"]);
        assert_eq!(text(&printed.add(Item::Note("summed up".into(), Style::new().fg(Color::DarkGray)), 40, compact)), ["", "summed up"]);
        assert_eq!(text(&printed.add(Item::Note("trying again".into(), Style::new().fg(Color::Yellow)), 40, compact)), ["", "trying again"]);
        assert_eq!(text(&printed.add(Item::Note("signed out".into(), Style::new()), 40, compact)), ["", "signed out"]);
        // A list stays too, as /skills answers with one.
        assert_eq!(text(&printed.add(Item::List(vec![Line::raw("/try-me")]), 40, compact)), ["", "/try-me"]);
        // Settings waiting to be approved are shown whole: the choices under
        // them name this diff, so hiding it would leave them unexplained.
        assert_eq!(text(&printed.add(Item::Changes(vec![Line::raw("  + new")]), 40, compact)), ["", "  + new"]);
        // A call that did not fail stays hidden, with what it gave.
        assert!(printed.add(tool("x"), 40, compact).is_empty());
        let lines = text(&printed.lines(40, compact));
        assert!(lines.contains(&"▸ bash  false".to_string()) && lines.contains(&"  exit status: 1".to_string()));
        assert!(lines.contains(&"could not sum up".to_string()) && lines.contains(&"summed up".to_string()) && lines.contains(&"/try-me".to_string()) && lines.contains(&"  + new".to_string()));
    }

    #[test]
    fn repeated_retries_of_one_failure_are_counted_not_repeated() {
        let compact = Shows { results: false, thinking: false, compact: true };
        let retry = |attempt: u32, error: &str| Item::Retry {
            text: format!("Trying again in 2 s ({attempt}): {error}"),
            error: error.into(),
            more: 0,
            told: false,
        };
        let busy = "429 Too Many Requests: Slow down";
        let first = "↻ Trying again in 2 s (1): 429 Too Many Requests: Slow down";
        let mut printed = Printed::default();
        assert_eq!(text(&printed.add(retry(1, busy), 80, compact)), [first]);
        assert!(printed.add(retry(2, busy), 80, compact).is_empty());
        assert!(printed.add(retry(3, busy), 80, compact).is_empty());
        assert_eq!(text(&printed.add(reply("back"), 80, compact)), ["  (and 2 more)", "", "  back"]);
        assert_eq!(text(&printed.lines(80, compact)), [first, "  (and 2 more)", "", "  back"]);
        let mut printed = Printed::default();
        printed.add(retry(1, busy), 80, compact);
        printed.add(retry(2, busy), 80, compact);
        let other = "↻ Trying again in 2 s (1): 503 Service Unavailable";
        assert_eq!(text(&printed.add(retry(1, "503 Service Unavailable"), 80, compact)), ["  (and 1 more)", "", other]);
        assert_eq!(text(&printed.lines(80, compact)), [first, "  (and 1 more)", "", other]);
    }

    #[test]
    fn repeated_calls_in_a_script_are_counted_not_repeated() {
        // A script polling for progress: the same call in a row, over and
        // over, is one row with a count, not a row per poll.
        let poll = |about: &str, output: &str| Item::Tool {
            name: "bash".into(),
            about: about.into(),
            dot: Style::new(),
            output: Output::Rows(vec![Row { line: Line::from(format!(" {output}")), wraps: false }]),
            by_user: false,
            error: false,
            in_script: true,
            more: 0,
            told: false,
        };
        let mut printed = Printed::default();
        assert_eq!(text(&printed.add(poll("poll", "1"), 40, HIDDEN)), ["▸ bash  poll"]);
        assert!(printed.add(poll("poll", "2"), 40, HIDDEN).is_empty());
        assert!(printed.add(poll("poll", "3"), 40, HIDDEN).is_empty());
        assert_eq!(text(&printed.lines(40, HIDDEN)), ["▸ bash  poll", "  (and 2 more)"]);
        assert_eq!(text(&printed.lines(40, SHOWN)), ["▸ bash  poll", "  1", "  (and 2 more)"]);
        // A different call ends the run, and the count is printed before it.
        assert_eq!(text(&printed.add(poll("other", "9"), 40, HIDDEN)), ["  (and 2 more)", "▸ bash  other"]);
        assert_eq!(text(&printed.lines(40, HIDDEN)), ["▸ bash  poll", "  (and 2 more)", "▸ bash  other"]);
    }

    #[test]
    fn a_separator_marks_a_new_session() {
        let compact = Shows { compact: true, ..SHOWN };
        let mut printed = Printed::default();
        printed.add(reply("before"), 40, compact);
        // Shown in compact view, across the width there is.
        assert_eq!(text(&printed.add(Item::Separator("New session.".into()), 24, compact)), ["", "───── New session. ─────"]);
        assert_eq!(text(&printed.lines(20, compact)), ["  before", "", "─── New session. ───"]);
        // Too narrow for the rule: the words alone, cut off.
        assert_eq!(text(&printed.lines(10, compact)).last().unwrap(), "New sessi…");
        // The reply before it is not the last reply of the new session.
        assert!(printed.last_reply().is_empty());
    }

    #[test]
    fn thinking_is_kept_while_it_is_hidden() {
        let all = Shows { results: true, thinking: true, compact: false };
        let thought = |text: &str| Item::Thought(text.into());
        let mut printed = Printed::default();
        printed.add(tool("x"), 40, SHOWN);
        assert!(printed.add(thought("so **then**"), 40, SHOWN).is_empty());
        // Calls stay together, as if there was nothing between them.
        assert_eq!(text(&printed.add(tool("y"), 40, SHOWN))[0], "▸ bash  ls");
        assert_eq!(text(&printed.lines(40, SHOWN)).len(), 6);
        let lines = text(&printed.lines(40, all));
        assert_eq!(lines[2..5], ["  x", "  so then", "▸ bash  ls"]);
        // It goes before anything that can be seen.
        printed.add(thought(&"x".repeat(KEPT)), 40, SHOWN);
        printed.add(reply("end"), 40, SHOWN);
        assert!(!printed.dropped && printed.size < KEPT);
        assert_eq!(text(&printed.lines(40, all)).len(), 8);
    }

    #[test]
    fn finds_the_last_reply() {
        let mut printed = Printed::default();
        assert!(printed.last_reply().is_empty());
        for item in [
            reply("old"),
            tool("x"),
            Item::Reply { text: "one".into(), shown: Some("ONE".into()), more: true, work: Work::default() },
            Item::Note("note".into(), Style::new()),
            reply("two"),
            tool("x"),
            Item::Prompt("next".into(), None),
        ] {
            printed.add(item, 40, SHOWN);
        }
        assert_eq!(printed.last_reply(), ["one", "two"]);
        let lines = text(&printed.lines(40, SHOWN));
        assert!(lines.contains(&"· ONE".into()) && !lines.contains(&"one".into()));
    }

    #[test]
    fn a_hidden_reply_can_still_be_quoted() {
        let mut printed = Printed::default();
        let item = Item::Reply { text: "original".into(), shown: Some(String::new()), more: false, work: Work::default() };
        assert!(printed.add(item, 40, SHOWN).is_empty());
        assert!(printed.lines(40, SHOWN).is_empty());
        assert_eq!(printed.last_reply(), ["original"]);
    }

    #[test]
    fn a_report_keeps_its_body_with_the_results() {
        let report = |text: &str, markdown: bool, error: bool| Item::Report {
            head: "The scout in the pane %3 (look) ended with exit code 0.".into(),
            dot: Style::new(), text: text.into(), markdown, error,
        };
        let head = "\u{25cc} The scout in the pane %3 (look) ended";
        // Without the results only the head shows, wrapped as a note's is.
        assert_eq!(text(&report("one\ntwo", false, false).lines(40, HIDDEN)), [head, "  with exit code 0."]);
        assert_eq!(text(&report("one\ntwo", false, false).lines(40, SHOWN)), [head, "  with exit code 0.", "  one", "  two"]);
        // Markdown is rendered; a long one is cut with how much went.
        assert_eq!(text(&report("**one** two", true, false).lines(40, SHOWN)).last().unwrap(), "  one two");
        let long = (0..20).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        let lines = text(&report(&long, false, false).lines(40, SHOWN));
        assert_eq!(lines.last().unwrap(), "  \u{2026} 4 more lines");
        // In compact view a report stays with its head, and a failed one's body too.
        let compact = Shows { results: false, thinking: false, compact: true };
        assert_eq!(text(&report("one", false, false).lines(40, compact)), [head, "  with exit code 0."]);
        assert_eq!(text(&report("one", false, true).lines(40, compact)).last().unwrap(), "  one");
    }

    #[test]
    fn keeps_a_limited_amount() {
        let mut printed = Printed::default();
        for at in 0..100 {
            printed.add(Item::Note(format!("{at} {}", "x".repeat(KEPT / 10)), Style::new()), 80, SHOWN);
        }
        assert!(printed.size <= KEPT && printed.items.len() > 5);
        let lines = text(&printed.lines(KEPT, SHOWN));
        assert!(lines[0].starts_with("Earlier output"));
        assert!(lines.last().is_some_and(|line| line.starts_with("99 ")));
        // One that is larger than that is still kept.
        printed.add(Item::Prompt("x".repeat(2 * KEPT), None), 80, SHOWN);
        assert_eq!(printed.items.len(), 1);
    }

    const COMPACT: Shows = Shows { results: false, thinking: false, compact: true };

    fn step(text: &str) -> Item {
        Item::Reply { text: text.into(), shown: None, more: true, work: Work::default() }
    }

    #[test]
    fn a_step_waits_for_its_calls() {
        let mut printed = Printed::default();
        assert!(printed.add(step("Looking at `x`:"), 80, COMPACT).is_empty());
        assert_eq!(text(&printed.held_lines(80, COMPACT)), ["· Looking at x"]);
        printed.worked(Duration::from_secs(65));
        assert!(printed.add(tool("x"), 80, COMPACT).is_empty());
        assert!(printed.add(tool("y"), 80, COMPACT).is_empty());
        let line = format!("· Looking at x{:>66}", "bash 2  1m 05s");
        assert_eq!(text(&printed.held_lines(80, COMPACT)), [line.as_str()]);
        // It is not among what is printed until something follows it.
        assert!(printed.lines(80, COMPACT).is_empty());
        assert!(printed.add(step("Then this."), 80, COMPACT)[0].to_string() == line);
        assert_eq!(text(&printed.release(80, COMPACT)), ["· Then this"]);
        assert!(printed.held_lines(80, COMPACT).is_empty() && printed.release(80, COMPACT).is_empty());
        assert_eq!(text(&printed.lines(80, COMPACT)), [line.as_str(), "· Then this"]);
        // The time stays longer than the tools, and the words longer than both.
        assert_eq!(text(&printed.lines(28, COMPACT))[0], "· Looking at x        1m 05s");
        // Everything is there in the other views, where nothing waits.
        assert_eq!(text(&printed.lines(40, HIDDEN)), ["· Looking at x:", "▸ bash  ls", "▸ bash  ls", "· Then this."]);
        assert_eq!(text(&printed.add(step("More."), 40, HIDDEN)), ["· More."]);
    }

    #[test]
    fn a_failed_call_ends_the_wait_of_its_step() {
        let mut printed = Printed::default();
        printed.add(step("Trying"), 40, COMPACT);
        let Item::Tool { name, about, output, .. } = tool("no") else { unreachable!() };
        let failed = Item::Tool { name, about, output, dot: Style::new().fg(Color::Red), by_user: false, error: true, in_script: false, more: 0, told: false };
        assert_eq!(text(&printed.add(failed, 40, COMPACT)), ["· Trying", "✗ bash  ls", "  no", "  no"]);
        assert!(printed.held_lines(40, COMPACT).is_empty());
    }

    #[test]
    fn changing_the_view_neither_loses_nor_repeats_a_step() {
        let mut printed = Printed::default();
        printed.add(step("Working"), 40, COMPACT);
        assert!(printed.held_lines(40, HIDDEN).is_empty());
        assert_eq!(text(&printed.lines(40, HIDDEN)), ["· Working"]);
        // Printed by that, so what follows does not bring it again.
        assert_eq!(text(&printed.add(reply("done"), 40, HIDDEN)), ["", "  done"]);
        assert_eq!(text(&printed.lines(40, COMPACT)), ["· Working", "", "  done"]);
    }

    #[test]
    fn the_calls_of_a_script_count_instead_of_it() {
        let mut work = Work::default();
        for (name, in_script) in [("read", true), ("bash", true), ("bash", true), ("lua", false), ("lua", false)] {
            work.count(name, in_script);
        }
        assert_eq!(work.calls, [("read".into(), 1), ("bash".into(), 2), ("lua".into(), 1)]);
    }

    #[test]
    fn a_long_note_ends_at_a_clause() {
        let short = |note, room| shortened(note, room).to_string();
        assert_eq!(short("It passes alone (a, b) — so it is a flake", 30), "It passes alone (a, b)");
        assert_eq!(short("3 of 4 pass; the sleep:: one fails even alone", 26), "3 of 4 pass");
        assert_eq!(short("Well, this is one long clause without an end", 20), "Well, this is one l…");
        assert_eq!(short("It fits", 7), "It fits");
        assert_eq!(headline("`quick` runs **well**.").as_deref(), Some("quick runs well"));
        // What is more than a note keeps its rows.
        for text in ["- one\n- two", "- one", "# Title", "one\n\ntwo", "```\nx\n```", &"x".repeat(NOTE_CHARS + 1)] {
            assert_eq!(headline(text), None, "{text}");
        }
    }
}
