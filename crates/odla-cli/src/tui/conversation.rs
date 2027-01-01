//! What is printed of the conversation, as it goes on and when it is replayed.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::agent::Agent;
use odla_core::message::{AssistantContent, AssistantMessage, Message, ToolCall, UserContent};
use odla_core::duration;
use odla_core::extension::{JOBS, ShownReply, woken};
use odla_core::session::{Session, branch_summary, is_summary, ran};
use odla_core::skills;
use odla_core::tools::ToolOutput;
use odla_core::view::View;

use super::{App, VIEW_ROWS, cut, dim, markdown, picker, printed, view, width};
use super::keys::Action;
use super::look::{BLUE, CORAL, GOLD};
use super::printed::{Item, Output, Row};
use super::text::{clean, wrap};

const OUTPUT_ROWS: usize = 5;
/// Of a command that the user ran, to see what it says.
pub const SHELL_ROWS: usize = 50;
/// Characters kept of a line that is shown in a few rows at most.
pub const LINE_CHARS: usize = 4096;

impl App {
    pub fn logo(&mut self, welcome: bool) {
        self.add(Item::Logo { big: self.setup.logo == odla_core::config::Logo::Big });
        self.welcome = welcome.then(OnceLock::new);
    }

    pub fn welcome(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let Some(recent) = &self.welcome else { return Vec::new() };
        let pair = |mut left: Line<'static>, right: &str| {
            let room = width.saturating_sub(right.len() + 2);
            if room == 0 { return cut(left, width); }
            left = cut(left, room);
            left.spans.push(Span::styled(format!("{right:>space$}", space = width - left.width()), dim()));
            left
        };
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut rows = vec![Line::default(), pair(Line::from(Span::styled("Recent sessions", bold)), "/resume")];
        if height >= 29 {
            let recent = recent.get_or_init(|| {
                let sessions = Session::recent(&self.setup.cwd).unwrap_or_default();
                sessions.into_iter().map(|session| {
                    let title = clean(&session.title).split_whitespace().collect::<Vec<_>>().join(" ");
                    (title.chars().take(100).collect(), picker::age(session.modified))
                }).collect()
            });
            for (i, (title, age)) in recent.iter().enumerate() {
                let link = if i + 1 == recent.len() { "╰─ " } else if i == 0 { "╭─ " } else { "├─ " };
                rows.push(pair(Line::from(vec![Span::styled(link, BLUE), Span::raw(title.clone())]), age));
            }
            rows.push(Line::default());
            rows.push(Line::styled("Shortcuts", bold));
        }
        rows.push(pair(Line::from("Choose a model"), "/model"));
        if let Some(key) = self.keys.of(Action::NextEffort) {
            rows.push(pair(Line::from("Change effort"), &key));
        }
        rows.push(pair(Line::from("Browse commands"), "/help"));
        rows
    }

    pub fn add(&mut self, item: Item) {
        self.done.extend(self.printed.add(item, width(), self.setup.shared.shows));
    }

    pub fn note(&mut self, text: &str, style: Style) {
        self.add(Item::Note(text.to_owned(), style));
    }

    pub fn retry(&mut self, wait: Duration, attempt: u32, error: &str) {
        let text = format!("Trying again in {} ({attempt}): {error}", crate::length(wait));
        self.add(Item::Retry { text, error: error.to_owned(), more: 0, told: false });
    }

    pub fn separator(&mut self, text: &str) {
        self.add(Item::Separator(text.to_owned()));
    }

    pub fn add_tool(&mut self, call: &ToolCall, dot: Style, output: Output, error: bool) {
        let about = self.agent.show(call).shortened(LINE_CHARS);
        let name = odla_core::tools::lua::shown(call.function.name.as_str()).to_owned();
        // A failed call stays in compact view, so the grey of the last finished
        // call is not needed for it, and would only show it twice.
        self.recent = if error { None } else { Some((name.clone(), about.clone(), Instant::now())) };
        // A call in a script is told by its id, `<script>/<number>`.
        let in_script = call.id.to_string().contains('/');
        self.printed.worked(self.noted.elapsed());
        self.add(Item::Tool { name, about, dot, output, by_user: false, error, in_script, more: 0, told: false });
    }

    pub fn add_shell(&mut self, command: &str, tell: bool, dot: Style, output: &str, error: bool) {
        let about = View::code("sh", command).shortened(LINE_CHARS);
        // The user's own command stays shown in compact view, so it needs no
        // grey recent row; a failed command stays by itself too.
        self.recent = None;
        self.add(Item::Tool {
            name: mark(tell).into(), about, dot, output: Output::Rows(text_rows(output, SHELL_ROWS)), by_user: true, error, in_script: false, more: 0, told: false,
        });
    }

    pub fn print_prompt(&mut self, prompt: &str) {
        self.add(Item::Prompt(prompt.to_owned(), duration::clock(std::time::SystemTime::now())));
    }

    pub fn add_reply(&mut self, text: String, shown: Option<String>, more: bool) {
        let shown = shown.map(|shown| clean(&shown));
        if !markdown::render(shown.as_ref().unwrap_or(&text), width()).is_empty() {
            if more {
                self.noted = Instant::now();
            }
            self.add(Item::Reply { text, shown, more, work: Default::default() });
        } else if shown.is_some() {
            // An extension can hide a reply, but /reply still quotes the original.
            self.add(Item::Reply { text, shown: Some(String::new()), more, work: Default::default() });
        }
    }

    /// Keep the finished blocks of the thinking, or all of it, also while it is hidden.
    pub fn print_thought(&mut self, all: bool) {
        let end = if all { self.thought.len() } else { markdown::last_block(&self.thought) };
        let text: String = self.thought.drain(..end).collect();
        if !text.trim().is_empty() {
            self.add(Item::Thought(text));
        }
    }

    pub fn replay(&mut self, agent: &Agent, session: &Session, history: &[Arc<Message>]) {
        // Calls that failed, from their results: they stay shown in compact view.
        let failed: Vec<String> = history.iter().flat_map(|message| match message.as_ref() {
            Message::User { content } => content.iter().filter_map(|part| match part {
                UserContent::ToolResult(result) if result.is_error => Some(result.call.to_string()),
                _ => None,
            }).collect::<Vec<_>>(),
            _ => Vec::new(),
        }).collect();
        let skipped = history.len().saturating_sub(self.replayed_messages);
        if skipped > 0 {
            self.note(&format!("{skipped} earlier messages are not shown."), dim());
        }
        let mut noted = None;
        for (at, (id, message)) in session.ids().iter().copied().zip(history).enumerate() {
            match message.as_ref() {
                Message::User { content } => {
                    for part in content {
                        if let UserContent::Text(text) = part {
                            if branch_summary(&text.text).is_some() {
                                self.note("The branch you left was summed up.", dim());
                                continue;
                            }
                            if is_summary(&text.text) {
                                self.note("Earlier messages were summed up.", dim());
                                // What follows in it is quoted for the model.
                                break;
                            }
                            if let Some(woken) = woken(&text.text) {
                                if at >= skipped {
                                    match report_of(&text.text) {
                                        Some(report) => self.add(report),
                                        None => self.note(self.agent.wake_preview(woken), dim()),
                                    }
                                }
                                continue;
                            }
                            if let Some((command, output)) = ran(&text.text) {
                                self.editor.remember(&format!("!{command}"));
                                if at >= skipped {
                                    // Whether it failed is not in what was saved of it.
                                    self.add_shell(command, true, Style::new(), output, false);
                                }
                                continue;
                            }
                            let prompt = skills::typed(&text.text);
                            self.editor.remember(prompt);
                            if at >= skipped {
                                self.add(Item::Prompt(prompt.to_owned(), odla_core::session::time(id).and_then(duration::clock)));
                            }
                        }
                    }
                }
                Message::Assistant(message) if at >= skipped => {
                    for part in &message.content {
                        if let AssistantContent::Reasoning(reasoning) = part {
                            self.thought = clean(&reasoning.text);
                            self.print_thought(true);
                        }
                    }
                    let text = reply_markdown(message);
                    let shown = agent.show_reply(ShownReply {
                        markdown: &text, id, has_tool_calls: message.tool_calls().next().is_some(),
                        replay_before: Some(&history[..at]),
                    });
                    if !text.is_empty() {
                        noted = odla_core::session::time(id);
                    }
                    self.add_reply(text, shown, message.tool_calls().next().is_some());
                    // The next message has what the calls gave, and was made when they ended.
                    let ended = session.ids().get(at + 1).and_then(|id| odla_core::session::time(*id));
                    if let (Some(noted), Some(ended)) = (noted, ended) && message.tool_calls().next().is_some() {
                        self.printed.worked(ended.duration_since(noted).unwrap_or_default());
                    }
                    for call in message.tool_calls() {
                        let error = failed.iter().any(|id| *id == call.id.to_string());
                        let dot = if error { Style::new().fg(Color::Red) } else { Style::new() };
                        let name = odla_core::tools::lua::shown(call.function.name.as_str()).to_owned();
                        let about = agent.show(call).shortened(LINE_CHARS);
                        self.add(Item::Tool { name, about, dot, output: Output::Rows(Vec::new()), by_user: false, error, in_script: false, more: 0, told: false });
                    }
                }
                _ => {}
            }
        }
        // A call from the history is not the last finished one, though add_tool
        // and add_shell stamped it as if it had just ended. In compact view it
        // would show again, grey, for RECENT after a reload or a switch.
        self.recent = None;
    }

}

pub fn prompt_lines(prompt: &str, width: usize, style: Style, quoted: Style, hang: &[Span<'static>]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for line in clean(prompt).lines() {
        // Quotes, as from /reply, stand back behind what the user says.
        let style = if line.starts_with('>') { quoted } else { style };
        lines.extend(wrap(&Line::styled(line.to_owned(), style), width, hang));
    }
    lines
}

/// Each separate text part starts a new block. Thinking and calls are not Markdown here.
pub fn reply_markdown(message: &AssistantMessage) -> String {
    let mut markdown = String::new();
    for part in &message.content {
        if let AssistantContent::Text(text) = part {
            if !markdown.is_empty() {
                markdown.push_str("\n\n");
            }
            markdown.push_str(&clean(&text.text));
        }
    }
    markdown
}

/// What the model thinks, to tell apart from what it says.
pub fn thought_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut lines = markdown::render_beside(text, width, printed::has_gutter(width));
    for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
        span.style = span.style.patch(dim().add_modifier(Modifier::ITALIC));
    }
    lines
}

/// What a command that the user runs starts with.
pub fn mark(tell: bool) -> &'static str {
    if tell { "!" } else { "!!" }
}

/// A call: its name, and what the tool shows of it.
pub fn about_lines(name: &str, about: &View, width: usize, dot: Style, results: bool) -> Vec<Line<'static>> {
    // What follows a tool row is aligned with the name.
    let hang = [Span::raw("  ")];
    let mut lines = Vec::new();
    let mut parts = view::parts(about, width.saturating_sub(2).max(1));
    // A failure has a mark of its own, not only a color. A call that went well is quiet.
    let failed = dot.fg == Some(Color::Red);
    let mark = match name.starts_with('!') {
        true => Span::styled("› ", if failed { dot } else { dot.fg(GOLD) }),
        false if failed => Span::styled("✗ ", dot.fg(CORAL)),
        false => Span::styled("▸ ", if dot.fg == Some(GOLD) { dot } else { dim() }),
    };
    // A drawing has to stay in one piece, so it goes below the name.
    let drawn = parts.iter().any(|(_, wraps)| !wraps);
    if parts.is_empty() || drawn {
        parts.insert(0, (Line::default(), true));
    }
    let most = if drawn { VIEW_ROWS } else { OUTPUT_ROWS };
    for (at, (mut line, wraps)) in parts.into_iter().enumerate() {
        if at == 0 {
            // Names stand in a column, as in the concept: padded to six, with a space after a longer one. A user's own command ("!" or "!!") is not padded.
            let field = if name.starts_with('!') || name.len() >= 6 { format!("{name} ") } else { format!("{name:<6}") };
            let name = Span::styled(if line.spans.is_empty() { name.to_owned() } else { field }, if dot == dim() { dot } else { dot.fg(BLUE) });
            line.spans.splice(0..0, [mark.clone(), name]);
        } else {
            line.spans.insert(0, hang[0].clone());
        }
        if wraps {
            lines.extend(wrap(&line, width, &hang));
        } else {
            lines.push(cut(line, width));
        }
        if lines.len() > most {
            lines.truncate(most);
            // Hidden results hide even the …: nothing stands in for what is not there.
            if results {
                lines.push(Line::styled("  …", dim()));
            }
            break;
        }
    }
    lines
}

/// Work that was not a call of this agent, coming back as a report: an agent or a command in a pane, an agent reporting to the one that started it, or a call of this agent that went on in the background. What it was told with is its head, as one sentence, and what it gave is its body. A wake that is only a note is none of these.
pub fn report_of(text: &str) -> Option<Item> {
    let (from, text) = woken(text)?;
    let report = |head: &str, body: &str, markdown: bool, error: bool| Item::Report {
        head: head.trim().to_owned(),
        dot: Style::new().fg(if error { Color::Red } else { Color::Green }),
        text: body.trim().to_owned(), markdown, error,
    };
    if from == "panes" {
        let (head, body) = text.split_once("\n\n")?;
        let kind = head.strip_prefix("The ")?.split_once(" in the pane ")?.0;
        let head = head.trim_end_matches(" Its output:").trim_end_matches(" It said:");
        let error = head.ends_with("was quit before it had a reply")
            || head.split("ended with exit code ").nth(1).is_some_and(|code| code.trim_end_matches('.').parse::<i32>().is_ok_and(|code| code != 0));
        return Some(report(head, body, kind != "command", error));
    }
    if from == "agents" {
        let (head, body) = match text.split_once("\n\nIts reply so far:\n\n") {
            Some((head, body)) => (head, body),
            None => text.split_once("\n\n")?,
        };
        let head = head.replace('\n', " ");
        let error = head.contains(") failed:");
        let head = head.trim_end_matches(" Its reply:").trim_end_matches(" Its reply so far:");
        return Some(report(head, body, true, error));
    }
    if from == JOBS {
        let (head, body) = text.split_once("\n\n")?;
        let error = head.contains(") failed after ");
        return Some(report(head.trim_end_matches(" Its result:"), body, false, error));
    }
    None
}

/// What to show of a result.
pub fn shown(output: ToolOutput) -> Output {
    match output.view {
        Some(view) => Output::View(view.shortened(VIEW_ROWS * LINE_CHARS)),
        None => Output::Rows(text_rows(&output.text, OUTPUT_ROWS)),
    }
}

pub fn row(text: String, style: Style, wraps: bool) -> Row {
    Row { line: Line::styled(text.chars().take(LINE_CHARS).collect::<String>(), style), wraps }
}

/// The last lines of `text`, at most `most`.
pub fn text_rows(text: &str, most: usize) -> Vec<Row> {
    let text = clean(text);
    let shown: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let hidden = shown.len().saturating_sub(most);
    let mut lines = Vec::new();
    if hidden > 0 {
        lines.push(row(format!(" … {hidden} earlier lines"), dim(), false));
    }
    for line in &shown[hidden..] {
        // A long line, such as minified code, gets two rows.
        lines.push(row(format!(" {line}"), dim(), true));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_markdown_contains_all_and_only_the_assistants_text() {
        let call = ToolCall::from_wire("call_1", odla_core::message::ToolFunction::new("bash".try_into().unwrap(), serde_json::json!({"command":"ignored"})));
        let message = AssistantMessage::new(vec![
            AssistantContent::text("First #8."),
            AssistantContent::ToolCall(call),
            AssistantContent::text("In owner/repo.\x1b[0m"),
        ]);
        assert_eq!(reply_markdown(&message), "First #8.\n\nIn owner/repo.");
    }
}
