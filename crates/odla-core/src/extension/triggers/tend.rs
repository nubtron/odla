//! The task of one trigger: wait, look, judge, and hand over what is due.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use futures::{FutureExt, StreamExt, stream};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout_at};
use tokio_util::sync::CancellationToken;

use super::super::Host;
use crate::tools::{Bash, Tool, ToolCtx};
use super::filter::{OnlyIf, Sorted};
use super::journal::{Due, Kind, Phase, Spec, Trigger, What, When, hash};
use super::panel::{FAILED, Scene, THERE, WAITING};
use super::{State, Told, filter, note, panel};
use super::describe::{message, next, scheduled};
use super::look::{Look, SEEN, TAIL, last, look, new_lines, tail, withhold};

/// How many looks in a row may fail before the agent is told.
const FAILURES: u32 = 3;
/// The longest sleep: the clock of a timer stands still while the computer sleeps.
const NAP: Duration = Duration::from_secs(60);
/// How late a time may be without a word about it.
const LATE: SignedDuration = SignedDuration::from_mins(2);
/// How many milliseconds a second between two looks has. The tests do not wait that long.
pub const SECOND: u64 = if cfg!(test) { 50 } else { 1000 };
/// How long setting a `wait_for` waits for its first look.
pub const FIRST: Duration = Duration::from_secs(5);
const AT_ONCE: usize = 16;
pub const HOUR: SignedDuration = SignedDuration::from_hours(1);

/// The task of one trigger.
pub struct Tend {
    state: Arc<State>,
    host: Host,
    name: String,
    id: u64,
    /// Whether the agent knows that looks fail.
    failing: bool,
    /// Since when a `WaitFor` was there on every look.
    there: Option<Timestamp>,
    /// How many times in a row there was no answer about something left out before.
    unanswered: u32,
    /// Whether the user knows that `allow` fails.
    warned: bool,
    /// What the last look printed, and what its `panel` keeps between looks.
    output: String,
    panel: Value,
}

impl Tend {
    pub fn new(state: Arc<State>, host: Host, name: String, id: u64) -> Self {
        Self { state, host, name, id, failing: false, there: None, unanswered: 0, warned: false, output: String::new(), panel: json!({}) }
    }

    pub async fn run(mut self) {
        let mut changes = self.state.changed.subscribe();
        // Whether what is due was found just now.
        let mut fresh = false;
        loop {
            changes.borrow_and_update();
            let Some(trigger) = self.trigger() else { return };
            let result = match trigger.phase.clone() {
                Phase::Paused => return,
                Phase::Running { .. } => {
                    if changes.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
                Phase::Waiting => {
                    fresh = true;
                    match self.wait(&trigger).await {
                        Ok(due) => self.record(What::Due(due)),
                        Err(error) => Err(error),
                    }
                }
                Phase::Due(due) if trigger.spec.quiet => return note(&self.host, self.over(&due)),
                Phase::Due(due) => self.deliver(&trigger, due, std::mem::take(&mut fresh)).await,
            };
            if result.is_err() {
                // Such as a full disk. What cannot be written down is not done.
                return note(&self.host, result);
            }
        }
    }

    fn trigger(&self) -> Option<Trigger> {
        let now = self.state.now.lock().unwrap();
        self.state.is(&now, &self.name, self.id).then(|| now.all[&self.name].clone())
    }

    fn record(&self, what: What) -> anyhow::Result<()> {
        let mut now = self.state.now.lock().unwrap();
        if self.state.is(&now, &self.name, self.id) {
            self.state.record(&mut now, &self.name, what)?;
            self.state.show(&now, &self.host);
        }
        Ok(())
    }

    /// The end of one that is quiet.
    fn over(&self, due: &Due) -> anyhow::Result<()> {
        let mut now = self.state.now.lock().unwrap();
        if self.state.is(&now, &self.name, self.id) {
            self.host.note(format!("The trigger `{}` is over: {}.", self.name, due.why));
            self.state.end(&mut now, &self.name)?;
            self.state.show(&now, &self.host);
        }
        Ok(())
    }

    /// Show how it is, with what the last look printed. `ends` is whether that is the end.
    async fn draw(&mut self, spec: &Spec, phase: &'static str, why: &str, ends: bool) {
        let scene = || Scene { name: self.name.clone(), phase, why: why.into(), output: self.output.clone() };
        let is_broken = self.state.now.lock().unwrap().broken.contains_key(&self.name);
        let (mut view, mut broken) = (None, None);
        if let Some(code) = spec.panel.as_ref().filter(|_| !is_broken) {
            match panel::draw(&self.host, code, scene(), self.panel.clone()).await {
                Ok((drawn, state)) => (view, self.panel) = (drawn, state),
                Err(error) => broken = Some(format!("its `panel` failed: {error:#}")),
            }
        }
        if view.is_none() && ends {
            view = Some(panel::ending(&scene(), matches!(spec.when, When::WaitFor { fail_for: Some(_), .. })));
        }
        let mut now = self.state.now.lock().unwrap();
        if !self.state.is(&now, &self.name, self.id) {
            return;
        }
        match view {
            Some(view) => drop(now.views.insert(self.name.clone(), view)),
            None => drop(now.views.remove(&self.name)),
        }
        if let Some(why) = broken {
            now.broken.insert(self.name.clone(), why);
        }
        self.state.show(&now, &self.host);
    }

    async fn look(&mut self, trigger: &Trigger) -> anyhow::Result<Look> {
        let cwd = self.state.now.lock().unwrap().cwd.clone();
        let known = self.trigger().and_then(|trigger| trigger.known);
        let bash: Arc<dyn Tool> = Arc::new(Bash::default());
        let waiting = Timestamp::now().duration_since(trigger.since).as_secs().max(0) as u64;
        let (mut look, output) = look(&trigger.spec.when, known.as_deref(), &cwd, &self.host, trigger.spec.look_timeout(self.state.settings.check_timeout), waiting, &bash).await;
        self.output = output;
        if let Some(allow) = &trigger.spec.allow {
            look = self.guard(allow, look).await?;
        }
        let mut now = self.state.now.lock().unwrap();
        if self.state.is(&now, &self.name, self.id) {
            let got = look.got();
            if matches!(look, Look::Failed { .. }) {
                now.failing.insert(self.name.clone());
            } else {
                now.failing.remove(&self.name);
            }
            let before = now.looked.insert(self.name.clone(), (Timestamp::now(), got.clone()));
            if before.map_or(String::new(), |(_, got)| got) != got {
                self.state.show(&now, &self.host);
            }
        }
        Ok(look)
    }

    /// Leave of a look only what `allow` lets through, before anything else sees it.
    async fn guard(&mut self, allow: &str, look: Look) -> anyhow::Result<Look> {
        let Look::Yes(_, lines) = look else { return Ok(withhold(look)) };
        let Sorted { kept, refused, broken } = filter::sort(allow, lines).await;
        if let Some(why) = broken.as_ref().filter(|_| !std::mem::replace(&mut self.warned, broken.is_some())) {
            self.host.note(format!("The trigger `{}` dropped what its `allow` failed on: {why}", self.name));
        }
        if !refused.is_empty() {
            self.record(What::Refused { lines: refused, broken })?;
        }
        Ok(if kept.is_empty() { Look::No(String::new()) } else { Look::Yes(new_lines(&kept), kept) })
    }

    /// What is left of `due` after the question about each of `events`, if anything.
    /// Those of `before` were judged already. All that is not surely a no stays.
    /// What a `WaitFor` printed is asked about on each look, also when it is the same:
    /// what is nothing at first may be a problem once it lasts.
    async fn judge(&mut self, trigger: &Trigger, due: Due, events: Vec<String>, before: Option<&Due>) -> anyhow::Result<Option<Due>> {
        let Some(filter) = &trigger.spec.only_if else { return Ok(Some(due)) };
        let lines = matches!(trigger.spec.when, When::Watch { .. });
        let known = self.trigger().and_then(|trigger| trigger.known).unwrap_or_default();
        // What is due already was not a no.
        let left_out_before = !lines && before.is_none() && !known.is_empty();
        let there_for = self.there.filter(|_| !lines).map(|since| Timestamp::now().duration_since(since).as_secs().max(0));
        let is_judged = |event: &String| before.is_some_and(|before| if lines { before.seen.contains(&hash(event)) } else { before.text == *event });
        let settings = self.state.settings;
        let judging = trigger.spec.judging.unwrap_or(settings.judging);
        let judged_cap = trigger.spec.judged.unwrap_or(settings.judged);
        let until = Instant::now() + Duration::from_secs(judging);
        let prepared = &filter.prepare(settings.sure_no);
        let model = &if filter.needs_model() {
            timeout_at(until, self.state.judge(&self.host)).await
                .map_err(|_| format!("getting the decision model took longer than {judging} s"))
                .and_then(|model| model.map(Some).map_err(|error| format!("{error:#}")))
        } else {
            Ok(None)
        };
        // Boxed, as the compiler cannot tell that it is Send otherwise.
        let asked: Vec<_> = events.iter().filter(|event| !is_judged(event) && !event.is_empty()).take(judged_cap).map(|event| async move {
            let model = *model.as_ref().map_err(Clone::clone)?;
            if Instant::now() >= until {
                return Err(format!("no filter result within {judging} s"));
            }
            let text: String = event.chars().take(TAIL).collect();
            let (verdict, left_out) = timeout_at(until, prepared.judge(model, &text, there_for)).await
                .map_err(|_| format!("no filter result within {judging} s"))?.map_err(|error| format!("{error:#}"))?;
            let hash = hash(event);
            Ok((hash, What::Judged {
                verdict, text, model: model.map_or_else(String::new, |model| model.name().into()),
                there_for, left_out, hash,
            }))
        }.boxed()).collect();
        let (mut out, mut judged, mut failure) = (Vec::new(), Vec::new(), None);
        let mut answers = stream::iter(asked).buffered(AT_ONCE);
        while let Some(answer) = answers.next().await {
            match answer {
                Ok((hash, what)) => {
                    judged.push(hash);
                    if matches!(what, What::Judged { left_out: true, .. }) {
                        out.push(hash);
                        if !lines && known.contains(&hash) {
                            // The same answer again, which would fill the journal.
                            continue;
                        }
                    }
                    self.record(what)?;
                }
                Err(why) => failure = Some(why),
            }
        }
        drop(answers);
        let kept: Vec<String> = events.into_iter().filter(|event| !out.contains(&hash(event))).collect();
        if kept.is_empty() {
            self.unanswered = 0;
            return Ok(None);
        }
        let unsure = kept.iter().filter(|event| !is_judged(event) && !judged.contains(&hash(event))).count();
        self.unanswered = if unsure > 0 { self.unanswered + 1 } else { 0 };
        if left_out_before && (1..FAILURES).contains(&self.unanswered) {
            // It was a no until now, and is asked again at the next look.
            return Ok(None);
        }
        let mut due = if lines { new_lines(&kept) } else { due };
        if unsure > 0 {
            let why = failure.unwrap_or_else(|| if lines { format!("more than {judged_cap} at once") } else { "nothing was printed".into() });
            due.why += &format!(", but `only_if` was not judged for {unsure} of {} ({why})", kept.len());
            if matches!(filter, OnlyIf::Lua { .. }) && trigger.spec.run.is_some() {
                due.kind = Kind::Report;
            }
        }
        Ok(Some(due))
    }

    /// Wait until there is something to do.
    async fn wait(&mut self, trigger: &Trigger) -> anyhow::Result<Due> {
        let (every, within, once) = match &trigger.spec.when {
            When::At(_) => {
                let Some(time) = next(trigger) else { return std::future::pending().await };
                loop {
                    let left = time.duration_since(Timestamp::now());
                    if left <= SignedDuration::ZERO {
                        let why = if -left > LATE { "it was due at" } else { "it is" };
                        return Ok(Due::new(Kind::Plain, format!("{why} {}", scheduled(time, &trigger.spec.when))));
                    }
                    sleep(left.unsigned_abs().min(NAP)).await;
                }
            }
            When::WaitFor { every, within, again, .. } => (*every, *within, !again),
            When::Watch { every, within, .. } => (*every, *within, false),
        };
        let deadline = within.map(|within| trigger.since + SignedDuration::from_secs(within as i64));
        let (mut armed, mut failures) = (trigger.armed, 0);
        let spec = &trigger.spec;
        // What comes is of no interest beyond the panel, but that it is over is.
        let goes_on = spec.quiet && !spec.is_once();
        // New lines are nothing that lasts.
        let there = if matches!(spec.when, When::WaitFor { .. }) { THERE } else { WAITING };
        loop {
            let left = deadline.map(|deadline| deadline.duration_since(Timestamp::now()));
            if let (Some(left), Some(within)) = (left, within) && left <= SignedDuration::ZERO {
                let why = format!("it gave up, as nothing came within {within} s");
                if !goes_on {
                    self.draw(spec, FAILED, &why, true).await;
                }
                return Ok(Due { last: true, ..Due::new(Kind::Report, why) });
            }
            let look = self.look(trigger).await?;
            match &look {
                Look::Yes(..) => _ = self.there.get_or_insert_with(Timestamp::now),
                Look::No(_) => self.there = None,
                Look::First(_) | Look::Failed { .. } | Look::Over { .. } => {}
            }
            match look {
                Look::Yes(due, events) if armed && !goes_on => {
                    (failures, self.failing) = (0, false);
                    let due = self.judge(trigger, due, events, None).await?;
                    self.draw(spec, if due.is_some() { there } else { WAITING }, "", due.is_some() && spec.is_once()).await;
                    if let Some(due) = due {
                        return Ok(due);
                    }
                }
                Look::Yes(..) => {
                    (failures, self.failing) = (0, false);
                    self.draw(spec, there, "", false).await;
                }
                Look::No(_) => {
                    // What was left out may come again, and is asked about then.
                    let left_out = self.trigger().is_some_and(|trigger| trigger.known.is_some());
                    if (!armed || left_out) && matches!(trigger.spec.when, When::WaitFor { .. }) {
                        self.record(What::Armed)?;
                        armed = true;
                    }
                    (failures, self.failing) = (0, false);
                    self.draw(spec, WAITING, "", false).await;
                }
                Look::First(lines) => {
                    self.record(What::Seen { lines })?;
                    self.draw(spec, WAITING, "", false).await;
                }
                Look::Over { why, text } => {
                    self.draw(spec, THERE, &why, true).await;
                    return Ok(Due { text, last: true, ..Due::new(Kind::Report, why) });
                }
                Look::Failed { why, text } if once => {
                    self.draw(spec, FAILED, &why, true).await;
                    return Ok(Due { text, last: true, ..Due::new(Kind::Report, why) });
                }
                Look::Failed { why, text } => {
                    failures += 1;
                    if failures == FAILURES && !self.failing && !goes_on {
                        self.failing = true;
                        self.draw(spec, FAILED, &why, false).await;
                        let why = format!("{why}, {FAILURES} times in a row. It goes on looking");
                        return Ok(Due { text, ..Due::new(Kind::Report, why) });
                    }
                }
            }
            let left = left.map_or(Duration::MAX, |left| left.unsigned_abs());
            sleep(Duration::from_millis(every.saturating_mul(SECOND)).min(left)).await;
        }
    }

    /// Run the command, or tell the agent.
    async fn deliver(&mut self, trigger: &Trigger, mut due: Due, fresh: bool) -> anyhow::Result<()> {
        while let Some(after) = due.after {
            let left = after.duration_since(Timestamp::now());
            if left <= SignedDuration::ZERO {
                break;
            }
            sleep(left.unsigned_abs().min(NAP)).await;
        }
        if due.kind == Kind::Look && !fresh {
            match self.look(trigger).await? {
                Look::Yes(newer, events) => match self.judge(trigger, newer, events, Some(&due)).await? {
                    Some(newer) => {
                        due = newer;
                        let is_wait = matches!(trigger.spec.when, When::WaitFor { .. });
                        self.draw(&trigger.spec, if is_wait { THERE } else { WAITING }, "", trigger.spec.is_once()).await;
                    }
                    None => return self.record(What::Gone),
                },
                Look::No(_) | Look::First(_) => return self.record(What::Gone),
                // Better what was there than nothing.
                Look::Failed { .. } | Look::Over { .. } => {}
            }
        }
        if let Some(command) = trigger.spec.run.as_ref().filter(|_| due.kind != Kind::Report) {
            return self.run_command(&trigger.spec, command, due).await;
        }
        self.tell(&trigger.spec, due)
    }

    fn tell(&self, spec: &Spec, due: Due) -> anyhow::Result<()> {
        let mut now = self.state.now.lock().unwrap();
        if !self.state.is(&now, &self.name, self.id) {
            return Ok(());
        }
        let time = Timestamp::now();
        while now.turns.front().is_some_and(|turn| time.duration_since(*turn) > HOUR) {
            now.turns.pop_front();
        }
        let limit = self.state.settings.limit;
        if now.turns.len() >= limit {
            for name in now.all.keys().cloned().collect::<Vec<_>>() {
                // What is worked on would lose its end, and is paused if it fires again.
                if !matches!(now.all[&name].phase, Phase::Paused | Phase::Running { .. }) {
                    self.state.set_paused(&mut now, true, &name, &self.host)?;
                }
            }
            self.host.note(format!("Triggers fired {limit} times within an hour, so all are paused. Go on with /triggers resume."));
            self.state.show(&now, &self.host);
            return Ok(());
        }
        let mut text = message(&self.name, spec, &due, now.all[&self.name].left_out);
        if let Some(why) = now.broken.get(&self.name) {
            text += &format!("\n\n[The user sees less than you meant, as {why}]");
        }
        // Before the agent is told, so that nothing is done twice.
        self.state.record(&mut now, &self.name, What::Started { seen: due.seen.clone() })?;
        now.turns.push_back(time);
        now.told.push(Told { id: self.id, name: self.name.clone(), due, text: text.clone(), begun: false });
        self.state.show(&now, &self.host);
        self.host.wake(&text);
        Ok(())
    }

    async fn run_command(&mut self, spec: &Spec, command: &str, due: Due) -> anyhow::Result<()> {
        let _busy = self.host.busy();
        let cwd = self.state.now.lock().unwrap().cwd.clone();
        let mut input = tempfile::NamedTempFile::new()?;
        input.write_all(due.text.as_bytes())?;
        self.record(What::Started { seen: due.seen })?;
        let ctx = ToolCtx { cwd, env: self.host.env(), cancel: CancellationToken::new(), whole: true, printed: Default::default() };
        let arguments = json!({"command": command, "timeout": self.state.settings.run_timeout, "stdin_from": input.path()});
        let output = Bash::default().run(arguments, &ctx).await;
        if output.exit_code != Some(0) && !matches!(spec.when, When::At(_)) {
            self.output = last(&output.text, SEEN).into();
            self.draw(spec, FAILED, "its command failed", spec.is_once()).await;
        }
        let mut now = self.state.now.lock().unwrap();
        if output.exit_code == Some(0) {
            self.state.finish(&mut now, &self.name, self.id, What::Done)?;
        } else if self.state.is(&now, &self.name, self.id) {
            let last = matches!(now.all[&self.name].phase, Phase::Running { last: true });
            let why = output.exit_code.map_or("its command did not finish".into(), |code| format!("its command failed (exit code {code})"));
            self.state.record(&mut now, &self.name, What::Failed { why: why.clone() })?;
            let due = Due { text: tail(&output.text).into(), last, ..Due::new(Kind::Report, why) };
            self.state.record(&mut now, &self.name, What::Due(due))?;
        }
        self.state.show(&now, &self.host);
        Ok(())
    }
}
