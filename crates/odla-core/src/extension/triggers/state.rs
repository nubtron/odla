//! The triggers of a session, as they are set, changed and shown.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use jiff::{SignedDuration, Timestamp};
use tokio::sync::{OnceCell, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::super::host::until;
use super::super::Host;
use crate::decision::DecisionModel;
use crate::dialog::{Choices, WaitReason};
use crate::tools::{Bash, Tool, ui};
use crate::view::{Line, Place, Span, Style, View};
use super::journal::{Due, Journal, Kind, Opened, Phase, Record, Spec, Trigger, What, When, apply};
use super::{Now, Outset, Settings, State, Task, Told, journal, note, panel};
use super::describe::{clip, coming, describe, line, local, next, said};
use super::look::{Look, look, withhold};
use super::tend::{FIRST, SECOND, Tend};

/// Seconds until the agent is told again after a turn that failed. The agent has
/// tried for half a minute by then, so this is for when a provider is down.
pub const AGAIN: [u64; 3] = if cfg!(test) { [4; 3] } else { [60, 5 * 60, 15 * 60] };
/// How much of the journal `/triggers log` shows.
const LOG: usize = 20;

impl State {
    pub fn new(settings: Settings) -> Arc<Self> {
        Arc::new(Self { settings, now: Mutex::default(), ids: AtomicU64::new(0), changed: watch::channel(()).0, judge: OnceCell::new(), shown: Mutex::default() })
    }

    /// The model that answers `only_if`.
    pub async fn judge(&self, host: &Host) -> anyhow::Result<&DecisionModel> {
        let load = || async { host.decision_model().await?.context("no `decision_model` is set in init.lua") };
        self.judge.get_or_try_init(load).await
    }

    /// Whether `only_if` can be answered.
    pub async fn can_judge(&self, host: &Host) -> bool {
        // Tests must not depend on the settings of who runs them.
        if cfg!(test) { self.judge.get().is_some() } else { self.judge(host).await.is_ok() }
    }

    pub fn session_start(self: &Arc<Self>, cwd: &Path, host: &Host) {
        let Some((_, file)) = host.session() else { return };
        let mut now = self.now.lock().unwrap();
        let path = journal::beside(&file);
        // This closes the journal there was, which may be the same.
        *now = Now { cwd: cwd.into(), path: path.clone(), ..Now::default() };
        // The front end took them away with the session.
        self.shown.lock().unwrap().clear();
        if now.path.exists() {
            // Opening can wait on a lock a just-started program still holds,
            // and that wait must not stall the interface, which this thread
            // is. It is a moment here, and only here: what is held is
            // finished on another thread.
            match Journal::open_try(&path) {
                Ok(Some(opened)) => note(host, self.apply_opened(&mut now, opened, host)),
                Ok(None) => {
                    now.opening = true;
                    self.show(&now, host);
                    drop(now);
                    self.spawn_open(path, host.clone());
                    return;
                }
                Err(error) => note(host, Err(error)),
            }
        }
        self.show(&now, host);
    }

    /// Put an opened journal in `now`, and go on with the triggers in it.
    fn apply_opened(self: &Arc<Self>, now: &mut Now, opened: Opened, host: &Host) -> anyhow::Result<()> {
        now.opening = false;
        match opened {
            Opened::Elsewhere(all, readable) => {
                now.elsewhere = true;
                now.all = all;
                // An unreadable journal (locked on Windows) still says
                // another odla has it, just not what is in it.
                if !now.all.is_empty() || !readable {
                    host.note("Another odla has this session open, and runs its triggers.");
                }
            }
            Opened::Here(journal, all) => {
                now.journal = Some(journal);
                now.elsewhere = false;
                now.all = all;
                for name in now.all.keys().cloned().collect::<Vec<_>>() {
                    if matches!(now.all[&name].phase, Phase::Running { .. }) {
                        self.record(now, &name, What::Interrupted)?;
                    }
                    self.start(now, &name, host);
                }
            }
        }
        // Whoever waits for the opening to land.
        self.changed.send_replace(());
        Ok(())
    }

    /// Open the journal on a thread, for when its lock was held just now.
    fn spawn_open(self: &Arc<Self>, path: PathBuf, host: Host) {
        let me = Arc::clone(self);
        let inside = host.clone();
        host.spawn(async move {
            let opened = tokio::task::spawn_blocking({
                let path = path.clone();
                move || Journal::open(&path)
            })
            .await;
            let opened = match opened {
                Ok(Ok(opened)) => opened,
                Ok(Err(error)) => {
                    me.clear_opening(&path);
                    return inside.note(format!("Triggers: {error:#}"));
                }
                Err(error) => {
                    me.clear_opening(&path);
                    return inside.note(format!("Triggers: {error:#}"));
                }
            };
            let mut now = me.now.lock().unwrap();
            // Another session, or one opened meanwhile, has it.
            if now.path != path || now.journal.is_some() {
                return;
            }
            note(&inside, me.apply_opened(&mut now, opened, &inside));
            me.show(&now, &inside);
        });
    }

    fn clear_opening(&self, path: &Path) {
        let mut now = self.now.lock().unwrap();
        if now.path == path {
            now.opening = false;
        }
    }

    /// Open the journal if it is not open yet, waiting for an opening
    /// already under way instead of starting another.
    pub async fn ensure_opened(self: &Arc<Self>, host: &Host) -> anyhow::Result<()> {
        enum Next {
            Done,
            Wait(watch::Receiver<()>),
            Open(PathBuf),
        }
        loop {
            // Subscribe while still holding `now`, so an opening that lands
            // between looking and waiting is not waited for in vain.
            let next = {
                let mut now = self.now.lock().unwrap();
                if now.journal.is_some() || now.elsewhere || now.path.as_os_str().is_empty() {
                    Next::Done
                } else if now.opening {
                    Next::Wait(self.changed.subscribe())
                } else {
                    now.opening = true;
                    Next::Open(now.path.clone())
                }
            };
            match next {
                Next::Done => return Ok(()),
                Next::Wait(mut changed) => {
                    if changed.changed().await.is_err() {
                        return Ok(());
                    }
                }
                Next::Open(path) => {
                    let opened = tokio::task::spawn_blocking({
                        let path = path.clone();
                        move || Journal::open(&path)
                    })
                    .await;
                    let opened = match opened {
                        Ok(Ok(opened)) => opened,
                        Ok(Err(error)) => {
                            self.clear_opening(&path);
                            return Err(error);
                        }
                        Err(error) => {
                            self.clear_opening(&path);
                            return Err(error.into());
                        }
                    };
                    let mut now = self.now.lock().unwrap();
                    if now.path == path && now.journal.is_none() {
                        self.apply_opened(&mut now, opened, host)?;
                    } else if now.path == path {
                        now.opening = false;
                    }
                    return Ok(());
                }
            }
        }
    }

    /// Set the trigger `name`, in place of the one there is.
    pub async fn set(self: &Arc<Self>, name: &str, spec: &Spec, cwd: &Path, host: &Host) -> anyhow::Result<Outset> {
        spec.check()?;
        let path = self.now.lock().unwrap().path.clone();
        if let Some(filter) = &spec.only_if {
            filter.check_lua()?;
            if filter.needs_model() {
                self.judge(host).await.context("`only_if` needs a decision model")?;
            }
        }
        let (mut seen, mut found) = (None, String::new());
        // A mistake in the script shows at once, and what is there now is known.
        if !matches!(spec.when, When::At(_)) {
            let bash: Arc<dyn Tool> = Arc::new(Bash::default());
            let first = look(&spec.when, None, cwd, host, spec.look_timeout(self.settings.check_timeout), 0, &bash);
            // A `WaitFor` can do without, and its script may itself wait.
            let limit = if matches!(spec.when, When::WaitFor { .. }) { FIRST } else { Duration::MAX };
            let first = timeout(limit, first).await.map(|(look, _)| {
                if spec.allow.is_some() { withhold(look) } else { look }
            });
            match first {
                Ok(Look::First(lines)) => seen = Some(lines),
                Ok(Look::Failed { why, text } | Look::Over { why, text }) => bail!("{why}: {text}"),
                Ok(Look::No(text)) if text.is_empty() => found = " It is not there yet.".into(),
                Ok(Look::No(text)) => {
                    found = format!(" It is not there yet. If this shows a mistake, set it again, as it would wait for ever:\n{text}\n");
                }
                Ok(Look::Yes(..)) => found = " It is there already.".into(),
                Err(_) => found = format!(" The first look takes longer than {} s, so its result is not known.", FIRST.as_secs()),
            }
        }
        if let Some(code) = &spec.panel {
            panel::check(code).map_err(anyhow::Error::msg)?;
        }
        self.ensure_opened(host).await?;
        let mut now = self.now.lock().unwrap();
        ensure!(now.path == path, "the session was left meanwhile");
        let replaced = now.all.contains_key(name);
        self.record(&mut now, name, What::Created { spec: spec.clone() })?;
        let known = seen.as_ref().map(Vec::len);
        if let Some(lines) = seen {
            self.record(&mut now, name, What::Seen { lines })?;
        }
        self.start(&mut now, name, host);
        self.show(&now, host);
        Ok(Outset { replaced, known, found, next: next(&now.all[name]) })
    }

    /// Ask the user before the model replaces a trigger that has an `allow` with one that
    /// others may get through, or deletes it, after which it could be set without.
    /// This is against a model that was talked into it, and no boundary, as it has `bash`.
    pub async fn agree(self: &Arc<Self>, name: &str, new: Option<&Spec>, host: &Host) -> anyhow::Result<()> {
        // Without a journal there is no trigger, and none is made to find that out.
        if self.now.lock().unwrap().path.exists() {
            self.ensure_opened(host).await?;
        }
        let Some(old) = self.now.lock().unwrap().all.get(name).map(|trigger| trigger.spec.clone()) else { return Ok(()) };
        let Some((allow, script, lua)) = old.guard() else { return Ok(()) };
        let guard = new.and_then(Spec::guard);
        if guard == Some((allow, script, lua)) {
            return Ok(());
        }
        let part = |title: &str, text: &str| View::from(Line::styled(title, Style::STRONG)).and(clip(text));
        let what = if new.is_some() { "change who can reach it with" } else { "delete" };
        let mut view = View::from(Line::styled(format!("The model wants to {what} the trigger `{name}`"), Style::WARN)).and(part("Allows now", allow));
        if let Some(new) = new {
            view = view.and(part("Would allow", guard.map_or("Everything", |(allow, ..)| allow)));
            if let When::Watch { script: other, lua: is_lua, .. } = &new.when && (other.as_str(), *is_lua) != (script, lua) {
                view = view.and(part("Its script now", script)).and(part("Would be", other));
            }
        }
        let choice = host.ask_for(WaitReason::Approval, view.and(""), Choices::buttons(["Deny", "Allow"]).keys("ny")).await;
        ensure!(choice == Some(1), "the user did not agree to this, or is not there to ask, so `{name}` stays as it is. Do not try another way");
        Ok(())
    }

    /// Write down what happened to a trigger, and change it.
    pub fn record(&self, now: &mut Now, name: &str, what: What) -> anyhow::Result<()> {
        let record = Record { at: Timestamp::now(), name: name.into(), what };
        now.journal.as_mut().context("another odla has this session open, and runs its triggers")?.write(&record)?;
        apply(&mut now.all, &record);
        self.changed.send_replace(());
        Ok(())
    }

    /// Whether the trigger `name` is still the one with the task `id`.
    pub fn is(&self, now: &Now, name: &str, id: u64) -> bool {
        now.tasks.get(name).is_some_and(|task| task.id == id) && now.all.contains_key(name)
    }

    /// What was due is over, and with it maybe the trigger.
    pub fn finish(&self, now: &mut Now, name: &str, id: u64, what: What) -> anyhow::Result<()> {
        // Its own turn may have replaced or deleted it.
        if !self.is(now, name, id) {
            return Ok(());
        }
        let last = matches!(now.all[name].phase, Phase::Running { last: true });
        self.record(now, name, what)?;
        if last { self.end(now, name) } else { Ok(()) }
    }

    /// The trigger is over. What was seen of it stays until the user goes on.
    pub fn end(&self, now: &mut Now, name: &str) -> anyhow::Result<()> {
        let view = now.views.remove(name);
        self.record(now, name, What::Ended)?;
        self.stop(now, name);
        view.map_or(Ok(()), |view| self.record(now, name, What::Left { view }))
    }

    pub fn clear(&self, now: &mut Now, host: &Host) -> anyhow::Result<()> {
        if now.elsewhere || now.all.left.is_empty() {
            return Ok(());
        }
        for name in now.all.left.keys().cloned().collect::<Vec<_>>() {
            self.record(now, &name, What::Cleared)?;
        }
        self.show(now, host);
        Ok(())
    }

    /// Tell the agent again later, as what was found is known by now and would not
    /// come again. The conversation has what it was told, and what it did.
    pub fn turn_failed(&self, now: &mut Now, turn: &Told, why: &str, host: &Host) -> anyhow::Result<()> {
        let failed = What::Failed { why: why.into() };
        if !self.is(now, &turn.name, turn.id) {
            return Ok(());
        }
        let Some(wait) = AGAIN.get(turn.due.failed) else {
            host.note(format!("The trigger `{}` gave up on this, as {} turns for it failed.", turn.name, AGAIN.len() + 1));
            return self.finish(now, &turn.name, turn.id, failed);
        };
        let last = matches!(now.all[&turn.name].phase, Phase::Running { last: true });
        self.record(now, &turn.name, failed)?;
        let why = format!("your turn for it failed ({why}). See above what it was about and what was done, and do the rest");
        let after = Some(Timestamp::now() + SignedDuration::from_millis((wait * SECOND) as i64));
        let due = Due { last, after, failed: turn.due.failed + 1, ..Due::new(Kind::Report, why) };
        self.record(now, &turn.name, What::Due(due))
    }

    /// Start the task of a trigger, in place of the one it has.
    fn start(self: &Arc<Self>, now: &mut Now, name: &str, host: &Host) {
        self.stop(now, name);
        let (id, stop) = (self.ids.fetch_add(1, Ordering::Relaxed), CancellationToken::new());
        now.tasks.insert(name.into(), Task { id, stop: stop.clone() });
        let tend = Tend::new(Arc::clone(self), host.clone(), name.into(), id);
        host.spawn_idle(until(stop, tend.run()));
    }

    fn stop(&self, now: &mut Now, name: &str) {
        if let Some(task) = now.tasks.remove(name) {
            task.stop.cancel();
        }
        now.looked.remove(name);
        now.failing.remove(name);
        now.views.remove(name);
        now.broken.remove(name);
    }

    /// Show the triggers above the prompt, unless another odla does.
    pub fn show(&self, now: &Now, host: &Host) {
        let mut panels = BTreeMap::new();
        if !now.elsewhere {
            let mut lines = Vec::new();
            // It was read before, so this is only in case.
            let read = |view| ui::read(view).unwrap_or_default();
            for (name, trigger) in now.all.iter() {
                let got = now.looked.get(name).map_or("", |(_, got)| got);
                match now.views.get(name).filter(|_| trigger.phase != Phase::Paused) {
                    Some(view) => {
                        let got = if now.failing.contains(name) { got } else { "" };
                        panels.insert(name.clone(), View::drawing(vec![line(name, trigger, got, trigger.spec.panel.is_none())]).and(read(view)));
                    }
                    None => lines.push(line(name, trigger, now.broken.get(name).map_or(got, String::as_str), true)),
                }
            }
            for (name, (at, view)) in &now.all.left {
                let ended = Line(vec![Span::new("• ", Style::DIM), Span::new(name, Style::STRONG), Span::new(format!("  ended {}", local(*at)), Style::DIM)]);
                panels.insert(name.clone(), View::drawing(vec![ended]).and(read(view)));
            }
            if !lines.is_empty() {
                panels.insert(String::new(), View::drawing(lines));
            }
        }
        let mut shown = self.shown.lock().unwrap();
        for key in shown.keys().filter(|key| !panels.contains_key(*key)) {
            host.close_panel(key);
        }
        for (key, view) in panels.iter().filter(|(key, view)| shown.get(*key) != Some(view)) {
            host.panel(key, Place::Above, view.clone());
        }
        *shown = panels;
    }

    pub fn list(&self) -> String {
        let now = self.now.lock().unwrap();
        if now.all.is_empty() && !now.elsewhere {
            return "There are no triggers in this session.".into();
        }
        let line = |(name, trigger): (&String, &Trigger)| {
            let mut parts = vec![name.clone(), describe(&trigger.spec, Some(self.settings.sure_no))];
            if trigger.spec.only_if.is_some() {
                let judging = trigger.spec.judging.unwrap_or(self.settings.judging);
                let judged = trigger.spec.judged.unwrap_or(self.settings.judged);
                parts.push(format!("filters up to {judged} in {judging} s"));
            }
            match &trigger.phase {
                Phase::Waiting => parts.extend(coming(trigger).map(|time| format!("next {time}"))),
                Phase::Due(due) => {
                    parts.push(format!("due: {}", due.why));
                    parts.extend(due.after.map(|time| format!("next {}", local(time))));
                }
                Phase::Running { .. } => parts.push("is worked on".into()),
                Phase::Paused => parts.push(trigger.held.as_ref().map_or("paused".into(), |due| format!("paused, with this due: {}", due.why))),
            }
            parts.extend(now.looked.get(name).map(|(time, got)| {
                format!("looked {}{}{got}", local(*time), if got.is_empty() { "" } else { ": " })
            }));
            parts.extend(now.broken.get(name).cloned());
            if trigger.left_out > 0 {
                parts.push(format!("{} left out", trigger.left_out));
            }
            if trigger.refused > 0 {
                parts.push(format!("{} refused by `allow`", trigger.refused));
            }
            parts.join(" · ")
        };
        let mut lines: Vec<String> = now.all.iter().map(line).collect();
        if now.elsewhere {
            lines.push("Another odla has this session open, and runs them.".into());
        }
        lines.join("\n")
    }

    pub fn log(&self) -> anyhow::Result<String> {
        let now = self.now.lock().unwrap();
        // Our own journal's records are in memory; re-reading the locked
        // file by path is refused on Windows.
        let records = match &now.journal {
            Some(journal) => journal.recent(),
            None => match journal::read(&now.path, LOG) {
                Ok((records, _)) => records,
                Err(error) if journal::locked_by_other(&error) => Vec::new(),
                Err(error) => return Err(error),
            },
        };
        if records.is_empty() {
            return Ok("Nothing has happened yet.".into());
        }
        Ok(records.iter().filter_map(|record| Some(format!("{} {} {}", local(record.at), record.name, said(&record.what)?)))
            .collect::<Vec<_>>().join("\n"))
    }

    fn known(&self, now: &Now, name: &str) -> anyhow::Result<()> {
        ensure!(!now.elsewhere, "Another odla has this session open, and runs its triggers.");
        let names = now.all.keys().cloned().collect::<Vec<_>>().join(", ");
        ensure!(now.all.contains_key(name), "There is no trigger `{name}`; there is {}.", if names.is_empty() { "none" } else { &names });
        Ok(())
    }

    /// Pause or go on with one, or all without a name.
    pub fn pause(self: &Arc<Self>, pause: bool, name: &str, host: &Host) -> anyhow::Result<String> {
        let mut now = self.now.lock().unwrap();
        if !name.is_empty() {
            self.known(&now, name)?;
            ensure!(!matches!(now.all[name].phase, Phase::Running { .. }), "`{name}` is worked on. Stop that first, with Esc.");
        }
        let names: Vec<String> = now.all.iter()
            .filter(|(other, _)| name.is_empty() || *other == name)
            .filter(|(_, trigger)| !matches!(trigger.phase, Phase::Running { .. }) && (trigger.phase == Phase::Paused) != pause)
            .map(|(name, _)| name.clone()).collect();
        for name in &names {
            self.set_paused(&mut now, pause, name, host)?;
        }
        if !pause {
            now.turns.clear();
        }
        self.show(&now, host);
        Ok(match (names.is_empty(), pause) {
            (true, _) => "Nothing to do.".into(),
            (_, true) => format!("Paused {}.", names.join(", ")),
            (_, false) => format!("Going on with {}.", names.join(", ")),
        })
    }

    pub fn set_paused(self: &Arc<Self>, now: &mut Now, pause: bool, name: &str, host: &Host) -> anyhow::Result<()> {
        self.record(now, name, if pause { What::Paused } else { What::Resumed })?;
        if pause {
            self.stop(now, name);
        } else {
            self.start(now, name, host);
        }
        Ok(())
    }

    pub fn run_now(self: &Arc<Self>, name: &str, host: &Host) -> anyhow::Result<String> {
        let mut now = self.now.lock().unwrap();
        self.known(&now, name)?;
        ensure!(!matches!(now.all[name].phase, Phase::Running { .. }), "`{name}` is worked on already.");
        ensure!(!now.all[name].spec.quiet, "`{name}` only shows something, and has nothing to do.");
        self.record(&mut now, name, What::Due(Due::new(Kind::Plain, "the user started it")))?;
        self.start(&mut now, name, host);
        Ok(String::new())
    }

    pub fn delete(&self, name: &str, host: &Host) -> anyhow::Result<()> {
        let mut now = self.now.lock().unwrap();
        if !now.elsewhere && now.all.left.contains_key(name) {
            self.record(&mut now, name, What::Cleared)?;
            self.show(&now, host);
            return Ok(());
        }
        self.known(&now, name)?;
        self.record(&mut now, name, What::Ended)?;
        self.stop(&mut now, name);
        self.show(&now, host);
        Ok(())
    }
}
