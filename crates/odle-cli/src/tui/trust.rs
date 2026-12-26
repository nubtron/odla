//! The question whether to trust a project, at the start and for `/trust`.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use odle_core::trust;

use super::{cut, dim, home_relative, text::clean};
use crate::Setup;

struct Choice {
    label: String,
    trusted: bool,
    /// The directory to remember it for; `None` is until odle ends.
    at: Option<PathBuf>,
}

pub struct Question {
    about: Vec<String>,
    choices: Vec<Choice>,
    at: usize,
}

pub enum Answer {
    /// Not yet.
    Wait,
    /// Leave it as it was.
    Cancel,
    Given,
}

impl Question {
    pub fn new(setup: &Setup) -> Self {
        let root = trust::root(&setup.cwd);
        let mut about = vec![match setup.trust {
            Some(true) => format!("{} is trusted.", home_relative(&root)),
            Some(false) => format!("{} is not trusted.", home_relative(&root)),
            None => format!("Do you trust {}?", home_relative(&root)),
        }];
        let files = files(setup);
        if !files.is_empty() {
            about.push(format!("It has {files}."));
        }
        about.push("These tell the model what to do, and it runs commands as you.".into());

        let choice = |label: String, trusted, at| Choice { label, trusted, at };
        let mut choices = vec![choice("Trust".into(), true, Some(root.clone()))];
        let home = std::env::var_os("HOME").map(PathBuf::from).and_then(|home| home.canonicalize().ok());
        // All of one's home, with its downloads, is too much to trust at once.
        if let Some(parent) = root.parent().filter(|parent| !home.is_some_and(|home| home.starts_with(parent))) {
            choices.push(choice(format!("Trust everything in {}", home_relative(parent)), true, Some(parent.into())));
        }
        choices.push(choice("Trust, only this time".into(), true, None));
        choices.push(choice("Do not trust".into(), false, Some(root)));
        choices.push(choice("Do not trust, only this time".into(), false, None));
        Self { about, choices, at: 0 }
    }

    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let about = self.about.iter().map(|line| Line::raw(clean(line)));
        let choices = self.choices.iter().enumerate().map(|(at, choice)| {
            let style = if at == self.at { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            Line::styled(format!("  {}", clean(&choice.label)), style)
        });
        let keys = Line::styled("Up and Down choose, Enter confirms, Esc decides later", dim());
        about.chain(choices).chain([keys]).map(|line| cut(line, width)).collect()
    }

    /// Changes `setup` once there is an answer. An error means that the answer
    /// counts now but could not be saved.
    pub fn key(&mut self, key: KeyEvent, setup: &mut Setup) -> anyhow::Result<Answer> {
        if !key.modifiers.is_empty() {
            return Ok(Answer::Wait);
        }
        match key.code {
            KeyCode::Up => self.at = self.at.saturating_sub(1),
            KeyCode::Down => self.at = (self.at + 1).min(self.choices.len() - 1),
            KeyCode::Esc => return Ok(Answer::Cancel),
            KeyCode::Enter => {
                let choice = &self.choices[self.at];
                setup.trust = Some(choice.trusted);
                if let Some(at) = &choice.at {
                    trust::save(&setup.cwd, at, choice.trusted)?;
                }
                return Ok(Answer::Given);
            }
            _ => {}
        }
        Ok(Answer::Wait)
    }
}

/// The project's files that need trust, for a sentence.
pub fn files(setup: &Setup) -> String {
    let root = trust::root(&setup.cwd);
    let files = trust::files(&setup.cwd);
    let names: Vec<String> = files.iter().map(|path| path.strip_prefix(&root).unwrap_or(path).display().to_string()).collect();
    names.join(", ")
}
