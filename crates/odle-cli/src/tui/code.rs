//! Which languages have colours.

use ratatui::text::Span;

use super::lua::Lua;
use super::shell::Shell;

pub enum Code {
    Lua(Lua),
    Shell(Shell),
}

impl Code {
    /// For the language of a code block, or the name that a call is shown with.
    pub fn new(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "lua" => Some(Self::Lua(Lua::default())),
            "bash" | "sh" | "shell" | "zsh" | "tmux_run" | "!" | "!!" => Some(Self::Shell(Shell::default())),
            _ => None,
        }
    }

    pub fn line(&mut self, line: &str) -> Vec<Span<'static>> {
        match self {
            Self::Lua(lua) => lua.line(line),
            Self::Shell(shell) => shell.line(line),
        }
    }
}
