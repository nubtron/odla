//! What is below the conversation, drawn again and again: the reply so far, what runs,
//! the prompt or what stands in for it, and the status.

use std::io::Stdout;
use std::time::{Duration, Instant};

use crossterm::terminal;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::agent::{Command, PromptKind};
use odla_core::dialog::Input as DialogInput;
use odla_core::duration;
use odla_core::view::{Place, View};

use super::{App, Front, SPIN, SPINNER, cut, dialog, dim, home_relative, printed, status, view, width};
use super::conversation::{LINE_CHARS, about_lines, mark, prompt_lines, thought_lines};
use super::keys::Action;
use super::look::GOLD;
use super::screen::Screen;
use super::text::clean;

/// How long the width must stay the same before everything is printed again, so
/// that dragging the border of a pane does it once.
const SETTLE: Duration = Duration::from_millis(100);
/// How many of them show calls that run at the same time; more are a number.
const SPINNERS: usize = 8;
/// How long the last finished call stays in compact view, grey, when no
/// other call is running.
const RECENT: Duration = Duration::from_secs(10);
const RECENT_FADE: Duration = Duration::from_millis(150);

/// One for each of the calls with these `ids`, which stands still if it is `held` up, and
/// one while the model writes. A script that waits for its calls, which are named after
/// it, has none.
fn spinners(frame: &'static str, ids: &[String], held: &[String]) -> Vec<Span<'static>> {
    let is_script = |id: &str| ids.iter().any(|other| other.strip_prefix(id).is_some_and(|rest| rest.starts_with('/')));
    let calls: Vec<_> = ids.iter().filter(|id| !is_script(id)).collect();
    let yellow = Style::new().fg(Color::Yellow);
    if calls.is_empty() {
        return vec![Span::styled(frame, yellow)];
    }
    let mut spans: Vec<_> = calls.iter().take(SPINNERS)
        .map(|id| if held.contains(id) { Span::styled(SPINNER[0], dim()) } else { Span::styled(frame, yellow) })
        .collect();
    if calls.len() > SPINNERS {
        spans.push(Span::styled(format!(" +{}", calls.len() - SPINNERS), yellow));
    }
    spans
}

/// Style and deadline for this frame. Use faint rather than guessing the terminal's background.
fn recent_frame(finished: Instant, now: Instant) -> Option<(Style, Instant)> {
    let end = finished + RECENT;
    let fade = end - RECENT_FADE;
    if now < fade {
        Some((dim(), fade))
    } else if now < end {
        Some((dim().add_modifier(Modifier::DIM), end))
    } else {
        None
    }
}

/// The same tint for every span, keeping other styles like bold and links.
fn tint(mut lines: Vec<Line<'static>>, style: Style) -> Vec<Line<'static>> {
    for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
        span.style = span.style.patch(style);
    }
    lines
}

impl App {
    /// What to print for good, with the last step: nothing more is added to it.
    pub fn take_done(&mut self) -> Vec<Line<'static>> {
        self.done.extend(self.printed.release(width(), self.setup.shared.shows));
        std::mem::take(&mut self.done)
    }

    pub fn draw(&mut self, screen: &mut Screen<Stdout>) -> anyhow::Result<()> {
        let size = terminal::size()?;
        if size.0 != self.width {
            self.width = size.0;
            self.reflow_at = Some(Instant::now() + SETTLE);
        }
        if let Some(open) = &mut self.dialog {
            let area = dialog::area(size.0, size.1);
            if open.area != area {
                open.area = area;
                self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Resize(area) });
            }
        }
        let mut done = if self.working.is_some() { std::mem::take(&mut self.done) } else { self.take_done() };
        if self.reflow_at.is_some_and(|at| at <= Instant::now()) {
            self.reflow_at = None;
            // Before that, there is nothing to gain from clearing the terminal.
            if !self.printed.is_empty() {
                screen.clear();
                done = self.printed.lines(size.0.max(1).into(), self.setup.shared.shows);
            }
        }
        screen.title(self.title.as_ref().map(|(_, title)| title.as_str()))?;
        let live = self.live(size.0.max(1).into(), size.1.into());
        screen.mouse(self.dialog.is_some())?;
        screen.draw(size, &done, &live)?;
        // Where the dialog starts on the terminal, for mouse input in it: the
        // cursor rests at the last live row, and the dialog is the last of them
        // (or the last rows that fit, when what is above it takes the rest).
        let room = usize::from(size.1).saturating_sub(1).max(1);
        let drawn = live.len().min(room);
        self.dialog_top = match (self.dialog.as_ref(), screen.cursor_row()) {
            (Some(_), Some(last)) if drawn > 0 => {
                let shown = self.dialog_rows.min(drawn);
                Some((last + 1).saturating_sub(drawn) + drawn - shown)
            }
            _ => None,
        };
        self.dialog_rows = if self.dialog.is_some() { self.dialog_rows.min(drawn) } else { 0 };
        if let Some(open) = &self.dialog
            && let Some(mut shown) = self.dialog_shown.clone()
        {
            // Rows above the dialog that took the rest of the screen are
            // not drawn either, as with mouse input in it.
            let hidden = shown.lines.len() - shown.lines.len().min(drawn);
            if hidden > 0 {
                shown.lines.drain(..hidden);
                shown.head = shown.head.saturating_sub(hidden);
                shown.clipped_rows += hidden;
            }
            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Shown(shown) });
        }
        Ok(())
    }

    /// How soon something of an extension looks different by itself.
    pub fn moves(&self) -> Option<Duration> {
        let statuses = self.statuses.values().flat_map(|line| &line.0).filter_map(|span| view::turns(&span.content));
        let dialog = self.dialog.as_ref().or(self.parked.last().filter(|_| self.peek)).and_then(|open| view::moves(&open.view));
        statuses.chain(self.panels.moves()).chain(dialog).min()
    }

    /// The rows below what is printed for good.
    fn live(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let compact = self.setup.shared.shows.compact;
        if self.working.is_some() {
            lines.extend(self.printed.held_lines(width, self.setup.shared.shows));
        }
        if !self.reply.is_empty() {
            self.reply_shown.gutter = printed::has_gutter(width);
            lines.extend(self.reply_shown.render(&self.reply, width, height));
        }
        let thinks = self.setup.shared.shows.thinking && !compact;
        if thinks && !self.thought.trim().is_empty() {
            lines.extend(thought_lines(&self.thought, width));
        }
        for (call, about, since) in &self.running {
            let mut call_lines = about_lines(odla_core::tools::lua::shown(call.function.name.as_str()), about, width, Style::new().fg(GOLD), self.setup.shared.shows.results);
            // How long this call has run, at the end of its last line when it fits there: several at once, as parallel calls and calls in a script are, each get theirs. On a full line it goes on its own row, not past the edge.
            let ran = odla_core::duration::human(since.elapsed());
            if let Some(last) = call_lines.last_mut()
                && last.width() + 1 + ran.len() <= width
            {
                last.spans.push(Span::styled(format!(" {ran}"), dim()));
            } else {
                call_lines.push(Line::styled(format!("  {ran}"), dim()));
            }
            lines.extend(call_lines);
        }
        if let Some((command, tell)) = &self.shell {
            lines.extend(about_lines(mark(*tell), &View::code("sh", command.as_str()).shortened(LINE_CHARS), width, Style::new().fg(GOLD), self.setup.shared.shows.results));
            lines.push(Line::styled("  Running", dim()));
        }
        self.recent_at = None;
        if compact && !self.asleep && self.running.is_empty() && self.shell.is_none()
            && let Some((name, about, finished)) = &self.recent
            && let Some((style, next)) = recent_frame(*finished, Instant::now())
        {
            lines.extend(tint(about_lines(name, about, width, dim(), self.setup.shared.shows.results), style));
            // Keep the deadline of what was actually drawn, even if the write runs past it.
            self.recent_at = Some(next);
        }
        for (kind, prompt) in &self.pending {
            let label = match kind {
                PromptKind::Steering => "⎈",
                PromptKind::FollowUp | PromptKind::Wake => "⏳",
            };
            lines.extend(prompt_lines(&format!("{label} {prompt}"), width, dim(), dim(), &[Span::raw("  ")]));
        }
        // The turn is over but a job goes on and will wake the agent: say so,
        // where the idle prompt alone would look like nothing is left to come.
        self.jobs_at = None;
        if !self.asleep && self.working.is_none() && self.shell.is_none()
            && !matches!(self.front(), Some(Front::Dialog | Front::Picker | Front::Answers | Front::Approval | Front::Question))
            && self.setup.shared.host.has_jobs()
        {
            // A call in a script resolves to the script's job, so a job is
            // shown once, by its number, not once per part.
            let mut shown: Vec<u32> = Vec::new();
            for call in self.setup.shared.host.calls() {
                let Some(number) = call.job else { continue };
                if shown.contains(&number) { continue; }
                shown.push(number);
                let text = format!("Waiting for background job {number} · {} · {}", duration::human(call.since.elapsed()), call.about);
                lines.push(cut(Line::styled(text, dim()), width));
            }
            self.jobs_at = Some(Instant::now() + Duration::from_secs(1));
        }
        if let Some(since) = self.building.or(self.working) {
            let elapsed = since.elapsed();
            let frame = SPINNER[(elapsed.as_millis() / SPIN.as_millis()) as usize % SPINNER.len()];
            if self.building.is_some() {
                let text = format!("{frame} Reloading Odla · {}", duration::human(elapsed));
                lines.push(cut(Line::styled(text, Style::new().fg(Color::Yellow)), width));
                return lines;
            }
            let yellow = Style::new().fg(GOLD);
            let ids: Vec<String> = self.running.iter().map(|(call, _, _)| call.id.to_string()).collect();
            let mut spans = spinners(frame, &ids, &self.setup.shared.host.held_up());
            spans.push(Span::styled(format!(" {}", duration::human(elapsed)), yellow));
            if let Some(name) = &self.tool_input {
                spans.push(Span::styled(format!(" · Tool input: {name}"), yellow));
            }
            if let Some(speed) = self.speed.span() {
                spans.extend([Span::styled(" · ", yellow), speed]);
            }
            // It is not needed twice.
            let thought = self.thought.lines().rev().find(|line| !thinks && !line.trim().is_empty());
            if let Some(thought) = self.doing.or(thought).filter(|_| !compact) {
                spans.push(Span::styled(format!(" · {}", thought.trim().trim_matches('*')), yellow));
            }
            lines.push(cut(Line::from(spans), width));
        }
        if self.reload.as_ref().is_some_and(|reload| !reload.by_model || self.working.is_none()) {
            lines.push(cut(Line::styled("Reloads when this session is free", dim()), width));
        } else if self.restart.is_some() && !self.can_restart() {
            lines.push(cut(Line::styled("New Odla installed · reloads when this session is free", dim()), width));
        }
        match self.front() {
            Some(Front::Leaving) => return lines,
            Some(Front::Dialog) => {
                if let Some(open) = &self.dialog {
                    let mut shown = open.lines();
                    self.dialog_rows = shown.len();
                    self.dialog_shown = Some(open.snapshot(&shown));
                    if open.parks && let Some(key) = self.keys.of(Action::ParkDialog) {
                        dialog::hint(&mut shown, format!(" · {key} to chat"), width);
                    }
                    lines.extend(shown);
                }
                return lines;
            }
            Some(Front::Picker) => {
                if let Some(picker) = &self.picker {
                    lines.extend(picker.lines(width, height));
                }
                return lines;
            }
            Some(Front::Answers) => {
                if let Some(answers) = &self.answers {
                    lines.extend(answers.lines(width, height, self.keys.of(Action::Submit).as_deref()));
                }
                return lines;
            }
            Some(Front::Approval) => {
                if let Some((approval, _)) = &self.approval {
                    lines.extend(approval.lines(width));
                }
                return lines;
            }
            Some(Front::Question) => {
                if let Some(question) = &self.question {
                    lines.extend(question.lines(width));
                }
                return lines;
            }
            None => {}
        }
        if width >= 32 && height >= 23 && self.working.is_none() {
            lines.extend(self.welcome(width, height));
        }
        lines.extend(self.panels.lines(Place::Above, width, height));
        let room = width.saturating_sub(2).max(1);
        let editor = self.editor.lines(room as u16);
        // On very short screens give the editor priority over the panels and the fuller status.
        let below = if let Some(menu) = &self.menu {
            menu.lines(width, height.saturating_sub(editor.len() + 2))
        } else {
            self.panels.lines(Place::Below, width, height)
        };
        // Short screens shed the status's descriptive parts (window, place, cost): see status().
        let short = height < editor.len() + below.len() + 6;
        lines.extend(self.parked_lines(width, height.saturating_sub(editor.len() + below.len() + 2)));
        for (at, line) in editor.into_iter().enumerate() {
            let mut spans = vec![Span::styled(if at == 0 { "› " } else { "  " }, GOLD)];
            spans.extend(line.spans);
            if at == 0 && self.editor.is_empty() {
                let hint = if self.working.is_some() { "Steer odla…" } else { "Ask odla…" };
                spans.push(Span::styled(hint, dim()));
                let used: usize = spans.iter().map(Span::width).sum();
                if width >= used + 8 {
                    spans.push(Span::styled(format!("{:>space$}", "/help", space = width - used), dim()));
                }
            }
            lines.push(cut(Line::from(spans), width));
        }
        lines.extend(below);
        lines.push(cut(self.status(width, short), width));
        lines
    }

    /// The dialogs put aside. One in view keeps its first rows where the prompt needs
    /// room: it is covered, not told of another size, so nothing in it moves.
    fn parked_lines(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        let key = self.keys.of(Action::ParkDialog).unwrap_or_default();
        let mut lines = Vec::new();
        for (at, open) in self.parked.iter().enumerate() {
            let last = at + 1 == self.parked.len();
            let mut shown = open.lines();
            if last && self.peek {
                let room = room.saturating_sub(lines.len());
                if room > 0 {
                    dialog::hint(&mut shown, format!(" · {key} goes back"), width);
                    lines.extend(tint(view::limited(shown, room, width), dim()));
                }
            } else if let Some(mut first) = shown.into_iter().next() {
                if last {
                    first.spans.insert(0, Span::raw(format!("{key} goes back to ")));
                }
                lines.extend(tint(vec![cut(first, width)], dim()));
            }
        }
        lines
    }

    // On a short screen (`short`) the descriptive parts — window, place and cost — give way,
    // keeping the model, effort, context share and anything that needs attention.
    fn status(&self, width: usize, short: bool) -> Line<'static> {
        if self.quit_asked {
            return Line::styled("Press Ctrl+C again to exit", dim());
        }
        let effort = (!self.setup.efforts.is_empty()).then_some(self.setup.effort);
        let cost = self.setup.shared.host.state().cost;
        let usage = status::usage(self.context, if short { None } else { cost });
        let color = self.setup.shared.host.provider_color(&self.setup.model.provider).and_then(view::color);
        let window = if short { None } else { self.setup.context_window() };
        let mut spans = status::model(self.setup.model.short_name(), window, effort, color);
        let usage_width: usize = usage.iter().map(Span::width).sum();
        let room_for_label = usage_width + 2 < width;
        let width = if room_for_label { width - usage_width - 2 } else { width };

        let mut parts = Vec::new();
        if self.asleep {
            parts.push(vec![Span::styled("asleep", dim())]);
        }
        if self.stash.is_some() {
            parts.push(vec![Span::styled("prompt stashed", dim())]);
        }
        if self.setup.shared.shows.thinking {
            parts.push(vec![Span::styled("thinking shown", dim())]);
        }
        // Extensions are asked last and kept longest: in a narrow pane the
        // plainer parts (the view toggles) give way before what they report,
        // such as how many jobs run, is cut off at the end of the bar.
        let mine: Vec<Vec<Span<'static>>> = self.statuses.values().map(|line| view::status(line).collect()).collect();
        let separator = || Span::styled(" · ", dim());
        let joined = |parts: &[Vec<Span<'static>>]| parts.iter().flat_map(|part| [separator()].into_iter().chain(part.iter().cloned())).collect::<Vec<Span<'static>>>();
        let width_of = |parts: &[Vec<Span<'static>>]| parts.iter().map(|part| 3 + part.iter().map(Span::width).sum::<usize>()).sum::<usize>();
        let left: usize = spans.iter().map(Span::width).sum();
        while left + width_of(&parts) + width_of(&mine) > width && parts.pop().is_some() {}
        let taken = left + width_of(&parts) + width_of(&mine);
        if !short {
            let branch = self.branch.as_deref().map(clean);
            let room = width.saturating_sub(taken + 3);
            let place: Vec<Span> = status::place(&clean(&home_relative(&self.setup.cwd)), branch.as_deref(), room);
            if place.iter().map(Span::width).sum::<usize>() <= room && !place.is_empty() {
                spans.push(separator());
                spans.extend(place);
            }
        }
        spans.extend(joined(&parts));
        spans.extend(joined(&mine));
        let mut line = cut(Line::from(spans), width);
        if room_for_label {
            line.spans.push(Span::raw(" ".repeat(width + 2 - line.width())));
            line.spans.extend(usage);
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::super::run::FRAME;
    use super::*;

    #[test]
    fn a_finished_call_dims_just_before_it_expires() {
        let finished = Instant::now();
        let end = finished + RECENT;
        let fade = end - RECENT_FADE;
        let faint = dim().add_modifier(Modifier::DIM);
        assert_eq!(recent_frame(finished, fade - Duration::from_millis(1)), Some((dim(), fade)));
        assert_eq!(recent_frame(finished, fade), Some((faint, end)));
        assert_eq!(recent_frame(finished, end), None);
        assert_eq!(recent_frame(finished, end + FRAME), None);
    }

    #[test]
    fn a_fading_call_is_tinted_without_losing_its_styles() {
        let faint = dim().add_modifier(Modifier::DIM);
        let lines = tint(vec![Line::from(vec![
            Span::styled("● bash", Style::new().add_modifier(Modifier::BOLD)),
            Span::styled("ls", Style::new().fg(Color::Cyan)),
        ])], faint);
        assert_eq!(lines[0].spans[0].style, faint.add_modifier(Modifier::BOLD));
        assert_eq!(lines[0].spans[1].style, faint);
    }

    #[test]
    fn there_is_a_spinner_for_each_call_and_it_stops_while_that_waits() {
        let shown = |ids: &[&str], held: &[&str]| {
            let [ids, held] = [ids, held].map(|ids| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>());
            Line::from(spinners("◑", &ids, &held)).to_string()
        };
        assert_eq!(shown(&[], &[]), "◑");
        // The script `a` waits for two calls, `ab` has none yet.
        assert_eq!(shown(&["a", "a/1", "a/2", "ab"], &["a/2"]), "◑◐◑");
        assert_eq!(shown(&["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"], &["9"]), "◑◑◑◑◑◑◑◑ +2");
    }
}
