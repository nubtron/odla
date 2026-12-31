//! A human-readable name for each terminal pane, so that an id such as `%113`
//! is shown as what it is: what runs there, the kind and task of the agent in
//! it, or what its session is about. The interface asks through
//! [`super::Extension::pane_name`] and [`super::Host::pane_name`]; this
//! extension only gathers the names, in the background, from the panes the
//! session's terminal workspace lists.
//!
//! A name is kept after its pane closes, and those of the panes this session
//! opened a job in are got back from their job records, so that a reply that
//! speaks of a pane of an hour ago still says which it was.
//!
//! ```lua
//! extensions["pane-names"] = {every = 5} -- seconds between looks; this is the default
//! -- extensions["pane-names"] = false     -- bare ids, as before
//! ```

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::ensure;
use serde::Deserialize;
use tokio::time::sleep;

use super::panes;
use super::terminal::Pane;
use super::{Extension, Host, Loader};

pub const NAME: &str = "pane-names";

/// How long a name may be, in characters.
const LONGEST: usize = 60;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    /// Seconds between two looks at the panes.
    every: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { every: 5 }
    }
}

/// The names gathered so far, and the session a look is already running for.
struct PaneNames {
    every: Duration,
    names: Arc<Mutex<BTreeMap<String, String>>>,
    started: Arc<Mutex<Option<String>>>,
}

pub fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let settings: Settings = loader.settings()?;
    ensure!((1..=3600).contains(&settings.every), "extensions[{NAME:?}] has every = {}, not a number of seconds between 1 and 3600", settings.every);
    Ok(Some(Arc::new(PaneNames {
        every: Duration::from_secs(settings.every as u64),
        names: Default::default(),
        started: Default::default(),
    }) as Arc<dyn Extension>))
}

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

/// Look at every pane once, and remember each name it gives. Names of panes
/// that are gone stay, and those of this session's closed job panes are got
/// back from their records.
async fn refresh(host: &Host, names: &Mutex<BTreeMap<String, String>>) {
    let Some(workspace) = host.terminal_workspace() else { return };
    let abouts: BTreeMap<String, String> = match host.session() {
        Some((session, _)) => panes::job_abouts(&session, &*workspace).await.into_iter().collect(),
        None => BTreeMap::new(),
    };
    let mut found = BTreeMap::new();
    for pane in workspace.panes().await.unwrap_or_default() {
        if let Some(name) = label(&pane, abouts.get(&pane.id).map(String::as_str)) {
            found.insert(pane.id, name);
        }
    }
    for (pane, about) in &abouts {
        found.entry(pane.clone()).or_insert_with(|| named_job(about));
    }
    names.lock().unwrap().extend(found);
}

impl Extension for PaneNames {
    fn name(&self) -> &'static str {
        NAME
    }

    fn session_start(&self, session_id: &str, _cwd: &Path, host: &Host) {
        // Without a terminal workspace there are no panes to name.
        if host.terminal_workspace().is_none() {
            return;
        }
        let mut started = self.started.lock().unwrap();
        if started.as_deref() == Some(session_id) {
            return;
        }
        *started = Some(session_id.to_owned());
        drop(started);
        let (names, every, host) = (Arc::clone(&self.names), self.every, host.clone());
        host.clone().spawn_idle(async move {
            loop {
                refresh(&host, &names).await;
                sleep(every).await;
            }
        });
    }

    fn pane_name(&self, pane: &str, _host: &Host) -> Option<String> {
        self.names.lock().unwrap().get(pane).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc as tokio_mpsc;

    fn pane(label: Option<&str>, topic: Option<&str>) -> Pane {
        Pane { id: "%113".into(), label: label.map(str::to_owned), topic: topic.map(str::to_owned), ..Pane::default() }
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
        // Not in the middle of a word, as a task cut at 60 characters was.
        assert!(short("You are auditing git push / merge state for the odla repository. READ-ONLY").ends_with("odla…"));
    }

    #[test]
    fn the_host_asks_the_extension() {
        let names = PaneNames {
            every: Duration::from_secs(5),
            names: Arc::new(Mutex::new(BTreeMap::from([("%113".into(), "intel-quota".into())]))),
            started: Default::default(),
        };
        let extension: Arc<dyn Extension> = Arc::new(names);
        let host = Host::new(|_| None);
        let _hooks = super::super::Hooks::new(&[extension], &host, tokio_mpsc::unbounded_channel().0);
        assert_eq!(host.pane_name("%113").as_deref(), Some("intel-quota"));
        assert_eq!(host.pane_name("%9"), None);
        assert_eq!(Host::new(|_| None).pane_name("%113"), None);
    }
}