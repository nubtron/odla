//! The agents that work for this one, as a tree above the prompt.

use std::collections::BTreeMap;
use std::time::Duration;

use futures::future::join_all;
use tokio::time::sleep;

use super::tmux::{self, AgentPane, AgentState};
use crate::extension::{Host, agents::{self, Activity}};
use crate::paths;
use crate::view::{Line, Place, Span, Style, View};

const EVERY: Duration = Duration::from_secs(1);
/// How many looks in a row must find nobody at work before the last one. An
/// agent that just got a message does not work yet.
const LOOKS: usize = 3;
const PANEL: &str = "agents";

/// Keep the tree up to date. tmux knows the agents, also after a reload, and is
/// only asked while some work, from each [`Host::look_for_agents`] on.
pub(crate) async fn show(host: Host) {
    let Some(pane) = tmux::pane() else { return };
    let host = host.named(tmux::NAME);
    let dir = paths::run();
    // What the agent before this one showed may no longer be so: the first
    // look below replaces or closes it.
    let mut last: Option<View> = None;
    loop {
        let mut looks = 0;
        while looks < LOOKS {
            let tree = tmux::working_agents(&pane).await.unwrap_or_default();
            looks = if tree.is_empty() { looks + 1 } else { 0 };
            let mut working = Vec::new();
            with_sockets(&tree, &mut working);
            let activities = join_all(working.into_iter().map(|(pane, pid)| {
                let dir = &dir;
                async move { agents::activity(dir, pid, pane).await.map(|activity| (pane, activity)) }
            })).await.into_iter().flatten().collect();
            let mut names = BTreeMap::new();
            named(&tree, &host, &mut names);
            let view = view(&tree, &activities, &names);
            if last.as_ref() != Some(&view) {
                if tree.is_empty() {
                    host.close_panel(PANEL);
                } else {
                    host.panel(PANEL, Place::Above, view.clone());
                }
                last = Some(view);
            }
            sleep(EVERY).await;
        }
        host.agents_may_work().notified().await;
    }
}

fn with_sockets<'a>(tree: &'a [AgentPane], working: &mut Vec<(&'a str, u32)>) {
    for agent in tree {
        if agent.state == AgentState::Working && let Some(pid) = agent.pid {
            working.push((&agent.pane, pid));
        }
        with_sockets(&agent.agents, working);
    }
}

fn view(tree: &[AgentPane], activities: &BTreeMap<&str, Activity>, names: &BTreeMap<String, String>) -> View {
    let mut lines = Vec::new();
    add(&mut lines, tree, activities, names, "");
    if lines.is_empty() { View::default() } else { View::drawing(lines) }
}

/// The names the extensions give the panes in `tree`, by pane id.
fn named(tree: &[AgentPane], host: &Host, names: &mut BTreeMap<String, String>) {
    for agent in tree {
        if let Some(name) = host.pane_name(&agent.pane) {
            names.insert(agent.pane.clone(), name);
        }
        named(&agent.agents, host, names);
    }
}

/// The pane as the line shows it: its id, and its name after it, unless the
/// name is only the kind and task the line already shows.
fn pane_shown(agent: &AgentPane, names: &BTreeMap<String, String>) -> String {
    match names.get(&agent.pane).filter(|name| !name.starts_with(&format!("{} ", agent.kind))) {
        Some(name) => format!(" {} · {} ", agent.pane, name),
        None => format!(" {} ", agent.pane),
    }
}

fn add(lines: &mut Vec<Line>, agents: &[AgentPane], activities: &BTreeMap<&str, Activity>, names: &BTreeMap<String, String>, before: &str) {
    for (at, agent) in agents.iter().enumerate() {
        let (branch, below) = if at + 1 == agents.len() { ("└─ ", "   ") } else { ("├─ ", "│  ") };
        let (state, style) = match agent.state {
            AgentState::Starting => ("starting", Style::DIM),
            AgentState::Working => ("working", Style::WARN),
            AgentState::Done => ("done", Style::GOOD),
            AgentState::Failed => ("failed", Style::BAD),
            AgentState::Idle => ("idle", Style::DIM),
        };
        let strong = |style: Style| Style { bold: true, ..style };
        let mut spans = vec![
            // The lines below an agent dim, the arm that holds it in the accent.
            Span::new(before.to_owned(), Style::DIM),
            Span::new(branch.to_owned(), Style::ACCENT),
            Span::new(agent.kind.clone(), strong(Style::ACCENT)),
            Span::new(pane_shown(agent, names), Style::DIM),
            Span::new(state, strong(style)),
        ];
        if let Some(activity) = activities.get(agent.pane.as_str()) {
            spans.push(Span::new(format!(" ({})", activity.label()), Style::DIM));
        }
        spans.push(Span::new(format!(" · {}", agent.task), Style::PLAIN));
        lines.push(Line(spans));
        add(lines, &agent.agents, activities, names, &format!("{before}{below}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Block, Content};

    fn agent(pane: &str, state: AgentState, agents: Vec<AgentPane>) -> AgentPane {
        AgentPane { pane: pane.into(), pid: Some(123), kind: "scout".into(), task: "look".into(), state, agents }
    }

    fn shown(tree: &[AgentPane], activities: &BTreeMap<&str, Activity>) -> Vec<String> {
        shown_named(tree, activities, &BTreeMap::new())
    }

    fn shown_named(tree: &[AgentPane], activities: &BTreeMap<&str, Activity>, names: &BTreeMap<String, String>) -> Vec<String> {
        let [Block::Lines { lines, wraps: false }] = &view(tree, activities, names).0[..] else { panic!("not a drawing") };
        let text = |span: &Span| match &span.content {
            Content::Text(text) => text.clone(),
            other => panic!("{other:?}"),
        };
        lines.iter().map(|line| line.0.iter().map(text).collect()).collect()
    }

    #[test]
    fn agents_are_below_the_one_that_started_them() {
        let tree = [
            agent("%1", AgentState::Working, vec![agent("%3", AgentState::Done, vec![])]),
            agent("%2", AgentState::Starting, vec![agent("%4", AgentState::Failed, vec![])]),
        ];
        let mut working = Vec::new();
        with_sockets(&tree, &mut working);
        assert_eq!(working, [("%1", 123)]);
        assert_eq!(shown(&tree, &BTreeMap::from([("%1", Activity::Reading)])), [
            "├─ scout %1 working (reading files) · look",
            "│  └─ scout %3 done · look",
            "└─ scout %2 starting · look",
            "   └─ scout %4 failed · look",
        ]);
        // A name that is the kind and task is already on the line; a window is not.
        let names = BTreeMap::from([("%1".to_owned(), "4:chezmoi".to_owned()), ("%3".to_owned(), "scout look".to_owned())]);
        assert_eq!(shown_named(&tree, &BTreeMap::new(), &names)[0], "├─ scout %1 · 4:chezmoi working · look");
        assert_eq!(shown_named(&tree, &BTreeMap::new(), &names)[1], "│  └─ scout %3 done · look");
    }
}
