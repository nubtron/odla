//! What was printed for good, kept to print it again when the width changes, as the
//! terminal cannot wrap text again that was wrapped here, and to show more or less
//! of the work.

use std::collections::VecDeque;

use odla_core::view::View;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{VIEW_ROWS, about_lines, approval, cut, dim, logo, markdown, prompt_lines, thought_lines, text::{clean, wrap}, view};

/// Bytes to keep, as many sessions are open at once.
const KEPT: usize = 256 * 1024;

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


pub enum Item {
    /// Drawn again each time, as it takes no room that way.
    Logo { big: bool },
    Workspace { path: String, branch: Option<String>, counts: String },
    Prompt(String, Option<String>),
    /// Markdown, and what an extension shows instead.
    Reply { text: String, shown: Option<String>, more: bool },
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
                    place.spans.push(Span::styled(format!("  {branch}"), Color::Cyan));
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
            Self::Prompt(text, clock) => {
                let mut lines = vec![heading("◆ You", Color::Yellow, clock.as_deref(), width)];
                // No hanging indent of its own: the rail timeline() puts in front
                // of every row already aligns the wrapped ones under the first.
                let body = prompt_lines(text, body_width(width), Style::new().add_modifier(Modifier::BOLD), &[]);
                lines.extend(timeline(body, width, true, false));
                lines.push(heading("● Odla", Color::Cyan, clock.as_deref(), width));
                lines
            }
            Self::Reply { text, shown, more } => {
                let body = markdown::render(shown.as_ref().unwrap_or(text), body_width(width));
                timeline(body, width, *more, true)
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
                let mut lines = wrap(&Line::from(vec![Span::styled("● ", *dot), Span::styled(head, Style::default())]), width, &[Span::raw("  ")]);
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
                // A call's result stays under the rail its row started with, as its about text does.
                let rail = Span::styled("│", dim());
                match output {
                    Output::Rows(rows) => for row in rows {
                        let mut line = row.line.clone();
                        line.spans.insert(0, rail.clone());
                        if row.wraps {
                            lines.extend(wrap(&line, width, &[Span::styled("│ ", dim())]).into_iter().take(2));
                        } else {
                            lines.push(cut(line, width));
                        }
                    },
                    Output::View(shown) => {
                        let room = width.saturating_sub(2).max(1);
                        for mut line in view::limited(view::lines(shown, room), VIEW_ROWS, room) {
                            line.spans.insert(0, Span::styled("│ ", dim()));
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
}

impl Printed {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Keep `item`, and return the lines to print for it: none if it is not shown.
    pub fn add(&mut self, item: Item, width: usize, shows: Shows) -> Vec<Line<'static>> {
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

    /// Everything kept, for another width or with other things shown.
    pub fn lines(&self, width: usize, shows: Shows) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if self.dropped && !shows.compact {
            lines.push(cut(Line::styled("Earlier output is not shown. /log has the whole session.", dim()), width));
            lines.push(Line::default());
        }
        let mut before = None;
        for item in self.items.iter().filter(|item| item.is_shown(shows)) {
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

fn heading(label: &'static str, color: Color, clock: Option<&str>, width: usize) -> Line<'static> {
    let mut line = Line::styled(label, color);
    if let Some(time) = clock.filter(|time| width > line.width() + time.len()) {
        line.spans.push(Span::styled(format!("{time:>room$}", room = width - line.width()), dim()));
    }
    cut(line, width)
}

/// Don't give up two columns in a sliver of a pane.
pub fn body_width(width: usize) -> usize {
    if width >= 20 { width - 2 } else { width }
}

/// The rail in front of a block. While `more` follows it, every line
/// continues the rail; otherwise the first line ends it with `╰`. A block
/// that `starts` one of the agent's messages begins with a `┤` notch, so
/// two messages sent one after another are not read as one where what came
/// between them -- a call -- is hidden.
pub fn timeline(mut lines: Vec<Line<'static>>, width: usize, more: bool, starts: bool) -> Vec<Line<'static>> {
    if body_width(width) < width {
        for (i, line) in lines.iter_mut().enumerate() {
            let rail = if more && starts && i == 0 { Span::styled("┤ ", dim()) }
                else if more { Span::styled("│ ", dim()) }
                else if i == 0 { Span::styled("╰ ", Color::Cyan) }
                else { Span::raw("  ") };
            line.spans.insert(0, rail);
        }
    }
    lines
}

/// Leave a line between turns, not between steps of one turn.
fn spaced(before: Option<&Item>, item: &Item, width: usize, shows: Shows) -> Vec<Line<'static>> {
    let mut lines = item.lines(width, shows);
    let step = |item: &Item| matches!(item, Item::Prompt(..) | Item::Tool { .. } | Item::Thought(_) | Item::Reply { .. });
    if let Some(prev) = before && !matches!(prev, Item::Logo { .. })
        && (matches!(item, Item::Prompt(..)) || !step(prev) || !step(item))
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
        Item::Reply { text: text.into(), shown: None, more: false }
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
        assert_eq!(lines, ["◆ You          10:24", "│ hi", "● Odla         10:24", "├ bash  ls", "├ bash  ls", "╰ done"]);
        assert_eq!(text(&printed.lines(9, HIDDEN))[0], "◆ You");
    }

    #[test]
    fn an_agent_message_starts_with_a_notch() {
        // In compact view the call between two messages is hidden, so
        // without the notch they would read as one message.
        let compact = Shows { results: false, thinking: false, compact: true };
        let more = |text: &str| Item::Reply { text: text.into(), shown: None, more: true };
        let mut printed = Printed::default();
        printed.add(more("- one\n- still one"), 40, compact);
        printed.add(tool("x"), 40, compact);
        printed.add(more("two"), 40, compact);
        printed.add(reply("done"), 40, compact);
        assert_eq!(text(&printed.lines(40, compact)), ["┤ • one", "│ • still one", "┤ two", "╰ done"]);
    }

    #[test]
    fn a_prompt_wraps_under_the_rail() {
        let item = Item::Prompt("one two three four five\n> quoted words here now".into(), None);
        assert_eq!(text(&item.lines(20, SHOWN)), ["◆ You", "│ one two three four", "│ five", "│ > quoted words", "│ here now", "● Odla"]);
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
            ["• one two", "  three", "├ bash ", "│ ls", "│ aaa bbb", "│ ccc ddd", "│ aaa bb…", "├ bash ", "│ ls", "│ x", "│ x"]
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
        assert_eq!(text(&shown.lines(14, SHOWN)), ["├ deploy to", "│ production", "│ done", "│ in 3 s"]);
        assert_eq!(text(&item(drawing(), Output::View(View::default())).lines(10, SHOWN)), ["├ deploy", "│ ┌──────…", "│ └──────…"]);
        assert_eq!(text(&item(View::default(), Output::View(drawing())).lines(20, SHOWN)), ["├ deploy", "│ ┌─────────┐", "│ └─────────┘"]);
        let long = Output::View(View::from("x\n".repeat(50)));
        assert_eq!(text(&item(View::default(), long).lines(20, SHOWN)).last().unwrap(), "│ … 35 more lines");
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
        assert_eq!(text(&hidden), ["├ bash  ls", "● ! ls", "│ out"]);
        assert_eq!(text(&printed.lines(40, HIDDEN)), text(&hidden));
        // They are still there.
        assert_eq!(text(&printed.lines(40, SHOWN)), ["├ bash  ls", "│ out", "● ! ls", "│ out"]);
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
        assert_eq!(text(&printed.add(item("!"), 40, compact)), ["● ! ls", "│ /tmp"]);
        assert_eq!(text(&printed.add(item("!!"), 40, compact)), ["● !! ls", "│ /tmp"]);
        // The chat stays apart from the rest, with no finished call of the
        // model: only the user's own commands, with what they gave.
        assert!(printed.add(tool("x"), 40, compact).is_empty());
        assert_eq!(text(&printed.lines(40, compact)), ["● ! ls", "│ /tmp", "● !! ls", "│ /tmp"]);
    }

    #[test]
    fn a_hidden_result_hides_even_the_ellipsis_of_a_long_call() {
        let item = Item::Tool {
            name: "bash".into(), about: View::from("x\n".repeat(50)), dot: Style::new(), output: Output::Rows(vec![]), by_user: false, error: false, in_script: false, more: 0, told: false,
        };
        assert_eq!(text(&item.lines(20, SHOWN)).last().unwrap(), "│ …");
        assert_ne!(text(&item.lines(20, HIDDEN)).last().unwrap(), "│ …");
    }

    #[test]
    fn compact_shows_the_chat_but_no_finished_calls() {
        let compact = Shows { compact: true, ..SHOWN };
        let mut printed = Printed::default();
        // The chat is shown, as it streams and finished.
        assert_eq!(text(&printed.add(reply("done"), 40, compact)), ["╰ done"]);
        assert_eq!(text(&printed.add(Item::Prompt("hi".into(), None), 40, compact)), ["", "◆ You", "│ hi", "● Odla"]);
        assert!(printed.add(tool("x"), 40, compact).is_empty());
        assert!(printed.add(Item::Thought("soon".into()), 40, compact).is_empty());
        // A note stays, in any colour: it may be the only answer a command gave.
        assert_eq!(text(&printed.add(Item::Note("noted".into(), Style::new()), 40, compact)), ["", "noted"]);
        // Not even the note that earlier output is gone.
        printed.dropped = true;
        assert_eq!(text(&printed.lines(40, compact)), ["╰ done", "", "◆ You", "│ hi", "● Odla", "", "noted"]);
        // The rest is still there, once compact is off.
        let lines = text(&printed.lines(40, SHOWN));
        assert!(lines[0].starts_with("Earlier output"));
        assert_eq!(lines[2..], ["╰ done", "", "◆ You", "│ hi", "● Odla", "├ bash  ls", "│ x", "│ x", "", "noted"]);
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
        assert_eq!(text(&printed.add(failed("exit status: 1"), 40, compact)), ["├ bash  false", "│ exit status: 1"]);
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
        assert!(lines.contains(&"├ bash  false".to_string()) && lines.contains(&"│ exit status: 1".to_string()));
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
        assert_eq!(text(&printed.add(reply("back"), 80, compact)), ["  (and 2 more)", "", "╰ back"]);
        assert_eq!(text(&printed.lines(80, compact)), [first, "  (and 2 more)", "", "╰ back"]);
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
        assert_eq!(text(&printed.add(poll("poll", "1"), 40, HIDDEN)), ["├ bash  poll"]);
        assert!(printed.add(poll("poll", "2"), 40, HIDDEN).is_empty());
        assert!(printed.add(poll("poll", "3"), 40, HIDDEN).is_empty());
        assert_eq!(text(&printed.lines(40, HIDDEN)), ["├ bash  poll", "  (and 2 more)"]);
        assert_eq!(text(&printed.lines(40, SHOWN)), ["├ bash  poll", "│ 1", "  (and 2 more)"]);
        // A different call ends the run, and the count is printed before it.
        assert_eq!(text(&printed.add(poll("other", "9"), 40, HIDDEN)), ["  (and 2 more)", "├ bash  other"]);
        assert_eq!(text(&printed.lines(40, HIDDEN)), ["├ bash  poll", "  (and 2 more)", "├ bash  other"]);
    }

    #[test]
    fn a_separator_marks_a_new_session() {
        let compact = Shows { compact: true, ..SHOWN };
        let mut printed = Printed::default();
        printed.add(reply("before"), 40, compact);
        // Shown in compact view, across the width there is.
        assert_eq!(text(&printed.add(Item::Separator("New session.".into()), 24, compact)), ["", "───── New session. ─────"]);
        assert_eq!(text(&printed.lines(20, compact)), ["╰ before", "", "─── New session. ───"]);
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
        assert_eq!(text(&printed.add(tool("y"), 40, SHOWN))[0], "├ bash  ls");
        assert_eq!(text(&printed.lines(40, SHOWN)).len(), 6);
        let lines = text(&printed.lines(40, all));
        assert_eq!(lines[2..5], ["│ x", "│ so then", "├ bash  ls"]);
        // It goes before anything that can be seen.
        printed.add(thought(&"x".repeat(KEPT)), 40, SHOWN);
        printed.add(reply("end"), 40, SHOWN);
        assert!(!printed.dropped && printed.size < KEPT);
        assert_eq!(text(&printed.lines(40, all)).len(), 7);
    }

    #[test]
    fn finds_the_last_reply() {
        let mut printed = Printed::default();
        assert!(printed.last_reply().is_empty());
        for item in [
            reply("old"),
            tool("x"),
            Item::Reply { text: "one".into(), shown: Some("ONE".into()), more: true },
            Item::Note("note".into(), Style::new()),
            reply("two"),
            tool("x"),
            Item::Prompt("next".into(), None),
        ] {
            printed.add(item, 40, SHOWN);
        }
        assert_eq!(printed.last_reply(), ["one", "two"]);
        let lines = text(&printed.lines(40, SHOWN));
        assert!(lines.contains(&"┤ ONE".into()) && !lines.contains(&"one".into()));
    }

    #[test]
    fn a_hidden_reply_can_still_be_quoted() {
        let mut printed = Printed::default();
        let item = Item::Reply { text: "original".into(), shown: Some(String::new()), more: false };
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
        let head = "\u{25cf} The scout in the pane %3 (look) ended";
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
}
