//! The commands and skills offered while the name after a `/` is typed.

use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::extension::CommandSpec;
use odla_core::skills;

use super::text::clean;
use super::{cut, dim};

const ROWS: usize = 8;
const COMMANDS: &[(&str, &str)] = &[
    ("new", "Start a new session"),
    ("clear", "Start a new session (alias for /new)"),
    ("tree", "Browse and branch this session (Esc Esc)"),
    ("reply", "Answer the last reply part by part"),
    ("retry", "Reply again without adding a prompt"),
    ("resume", "Choose a session to continue"),
    ("fork-tmux", "Go on in a copy of this session too, in a new tmux pane"),
    ("reload", "Rebuild and install Odla, then reopen this session once free (all, force)"),
    ("reload-quick", "The same with a less optimised build, in seconds (all, force)"),
    ("sleep", "Take less memory until the next key or message"),
    ("jobs", "List what runs in the background, or stop one: stop <number>"),
    ("diff", "Show the uncommitted changes in a tmux popup"),
    ("log", "Show the whole session in a tmux popup"),
    ("compact", "Sum up the conversation to free context"),
    ("model", "Choose a model or type its provider/model ID"),
    ("effort", "Change how much the model thinks, such as high"),
    ("mcp", "Choose an MCP server, or sign in: login <server>"),
    ("skills", "List the skills"),
    ("trust", "Choose whether to use this project's instructions and skills"),
    ("unstash", "Bring back the stashed prompt"),
    ("quit", "Exit"),
];

/// The arguments `/reload` and `/reload-quick` take, offered once a space
/// follows the name: what each does belongs there, in full words, where the
/// name is chosen.
const RELOAD_ARGUMENTS: &[(&str, &str)] = &[
    ("all", "Build once, then reload every open session, each once it is free"),
    ("force", "Stop this session's work at once instead of waiting until it is free"),
];

struct Item {
    name: String,
    about: String,
}

pub struct Menu {
    items: Vec<Item>,
    /// The arguments of `command`, while those are shown instead of the names.
    arguments: Vec<Item>,
    command: String,
    arguing: bool,
    /// The items that match what is typed, best first.
    matches: Vec<usize>,
    at: usize,
    /// Closed by the user, until another name is started.
    closed: bool,
}

impl Menu {
    /// Reads the skills once, so they are not read again on every key.
    pub fn new(cwd: &Path, trusted: bool, more: &[CommandSpec]) -> Self {
        let mut items: Vec<Item> =
            COMMANDS.iter().copied().chain(more.iter().map(|command| (command.name, command.about))).map(|(name, about)| Item { name: name.into(), about: about.into() }).collect();
        for skill in skills::load(cwd, trusted).found {
            // A command wins over a skill with its name.
            if items.iter().all(|item| item.name != skill.name) {
                items.push(Item { name: skill.name, about: clean(&skill.description) });
            }
        }
        let arguments = RELOAD_ARGUMENTS.iter().copied().map(|(name, about)| Item { name: name.into(), about: about.into() }).collect();
        Self { items, arguments, command: String::new(), arguing: false, matches: Vec::new(), at: 0, closed: false }
    }

    /// Show what matches `typed`: that very name, then names that start with
    /// it, then names that contain it.
    pub fn filter(&mut self, typed: &str) {
        self.arguing = false;
        let items = &self.items;
        self.matches = (0..items.len()).filter(|at| items[*at].name.contains(typed)).collect();
        self.matches.sort_by_key(|at| (items[*at].name != typed, !items[*at].name.starts_with(typed)));
        self.at = 0;
    }

    /// Show what matches `typed` of the arguments of `command`, as `filter`
    /// does for names.
    pub fn filter_argument(&mut self, command: &str, typed: &str) {
        self.arguing = true;
        self.command = command.into();
        let items = &self.arguments;
        self.matches = (0..items.len()).filter(|at| items[*at].name.contains(typed)).collect();
        self.matches.sort_by_key(|at| (items[*at].name != typed, !items[*at].name.starts_with(typed)));
        self.at = 0;
    }

    /// The command whose arguments are shown, if they are.
    pub fn for_command(&self) -> Option<&str> {
        self.arguing.then_some(self.command.as_str())
    }

    fn shown(&self) -> &[Item] {
        if self.arguing { &self.arguments } else { &self.items }
    }

    pub fn is_open(&self) -> bool {
        !self.closed && !self.matches.is_empty()
    }

    pub fn close(&mut self) {
        self.closed = true;
    }

    pub fn up(&mut self) {
        self.at = self.at.saturating_sub(1);
    }

    pub fn down(&mut self) {
        self.at = (self.at + 1).min(self.matches.len().saturating_sub(1));
    }

    /// The name of the marked row.
    pub fn marked(&self) -> Option<&str> {
        self.matches.get(self.at).map(|at| self.shown()[*at].name.as_str())
    }

    /// At most `room` rows, with the marked one among them.
    pub fn lines(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        if !self.is_open() {
            return Vec::new();
        }
        let rows = room.clamp(1, ROWS);
        let first = (self.at + 1).saturating_sub(rows);
        let items = self.shown();
        let label = |item: &Item| if self.arguing { format!("/{} {}", self.command, item.name) } else { format!("/{}", item.name) };
        let shown = self.matches.iter().enumerate().skip(first).take(rows);
        let column = shown.clone().map(|(_, at)| label(&items[*at]).chars().count()).max().unwrap_or_default();
        shown
            .map(|(row, at)| {
                let item = &items[*at];
                let accent = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
                let (mark, style) = if row == self.at { ("→ ", accent) } else { ("  ", Style::new()) };
                let name = Span::styled(format!("{:<column$}", clean(&label(item))), style);
                cut(Line::from(vec![Span::styled(mark, style), name, Span::styled(format!("  {}", item.about), dim())]), width)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(names: &[&str]) -> Menu {
        let items = names.iter().map(|name| Item { name: (*name).into(), about: "about".into() }).collect();
        let arguments = RELOAD_ARGUMENTS.iter().copied().map(|(name, about)| Item { name: name.into(), about: about.into() }).collect();
        Menu { items, arguments, command: String::new(), arguing: false, matches: Vec::new(), at: 0, closed: false }
    }

    fn names(menu: &mut Menu, typed: &str) -> Vec<String> {
        menu.filter(typed);
        menu.matches.iter().map(|at| menu.items[*at].name.clone()).collect()
    }

    #[test]
    fn the_best_match_comes_first() {
        let mut menu = menu(&["gh-stack", "stack-merge", "stack", "other"]);
        assert_eq!(names(&mut menu, "stack"), ["stack", "stack-merge", "gh-stack"]);
        assert_eq!(names(&mut menu, "").len(), 4);
        assert!(names(&mut menu, "etc/hosts").is_empty() && !menu.is_open());
    }

    #[test]
    fn the_marked_row_stays_in_view() {
        let mut menu = menu(&["a", "b", "c", "d"]);
        menu.filter("");
        menu.up();
        assert_eq!(menu.marked(), Some("a"));
        for _ in 0..9 {
            menu.down();
        }
        assert_eq!(menu.marked(), Some("d"));
        let rows: Vec<String> = menu.lines(40, 2).iter().map(ToString::to_string).collect();
        assert_eq!(rows, ["  /c  about", "→ /d  about"]);
        assert_eq!(menu.lines(40, 0).len(), 1);
        menu.close();
        assert!(menu.lines(40, 2).is_empty());
    }

    #[test]
    fn offers_the_reload_arguments_once_the_name_is_typed() {
        let mut menu = menu(&["reload"]);
        menu.filter_argument("reload", "");
        assert_eq!(menu.for_command(), Some("reload"));
        assert_eq!(menu.marked(), Some("all"));
        let rows: Vec<String> = menu.lines(120, 2).iter().map(ToString::to_string).collect();
        assert!(rows[0].contains("/reload all") && rows[0].contains("every open session"), "{rows:?}");
        assert!(rows[1].contains("/reload force") && rows[1].contains("at once"), "{rows:?}");
        menu.filter_argument("reload", "f");
        assert_eq!(menu.marked(), Some("force"));
        menu.filter("reload");
        assert_eq!(menu.for_command(), None);
    }
}
