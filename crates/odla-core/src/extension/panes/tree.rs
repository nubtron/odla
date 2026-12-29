//! The agents that work for this one, as a tree above the prompt.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use tokio::time::sleep;

use super::{Connection, AgentPane, AgentState, working_agents};
use crate::extension::{Host, agents::{self, Activity}};
use crate::paths;
use crate::view::{Line, Place, Span, Style, View};

const EVERY: Duration = Duration::from_secs(1);
/// How many looks in a row must find nobody at work before the last one. An
/// agent that just got a message does not work yet.
const LOOKS: usize = 3;
const PANEL: &str = "agents";

/// Poll while any child works, and start again when a pane may have new work.
pub(super) async fn show(host: Host, connection: Arc<Connection>) {
    let dir = paths::run();
    // What the agent before this one showed may no longer be so: the first
    // look below replaces or closes it.
    let mut last: Option<View> = None;
    loop {
        let mut looks = 0;
        while looks < LOOKS {
            let tree = working_agents(&*connection.interface).await.unwrap_or_default();
            looks = if tree.is_empty() { looks + 1 } else { 0 };
            let mut working = Vec::new();
            with_sockets(&tree, &mut working);
            let activities = join_all(working.into_iter().map(|(pane, pid)| {
                let dir = &dir;
                let instance = connection.interface.instance();
                async move { agents::activity(dir, pid, instance, pane).await.map(|activity| (pane, activity)) }
            })).await.into_iter().flatten().collect();
            let view = view(&tree, &activities);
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
        connection.changed.notified().await;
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

fn view(tree: &[AgentPane], activities: &BTreeMap<&str, Activity>) -> View {
    let mut lines = Vec::new();
    add(&mut lines, tree, activities, "");
    if lines.is_empty() { View::default() } else { View::drawing(lines) }
}

fn add(lines: &mut Vec<Line>, agents: &[AgentPane], activities: &BTreeMap<&str, Activity>, before: &str) {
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
            Span::new(format!(" {} ", agent.pane), Style::DIM),
            Span::new(state, strong(style)),
        ];
        if let Some(activity) = activities.get(agent.pane.as_str()) {
            spans.push(Span::new(format!(" ({})", activity.label()), Style::DIM));
        }
        spans.push(Span::new(format!(" · {}", agent.task), Style::PLAIN));
        lines.push(Line(spans));
        add(lines, &agent.agents, activities, &format!("{before}{below}"));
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
        let [Block::Lines { lines, wraps: false }] = &view(tree, activities).0[..] else { panic!("not a drawing") };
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
    }
}
