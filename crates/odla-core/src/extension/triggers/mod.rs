//! Triggers: when something is there, tell the agent or run a command. They
//! belong to a session, run while it is open, and are kept in its [`journal`].
//!
//! Each has a task that waits, looks with a script, and hands over what it
//! found. The agent gets it with its next request, or as a turn.

mod describe;
mod filter;
mod journal;
mod look;
mod panel;
mod state;
mod tend;
mod tools;
mod when;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use anyhow::{bail, ensure};
use async_trait::async_trait;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;

use super::{CommandSpec, Extension, Host, Loader, woken};
use crate::agent::{Event, Outcome, PromptKind};
use crate::decision::DecisionModel;
use crate::tools::Tool;
use crate::view::View;
pub use filter::OnlyIf;
use filter::check_cutoff;
use journal::{All, Journal, Trigger, What, check_budget};
pub use journal::{Due, Kind, Phase, Spec, When};
use tools::{Create, Delete, List};
pub use when::Schedule;

pub const NAME: &str = "triggers";

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    /// Seconds between two looks, if the model does not say.
    every: u64,
    /// Seconds one look may take.
    check_timeout: u64,
    /// Seconds a command may take that is run instead of telling the agent.
    run_timeout: u64,
    /// How often triggers may tell the agent something in an hour, as one can set
    /// itself off.
    limit: usize,
    /// Below this probability of yes, a single-question filter drops the event.
    sure_no: f64,
    /// Seconds one look may spend filtering its events.
    judging: u64,
    /// How many events of one look may be filtered.
    judged: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self { every: 30, check_timeout: 60, run_timeout: 3600, limit: 20, sure_no: 0.25, judging: 30, judged: 100 }
    }
}

/// The task of a trigger.
struct Task {
    /// Tells it from another that had the same name.
    id: u64,
    stop: CancellationToken,
}

/// The result of creating or replacing a trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outset {
    /// Whether there was already a trigger of this name.
    pub replaced: bool,
    /// How many lines the first look of a `Watch` printed and took as known.
    pub known: Option<usize>,
    /// A summary of the first look of a `WaitFor`, empty for other triggers.
    pub found: String,
    /// When a time-based trigger is next scheduled to fire.
    pub next: Option<Timestamp>,
}

/// What the agent was told, until it is done with it.
struct Told {
    id: u64,
    name: String,
    due: Due,
    text: String,
    /// Whether the agent started a turn for it.
    begun: bool,
}

#[derive(Default)]
struct Now {
    cwd: PathBuf,
    /// Where the journal is, or would be.
    path: PathBuf,
    /// Opened by the first trigger.
    journal: Option<Journal>,
    /// Another odla has the same session open, and runs its triggers.
    elsewhere: bool,
    /// The journal is being opened on a thread, by whoever got there first.
    opening: bool,
    all: All,
    tasks: BTreeMap<String, Task>,
    /// When each one last looked, and in a few words what it got if that was not it.
    looked: BTreeMap<String, (Timestamp, String)>,
    /// Those whose last look went wrong.
    failing: BTreeSet<String>,
    /// What the user sees of each, as [`ui::read`] takes it.
    views: BTreeMap<String, Value>,
    /// Why the `panel` of one is not used any more.
    broken: BTreeMap<String, String>,
    working: bool,
    told: Vec<Told>,
    /// When triggers told the agent something in the last hour.
    turns: VecDeque<Timestamp>,
}

struct State {
    settings: Settings,
    now: Mutex<Now>,
    ids: AtomicU64,
    /// Told of each change to `now`.
    changed: watch::Sender<()>,
    /// Kept, as the command that gets its key may ask the user.
    judge: OnceCell<DecisionModel>,
    /// The panels there are, by key, so that each is only sent when it is another.
    shown: Mutex<BTreeMap<String, View>>,
}

/// For other extensions, from [`Host::extension`].
pub struct Triggers(Arc<State>);

/// A trigger of the session, whoever set it.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// Starts with `extension:` if an extension set it.
    pub name: String,
    pub spec: Spec,
    pub phase: Phase,
    /// The latest background look in this run of the trigger, with the same summary
    /// as `/triggers`. An empty summary means there was nothing to report here.
    pub looked: Option<(Timestamp, String)>,
}

impl Triggers {
    /// Set a trigger that is called `extension:name`, after the extension that `host` is
    /// of. It is like one of the model, which is woken by it, and the user and the model
    /// can change it as well. One with this name is replaced, but goes on as it is if
    /// `spec` is the same, so this can come at each start of a session.
    ///
    /// Returns `None` if the trigger is unchanged, without running its script again.
    /// Otherwise, returns the first look (if any), or an error if the script failed.
    pub async fn set(&self, host: &Host, name: &str, spec: Spec) -> anyhow::Result<Option<Outset>> {
        let name = name_for(host, name)?;
        // Until then it is not known which there are, and one set again would count as new.
        self.0.ensure_opened(&host.named(NAME)).await?;
        let cwd = {
            let now = self.0.now.lock().unwrap();
            if now.all.get(&name).is_some_and(|trigger| trigger.spec == spec) {
                return Ok(None);
            }
            now.cwd.clone()
        };
        if let When::At(Schedule::Once(time)) = spec.when {
            ensure!(time > Timestamp::now(), "{time} is over");
        }
        // The agent's events tell which prompts are of triggers by the name of the host.
        self.0.set(&name, &spec, &cwd, &host.named(NAME)).await.map(Some)
    }

    /// Remove one that the extension of `host` set, by the name it gave. Nothing happens
    /// if it is not there, as when it fired and is over.
    pub fn remove(&self, host: &Host, name: &str) -> anyhow::Result<()> {
        let name = name_for(host, name)?;
        if !self.0.now.lock().unwrap().all.contains_key(&name) {
            return Ok(());
        }
        self.0.delete(&name, &host.named(NAME))
    }

    /// What is claimed by which trigger.
    pub(super) fn claims(&self) -> Vec<(String, String)> {
        let now = self.0.now.lock().unwrap();
        now.all.iter().filter_map(|(name, trigger)| Some((name.clone(), trigger.spec.claim.clone()?))).collect()
    }

    /// All of the session.
    pub fn list(&self) -> Vec<Info> {
        let now = self.0.now.lock().unwrap();
        now.all.iter().map(|(name, Trigger { spec, phase, .. })| Info {
            name: name.clone(),
            spec: spec.clone(),
            phase: phase.clone(),
            looked: now.looked.get(name).cloned(),
        }).collect()
    }
}

/// What a trigger of the extension that `host` is of is called.
fn name_for(host: &Host, name: &str) -> anyhow::Result<String> {
    Ok(format!("{}:{}", host.name(), one_word(name)?))
}

fn one_word(name: &str) -> anyhow::Result<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join("-");
    ensure!(!name.is_empty(), "it needs a name");
    Ok(name)
}

pub fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let settings: Settings = loader.settings()?;
    let Settings { every, check_timeout, run_timeout, limit, sure_no, judging, judged } = settings;
    ensure!(every > 0 && check_timeout > 0 && run_timeout > 0 && limit > 0, "the numbers have to be 1 or more");
    check_cutoff(sure_no)?;
    check_budget(Some(judging), Some(judged))?;
    // Without a session that goes on, there is nobody to wake.
    Ok(loader.interactive.then(|| Arc::new(Triggers(State::new(settings))) as _))
}

#[async_trait]
impl Extension for Triggers {
    fn name(&self) -> &'static str {
        NAME
    }

    fn tools(&self, host: &Host) -> Vec<Arc<dyn Tool>> {
        let state = || Arc::clone(&self.0);
        vec![Arc::new(Create(state(), host.clone())), Arc::new(Delete(state(), host.clone())), Arc::new(List(state(), host.clone()))]
    }

    fn commands(&self) -> &'static [CommandSpec] {
        &[CommandSpec { name: "triggers", about: "List the triggers; pause, resume, run or delete <name>, or log" }]
    }

    async fn command(&self, _: &str, arguments: &str, host: &Host) -> anyhow::Result<String> {
        self.0.ensure_opened(host).await?;
        let (action, name) = arguments.split_once(char::is_whitespace).unwrap_or((arguments, ""));
        let name = name.trim();
        match (action, name) {
            ("", "") => Ok(self.0.list()),
            ("log", "") => self.0.log(),
            ("pause" | "resume", _) => self.0.pause(action == "pause", name, host),
            ("run" | "delete", "") => bail!("Use /triggers {action} <name>."),
            ("run", _) => self.0.run_now(name, host),
            ("delete", _) => self.0.delete(name, host).map(|()| "Deleted.".into()),
            _ => bail!("Use /triggers, /triggers log, or /triggers pause, resume, run or delete <name>."),
        }
    }

    fn session_start(&self, _: &str, cwd: &Path, host: &Host) {
        self.0.session_start(cwd, host);
    }

    fn agent_replaced(&self, host: &Host) {
        let mut now = self.0.now.lock().unwrap();
        now.working = false;
        for told in std::mem::take(&mut now.told) {
            if self.0.is(&now, &told.name, told.id) {
                note(host, self.0.record(&mut now, &told.name, What::Due(told.due)));
            }
        }
    }

    fn on_event(&self, event: &Event, host: &Host) {
        // Parts of a reply come often.
        if !matches!(event, Event::Prompt { .. } | Event::PromptsCancelled(_) | Event::Idle(_)) {
            return;
        }
        let mut now = self.0.now.lock().unwrap();
        if let Event::Prompt { kind, .. } = event && *kind != PromptKind::Wake {
            // The user goes on, and has seen how those ended.
            note(host, self.0.clear(&mut now, host));
        }
        let mut failure = None;
        let (over, result): (Vec<Told>, _) = match event {
            Event::Prompt { kind, text } => {
                let is_first = !std::mem::replace(&mut now.working, true);
                let told = now.told.iter().position(|told| *kind == PromptKind::Wake && woken(text) == Some((NAME, &told.text)));
                let Some(at) = told else { return };
                if is_first {
                    return now.told[at].begun = true;
                }
                // It is part of other work, whose end may be far. Look on.
                (vec![now.told.remove(at)], What::Done)
            }
            Event::PromptsCancelled(prompts) => {
                let dropped = |told: &mut Told| prompts.iter().any(|(_, text)| woken(text) == Some((NAME, &told.text)));
                (now.told.extract_if(.., dropped).collect(), What::Cancelled)
            }
            Event::Idle(outcome) => {
                now.working = false;
                let result = match outcome {
                    Outcome::Done => What::Done,
                    Outcome::Aborted => What::Cancelled,
                    Outcome::Failed(why) => {
                        failure = Some(why.clone());
                        What::Failed { why: why.clone() }
                    }
                };
                (now.told.extract_if(.., |told| told.begun).collect(), result)
            }
            _ => return,
        };
        for told in over {
            let ended = match &failure {
                Some(why) => self.0.turn_failed(&mut now, &told, why, host),
                None => self.0.finish(&mut now, &told.name, told.id, result.clone()),
            };
            note(host, ended);
        }
        self.0.show(&now, host);
    }
}

fn note(host: &Host, result: anyhow::Result<()>) {
    if let Err(error) = result {
        host.note(format!("Triggers: {error:#}"));
    }
}

#[cfg(test)]
mod tests;
