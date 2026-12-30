//! The lists opened by /resume, /model, /mcp and /tree.

use std::time::SystemTime;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use odla_core::session::{Summary, TreeNode};

use super::{cut, dim, status, text::clean, view};

#[derive(Clone)]
pub enum Choice {
    Session(Summary),
    Model { name: String, window: Option<u64>, color: Option<Color>, current: bool, default: bool },
    Node(TreeNode, String),
    /// Of a session that another odla has open: leave it alone, or go on in a copy.
    Leave,
    Fork(Summary),
    /// A row of /mcp, as it was when the list was opened.
    Server(ServerRow),
    /// One thing to do with that server, chosen in the list /mcp opens for it.
    ServerAction(ServerRow, ServerAction, String),
}

/// What /mcp shows of a server. Plain values, so the list is a snapshot: what
/// the server does while it is open does not change its rows.
#[derive(Clone)]
pub struct ServerRow {
    pub name: String,
    /// What it is for, one line, or empty.
    pub about: String,
    /// Where it is: an address, or a program to start.
    pub place: String,
    pub signed_in: bool,
    /// How many tools it offers, if it is running.
    pub running: Option<usize>,
    /// The types of agents that do not get it; empty for those that this one gets.
    pub not_for: Vec<String>,
    /// Whether the user would have to sign in first.
    pub needs_sign_in: bool,
    /// Why its last start failed, if it has not run since.
    pub failed: Option<String>,
}

impl ServerRow {
    /// Those that need the user first, as pi orders them: one waiting for a
    /// sign-in, then one whose last start failed, then running ones, then the
    /// others this agent gets, and last those for other agents.
    fn rank(&self) -> u8 {
        if self.needs_sign_in {
            0
        } else if self.failed.is_some() && self.running.is_none() {
            1
        } else if self.running.is_some() {
            2
        } else if self.not_for.is_empty() {
            3
        } else {
            4
        }
    }

    /// The mark at the left of its row: a filled dot, green when it runs,
    /// yellow when it waits for a sign-in and red when its last start failed;
    /// an empty one when it has not started, as it starts when it is used.
    fn mark(&self) -> (&'static str, Style) {
        if self.running.is_some() {
            ("●", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD))
        } else if self.needs_sign_in {
            ("●", Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        } else if self.failed.is_some() {
            ("●", Style::new().fg(Color::Red).add_modifier(Modifier::BOLD))
        } else {
            ("○", dim())
        }
    }
}

#[derive(Clone, Copy)]
pub enum ServerAction {
    SignIn,
    SignOut,
    Tools,
    Details,
}

pub struct Picker {
    choices: Vec<Choice>,
    visible: Vec<usize>,
    at: usize,
    query: Option<String>,
}

impl Picker {
    fn new(choices: Vec<Choice>, at: usize, query: Option<String>) -> Self {
        Self { visible: (0..choices.len()).collect(), choices, at, query }
    }

    pub fn sessions(sessions: Vec<Summary>) -> Self {
        Self::new(sessions.into_iter().map(Choice::Session).collect(), 0, None)
    }

    /// `windows` has the context window of each, as far as they are known, and
    /// `colors` the colour of each provider, when an extension gives one.
    pub fn models(models: &[String], windows: &[Option<u64>], colors: &[Option<odla_core::view::Color>], current: &str, default: &str) -> Self {
        let at = models.iter().position(|name| name == current).unwrap_or_default();
        let windows = windows.iter().copied().chain(std::iter::repeat(None));
        let colors = colors.iter().copied().chain(std::iter::repeat(None));
        let choices = models.iter().zip(windows).zip(colors).map(|((name, window), color)| Choice::Model {
            name: name.clone(), window, color: color.and_then(view::color), current: name == current, default: name == default,
        }).collect();
        Self::new(choices, at, Some(String::new()))
    }

    pub fn tree(nodes: Vec<TreeNode>) -> Self {
        // Indent at forks only, so long conversations stay readable.
        let root = nodes.len();
        let mut children = vec![Vec::new(); root + 1];
        for (i, node) in nodes.iter().enumerate() {
            children[node.parent.unwrap_or(root)].push(i);
        }
        let mut choices = Vec::new();
        let mut at = 0;
        let mut stack = vec![(root, String::new(), String::new())];
        while let Some((i, prefix, indent)) = stack.pop() {
            if i != root {
                let node = &nodes[i];
                if node.current { at = choices.len(); }
                let marker = if node.current { "● " } else { "  " };
                let label = clean(&node.label).split_whitespace().collect::<Vec<_>>().join(" ");
                choices.push(Choice::Node(node.clone(), format!("{marker}{prefix}{label}")));
            }
            let siblings = &children[i];
            for &child in siblings.iter().rev() {
                let (arm, bar) = if siblings.len() == 1 { ("", "") }
                    else if Some(&child) == siblings.last() { ("└─ ", "   ") }
                    else { ("├─ ", "│  ") };
                stack.push((child, format!("{indent}{arm}"), format!("{indent}{bar}")));
            }
        }
        Self::new(choices, at, Some(String::new()))
    }

    fn filter(&mut self) {
        let query = self.query.as_deref().unwrap_or_default().to_ascii_lowercase();
        self.visible.clear();
        self.at = 0;
        if self.is_search_picker() && !query.trim().is_empty() {
            let mut matches: Vec<_> = self.choices.iter().enumerate().filter_map(|(i, choice)| {
                let text = match choice {
                    Choice::Model { name, .. } => name.to_ascii_lowercase(),
                    Choice::Server(row) => format!("{} {} {}", row.name, row.about, row.place).to_ascii_lowercase(),
                    _ => return None,
                };
                Some((fuzzy(&text, &query)?, i))
            }).collect();
            // Ties stay in the order shown. Keep the ranking until the query changes.
            matches.sort_unstable();
            self.visible.extend(matches.into_iter().map(|(_, i)| i));
            return;
        }
        for (i, choice) in self.choices.iter().enumerate() {
            match choice {
                Choice::Model { current: true, .. } => self.at = i,
                Choice::Node(_, label) if !query.is_empty() && !label.to_ascii_lowercase().contains(&query) => continue,
                _ => {}
            }
            self.visible.push(i);
        }
    }

    /// The MCP servers, those that need the user first.
    pub fn servers(mut rows: Vec<ServerRow>) -> Self {
        rows.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| a.name.cmp(&b.name)));
        Self::new(rows.into_iter().map(Choice::Server).collect(), 0, Some(String::new()))
    }

    /// What can be done with one: sign in or out, see its tools when it runs,
    /// and its details always.
    pub fn server_actions(row: &ServerRow) -> Self {
        let mut actions = Vec::new();
        if row.needs_sign_in {
            actions.push(ServerAction::SignIn);
        }
        if row.signed_in {
            actions.push(ServerAction::SignOut);
        }
        if row.running.is_some() {
            actions.push(ServerAction::Tools);
        }
        actions.push(ServerAction::Details);
        let label = |action: &ServerAction| match action {
            ServerAction::SignIn => "Sign in".to_owned(),
            ServerAction::SignOut => "Sign out".to_owned(),
            ServerAction::Tools => format!("Tools ({}): names and descriptions", row.running.unwrap_or_default()),
            ServerAction::Details => "Details".to_owned(),
        };
        let choices = actions.into_iter().map(|action| Choice::ServerAction(row.clone(), action, label(&action))).collect();
        Self::new(choices, 0, None)
    }

    /// What to do about a session that another odla has open.
    pub fn in_use(session: Summary) -> Self {
        Self::new(vec![Choice::Leave, Choice::Fork(session)], 0, None)
    }

    pub fn selected(&self) -> Option<Choice> {
        Some(self.choices[*self.visible.get(self.at)?].clone())
    }

    fn is_model_picker(&self) -> bool {
        matches!(self.choices.first(), Some(Choice::Model { .. }))
    }

    /// One whose rows are searched and ranked as they are typed, wrapping at the ends.
    fn is_search_picker(&self) -> bool {
        matches!(self.choices.first(), Some(Choice::Model { .. } | Choice::Server(_)))
    }

    pub fn key(&mut self, key: KeyEvent) {
        let last = self.visible.len().saturating_sub(1);
        match key.code {
            KeyCode::Home => self.at = 0,
            KeyCode::End => self.at = last,
            KeyCode::PageUp => self.at = self.at.saturating_sub(10),
            KeyCode::PageDown => self.at = (self.at + 10).min(last),
            KeyCode::Up if key.modifiers.is_empty() => {
                self.at = if self.at == 0 && self.is_search_picker() { last } else { self.at.saturating_sub(1) };
            }
            KeyCode::Down if key.modifiers.is_empty() => {
                self.at = if self.at == last && self.is_search_picker() { 0 } else { (self.at + 1).min(last) };
            }
            KeyCode::Backspace if key.modifiers.is_empty() => {
                if let Some(query) = &mut self.query {
                    query.pop();
                    self.filter();
                }
            }
            KeyCode::Char(ch) if (key.modifiers - KeyModifiers::SHIFT).is_empty() => {
                if let Some(query) = &mut self.query {
                    query.push(ch);
                    self.filter();
                }
            }
            _ => {}
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(query) = &mut self.query {
            query.push_str(text.trim());
            self.filter();
        }
    }

    pub fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let tree = matches!(self.choices.first(), Some(Choice::Node(..)));
        let accent = Style::new().fg(Color::Cyan);
        let bold = accent.add_modifier(Modifier::BOLD);
        let models = self.is_model_picker();
        let servers = matches!(self.choices.first(), Some(Choice::Server(_)));
        let action_server = match self.choices.first() {
            Some(Choice::ServerAction(row, _, _)) => Some(row.name.clone()),
            _ => None,
        };
        let title = match &self.query {
            Some(query) if models => Line::from(vec![
                Span::styled("› ", bold), Span::raw(clean(query)), Span::styled("▏", accent),
                Span::styled(if query.is_empty() { "Filter models…" } else { "" }, dim()),
            ]),
            Some(query) if servers => Line::from(vec![
                Span::styled("MCP servers  › ", bold), Span::raw(clean(query)), Span::styled("▏", accent),
                Span::styled(if query.is_empty() { "type to search" } else { "" }, dim()),
            ]),
            Some(query) if query.is_empty() => Line::from(vec![
                Span::styled("Session tree", bold), Span::styled(" · ", dim()),
                Span::styled("●", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)),
                Span::styled(" current · type to filter · Enter selects · Esc cancels", dim()),
            ]),
            Some(query) => Line::from(vec![
                Span::styled("Session tree", bold), Span::styled(": ", dim()),
                Span::raw(clean(query)), Span::styled("▏", accent),
            ]),
            None if matches!(self.choices.first(), Some(Choice::Leave)) => {
                Line::styled("Another odla has this session open (Enter chooses, Esc cancels)", dim())
            }
            None if action_server.is_some() => {
                Line::styled(format!("MCP server {} (Enter chooses, Esc cancels)", clean(action_server.as_deref().unwrap_or_default())), dim())
            }
            None => Line::styled("Resume a session (Enter opens, Esc cancels)", dim()),
        };
        let mut lines = Vec::new();
        if models && height >= 8 {
            lines.push(Line::styled("─".repeat(width), dim()));
            lines.push(cut(Line::styled("Choose a model", Modifier::BOLD), width));
        }
        lines.push(cut(title, width));
        if tree {
            lines.push(cut(Line::from(vec![
                Span::styled("Alt+Enter", bold),
                Span::styled(" also sums up the branch you leave, for the model", dim()),
            ]), width));
        }
        if servers {
            lines.push(cut(Line::styled("They start when they are used", dim()), width));
        }
        let head = lines.len();
        let limit = if tree { 24 } else if servers { 12 } else { 10 };
        let rows = height.saturating_sub(head + 1).clamp(1, limit);
        let first = self.at.saturating_sub(rows / 2).min(self.visible.len().saturating_sub(rows));
        for (at, &index) in self.visible.iter().enumerate().skip(first).take(rows) {
            let label = match &self.choices[index] {
                Choice::Model { name, window, color, current, default } => {
                    let selected = at == self.at;
                    let name = clean(name);
                    let (provider, id) = name.split_at(name.find('/').map_or(0, |i| i + 1));
                    let mut row = Line::from(vec![
                        Span::styled(if selected { "→ " } else { "  " }, bold),
                        Span::styled(if *current { "✓ " } else { "  " }, Style::new().fg(Color::Green)),
                        Span::styled(provider.to_owned(), color.map_or_else(dim, |color| Style::new().fg(color))),
                        Span::styled(id.to_owned(), if selected { bold } else { Style::new() }),
                    ]);
                    row.spans.extend(window.map(status::window));
                    row.spans.push(Span::styled(if *default { " · default" } else { "" }, dim()));
                    lines.push(cut(row, width));
                    continue;
                }
                Choice::Server(row) => {
                    let selected = at == self.at;
                    let (mark, mark_style) = row.mark();
                    let mut line = Line::from(vec![
                        Span::styled(if selected { "→ " } else { "  " }, bold),
                        Span::styled(format!("{mark} "), mark_style),
                        Span::styled(row.name.clone(), if selected { bold } else { Style::new() }),
                    ]);
                    if !row.about.is_empty() {
                        line.spans.push(Span::styled(format!("  {}", row.about), dim()));
                    }
                    line.spans.push(Span::styled(format!("  {}", row.place), dim()));
                    if row.signed_in {
                        line.spans.push(Span::styled(" · signed in", dim()));
                    } else if row.needs_sign_in {
                        line.spans.push(Span::styled(" · needs sign-in", Style::new().fg(Color::Yellow)));
                    }
                    if let Some(tools) = row.running {
                        line.spans.push(Span::styled(format!(" · running, {tools} tools"), dim()));
                    }
                    if row.failed.is_some() && !row.needs_sign_in && row.running.is_none() {
                        line.spans.push(Span::styled(" · last try failed", Style::new().fg(Color::Red)));
                    }
                    if !row.not_for.is_empty() {
                        line.spans.push(Span::styled(format!(" · not for {}", row.not_for.join(", ")), dim()));
                    }
                    lines.push(cut(line, width));
                    continue;
                }
                Choice::ServerAction(_, _, label) => label.clone(),
                Choice::Node(node, label) => {
                    lines.push(cut(node_line(node, label, at == self.at), width));
                    continue;
                }
                Choice::Leave => "Leave it alone".into(),
                Choice::Fork(_) => "Fork it: go on in a copy with an id of its own".into(),
                Choice::Session(session) => {
                    let title = clean(&session.title).split_whitespace().collect::<Vec<_>>().join(" ");
                    format!("{:>6}  {title}", age(session.modified))
                }
            };
            let (mark, style) = if at == self.at { ("→ ", bold) } else { ("  ", Style::new()) };
            lines.push(cut(Line::styled(format!("{mark}{label}"), style), width));
        }
        if lines.len() == head {
            let empty = if tree { "No matching messages" } else if servers { "No matching servers" } else { "No matching models" };
            lines.push(cut(Line::styled(empty, dim()), width));
        }
        if (models || servers) && lines.len() < height {
            let count = self.visible.len();
            let pos = (self.at + 1).min(count);
            let enter = if servers { "Enter manages" } else { "Enter select" };
            lines.push(cut(Line::styled(format!("{pos}/{count}  ↑↓ move · {enter} · Esc cancel"), dim()), width));
        }
        lines
    }
}

/// One row of the session tree, as stored in [`Picker::tree`]: the marker and
/// branch lines dim or in the accent, the current `●` green, and the label
/// coloured by what it is ([`label_spans`]). The text is the stored one, unchanged.
fn node_line(node: &TreeNode, shown: &str, selected: bool) -> Line<'static> {
    let label = clean(&node.label).split_whitespace().collect::<Vec<_>>().join(" ");
    let after = shown.char_indices().nth(2).map_or(shown.len(), |(at, _)| at);
    let prefix = shown[after..].strip_suffix(&label).unwrap_or_default();
    let mut spans = vec![
        Span::styled(if selected { "→ " } else { "  " }, Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(if node.current { "● " } else { "  " },
            if node.current { Style::new().fg(Color::Green).add_modifier(Modifier::BOLD) } else { Style::new() }),
    ];
    // The arms of a fork in the accent, the lines they hang from dim.
    for ch in prefix.chars() {
        let style = match ch {
            '├' | '└' | '─' => Style::new().fg(Color::Cyan),
            '│' => dim(),
            _ => Style::new(),
        };
        spans.push(Span::styled(ch.to_string(), style));
    }
    spans.extend(label_spans(&label, selected || node.current));
    Line::from(spans)
}

/// A tree label in colours by kind: `You:` cyan, `Odla:` the blue of the model
/// in the status bar, `Tools:` and `!` commands yellow (the counts after a tool
/// name dim), summaries green, `System` red, and whatever an extension woke
/// this with in magenta. Emphasised — the row chosen, or the current one — in bold.
fn label_spans(label: &str, emph: bool) -> Vec<Span<'static>> {
    let bold = |style: Style| if emph { style.add_modifier(Modifier::BOLD) } else { style };
    let plain = |text: &str| Span::styled(text.to_owned(), bold(Style::new()));
    let tag = |text: &str, color: Color| Span::styled(text.to_owned(), bold(Style::new().fg(color)));
    if let Some(rest) = label.strip_prefix("Tools: ") {
        let mut spans = vec![tag("Tools:", Color::Yellow), plain(" ")];
        for (at, item) in rest.split(", ").enumerate() {
            if at > 0 { spans.push(Span::styled(", ", dim())); }
            match item.split_once(" ×") {
                Some((name, count)) => {
                    spans.push(tag(name, Color::Yellow));
                    spans.push(Span::styled(format!(" ×{count}"), dim()));
                }
                None => spans.push(tag(item, Color::Yellow)),
            }
        }
        return spans;
    }
    if matches!(label, "Summary" | "Tool result") {
        return vec![tag(label, if label == "Summary" { Color::Green } else { Color::Yellow })];
    }
    for (name, color) in [("You", Color::Cyan), ("Odla", Color::Rgb(97, 145, 214)), ("Summary of a branch", Color::Green), ("System", Color::Red)] {
        if let Some(rest) = label.strip_prefix(name).and_then(|rest| rest.strip_prefix(": ")) {
            return vec![tag(&format!("{name}:"), color), plain(&format!(" {rest}"))];
        }
    }
    if let Some(command) = label.strip_prefix('!') {
        return vec![tag("!", Color::Yellow), plain(command)];
    }
    // What woke it, as `monitor: CI passed`: the extension that sent it.
    if let Some((who, rest)) = label.split_once(": ").filter(|&(who, _)| !who.is_empty() && !who.contains(' ')) {
        return vec![tag(&format!("{who}:"), Color::Magenta), plain(&format!(" {rest}"))];
    }
    vec![plain(label)]
}

/// Each word can match anywhere. Prefer contiguous text, then the fewest skipped characters.
fn fuzzy(name: &str, query: &str) -> Option<usize> {
    let mut score = 0;
    for word in query.split_whitespace() {
        if name == word || name.rsplit('/').next() == Some(word) { continue; }
        if name.contains(word) {
            score += 1;
            continue;
        }
        let mut rest = name;
        for (i, ch) in word.chars().enumerate() {
            let skip = rest.find(ch)?;
            if i > 0 { score += skip; }
            rest = &rest[skip + ch.len_utf8()..];
        }
        score += 2;
    }
    Some(score)
}

pub(super) fn age(time: SystemTime) -> String {
    let minutes = time.elapsed().unwrap_or_default().as_secs() / 60;
    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m ago"),
        60..1440 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_ranks_matches_and_clearing_it_restores_the_current_model() {
        let models = ["custom/g-p-t", "custom/gpt-mini", "custom/gpt"].map(String::from);
        let mut picker = Picker::models(&models, &[], &[], &models[1], &models[0]);
        picker.paste("GPT cstm");
        assert_eq!(picker.visible, [2, 1, 0]);
        picker.key(KeyCode::Up.into());
        assert_eq!(picker.at, 2);
        picker.key(KeyCode::Down.into());
        assert_eq!(picker.at, 0);
        for _ in 0..8 { picker.key(KeyCode::Backspace.into()); }
        assert_eq!(picker.visible, [0, 1, 2]);
        assert_eq!(picker.at, 1);
    }

    #[test]
    fn a_model_row_has_the_colour_of_its_provider() {
        let models = ["openrouter/muse-ember-1.1".to_owned(), "opencode-go/muse-ember-1.1".to_owned(), "codex/gpt-6.2-sol".to_owned()];
        let violet = odla_core::view::Color::Rgb(170, 110, 210);
        let orange = odla_core::view::Color::Rgb(225, 130, 55);
        let picker = Picker::models(&models, &[], &[Some(violet), Some(orange), None], &models[2], &models[2]);
        let coloured = |provider: &str| {
            picker.lines(80, 12).iter().flat_map(|line| &line.spans).find(|span| span.content == provider).and_then(|span| span.style.fg)
        };
        // The same Ember, told apart by its provider; a provider with no colour stays dim.
        assert_eq!(coloured("openrouter/"), Some(Color::Rgb(170, 110, 210)));
        assert_eq!(coloured("opencode-go/"), Some(Color::Rgb(225, 130, 55)));
        assert_eq!(coloured("codex/"), dim().fg);
    }

    #[test]
    fn tree_labels_keep_their_text_and_colour_each_kind() {
        let text = |spans: &[Span<'static>]| spans.iter().map(|span| span.content.to_string()).collect::<String>();
        let tools = label_spans("Tools: read ×2, bash", false);
        assert_eq!(text(&tools), "Tools: read ×2, bash");
        assert_eq!(tools[0].style.fg, Some(Color::Yellow));
        assert!(tools.iter().any(|span| span.style.fg == dim().fg));
        let you = label_spans("You: make it pretty", true);
        assert_eq!(text(&you), "You: make it pretty");
        assert_eq!(you[0].style.fg, Some(Color::Cyan));
        assert!(you[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(label_spans("Odla: done", false)[0].style.fg, Some(Color::Rgb(97, 145, 214)));
        assert_eq!(text(&label_spans("monitor: CI passed", false)), "monitor: CI passed");
        assert_eq!(label_spans("monitor: CI passed", false)[0].style.fg, Some(Color::Magenta));
    }

    fn row(name: &str, about: &str) -> ServerRow {
        ServerRow { name: name.into(), about: about.into(), place: "x".into(), signed_in: false, running: None, not_for: Vec::new(), needs_sign_in: false, failed: None }
    }

    #[test]
    fn servers_come_those_needing_the_user_first_and_search_finds_what_they_are_for() {
        let mut other = row("looker", "Looks things up");
        other.not_for = vec!["main".into()];
        let mut waiting = row("slack", "");
        waiting.needs_sign_in = true;
        let mut running = row("jira", "Issues");
        running.running = Some(4);
        let mut broken = row("broken", "");
        broken.failed = Some("it crashed".into());
        let mut picker = Picker::servers(vec![other, row("open", ""), waiting, running, broken]);
        let names: Vec<_> = picker.visible.iter().map(|&i| match &picker.choices[i] { Choice::Server(row) => row.name.clone(), _ => unreachable!() }).collect();
        assert_eq!(names, ["slack", "broken", "jira", "open", "looker"]);
        picker.paste("things");
        assert_eq!(picker.visible.len(), 1);
        assert!(matches!(picker.selected(), Some(Choice::Server(row)) if row.name == "looker"));
        picker.key(KeyCode::Up.into());
        assert_eq!(picker.at, 0);
        for _ in 0..6 { picker.key(KeyCode::Backspace.into()); }
        assert_eq!(picker.visible.len(), 5);
        // The mark at the left of a row says how it stands, before its name.
        let marks: Vec<_> = ["slack", "broken", "jira", "open", "looker"].iter().map(|name| {
            let row = picker.choices.iter().find_map(|choice| match choice { Choice::Server(row) if &row.name == name => Some(row), _ => None }).unwrap();
            (*name, row.mark())
        }).collect();
        assert_eq!(marks, [
            ("slack", ("●", Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))),
            ("broken", ("●", Style::new().fg(Color::Red).add_modifier(Modifier::BOLD))),
            ("jira", ("●", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD))),
            ("open", ("○", dim())),
            ("looker", ("○", dim())),
        ]);
        let lines = picker.lines(80, 20);
        let text = |line: &Line<'static>| line.spans.iter().map(|span| span.content.to_string()).collect::<String>();
        assert!(lines.iter().any(|line| text(line).contains("● broken") && text(line).contains("last try failed")));
        assert!(lines.iter().any(|line| text(line).contains("○ open")));
        // What one server can do: no sign-in for a local one that is not running.
        let local = row("local", "");
        let Picker { choices, .. } = Picker::server_actions(&local);
        assert!(matches!(choices.as_slice(), [Choice::ServerAction(_, ServerAction::Details, _)]));
        let waiting = Picker::server_actions(&ServerRow { needs_sign_in: true, running: Some(2), ..row("remote", "") });
        assert_eq!(waiting.choices.len(), 3);
    }
}
