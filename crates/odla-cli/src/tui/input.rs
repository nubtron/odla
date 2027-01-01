//! What the user types, and who gets it: an overlay, the menu or the editor.

use std::time::{Duration, Instant};

use crossterm::event::{
    Event as Input, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers, MouseEvent,
};
use ratatui::style::{Color, Style};
use odla_core::agent::{Command, PromptKind};
use odla_core::model::Effort;
use odla_core::dialog::Input as DialogInput;
use odla_core::session::Session;
use odla_core::skills;

use super::{AfterStop, App, Front, dialog, dim};
use super::answers::Answers;
use super::commands::NO_EFFORT;
use super::keys::{Action, Binding};
use super::menu::Menu;
use super::picker::{Choice, Picker};
use super::trust::Answer;

impl App {
    pub fn input(&mut self, input: Input) -> anyhow::Result<()> {
        match input {
            Input::Key(key) if key.kind != KeyEventKind::Release => {
                let previous_escape = self.last_escape.take();
                let last_key = self.last_key.replace(Instant::now());
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                if control && key.code == KeyCode::Char('c') {
                    let picking = matches!(self.front(), Some(Front::Picker | Front::Answers));
                    self.interrupt();
                    if picking {
                        self.unstash();
                    }
                    self.update_menu();
                    return Ok(());
                }
                self.quit_asked = false;
                let front = self.front();
                match front {
                    Some(Front::Dialog) => {
                        if self.dialog.as_ref().is_some_and(|open| open.parks)
                            && matches!(self.keys.find(key), Some(Binding::Action(Action::ParkDialog)))
                        {
                            self.park();
                        } else if let Some(open) = &mut self.dialog
                            && let Some(press) = open.key(key, last_key)
                        {
                            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Key(press) });
                        }
                        return Ok(());
                    }
                    Some(Front::Leaving) => {
                        if key.code == KeyCode::Esc {
                            self.stop();
                        }
                        return Ok(());
                    }
                    _ => {}
                }
                // The keys that only change what is shown work also while a
                // prompt of ours waits for an answer, a picker or /reply
                // included: they redraw what is behind it and touch nothing
                // it owns. A dialog of an extension still gets every key.
                if let Some(Binding::Action(action @ (Action::ToggleResults | Action::ToggleThinking | Action::ToggleCompact))) = self.keys.find(key).cloned() {
                    self.act(action);
                    return Ok(());
                }
                if front == Some(Front::Picker) {
                    self.pick_key(key);
                    self.unstash();
                    self.update_menu();
                    return Ok(());
                }
                if front == Some(Front::Answers) {
                    self.answers_key(key);
                    self.unstash();
                    self.update_menu();
                    return Ok(());
                }
                if front == Some(Front::Approval) {
                    self.approval_key(key);
                    return Ok(());
                }
                if front == Some(Front::Question) {
                    self.trust_key(key);
                    return Ok(());
                }
                if self.menu_key(key) {
                    return Ok(());
                }
                match key.code {
                    // One by the model goes with its turn.
                    KeyCode::Esc if self.reload.as_ref().is_some_and(|reload| !reload.by_model || self.working.is_none()) => {
                        self.reload = None;
                        self.note("Reload cancelled.", dim());
                    }
                    KeyCode::Esc if self.shell.is_some() => self.agent.send(Command::StopShell),
                    KeyCode::Esc if self.stop_closes_parked() => self.park(),
                    KeyCode::Esc if self.working.is_none() && self.editor.is_empty() => {
                        if previous_escape.is_some_and(|at| at.elapsed() < Duration::from_millis(500)) {
                            if let Err(error) = self.command("tree") {
                                self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
                            }
                        } else {
                            self.last_escape = Some(Instant::now());
                        }
                    }
                    KeyCode::Esc => self.stop(),
                    _ => match self.keys.find(key).cloned() {
                        // Then it is an ordinary key of the editor, which deletes.
                        Some(Binding::Action(Action::Exit)) if !self.editor.is_empty() => self.editor.key(key),
                        Some(Binding::Action(action)) => self.act(action),
                        Some(Binding::Run(command)) => {
                            self.submit_text(PromptKind::Steering, command);
                            self.unstash();
                        }
                        None => self.editor.key(key),
                    },
                }
                self.update_menu();
            }
            Input::Paste(text) => {
                self.last_escape = None;
                match self.front() {
                    Some(Front::Dialog) => {
                        if let Some(open) = &self.dialog {
                            self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Paste(text) });
                        }
                    }
                    Some(Front::Picker) => {
                        if let Some(picker) = &mut self.picker {
                            picker.paste(&text);
                        }
                    }
                    Some(Front::Answers) => {
                        if let Some(answers) = &mut self.answers {
                            answers.paste(&text);
                        }
                    }
                    Some(Front::Approval | Front::Question | Front::Leaving) => {}
                    None => {
                        self.editor.paste(&text);
                        self.update_menu();
                    }
                }
            }
            Input::Mouse(mouse) => {
                if let Some(event) = self.mouse(mouse)
                    && let Some(open) = &self.dialog {
                    self.agent.send(Command::Dialog { id: open.id, input: event });
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Mouse input in the dialog as last drawn, told as a [`DialogInput`] tells it.
    fn mouse(&mut self, mouse: MouseEvent) -> Option<DialogInput> {
        let kind = dialog::kind(mouse.kind)?;
        let (x, y) = dialog::at(mouse.column, mouse.row, self.dialog_top?, self.dialog_rows)?;
        let last = self.last_key;
        let Some(open) = &mut self.dialog else { return None };
        if !open.mouse(last) {
            return None;
        }
        Some(DialogInput::Mouse { kind, x, y })
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Submit => self.submit(PromptKind::Steering),
            Action::FollowUp => self.submit(PromptKind::FollowUp),
            Action::Newline => self.editor.newline(),
            Action::Recall => self.agent.send(Command::CancelSteering),
            Action::NextEffort => self.next_effort(),
            Action::Stash => self.toggle_stash(),
            Action::PasteImage => self.paste_image = true,
            Action::ToggleResults => {
                self.setup.shared.shows.results ^= true;
                self.setup.sync_fork_arguments();
                self.reflow_at = Some(Instant::now());
            }
            Action::ToggleThinking => {
                self.setup.shared.shows.thinking ^= true;
                self.setup.sync_fork_arguments();
                self.reflow_at = Some(Instant::now());
            }
            Action::ToggleCompact => {
                self.setup.shared.shows.compact ^= true;
                self.setup.sync_fork_arguments();
                self.setup.shared.host.set_compact_view(self.setup.shared.shows.compact);
                self.reflow_at = Some(Instant::now());
            }
            Action::ParkDialog => self.park(),
            Action::Exit => self.quit = true,
        }
    }

    /// Match the menu to what is in the editor.
    pub fn update_menu(&mut self) {
        match self.editor.naming() {
            Some(name) => self.menu.get_or_insert_with(|| Menu::new(&self.setup.cwd, self.setup.trusted(), self.agent.commands())).filter(name),
            None => match self.editor.arguing().map(|(name, argument)| (name.to_owned(), argument.to_owned())) {
                // The commands whose arguments are worth offering by name, with what each takes.
                Some((ref command, ref argument)) if matches!(command.as_str(), "reload" | "reload-quick" | "effort" | "jobs") => {
                    let items = match command.as_str() {
                        "effort" => self.setup.efforts.iter().map(|effort| (effort.name().to_owned(), if *effort == self.setup.effort { "the level in use".to_owned() } else { String::new() })).collect(),
                        "jobs" => vec![("stop".to_owned(), "Stop a background job, then its number".to_owned())],
                        _ => [("all", "Build once, then reload every open session, each once it is free"), ("force", "Stop this session's work at once instead of waiting until it is free")].into_iter().map(|(name, about)| (name.to_owned(), about.to_owned())).collect(),
                    };
                    self.menu.get_or_insert_with(|| Menu::new(&self.setup.cwd, self.setup.trusted(), self.agent.commands())).filter_argument(command, argument, items)
                }
                _ => self.menu = None,
            },
        }
    }

    /// Let an open menu use `key`. `false` when the key is not for it.
    fn menu_key(&mut self, key: KeyEvent) -> bool {
        let Some(menu) = self.menu.as_mut().filter(|menu| menu.is_open() && key.modifiers.is_empty()) else {
            return false;
        };
        match key.code {
            KeyCode::Up => menu.up(),
            KeyCode::Down => menu.down(),
            KeyCode::Esc => menu.close(),
            // Enter sends a name, or an argument, that is complete.
            KeyCode::Enter if menu.marked() == self.editor.naming() => return false,
            KeyCode::Enter if self.editor.arguing().is_some_and(|(_, typed)| menu.marked() == Some(typed)) => return false,
            KeyCode::Tab | KeyCode::Enter => {
                let name = menu.marked().unwrap_or_default().to_owned();
                let command = menu.for_command().map(str::to_owned);
                self.menu = None;
                // `stop` is followed by a number that is still to type.
                self.editor.set(&match command.as_deref() {
                    Some("jobs") => format!("/jobs {name} "),
                    Some(command) => format!("/{command} {name}"),
                    None => format!("/{name} "),
                });
                // These show something without an argument, so they need no second key.
                if matches!(name.as_str(), "model" | "mcp") {
                    match self.command(&name) {
                        // Empty list: leave /model ready for a full ID.
                        Ok(_) if name == "model" && !matches!(self.front(), Some(Front::Picker | Front::Approval)) => {}
                        Ok(_) => self.editor.set(""),
                        Err(error) => self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                    }
                    self.unstash();
                }
            }
            _ => return false,
        }
        true
    }

    fn interrupt(&mut self) {
        match self.front() {
            Some(Front::Dialog) => {
                // It goes at once, whatever the extension does.
                if let Some(open) = self.dialog.take() {
                    self.agent.send(Command::Dialog { id: open.id, input: DialogInput::Cancelled });
                }
            }
            Some(Front::Picker) => drop(self.picker.take()),
            Some(Front::Answers) => drop(self.answers.take()),
            Some(Front::Approval) => {
                drop(self.approval.take());
                self.agent.send(Command::UserWait(None));
            }
            Some(Front::Question) => {
                drop(self.question.take());
                self.agent.send(Command::UserWait(None));
            }
            // Leaving is not interrupted here: Ctrl+C falls through to the
            // editor and the work under it, as it did before.
            Some(Front::Leaving) | None => {
                if !self.editor.is_empty() {
                    self.editor.set("");
                } else if self.shell.is_some() {
                    self.agent.send(Command::StopShell);
                } else if self.stop_closes_parked() {
                    self.park();
                } else if self.working.is_some() {
                    self.stop();
                } else if self.quit_asked {
                    self.quit = true;
                } else {
                    self.quit_asked = true;
                }
            }
        }
    }

    /// Stop the work, and give back the prompts it had not taken up.
    pub fn stop(&mut self) {
        if self.working.is_none() {
            return;
        }
        self.agent.send(Command::Abort);
    }

    pub fn set_effort(&mut self, effort: Effort) {
        self.setup.effort = effort;
        self.setup.sync_fork_arguments();
        self.agent.send(Command::SetEffort(effort));
    }

    /// The next level that the model takes, and after the highest the lowest.
    fn next_effort(&mut self) {
        let levels = &self.setup.efforts;
        match levels.iter().find(|level| **level > self.setup.effort).or(levels.first()) {
            Some(level) => self.set_effort(*level),
            None => self.note(NO_EFFORT, dim()),
        }
    }

    /// Put aside what is typed, or bring it back when nothing is.
    fn toggle_stash(&mut self) {
        let text = self.editor.text();
        if text.trim().is_empty() {
            if self.stash.is_none() {
                self.note("There is no prompt to stash.", dim());
            }
            self.unstash();
        } else if self.stash.is_some() {
            self.note("A prompt is already stashed. It comes back once you send this one.", Style::new().fg(Color::Yellow));
        } else {
            self.stash = Some(text);
            self.editor.set("");
        }
    }

    /// Bring back the stashed prompt, unless that would replace another. While
    /// a picker or /reply is open it waits, as those may put a prompt in the editor.
    pub fn unstash(&mut self) {
        if !matches!(self.front(), Some(Front::Picker | Front::Answers | Front::Leaving)) && self.editor.text().trim().is_empty() && let Some(text) = self.stash.take() {
            self.editor.set(&text);
        }
    }

    fn submit(&mut self, kind: PromptKind) {
        if let Some(text) = self.editor.submit() {
            self.submit_text(kind, text);
            self.unstash();
        }
    }

    fn submit_text(&mut self, kind: PromptKind, text: String) {
        self.welcome = None;
        self.peek = false;
        if let Some(command) = text.strip_prefix('!') {
            let (command, tell) = command.strip_prefix('!').map_or((command, true), |command| (command, false));
            let command = command.trim().to_owned();
            if !command.is_empty() {
                if self.shell.is_some() {
                    // With a key for the command, there may be a draft.
                    if self.editor.is_empty() {
                        self.editor.set(&text);
                    }
                    return self.note("Another command is running. Esc stops it.", Style::new().fg(Color::Yellow));
                }
                self.shell = Some((command.clone(), tell));
                return self.agent.send(Command::Shell { command, tell });
            }
        }
        if let Some(command) = text.strip_prefix('/')
            // A path such as /etc/hosts is not a command.
            && !command.split_whitespace().next().unwrap_or_default().contains('/')
        {
            match self.command(command) {
                Ok(true) => return,
                Ok(false) if skills::is_call(&self.setup.cwd, self.setup.trusted(), &text) => {}
                Ok(false) => {
                    let name = command.split_whitespace().next().unwrap_or_default();
                    return self.note(&format!("There is no command or skill /{name}. Try /help."), Style::new().fg(Color::Red));
                }
                Err(error) => return self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
            }
        }
        self.send(kind, text);
    }

    pub fn send(&mut self, kind: PromptKind, text: String) {
        self.start_working();
        self.pending.push((kind, text.clone()));
        self.agent.send(match kind {
            PromptKind::Steering => Command::Prompt(text),
            PromptKind::FollowUp | PromptKind::Wake => Command::Queue(text),
        });
    }

    /// Put the dialog in front aside, or bring back the last one.
    fn park(&mut self) {
        let (id, parked) = if let Some(open) = self.dialog.take_if(|open| open.parks) {
            let id = open.id;
            self.parked.push(open);
            self.peek = true;
            (id, true)
        } else if self.dialog.is_none() && let Some(open) = self.parked.pop() {
            let id = open.id;
            self.dialog = Some(open);
            (id, false)
        } else {
            return;
        };
        self.dialog_shown = None;
        self.agent.send(Command::ParkDialog { id, parked });
    }

    /// Whether stopping the turn would close a dialog that was put aside, with the
    /// answers so far. Then the keys that stop go back to it first.
    fn stop_closes_parked(&self) -> bool {
        self.working.is_some() && self.parked.last().is_some_and(|open| self.setup.shared.host.dialog_in_turn(open.id))
    }

    fn approval_key(&mut self, key: KeyEvent) {
        let Some(answer) = self.approval.as_mut().and_then(|(approval, _)| approval.key(key)) else { return };
        let Some((_, command)) = self.approval.take() else { return };
        self.agent.send(Command::UserWait(None));
        if let Err(error) = answer.and_then(|()| self.run_command(&command)) {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
    }

    fn trust_key(&mut self, key: KeyEvent) {
        let Some(question) = &mut self.question else { return };
        let before = self.setup.trust;
        let result = question.key(key, &mut self.setup);
        if matches!(result, Ok(Answer::Wait)) {
            return;
        }
        self.question = None;
        self.agent.send(Command::UserWait(None));
        if let Err(error) = &result {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
        if self.setup.trust == before {
            return;
        }
        if self.busy() {
            // Restart once the work has stopped, and go on with it there.
            self.stop_for(AfterStop::TrustRestart { before });
            self.note(if self.setup.trusted() { "This project is trusted." } else { "This project is not trusted." }, dim());
            self.show_context(true, true);
            return;
        }
        // The system prompt has the instructions and skills.
        if let Err(error) = Self::agent_config(&self.setup).and_then(|config| self.restart(config).map(|_| ())) {
            self.setup.trust = before;
            return self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
        self.note(if self.setup.trusted() { "This project is trusted." } else { "This project is not trusted." }, dim());
        self.show_context(true, true);
    }

    fn answers_key(&mut self, key: KeyEvent) {
        if (key.code, key.modifiers) == (KeyCode::Esc, KeyModifiers::NONE) {
            return self.keep_answers();
        }
        let kind = match self.keys.find(key) {
            Some(Binding::Action(Action::Submit)) => PromptKind::Steering,
            Some(Binding::Action(Action::FollowUp)) => PromptKind::FollowUp,
            Some(Binding::Action(Action::Newline)) => return self.answers.iter_mut().for_each(Answers::newline),
            _ => return self.answers.iter_mut().for_each(|answers| answers.key(key)),
        };
        let prompt = self.answers.take().map(Answers::prompt).unwrap_or_default();
        if !prompt.is_empty() {
            self.editor.remember(&prompt);
            self.send(kind, prompt);
        }
    }

    /// Close /reply, with what was answered in the editor.
    pub fn keep_answers(&mut self) {
        let prompt = self.answers.take().map(Answers::prompt).unwrap_or_default();
        if !prompt.is_empty() {
            // Recalled prompts may have come there meanwhile.
            let text = self.editor.text();
            self.editor.set(&if text.is_empty() { prompt } else { format!("{prompt}\n\n{text}") });
        }
    }

    fn pick_key(&mut self, key: KeyEvent) {
        let Some(picker) = &mut self.picker else { return };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => self.picker = None,
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some(choice) = picker.selected() else { return };
                self.picker = None;
                let result = match choice {
                    Choice::Session(chosen) => {
                        if self.busy() {
                            self.stop_for(AfterStop::Resume(chosen));
                            self.note("Resuming once the work stops.", dim());
                            Ok(())
                        } else {
                            self.resume_summary(chosen)
                        }
                    }
                    Choice::Leave => Ok(()),
                    Choice::Fork(session) => Session::copy(&session.path, &self.setup.cwd)
                        .and_then(|copy| Session::open(&copy))
                        .and_then(|(session, history)| self.resume(session, history)),
                    Choice::Model { name, .. } => self.switch_model(&name),
                    Choice::Node(node, _) => {
                        if self.busy() {
                            self.stop_for(AfterStop::GoTo(node));
                            self.note("Continuing once the work stops.", dim());
                            Ok(())
                        } else {
                            self.go_to(node, None)
                        }
                    }
                    Choice::Server(row) => {
                        self.picker = Some(Picker::server_actions(&row));
                        Ok(())
                    }
                    Choice::ServerAction(row, action, _) => self.server_action(&row, action),
                };
                if let Err(error) = result {
                    self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
                }
            }
            (KeyCode::Enter, KeyModifiers::ALT) => {
                let Some(Choice::Node(node, _)) = picker.selected() else { return };
                self.picker = None;
                self.leaving = Some(node.clone());
                if self.busy() {
                    self.stop_for(AfterStop::Leave(node));
                } else {
                    self.agent.send(Command::Leave(node));
                    self.start_working();
                }
            }
            _ => picker.key(key),
        }
    }

}
