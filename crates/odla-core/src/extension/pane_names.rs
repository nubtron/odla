//! A human-readable name for each tmux pane, so that an id such as `%113` is
//! shown as what it is: the window it is in and what runs there, or the kind
//! and task of the agent in it. The interface asks through
//! [`super::Extension::pane_name`] and [`super::Host::pane_name`]; this
//! extension only gathers the names, in the background.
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

use super::{Extension, Host, Loader};
use crate::tools::tmux::{self, PaneInfo};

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

/// One line of a name: whitespace as one space, and cut at [`LONGEST`].
fn short(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > LONGEST {
        format!("{}…", flat.chars().take(LONGEST - 1).collect::<String>().trim_end())
    } else {
        flat
    }
}

/// What a job record says, as a name: the command, without the `command` it starts with.
fn named_job(about: &str) -> String {
    short(about.strip_prefix("command ").unwrap_or(about))
}

/// The name of `pane`: the agent in it, else what this session started in it,
/// else its window and the directory it is in.
fn label(pane: &PaneInfo, session: Option<&str>) -> Option<String> {
    if let Some(agent) = &pane.agent {
        return Some(short(agent));
    }
    if pane.owner && let Some(about) = session.and_then(|session| tmux::job_about(session, &pane.id)) {
        return Some(named_job(&about));
    }
    let mut parts = vec![pane.window.clone()];
    if let Some(dir) = pane.cwd.file_name().and_then(|dir| dir.to_str()).filter(|dir| !dir.is_empty()) {
        parts.push(dir.to_owned());
    }
    let name = short(&parts.join(" · "));
    (!name.is_empty()).then_some(name)
}

/// Look at every pane once, and remember each name it gives. Names of panes
/// that are gone stay, and those of this session's closed job panes are got
/// back from their records.
async fn refresh(host: &Host, names: &Mutex<BTreeMap<String, String>>) {
    let session = host.session().map(|(id, _)| id);
    let mut found = BTreeMap::new();
    for pane in tmux::all_panes().await.unwrap_or_default() {
        if let Some(name) = label(&pane, session.as_deref()) {
            found.insert(pane.id, name);
        }
    }
    if let Some(session) = &session {
        for pane in tmux::job_panes(session) {
            if !found.contains_key(&pane) && let Some(about) = tmux::job_about(session, &pane) {
                found.insert(pane, named_job(&about));
            }
        }
    }
    names.lock().unwrap().extend(found);
}

impl Extension for PaneNames {
    fn name(&self) -> &'static str {
        NAME
    }

    fn session_start(&self, session_id: &str, _cwd: &Path, host: &Host) {
        // Outside tmux there are no panes to name.
        if tmux::pane().is_none() {
            return;
        }
        let mut started = self.started.lock().unwrap();
        if started.as_deref() == Some(session_id) {
            return;
        }
        *started = Some(session_id.to_owned());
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
    use std::path::PathBuf;
    use tokio::sync::mpsc as tokio_mpsc;

    fn pane(agent: Option<&str>, owner: bool) -> PaneInfo {
        PaneInfo {
            id: "%113".into(),
            window: "5:chezmoi/jobs".into(),
            title: String::new(),
            cwd: PathBuf::from("/Users/me/repos/workstation-config"),
            command: "bash".into(),
            agent: agent.map(str::to_owned),
            owner,
        }
    }

    #[test]
    fn an_agent_pane_is_named_by_its_task() {
        assert_eq!(label(&pane(Some("scout look  up\nthe pane"), false), None).as_deref(), Some("scout look up the pane"));
    }

    #[test]
    fn another_pane_is_named_by_its_window_and_directory() {
        assert_eq!(label(&pane(None, false), None).as_deref(), Some("5:chezmoi/jobs · workstation-config"));
    }

    #[test]
    fn a_job_is_named_by_what_was_started_in_it() {
        assert_eq!(named_job("command ansible-playbook  site.yml"), "ansible-playbook site.yml");
        assert_eq!(named_job("scout look"), "scout look");
    }

    #[test]
    fn a_name_is_cut_at_a_word_end() {
        let name = short(&"word ".repeat(30));
        assert!(name.chars().count() <= LONGEST && name.ends_with('…'), "{name}");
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