//! The agents that work for this one, as a tree above the prompt.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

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
/// How long a finished agent stays in the panel after its reply was collected, so its end is still there to see where the work was watched. It is hidden, not gone: it can still be asked.
const RETAIN: Duration = Duration::from_secs(30);

/// Poll while any child works, and start again when a pane may have new work.
pub(super) async fn show(host: Host, connection: Arc<Connection>) {
    let dir = paths::run();
    // What the agent before this one showed may no longer be so: the first
    // look below replaces or closes it.
    let mut last: Option<View> = None;
    // When each pane was first seen working, and when each was first seen finished: the panel shows the one and lets go of the other after `RETAIN`. Both are looked up here, while the tree is at hand; what moves in the panel is drawn by the front end.
    let mut starts: BTreeMap<String, SystemTime> = BTreeMap::new();
    let mut finished: BTreeMap<String, Instant> = BTreeMap::new();
    loop {
        let mut looks = 0;
        while looks < LOOKS {
            let tree = working_agents(&*connection.workspace).await.unwrap_or_default();
            let present = register(&tree, &mut starts, &mut finished);
            starts.retain(|pane, _| present.contains(pane));
            let tree = retained(tree, &finished, Instant::now());
            looks = if tree.is_empty() { looks + 1 } else { 0 };
            let mut working = Vec::new();
            with_sockets(&tree, &mut working);
            let activities = join_all(working.into_iter().map(|(pane, pid)| {
                let dir = &dir;
                let instance = connection.workspace.instance();
                async move { agents::activity(dir, pid, instance, pane).await.map(|activity| (pane, activity)) }
            })).await.into_iter().flatten().collect();
            let mut names = BTreeMap::new();
            named(&tree, &host, &mut names).await;
            let view = view(&tree, &activities, &names, &starts);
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

/// Note when each pane was first seen, and when it was first seen finished. A pane that works again is not finished any more, so its end is forgotten.
fn register(tree: &[AgentPane], starts: &mut BTreeMap<String, SystemTime>, finished: &mut BTreeMap<String, Instant>) -> BTreeSet<String> {
    let mut present = BTreeSet::new();
    fn walk(tree: &[AgentPane], starts: &mut BTreeMap<String, SystemTime>, finished: &mut BTreeMap<String, Instant>, present: &mut BTreeSet<String>) {
        for agent in tree {
            present.insert(agent.pane.clone());
            starts.entry(agent.pane.clone()).or_insert_with(SystemTime::now);
            if matches!(agent.state, AgentState::Done | AgentState::Failed) {
                finished.entry(agent.pane.clone()).or_insert_with(Instant::now);
            } else {
                finished.remove(&agent.pane);
            }
            walk(&agent.agents, starts, finished, present);
        }
    }
    walk(tree, starts, finished, &mut present);
    present
}

/// The panes to show now: finished ones go after `RETAIN`, unless an agent that works for them is still shown.
fn retained(agents: Vec<AgentPane>, finished: &BTreeMap<String, Instant>, now: Instant) -> Vec<AgentPane> {
    agents.into_iter().filter_map(|mut agent| {
        agent.agents = retained(agent.agents, finished, now);
        let old = matches!(agent.state, AgentState::Done | AgentState::Failed)
            && finished.get(&agent.pane).is_some_and(|at| now.duration_since(*at) > RETAIN);
        (!old || !agent.agents.is_empty()).then_some(agent)
    }).collect()
}

fn view(tree: &[AgentPane], activities: &BTreeMap<&str, (Activity, Option<String>)>, names: &BTreeMap<String, String>, starts: &BTreeMap<String, SystemTime>) -> View {
    let mut lines = Vec::new();
    add(&mut lines, tree, activities, names, starts, "");
    if lines.is_empty() { View::default() } else { View::drawing(lines) }
}

/// The names the extensions give the panes in `tree`, by pane id, gathered now for those panes.
async fn named(tree: &[AgentPane], host: &Host, names: &mut BTreeMap<String, String>) {
    let mut panes = Vec::new();
    collect(tree, &mut panes);
    for (pane, name) in host.pane_names(&panes).await {
        names.insert(pane, name);
    }
}

fn collect(tree: &[AgentPane], panes: &mut Vec<String>) {
    for agent in tree {
        panes.push(agent.pane.clone());
        collect(&agent.agents, panes);
    }
}

/// The name a pane was given, after its identity, unless it is only the kind and task the line already shows.
fn pane_named<'a>(agent: &AgentPane, names: &'a BTreeMap<String, String>) -> Option<&'a String> {
    names.get(&agent.pane).filter(|name| !name.starts_with(&format!("{} ", agent.kind)))
}

fn add(lines: &mut Vec<Line>, agents: &[AgentPane], activities: &BTreeMap<&str, (Activity, Option<String>)>, names: &BTreeMap<String, String>, starts: &BTreeMap<String, SystemTime>, before: &str) {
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
            // Who it is: its kind and its pane, which stay its name in every session. What it was asked for comes last, plain.
            Span::new(format!("{} {}", agent.kind, agent.pane), strong(Style::ACCENT)),
        ];
        if let Some(name) = pane_named(agent, names) {
            spans.push(Span::new(format!(" · {name}"), Style::DIM));
        }
        spans.push(Span::new(format!(" {state}"), strong(style)));
        if matches!(agent.state, AgentState::Starting | AgentState::Working)
            && let Some(start) = starts.get(&agent.pane) {
            spans.push(Span::new(" for ", Style::DIM));
            spans.push(Span::since(*start, Style::DIM));
        }
        if let Some((activity, doing)) = activities.get(agent.pane.as_str()) {
            let doing = doing.as_deref().filter(|doing| !doing.is_empty()).map_or_else(String::new, |doing| format!(" · {doing}"));
            let label = activity.label();
            spans.push(Span::new(format!(" ({label}{doing})"), Style::DIM));
        }
        spans.push(Span::new(format!(" · {}", agent.task), Style::PLAIN));
        lines.push(Line(spans));
        add(lines, &agent.agents, activities, names, starts, &format!("{before}{below}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Block, Content};

    fn agent(pane: &str, state: AgentState, agents: Vec<AgentPane>) -> AgentPane {
        AgentPane { pane: pane.into(), pid: Some(123), kind: "scout".into(), task: "look".into(), state, agents }
    }

    fn shown(tree: &[AgentPane], activities: &BTreeMap<&str, (Activity, Option<String>)>) -> Vec<String> {
        shown_named(tree, activities, &BTreeMap::new())
    }

    fn shown_named(tree: &[AgentPane], activities: &BTreeMap<&str, (Activity, Option<String>)>, names: &BTreeMap<String, String>) -> Vec<String> {
        shown_started(tree, activities, names, &BTreeMap::from([("%1".to_owned(), SystemTime::now())]))
    }

    fn shown_started(tree: &[AgentPane], activities: &BTreeMap<&str, (Activity, Option<String>)>, names: &BTreeMap<String, String>, starts: &BTreeMap<String, SystemTime>) -> Vec<String> {
        let [Block::Lines { lines, wraps: false }] = &view(tree, activities, names, starts).0[..] else { panic!("not a drawing") };
        let text = |span: &Span| match &span.content {
            Content::Text(text) => text.clone(),
            Content::Since(_) => "0s".to_owned(),
            Content::Spinner => "\u{25d0}".to_owned(),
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
        assert_eq!(shown(&tree, &BTreeMap::from([("%1", (Activity::Reading, Some("read src/x.rs".into())))])) , [
            "├─ scout %1 working for 0s (reading files · read src/x.rs) · look",
            "│  └─ scout %3 done · look",
            "└─ scout %2 starting · look",
            "   └─ scout %4 failed · look",
        ]);
        // A name that is the kind and task is already on the line; a window is not.
        let names = BTreeMap::from([("%1".to_owned(), "4:chezmoi".to_owned()), ("%3".to_owned(), "scout look".to_owned())]);
        assert_eq!(shown_named(&tree, &BTreeMap::new(), &names)[0], "├─ scout %1 · 4:chezmoi working for 0s · look");
        assert_eq!(shown_named(&tree, &BTreeMap::new(), &names)[1], "│  └─ scout %3 done · look");
    }

    #[test]
    fn a_finished_agent_stays_a_while_then_goes() {
        let now = Instant::now();
        let old = now.checked_sub(RETAIN + Duration::from_secs(1)).unwrap();
        let done = |agents: Vec<AgentPane>| retained(agents, &BTreeMap::from([("%1".to_owned(), old), ("%2".to_owned(), now)]), now);
        // Its end is old: it goes, unless one that works for it is still there.
        assert!(done(vec![agent("%1", AgentState::Done, vec![])]).is_empty());
        assert_eq!(done(vec![agent("%1", AgentState::Done, vec![agent("%2", AgentState::Working, vec![])] )]).len(), 1);
        // Just finished: it stays.
        assert_eq!(done(vec![agent("%2", AgentState::Done, vec![])]).len(), 1);
    }
}
