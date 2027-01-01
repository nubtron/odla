//! What is open, and what can be opened instead: sessions, models, servers and branches.

use std::sync::Arc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::agent::{Agent, Command};
use odla_core::message::Message;
use odla_core::mcp::Server;
use odla_core::model::Effort;
use odla_core::config::{Config, ModelConfig};
use odla_core::context;
use odla_core::dialog::WaitReason;
use odla_core::session::{InUse, Session, Summary, TreeNode, branch_message};
use odla_core::skills;

use crate::{Asked, Setup, context_window, model_infos, not_restored};

use super::run::SignIn;
use super::{App, AfterStop, Front, ModelSwitch, approval, dim, home_relative, trust};
use super::editor::Editor;
use super::picker::{Picker, ServerAction, ServerRow};
use super::printed::Item;
use super::status::Speed;
use super::text::clean;

impl App {
    pub fn open(&mut self, config: odla_core::agent::Config, session: Session, history: Vec<Message>) {
        // What extensions do belongs to the session that is left.
        self.after_stop = None;
        self.setup.shared.host.stop();
        self.statuses.clear();
        self.reply_shown.clear();
        self.title = None;
        self.panels.clear();
        self.dialog = None;
        self.parked.clear();
        self.recent = None;
        self.session = session.path.clone();
        self.agent = Agent::spawn_replaying(config, session, history, |agent, session, history| self.replay(agent, session, history));
        self.context = self.saved_context();
        self.cached = None;
        self.speed = Speed::default();
    }

    /// What the agent knows of the context before its first reply.
    fn saved_context(&self) -> Option<(u64, Option<u64>)> {
        let tokens = self.setup.shared.host.state().context;
        (tokens > 0).then(|| (tokens, self.setup.context_window()))
    }

    /// Open a session with the model and effort it used, or if that cannot be,
    /// with those there are now.
    pub fn resume(&mut self, session: Session, history: Vec<Message>) -> anyhow::Result<()> {
        let asked = std::mem::take(&mut self.asked);
        let Some(used) = session.used.clone() else {
            self.open(Self::agent_config(&self.setup)?, session, history);
            return Ok(());
        };
        let restored = Config::load().and_then(|config| {
            let (model, effort) = asked.or(Some(&used), &config)?;
            let setup = self.setup_with(model, &config, effort)?;
            Ok((Self::agent_config(&setup)?, setup))
        });
        match restored {
            Ok((config, setup)) => {
                self.setup = setup;
                self.open(config, session, history);
            }
            Err(error) => {
                self.open(Self::agent_config(&self.setup)?, session, history);
                self.note(&not_restored(&used, &error), Style::new().fg(Color::Yellow));
            }
        }
        Ok(())
    }

    /// Start a new session, leaving this one.
    pub fn start_new(&mut self) -> anyhow::Result<()> {
        self.open(Self::agent_config(&self.setup)?, self.setup.new_session(), Vec::new());
        self.separator("New session.");
        self.logo(true);
        self.show_context(true, true);
        Ok(())
    }

    /// Go on with the session `chosen`, or show what can be done instead when
    /// another odla has it open.
    pub fn resume_summary(&mut self, chosen: Summary) -> anyhow::Result<()> {
        match Session::open(&chosen.path) {
            Err(error) if error.is::<InUse>() => {
                self.picker = Some(Picker::in_use(chosen));
                Ok(())
            }
            opened => opened.and_then(|(session, history)| self.resume(session, history)),
        }
    }

    /// Stop the work and a running `!` command, to do `action` once stopped.
    pub fn stop_for(&mut self, action: AfterStop) {
        self.after_stop = Some(action);
        if self.shell.is_some() {
            self.agent.send(Command::StopShell);
        }
        if self.working.is_some() {
            self.agent.send(Command::Abort);
        }
    }

    /// The same with another model.
    fn setup_with(&self, model: ModelConfig, config: &Config, effort: Effort) -> anyhow::Result<Setup> {
        Setup::new(model, config, effort, self.setup.cwd.clone(), self.setup.shared.clone(), self.setup.trust)
    }

    /// Show counts at startup; /context names the files and servers behind them.
    pub fn show_context(&mut self, problems: bool, workspace: bool) {
        let files = context::load(&self.setup.cwd, self.setup.trusted());
        let skills = skills::load(&self.setup.cwd, self.setup.trusted());
        let counts = [("Instructions", files.len()), ("Skills", skills.found.len()), ("MCP", self.setup.shared.mcp.iter().count())];
        let counts = counts.into_iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{name}: {n}")).collect::<Vec<_>>().join(" · ");
        if workspace {
            self.add(Item::Workspace {
                path: clean(&home_relative(&self.setup.cwd)).replace('\n', " "),
                branch: self.branch.as_deref().map(clean), counts,
            });
        }
        self.show_problems(&skills.problems);
        let left_out = trust::files(&self.setup);
        if !self.setup.trusted() && !left_out.is_empty() {
            self.note(&format!("Not used, as you do not trust this project: {left_out} (/trust changes that)"), Style::new().fg(Color::Yellow));
        }
        if problems && !self.setup.shared.problems.is_empty() {
            self.note(&self.setup.shared.problems.join("\n"), Style::new().fg(Color::Yellow));
        }
        if problems && let Some(waiting) = approval::waiting() {
            self.add(Item::Changes(waiting));
        }
    }

    pub fn list_context(&mut self) {
        let files = context::load(&self.setup.cwd, self.setup.trusted());
        let servers = self.setup.shared.mcp.iter().map(|server| server.name.as_str()).collect::<Vec<_>>();
        let mut lines = vec![Line::styled(format!("Instructions: {}", files.len()), Color::Cyan)];
        lines.extend(files.iter().map(|file| Line::raw(format!("  {}", clean(&home_relative(&file.path))))));
        let count = skills::load(&self.setup.cwd, self.setup.trusted()).found.len();
        lines.push(Line::styled(format!("Skills: {count}  /skills"), dim()));
        lines.push(Line::styled(format!("MCP servers: {}  /mcp", servers.len()), dim()));
        if !servers.is_empty() {
            lines.push(Line::raw(format!("  {}", clean(&servers.join(", ")))));
        }
        self.add(Item::List(lines));
    }

    fn show_problems(&mut self, problems: &[String]) {
        if !problems.is_empty() {
            self.note(&format!("Skills that cannot be used:\n{}", problems.join("\n")), Style::new().fg(Color::Yellow));
        }
    }

    /// The MCP servers as a list to search, like /model.
    pub fn pick_servers(&mut self) {
        let shared = &self.setup.shared;
        if shared.mcp.is_empty() && shared.other_mcp.is_empty() {
            return self.note(&format!("There are no MCP servers in {}", odla_core::paths::mcp().display()), dim());
        }
        let rows: Vec<ServerRow> = shared.mcp.iter().chain(shared.other_mcp.iter()).map(|server| self.server_row(server)).collect();
        self.picker = Some(Picker::servers(rows));
    }

    pub fn server_row(&self, server: &Arc<Server>) -> ServerRow {
        // The same Arc is in one of the two maps, which says whether this agent gets it.
        let not_for = self.setup.shared.other_mcp.iter().any(|other| Arc::ptr_eq(other, server));
        ServerRow {
            name: server.name.clone(),
            about: server.config.description.as_deref().map(|about| clean(about).split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default(),
            place: clean(&server.place()),
            signed_in: server.is_signed_in(),
            running: server.running(),
            not_for: if not_for { server.config.exclude_agents.clone() } else { Vec::new() },
            needs_sign_in: server.needs_sign_in(),
            failed: server.last_error(),
        }
    }

    /// What the Details of one server in /mcp shows.
    fn server_details(&self, server: &Arc<Server>, row: &ServerRow) -> String {
        let mut text = format!("{}  {}", server.name, server.place());
        if let Some(about) = &server.config.description {
            text += &format!("\n{}", clean(about));
        }
        if !row.not_for.is_empty() {
            text += &format!("\nNot for {}. /mcp login {} signs in for the agents that get it.", row.not_for.join(", "), server.name);
        }
        if row.needs_sign_in {
            text += &format!("\nSign in with /mcp login {}.", server.name);
        } else if row.signed_in {
            text += "\nSigned in.";
        }
        match &row.running {
            Some(tools) => text += &format!("\nRunning, {tools} tools."),
            None => text += "\nIt starts when one of its tools is used, and stops after ten minutes without use.",
        }
        if row.running.is_none()
            && let Some(failed) = &row.failed
        {
            text += &format!("\nIts last start failed: {}", clean(failed));
        }
        text += &format!("\nA call may take {} s.", server.config.timeout().as_secs());
        text
    }

    /// What was chosen for a server in /mcp.
    pub fn server_action(&mut self, row: &ServerRow, action: ServerAction) -> anyhow::Result<()> {
        let server = Arc::clone(self.setup.shared.server(&row.name)?);
        match action {
            ServerAction::SignIn => self.queue_login(SignIn::Server(server)),
            ServerAction::SignOut => {
                let was = server.logout()?;
                self.note(if was { "Signed out." } else { "There was no sign-in." }, dim());
            }
            ServerAction::Tools => match server.tool_list() {
                Some(tools) => {
                    let mut text = format!("{}: {} tools", server.name, tools.len());
                    for (name, about) in &tools {
                        text += &format!("\n  {name}{}", if about.is_empty() { String::new() } else { format!(": {about}") });
                    }
                    self.note(&text, dim());
                }
                None => self.note(&format!("{} is not running now. It starts when one of its tools is used.", server.name), dim()),
            },
            ServerAction::Details => self.note(&self.server_details(&server, row), dim()),
        }
        Ok(())
    }

    pub fn list_skills(&mut self) {
        let skills = skills::load(&self.setup.cwd, self.setup.trusted());
        let mut lines = Vec::new();
        for skill in &skills.found {
            let name = Span::styled(format!("/{}", clean(&skill.name)), Style::new().add_modifier(Modifier::BOLD));
            let about = Span::styled(format!("  {}", clean(&skill.description)), dim());
            lines.push(Line::from(vec![name, about]));
        }
        if lines.is_empty() {
            self.note("There are no skills here. They go in .agents/skills or .claude/skills, here or in your home directory.", dim());
        } else {
            self.add(Item::List(lines));
        }
        self.show_problems(&skills.problems);
    }

    /// `query` is what to search for from the start.
    pub fn pick_model(&mut self, query: &str) -> anyhow::Result<()> {
        let config = Config::load()?;
        let models = config.selectable_models();
        if models.is_empty() {
            self.note("Set selectable_models in init.lua, or use /model <provider/model>.", dim());
        } else {
            // One that is not valid says why when it is chosen.
            let configs: Vec<_> = models.iter().map(|name| config.model(name).ok()).collect();
            let mut infos = model_infos(configs.iter().flatten()).into_iter();
            let windows: Vec<_> = configs.iter().map(|model| context_window(model.as_ref()?, infos.next().flatten().as_ref())).collect();
            let host = &self.setup.shared.host;
            let colors: Vec<_> = models.iter().map(|name| host.provider_color(name.split('/').next().unwrap_or(name))).collect();
            let mut picker = Picker::models(models, &windows, &colors, &self.setup.model.name, config.default_model());
            picker.paste(query);
            self.picker = Some(picker);
        }
        Ok(())
    }

    /// Switch to `name`: at once when idle, else by stopping the work and
    /// going on with it on the new model, as soon as that has stopped.
    pub fn switch_model(&mut self, name: &str) -> anyhow::Result<()> {
        if !self.busy() {
            return self.apply_model(name).map(|_| ());
        }
        // Say why it cannot be used now, not once the work has stopped.
        self.model_setup(name)?;
        let go_on = self.working.is_some();
        self.stop_for(AfterStop::Model(ModelSwitch { name: name.to_owned(), tell: None, go_on }));
        self.note(&format!("Switching to {name}."), dim());
        Ok(())
    }

    /// The setup and agent config for `name`, with the settings as they are now.
    fn model_setup(&self, name: &str) -> anyhow::Result<(Setup, odla_core::agent::Config)> {
        // Read again so edits to init.lua take effect without restarting Odla.
        let config = Config::load()?;
        let model = config.model(name)?;
        let effort = config.default_effort(&model);
        let setup = self.setup_with(model, &config, effort)?;
        let agent = Self::agent_config(&setup)?;
        Ok((setup, agent))
    }

    /// Go on with this session in model `name`, replacing the agent. Gives
    /// whether the conversation waits for a reply, as after a stopped turn.
    fn apply_model(&mut self, name: &str) -> anyhow::Result<bool> {
        let (setup, agent) = self.model_setup(name)?;
        let awaiting = self.restart(agent)?;
        self.setup = setup;
        self.context = self.saved_context();
        self.cached = None;
        self.speed = Speed::default();
        Ok(awaiting)
    }

    /// Do the action waiting for the work to stop, once it has.
    pub fn try_after_stop(&mut self) {
        if self.busy() {
            return;
        }
        let Some(action) = self.after_stop.take() else { return };
        let result = match action {
            AfterStop::Model(switch) => {
                // Without a receiver, the extension no longer waits for it.
                if switch.tell.as_ref().is_some_and(|tell| tell.is_closed()) {
                    return;
                }
                match self.apply_model(&switch.name) {
                    Ok(awaiting) => {
                        if let Some(tell) = switch.tell {
                            let _ = tell.send(Ok(()));
                        }
                        if switch.go_on && awaiting {
                            self.agent.send(Command::Retry);
                            self.start_working();
                        }
                    }
                    Err(error) => match switch.tell {
                        Some(tell) => {
                            let _ = tell.send(Err(error));
                        }
                        None => self.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                    },
                }
                Ok(())
            }
            AfterStop::New => self.start_new(),
            AfterStop::Resume(summary) => self.resume_summary(summary),
            AfterStop::GoTo(node) => self.go_to(node, None),
            AfterStop::Leave(node) => {
                self.leaving = Some(node.clone());
                self.agent.send(Command::Leave(node));
                self.start_working();
                Ok(())
            }
            AfterStop::Retry => {
                self.agent.send(Command::Retry);
                self.start_working();
                Ok(())
            }
            AfterStop::TrustRestart { before } => match Self::agent_config(&self.setup).and_then(|config| self.restart(config)) {
                Ok(awaiting) => {
                    if awaiting {
                        self.agent.send(Command::Retry);
                        self.start_working();
                    }
                    Ok(())
                }
                Err(error) => {
                    self.setup.trust = before;
                    Err(error)
                }
            },
        };
        if let Err(error) = result {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
        }
    }

    /// Go on with the same conversation in an agent with `config`. Gives
    /// whether the conversation waits for a reply, as after a stopped turn.
    pub fn restart(&mut self, config: odla_core::agent::Config) -> anyhow::Result<bool> {
        let (session, history) = if Session::has_header(&self.session) {
            Session::open(&self.session)?
        } else if self.session.exists() {
            (Session::fresh_at(&self.session, &self.setup.cwd), Vec::new())
        } else {
            (self.setup.new_session(), Vec::new())
        };
        let awaiting = match history.last() {
            Some(Message::User { .. }) => true,
            Some(Message::Assistant(reply)) => reply.tool_calls().next().is_some(),
            _ => false,
        };
        // A dialog of the agent being replaced cannot be answered any more.
        self.dialog = None;
        self.parked.clear();
        self.session = session.path.clone();
        self.agent = Agent::spawn(config, session, history);
        if let Some(reason) = match self.front() {
            Some(Front::Approval) => Some(WaitReason::Approval),
            Some(Front::Question) => Some(WaitReason::Trust),
            _ => None,
        } {
            self.agent.send(Command::UserWait(Some(reason)));
        }
        Ok(awaiting)
    }

    pub fn pick(&mut self, asked: Asked) -> anyhow::Result<()> {
        self.asked = asked;
        let sessions = Session::list(&self.setup.cwd)?;
        if sessions.is_empty() {
            self.note("There are no saved sessions in this directory.", dim());
        } else {
            self.picker = Some(Picker::sessions(sessions));
        }
        Ok(())
    }

    /// Go on from `node` of the tree, with the summary of the branch that is left.
    pub fn go_to(&mut self, node: TreeNode, summary: Option<&str>) -> anyhow::Result<()> {
        let config = Self::agent_config(&self.setup)?;
        let (mut session, mut history) = node.select(&self.session)?;
        if let Some(summary) = summary {
            let message = branch_message(summary);
            session.append(&message)?;
            history.push(message);
        }
        self.editor = Editor::new();
        self.note("Continuing from the session tree.", dim());
        self.open(config, session, history);
        if let Some(prompt) = node.prompt {
            self.editor.set(&prompt);
            self.update_menu();
        }
        Ok(())
    }

    /// The branch to leave is summed up, and its agent has ended.
    pub fn left(&mut self, summary: Option<String>, waiting: Vec<String>) {
        let Some(node) = self.leaving.take() else { return };
        self.working = None;
        self.doing = None;
        self.setup.shared.host.foreground_idle();
        if summary.is_none() {
            self.note("There was nothing to sum up.", dim());
        }
        if let Err(error) = self.go_to(node, summary.as_deref()) {
            self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
            // Stay, but that takes an agent too.
            if let Err(error) = Self::agent_config(&self.setup).and_then(|config| self.restart(config).map(|_| ())) {
                self.note(&format!("{error:#}"), Style::new().fg(Color::Red));
            }
        }
        for text in waiting {
            self.agent.send(Command::Wake(text));
        }
        self.unstash();
        self.try_reload(false);
    }
}
