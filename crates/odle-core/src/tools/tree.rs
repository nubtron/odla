//! The agents that work for this one, as a tree above the prompt.

use std::time::Duration;

use tokio::time::sleep;

use super::tmux::{self, AgentPane, AgentState};
use crate::extension::Host;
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
    // What the agent before this one showed may no longer be so.
    let mut last = None;
    loop {
        let mut looks = 0;
        while looks < LOOKS {
            let tree = tmux::working_agents(&pane).await.unwrap_or_default();
            looks = if tree.is_empty() { looks + 1 } else { 0 };
            if last.as_ref() != Some(&tree) {
                if tree.is_empty() {
                    host.close_panel(PANEL);
                } else {
                    host.panel(PANEL, Place::Above, view(&tree));
                }
                last = Some(tree);
            }
            sleep(EVERY).await;
        }
        host.agents_may_work().notified().await;
    }
}

fn view(tree: &[AgentPane]) -> View {
    let mut lines = Vec::new();
    add(&mut lines, tree, "");
    View::drawing(lines)
}

fn add(lines: &mut Vec<Line>, agents: &[AgentPane], before: &str) {
    for (at, agent) in agents.iter().enumerate() {
        let (branch, below) = if at + 1 == agents.len() { ("└─ ", "   ") } else { ("├─ ", "│  ") };
        let (state, style) = match agent.state {
            AgentState::Starting => ("starting", Style::DIM),
            AgentState::Working => ("working", Style::WARN),
            AgentState::Done => ("done", Style::GOOD),
            AgentState::Failed => ("failed", Style::BAD),
            AgentState::Idle => ("idle", Style::DIM),
            AgentState::Ended => ("ended", Style::DIM),
        };
        let strong = |style: Style| Style { bold: true, ..style };
        lines.push(Line(vec![
            // The lines below an agent dim, the arm that holds it in the accent.
            Span::new(before.to_owned(), Style::DIM),
            Span::new(branch.to_owned(), Style::ACCENT),
            Span::new(agent.kind.clone(), strong(Style::ACCENT)),
            Span::new(format!(" {} ", agent.pane), Style::DIM),
            Span::new(state, strong(style)),
            Span::new(format!(" · {}", agent.task), Style::PLAIN),
        ]));
        add(lines, &agent.agents, &format!("{before}{below}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Block, Content};

    fn agent(pane: &str, state: AgentState, agents: Vec<AgentPane>) -> AgentPane {
        AgentPane { pane: pane.into(), kind: "scout".into(), task: "look".into(), state, agents }
    }

    fn shown(tree: &[AgentPane]) -> Vec<String> {
        let [Block::Lines { lines, wraps: false }] = &view(tree).0[..] else { panic!("not a drawing") };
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
        assert_eq!(shown(&tree), [
            "├─ scout %1 working · look",
            "│  └─ scout %3 done · look",
            "└─ scout %2 starting · look",
            "   └─ scout %4 failed · look",
        ]);
    }
}
