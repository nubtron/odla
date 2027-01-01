//! What the agent does.

use std::time::Instant;

use crossterm::terminal;
use ratatui::style::{Color, Style};
use odla_core::agent::{Command, Event, Outcome, PromptKind, Why};
use odla_core::message::Message;
use odla_core::model::Delta;
use odla_core::dialog::{Input as DialogInput, Step};
use odla_core::extension::{ShownReply, woken};

use super::{AfterStop, App, ModelSwitch, Reload, dialog, dim, reload, status};
use super::conversation::{LINE_CHARS, reply_markdown, report_of, shown};
use super::text::clean;

impl App {
    pub fn event(&mut self, event: Event) {
        match event {
            Event::Prompt { kind: PromptKind::Wake, text } => {
                self.start_working();
                // Work that was not a call of this agent coming back is a report, printed as one: an agent or job reporting is a call finishing, not a message in the chat.
                match report_of(&text) {
                    Some(report) => self.add(report),
                    None => self.note(woken(&text).map_or(text.as_str(), |wake| self.agent.wake_preview(wake)), dim()),
                }
            }
            Event::Prompt { kind, text } => {
                self.remove_pending(kind, &text);
                self.print_prompt(&text);
            }
            Event::PromptsCancelled(prompts) => {
                let mut draft = Vec::new();
                for (kind, text) in prompts {
                    if let Some((_, text)) = woken(&text) {
                        self.note(&format!("The model was not told: {text}"), Style::new().fg(Color::Yellow));
                        continue;
                    }
                    self.remove_pending(kind, &text);
                    draft.push(text);
                }
                let text = self.editor.text();
                if !text.is_empty() {
                    draft.push(text);
                }
                self.editor.set(&draft.join("\n"));
                self.update_menu();
            }
            Event::Delta(Delta::Text(text)) => {
                self.speed.delta(&text);
                if !text.is_empty() {
                    self.doing = None;
                    self.print_thought(true);
                }
                // Leave this in the live area until the whole message can be transformed.
                self.reply.push_str(&clean(&text));
            }
            Event::Delta(Delta::Reasoning(text)) => {
                self.speed.delta(&text);
                if !text.trim().is_empty() {
                    self.doing = None;
                }
                self.thought.push_str(&clean(&text));
                self.print_thought(false);
            }
            Event::Delta(Delta::ToolInput(name)) => self.tool_input = Some(clean(&name)),
            Event::Delta(Delta::Arguments(json)) => self.speed.delta(&json),
            Event::Reply { id, message, usage, time, miss } => {
                self.tool_input = None;
                self.speed.reply(&usage, time);
                self.doing = None;
                self.reply = String::new();
                self.reply_shown.clear();
                self.print_thought(true);
                if let Message::Assistant(message) = message.as_ref() {
                    let text = reply_markdown(message);
                    let shown = self.agent.show_reply(ShownReply {
                        markdown: &text, id, has_tool_calls: message.tool_calls().next().is_some(),
                        replay_before: None,
                    });
                    self.add_reply(text, shown, message.tool_calls().next().is_some());
                }
                if let Some(used) = usage.context_tokens() {
                    self.context = Some((used, self.setup.context_window()));
                }
                self.cached = status::cached(&usage);
                if let Some(miss) = miss {
                    self.note(&status::missed(&miss), Style::new().fg(Color::Yellow));
                }
            }
            // The bar has the cost from the host.
            Event::Used { .. } => {}
            Event::ToolStart(call) => {
                let about = self.agent.show(&call).shortened(LINE_CHARS);
                self.running.push((call, about, Instant::now()));
            }
            Event::BecameJob { call, output, .. } => {
                self.running.retain(|(running, _, _)| running.id != call.id);
                let error = output.is_error;
                let color = if error { Color::Red } else { Color::Green };
                self.add_tool(&call, Style::new().fg(color), shown(output), error);
            }
            Event::ToolEnd { call, output } => {
                if call.function.name.as_str() == reload::TOOL_NAME && !output.is_error {
                    let quick = call.function.arguments.get("quick").is_some_and(|value| value.as_bool() == Some(true));
                    match reload::build(&self.setup.cwd) {
                        // What the user asked for stays.
                        Ok(_) if self.reload.as_ref().is_some_and(|reload| !reload.by_model) => {}
                        Ok(build) => self.reload = Some(Reload { build, quick, all: false, force: false, by_model: true, only_ghost: false }),
                        Err(error) => self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                    }
                }
                self.running.retain(|(running, _, _)| running.id != call.id);
                self.branch = status::branch(&self.setup.cwd);
                let error = output.is_error;
                let color = if error { Color::Red } else { Color::Green };
                self.add_tool(&call, Style::new().fg(color), shown(output), error);
            }
            Event::ShellEnd { command, tell, output } => {
                self.shell = None;
                self.branch = status::branch(&self.setup.cwd);
                let error = output.is_error;
                let color = if error { Color::Red } else { Color::Green };
                self.add_shell(&command, tell, Style::new().fg(color), &output.text, error);
                self.try_after_stop();
            }
            Event::Retry { attempt, wait, error } => {
                self.tool_input = None;
                self.speed.drop_reply();
                self.reply.clear();
                self.reply_shown.clear();
                self.thought.clear();
                self.doing = None;
                self.retry(wait, attempt, &error);
            }
            Event::Compacting => {
                // Also when a compact asked for during work runs after it, with
                // nothing else showing that it is going on.
                self.start_working();
                self.doing = Some(if self.leaving.is_some() { "Summing up the branch" } else { "Summing up the conversation" });
            }
            Event::Left { summary, waiting } => self.left(summary, waiting),
            Event::Compacted { before, after, why } => {
                self.doing = None;
                self.context = Some((after, self.setup.context_window()));
                let size = |tokens: u64| if tokens < 1000 { "<1k".into() } else { format!("{}k", tokens / 1000) };
                let why = match why {
                    Why::Full | Why::Asked => "",
                    Why::Model => " as the model asked",
                    Why::Forgotten => " after a long break",
                    Why::NewTask => " for a new task",
                };
                self.note(&format!("Summed up the conversation{why}: {} → {} tokens.", size(before), size(after)), dim());
            }
            Event::Warning(text) => self.note(&text, Style::new().fg(Color::Yellow)),
            Event::Note(text) => self.note(&text, dim()),
            Event::Restart(binary) => {
                if self.restart.is_none() && !self.is_free() {
                    self.note("Another session installed a new Odla. This one reloads once it is free.", dim());
                }
                self.restart = Some((binary, false));
            }
            Event::SetModel { name, done } => {
                self.after_stop = Some(AfterStop::Model(ModelSwitch { name, tell: Some(done), go_on: false }));
                self.try_after_stop();
            }
            Event::Status { extension, text: Some(text) } => drop(self.statuses.insert(extension, text)),
            Event::Status { extension, text: None } => drop(self.statuses.remove(extension)),
            Event::Title { extension, title: Some(title) } => self.title = Some((extension, clean(&title).replace('\n', " "))),
            Event::Title { extension, title: None } => drop(self.title.take_if(|(from, _)| *from == extension)),
            Event::Dialog { id, step: Step::Open } => {
                let (width, height) = terminal::size().unwrap_or((80, 24));
                let area = dialog::area(width, height);
                // It came just as this one was brought back, so that stays aside.
                self.parked.extend(self.dialog.take());
                self.dialog = Some(dialog::Open::new(id, area));
                self.dialog_shown = None;
                self.agent.send(Command::Dialog { id, input: DialogInput::Resize(area) });
            }
            Event::Dialog { id, step: Step::Close } => {
                self.parked.retain(|open| open.id != id);
                if self.dialog.take_if(|open| open.id == id).is_some() {
                    self.dialog_shown = None;
                }
            }
            Event::Dialog { id, step } => if let Some(open) = self.dialog.iter_mut().chain(&mut self.parked).find(|open| open.id == id) {
                match step {
                    Step::Show(view) => open.view = view,
                    Step::Parkable => open.parks = true,
                    Step::Picture => {
                        let picture = super::picture::png(&open.lines(), open.area.width);
                        self.agent.send(Command::Dialog { id, input: DialogInput::Picture(picture) });
                    }
                    // Done when the key was pressed.
                    Step::Open | Step::Parked(_) | Step::Close => {}
                }
            },
            Event::Panel { extension, key, panel } => self.panels.set(extension, key, panel),
            Event::Exit => self.quit = true,
            Event::Idle(outcome) => {
                if self.leaving.take().is_some() {
                    self.unstash();
                }
                self.speed.drop_reply();
                self.print_thought(true);
                let partial = std::mem::take(&mut self.reply);
                self.reply_shown.clear();
                self.tool_input = None;
                self.add_reply(partial, None, false);
                self.doing = None;
                self.running.clear();
                if outcome != Outcome::Done && self.reload.take_if(|reload| reload.by_model).is_some() {
                    self.note("Reload request cancelled.", dim());
                }
                match outcome {
                    Outcome::Done => {}
                    Outcome::Aborted => self.note("Stopped.", Style::new().fg(Color::Yellow)),
                    Outcome::Failed(error) => self.note(&error, Style::new().fg(Color::Red)),
                }
                self.working = (!self.pending.is_empty()).then(Instant::now);
                self.try_after_stop();
                if self.working.is_none() {
                    self.setup.shared.host.foreground_idle();
                    // Give unused heap pages back to Linux while we wait for input.
                    #[cfg(all(target_os = "linux", target_env = "gnu"))]
                    // SAFETY: malloc_trim is thread-safe and zero requests no padding.
                    unsafe { libc::malloc_trim(0); }
                    if (!self.editor.is_empty() || self.stash.is_some()) && self.reload.take_if(|reload| reload.by_model).is_some() {
                        self.note("Reload skipped to keep your draft. Use /reload or /reload-quick when ready.", dim());
                    }
                    self.try_reload(false);
                }
            }
        }
    }

    fn remove_pending(&mut self, kind: PromptKind, text: &str) {
        if let Some(at) = self.pending.iter().position(|(mode, prompt)| *mode == kind && prompt == text) {
            self.pending.remove(at);
        }
    }
}
