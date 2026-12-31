//! A human-readable name for each terminal pane, so that an id such as `%113`
//! is shown as what it is: what runs there, the kind and task of the agent in
//! it, or what its session is about. The interface asks through
//! [`super::Extension::pane_name`] and [`super::Host::pane_name`] while it
//! draws; this extension only gathers the names, on demand: what is shown
//! asks for the ids it mentions through [`super::Host::pane_names`], and a
//! name is remembered then, kept after its pane closes. Those of the panes
//! this session opened a job in are got back from their job records, so
//! that a reply that speaks of a pane of an hour ago still says which it was.
//!
//! ```lua
//! -- extensions["pane-names"] = false     -- bare ids, as before
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use super::panes;
use super::terminal::{Pane, TerminalWorkspace};
use super::{Extension, Host, Loader};

pub const NAME: &str = "pane-names";

/// How long a name may be, in characters.
const LONGEST: usize = 60;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {}

pub fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let _: Settings = loader.settings()?;
    Ok(Some(Arc::new(PaneNames) as _))
}

struct PaneNames;

/// One line of a name: whitespace as one space, and cut at [`LONGEST`] at a
/// word end, so a name never stops in the middle of a word.
fn short(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= LONGEST {
        return flat;
    }
    let head: String = flat.chars().take(LONGEST - 1).collect();
    let head = match head.rfind(' ') {
        Some(at) if at > 0 => &head[..at],
        _ => &head,
    };
    format!("{}…", head.trim_end())
}

/// What a job record says, as a name: the command, without the `command` it starts with.
fn named_job(about: &str) -> String {
    short(about.strip_prefix("command ").unwrap_or(about))
}

/// The name of `pane`: the agent in it, else what its session is about, else
/// what this session started in it, as `about` says.
fn label(pane: &Pane, about: Option<&str>) -> Option<String> {
    if let Some(agent) = &pane.label {
        return Some(short(agent));
    }
    if let Some(topic) = &pane.topic {
        return Some(short(topic));
    }
    about.map(named_job)
}

/// Look only at `panes` in `workspace`, and remember each name found. A pane
/// with none yet is left unremembered, so a later ask may find one once its
/// agent has named it. Names of panes that are gone are got back from this
/// session's closed job panes, by their records.
async fn lookup(host: &Host, workspace: &Arc<dyn TerminalWorkspace>, panes: &[String]) -> BTreeMap<String, String> {
    let mut found: BTreeMap<String, String> = panes.iter().filter_map(|pane| host.remembered_pane_name(pane).map(|name| (pane.clone(), name))).collect();
    let missing: Vec<String> = panes.iter().filter(|pane| !found.contains_key(*pane)).cloned().collect();
    if missing.is_empty() {
        return found;
    }
    let mut named = BTreeMap::new();
    for pane in workspace.panes().await.unwrap_or_default() {
        if missing.contains(&pane.id) && let Some(name) = label(&pane, None) {
            named.insert(pane.id.clone(), name);
        }
    }
    if missing.iter().any(|pane| !named.contains_key(pane))
        && let Some((session, _)) = host.session()
    {
        let abouts: BTreeMap<String, String> = panes::job_abouts(&session, &**workspace).await.into_iter().collect();
        let still: Vec<String> = missing.iter().filter(|pane| !named.contains_key(*pane)).cloned().collect();
        for pane in &still {
            if let Some(about) = abouts.get(pane) {
                named.insert(pane.clone(), named_job(about));
            }
        }
    }
    host.remember_pane_names(&named);
    found.extend(named);
    found
}

#[async_trait]
impl Extension for PaneNames {
    fn name(&self) -> &'static str {
        NAME
    }

    fn pane_name(&self, pane: &str, host: &Host) -> Option<String> {
        host.remembered_pane_name(pane)
    }

    async fn pane_names(&self, panes: &[String], host: &Host) -> BTreeMap<String, String> {
        match host.terminal_workspace() {
            Some(workspace) => lookup(host, &workspace, panes).await,
            None => panes.iter().filter_map(|pane| host.remembered_pane_name(pane).map(|name| (pane.clone(), name))).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::terminal::{OpenPane, PaneChange};
    use tokio::sync::mpsc as tokio_mpsc;

    fn pane(label: Option<&str>, topic: Option<&str>) -> Pane {
        Pane { id: "%113".into(), label: label.map(str::to_owned), topic: topic.map(str::to_owned), ..Pane::default() }
    }

    struct Listed(Vec<Pane>);

    #[async_trait]
    impl TerminalWorkspace for Listed {
        fn instance(&self) -> &str { "test" }
        fn current_pane(&self) -> &str { "main" }
        async fn open(&self, _: OpenPane<'_>) -> anyhow::Result<Option<String>> { Ok(None) }
        async fn panes(&self) -> anyhow::Result<Vec<Pane>> { Ok(self.0.clone()) }
        async fn close(&self, _: &str) -> anyhow::Result<()> { Ok(()) }
        async fn update(&self, _: &str, _: PaneChange<'_>) -> anyhow::Result<()> { Ok(()) }
    }

    #[test]
    fn an_agent_pane_is_named_by_its_task() {
        assert_eq!(label(&pane(Some("scout look  up\nthe pane"), None), None).as_deref(), Some("scout look up the pane"));
    }

    #[test]
    fn a_session_pane_is_named_by_what_it_is_about() {
        assert_eq!(label(&pane(None, Some("fix the pane names")), None).as_deref(), Some("fix the pane names"));
    }

    #[test]
    fn a_job_pane_is_named_by_what_was_started_in_it() {
        assert_eq!(label(&pane(None, None), Some("command ansible-playbook site.yml")).as_deref(), Some("ansible-playbook site.yml"));
        assert_eq!(named_job("scout look"), "scout look");
        assert_eq!(label(&pane(None, None), None), None);
    }

    #[test]
    fn a_name_is_cut_at_a_word_end() {
        let name = short(&"word ".repeat(30));
        assert!(name.chars().count() <= LONGEST && name.ends_with("word…"), "{name}");
    }

    #[tokio::test]
    async fn only_the_panes_asked_for_are_looked_up_and_remembered() {
        let host = Host::new(|_| None);
        let mut second = pane(None, Some("fix the parser"));
        second.id = "%2".into();
        let mut third = pane(None, None);
        third.id = "%3".into();
        let workspace = Arc::new(Listed(vec![pane(Some("scout look"), None), second, third])) as Arc<dyn TerminalWorkspace>;
        let found = lookup(&host, &workspace, &["%113".into(), "%2".into(), "%3".into(), "%9".into()]).await;
        assert_eq!(found, BTreeMap::from([("%113".to_owned(), "scout look".to_owned()), ("%2".to_owned(), "fix the parser".to_owned())]));
        // Remembered for the quick question, without asking the workspace again; a pane with no name yet is not.
        assert_eq!(PaneNames.pane_name("%2", &host).as_deref(), Some("fix the parser"));
        assert_eq!(PaneNames.pane_name("%3", &host), None);
    }

    #[test]
    fn the_host_asks_the_extension() {
        let host = Host::new(|_| None);
        host.remember_pane_names(&BTreeMap::from([("%113".into(), "intel-quota".into())]));
        let extension: Arc<dyn Extension> = Arc::new(PaneNames);
        let _hooks = super::super::Hooks::new(&[extension], &host, tokio_mpsc::unbounded_channel().0);
        assert_eq!(host.pane_name("%113").as_deref(), Some("intel-quota"));
        assert_eq!(host.pane_name("%9"), None);
        assert_eq!(Host::new(|_| None).pane_name("%113"), None);
    }
}
