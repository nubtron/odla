//! The agents that work for this one, as a tree above the prompt.

use std::sync::Arc;
use std::time::Duration;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use odle_core::tools::tmux::{self, AgentPane, AgentState};
use tokio::sync::{Notify, mpsc};
use tokio::time::sleep;

use super::text::clean;
use super::{cut, dim};

const EVERY: Duration = Duration::from_secs(1);
/// How many looks in a row must find nobody at work before the last one. An
/// agent that just got a message does not work yet.
const LOOKS: usize = 3;
const ROWS: usize = 10;

/// tmux knows the agents, also after a reload, and is only asked while some work.
pub struct Agents {
    start: Arc<Notify>,
    found: mpsc::UnboundedReceiver<Vec<AgentPane>>,
    tree: Vec<AgentPane>,
}

impl Agents {
    pub fn new() -> Self {
        let start = Arc::new(Notify::new());
        let (tx, found) = mpsc::unbounded_channel();
        if let Some(pane) = tmux::pane() {
            tokio::spawn(watch(pane, Arc::clone(&start), tx));
        }
        Self { start, found, tree: Vec::new() }
    }

    /// Some may work from now on.
    pub fn look(&self) {
        self.start.notify_one();
    }

    /// Wait until the tree is another one.
    pub async fn changed(&mut self) {
        match self.found.recv().await {
            Some(tree) => self.tree = tree,
            // Not in tmux.
            None => std::future::pending().await,
        }
    }

    pub fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        add(&mut lines, &self.tree, "", width);
        let most = ROWS.min(height / 3).max(1);
        if lines.len() > most {
            let more = lines.len() - (most - 1);
            lines.truncate(most - 1);
            lines.push(cut(Line::styled(format!("… {more} more agents"), dim()), width));
        }
        lines
    }
}

async fn watch(pane: String, start: Arc<Notify>, found: mpsc::UnboundedSender<Vec<AgentPane>>) {
    let mut last = Vec::new();
    loop {
        start.notified().await;
        let mut looks = 0;
        while looks < LOOKS {
            let tree = tmux::working_agents(&pane).await.unwrap_or_default();
            looks = if tree.is_empty() { looks + 1 } else { 0 };
            if tree != last {
                last.clone_from(&tree);
                if found.send(tree).is_err() {
                    return;
                }
            }
            sleep(EVERY).await;
        }
    }
}

fn add(lines: &mut Vec<Line<'static>>, agents: &[AgentPane], before: &str, width: usize) {
    for (at, agent) in agents.iter().enumerate() {
        let (branch, below) = if at + 1 == agents.len() { ("└─ ", "   ") } else { ("├─ ", "│  ") };
        let (state, style) = match agent.state {
            AgentState::Starting => ("starting", dim()),
            AgentState::Working => ("working", Style::new().fg(Color::Yellow)),
            AgentState::Done => ("done", Style::new().fg(Color::Green)),
            AgentState::Failed => ("failed", Style::new().fg(Color::Red)),
            AgentState::Idle => ("idle", dim()),
            AgentState::Ended => ("ended", dim()),
        };
        let spans = vec![
            Span::styled(format!("{before}{branch}"), dim()),
            Span::raw(format!("{} {} ", clean(&agent.kind), agent.pane)),
            Span::styled(state, style),
            Span::styled(format!(" · {}", clean(&agent.task)), dim()),
        ];
        lines.push(cut(Line::from(spans), width));
        add(lines, &agent.agents, &format!("{before}{below}"), width);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(pane: &str, state: AgentState, agents: Vec<AgentPane>) -> AgentPane {
        AgentPane { pane: pane.into(), kind: "scout".into(), task: "look".into(), state, agents }
    }

    fn shown(tree: Vec<AgentPane>, width: usize, height: usize) -> Vec<String> {
        let agents = Agents { start: Arc::default(), found: mpsc::unbounded_channel().1, tree };
        agents.lines(width, height).iter().map(Line::to_string).collect()
    }

    #[test]
    fn agents_are_below_the_one_that_started_them() {
        let tree = vec![
            agent("%1", AgentState::Working, vec![agent("%3", AgentState::Done, vec![])]),
            agent("%2", AgentState::Starting, vec![agent("%4", AgentState::Failed, vec![])]),
        ];
        assert_eq!(shown(tree, 80, 40), [
            "├─ scout %1 working · look",
            "│  └─ scout %3 done · look",
            "└─ scout %2 starting · look",
            "   └─ scout %4 failed · look",
        ]);
        assert!(shown(vec![], 80, 40).is_empty());
    }

    #[test]
    fn many_agents_leave_room_for_the_rest() {
        let tree = |count| (0..count).map(|_| agent("%1", AgentState::Working, vec![])).collect();
        assert_eq!(shown(tree(4), 12, 12).len(), 4);
        let lines = shown(tree(5), 12, 12);
        assert_eq!((lines.len(), lines[0].as_str(), lines[3].as_str()), (4, "├─ scout %1…", "… 2 more ag…"));
    }
}
