//! The commands that start with a slash.

use std::sync::Arc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::agent::Command;
use odla_core::model::Effort;
use odla_core::config::Config;
use odla_core::dialog::WaitReason;
use odla_core::session::Session;

use crate::Asked;

use super::{AfterStop, App, Reload, dim, menu, reload, status};
use super::answers::Answers;
use super::approval::Approval;
use super::picker::Picker;
use super::printed::Item;
use super::run::SignIn;
use super::trust::Question;

pub const NO_EFFORT: &str = "Odla sends this model no effort.";

impl App {
    /// Run a built-in command. `false` when there is none with that name.
    pub fn command(&mut self, command: &str) -> anyhow::Result<bool> {
        // These read the settings again, which the user may just have changed.
        if matches!(command.split_whitespace().next(), Some("reload" | "reload-quick" | "model")) && let Some(approval) = Approval::new() {
            self.add(Item::Changes(approval.changes()));
            self.approval = Some((approval, command.to_owned()));
            self.agent.send(Command::UserWait(Some(WaitReason::Approval)));
            return Ok(true);
        }
        self.run_command(command)
    }

    /// Sign in, at once when idle, else once the work has stopped: signing in
    /// takes the prompt, which the work also needs.
    pub fn queue_login(&mut self, login: SignIn) {
        if self.busy() {
            self.note(&format!("Signing in to {} once the work stops.", login.name()), dim());
        }
        self.login = Some(login);
    }

    /// The token count, cache and speed of the last reply, as they were in the status bar.
    fn stats(&self) -> String {
        let mut parts = Vec::new();
        if let Some((used, _)) = self.context {
            parts.push(format!("{} tokens", status::tokens(used)));
        }
        if let Some(percent) = self.cached {
            parts.push(format!("cache {percent}%"));
        }
        if let Some(speed) = self.speed.text() {
            parts.push(speed);
        }
        if parts.is_empty() { "No stats yet.".into() } else { parts.join(" \u{00b7} ") }
    }

    pub fn run_command(&mut self, command: &str) -> anyhow::Result<bool> {
        let (name, argument) = command.trim().split_once(char::is_whitespace).unwrap_or((command.trim(), ""));
        let name = if name == "clear" { "new" } else { name };
        let argument = argument.trim();
        match name {
            "help" => {
                // Headings in cyan, what is named in bold and what it does in the
                // terminal's own foreground: in one grey the sections and the
                // keys could not be told from the explanations.
                let heading = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
                let named = Style::new().add_modifier(Modifier::BOLD);
                let row = |name: &str, about: &str| {
                    Line::from(vec![Span::raw("  "), Span::styled(name.to_owned(), named), Span::raw(format!("  {about}"))])
                };
                let mut lines = vec![Line::styled("Keys", heading)];
                lines.extend(self.keys.bindings().iter().map(|(key, about)| row(key, about)));
                lines.push(row("Esc", "stops the work"));
                lines.push(row("Esc Esc or /tree", "browses branches; Alt+Enter there also sums up the one you leave"));
                lines.push(Line::default());
                lines.push(Line::styled("Typing", heading));
                lines.push(row("!<command>", "runs a command and shows the model its output; !!<command> does not show it"));
                lines.push(row("/<skill> <what to do>", "uses a skill"));
                lines.push(row("Tab", "completes a name after /"));
                lines.push(Line::default());
                lines.push(Line::styled("Commands", heading));
                for (name, about) in menu::COMMANDS {
                    let about = if *name == "reply" {
                        "Answer the last reply part by part, with each part quoted above its answer"
                    } else {
                        about
                    };
                    lines.push(row(&format!("/{name}"), about));
                }
                let commands = self.agent.commands();
                if !commands.is_empty() {
                    lines.push(Line::default());
                    lines.push(Line::styled("Commands from extensions", heading));
                    for command in commands {
                        lines.push(row(&format!("/{}", command.name), command.about));
                    }
                }
                self.add(Item::List(lines));
            }
            "quit" | "exit" => self.quit = true,
            "new" => {
                if self.busy() {
                    self.stop_for(AfterStop::New);
                    self.note("New session once the work stops.", dim());
                } else {
                    self.start_new()?;
                }
            }
            "context" => self.list_context(),
            "skills" => self.list_skills(),
            "login" => {
                anyhow::ensure!(argument.is_empty(), "Use /login alone, or /mcp login <server> for an MCP server.");
                self.queue_login(SignIn::ChatGpt);
            }
            "mcp" => match argument.split_once(char::is_whitespace) {
                Some(("login", server)) => self.queue_login(SignIn::Server(Arc::clone(self.setup.shared.server(server.trim())?))),
                Some(("logout", server)) => {
                    let was = self.setup.shared.server(server.trim())?.logout()?;
                    self.note(if was { "Signed out." } else { "There was no sign-in." }, dim());
                }
                _ if argument.is_empty() => self.pick_servers(),
                // One server name on its own opens what can be done with it.
                _ => {
                    let server = Arc::clone(self.setup.shared.server(argument)?);
                    let row = self.server_row(&server);
                    self.picker = Some(Picker::server_actions(&row));
                }
            },
            "trust" => {
                self.question = Some(Question::new(&self.setup));
                self.agent.send(Command::UserWait(Some(WaitReason::Trust)));
            }
            "resume" => self.pick(Asked::default())?,
            "tree" => {
                let nodes = if self.session.exists() { Session::tree(&self.session)? } else { Vec::new() };
                if nodes.is_empty() {
                    self.note("No messages in this session yet.", dim());
                } else {
                    self.picker = Some(Picker::tree(nodes));
                }
            }
            "reply" => {
                self.answers = Answers::new(self.printed.last_reply());
                if self.answers.is_none() {
                    self.note("There is no reply to answer yet.", dim());
                }
            }
            "stats" => {
                anyhow::ensure!(argument.is_empty(), "Use /stats alone.");
                self.note(&self.stats(), dim());
            }
            "jobs" => match argument.strip_prefix("stop").map(|number| number.trim().parse()) {
                Some(Ok(number)) => {
                    anyhow::ensure!(self.setup.shared.host.stop_job(number), "There is no background job {number}.");
                    self.note(&format!("Stopping background job {number}."), dim());
                }
                None if argument.is_empty() => self.note(&self.setup.shared.host.list_jobs(), dim()),
                _ => anyhow::bail!("Use /jobs or /jobs stop <number>."),
            },
            "compact" => {
                if self.working.is_some() {
                    self.note("Summing up once the work stops.", dim());
                }
                self.agent.send(Command::Compact);
                self.start_working();
            }
            "retry" => {
                anyhow::ensure!(argument.is_empty(), "Use /retry alone.");
                if self.busy() {
                    self.stop_for(AfterStop::Retry);
                } else {
                    self.agent.send(Command::Retry);
                    self.start_working();
                }
            }
            "reload" | "reload-quick" => {
                anyhow::ensure!(matches!(argument, "" | "all" | "force"), "Use /{name}, /{name} all or /{name} force.");
                let force = argument == "force";
                let build = reload::build(&self.setup.cwd)?;
                self.reload = Some(Reload { build, quick: name == "reload-quick", all: argument == "all", force, by_model: false, only_ghost: false });
                if force {
                    if self.shell.is_some() {
                        self.agent.send(Command::StopShell);
                    }
                    self.stop();
                }
                self.try_reload(false);
            }
            "sleep" => self.sleepy = Some(true),
            // Neither an ID nor a role: search for it, as pi does.
            "model" if argument.is_empty() || Config::load()?.model(argument).is_err() => self.pick_model(argument)?,
            "model" => self.switch_model(argument)?,
            // Sending any command brings it back.
            "unstash" => {
                if self.stash.is_none() {
                    self.note("There is no stashed prompt.", dim());
                }
            }
            "effort" => {
                let levels = &self.setup.efforts;
                anyhow::ensure!(!levels.is_empty(), NO_EFFORT);
                let effort = argument.parse().ok().filter(|effort| levels.contains(effort));
                self.set_effort(effort.ok_or_else(|| anyhow::anyhow!("Use /effort {}.", Effort::list(levels)))?);
            }
            _ if self.agent.commands().iter().any(|command| command.name == name) => {
                self.agent.send(Command::Run { name: name.into(), arguments: argument.into() });
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
