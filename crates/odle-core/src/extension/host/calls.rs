//! The calls that run, of the model and in its scripts, and those of them that go on
//! in the background as jobs.

use std::iter::successors;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::tools::lua::label;
use crate::tools::{Live, Printed};

/// Who a message about a job is from, as [`woken`] tells.
pub const JOBS: &str = "jobs";

#[derive(Default)]
pub(super) struct Calls {
    /// The number of the last job.
    last: u32,
    running: Vec<Arc<Call>>,
}

/// A call, from before any extension looks at it until it has its result.
pub(crate) struct Call {
    id: String,
    tool: String,
    about: String,
    since: Instant,
    /// The script that makes it.
    script: Option<Arc<Call>>,
    /// Also cancelled with that of the script.
    pub stop: CancellationToken,
    /// Cancelled when the model asked not to wait for it.
    pub background: CancellationToken,
    /// Which extension stopped it, and why.
    stopped: OnceLock<String>,
    /// What it waits for outside this terminal.
    waits: Mutex<Vec<Arc<str>>>,
    /// How often it is held up here, by the user or another call; see [`hold`].
    held: AtomicUsize,
    pub printed: Live,
    /// If it is a script, a line for each call that it made; see [`log`](crate::tools::lua::log).
    pub made: Mutex<Vec<String>>,
    /// Set once it goes on in the background.
    job: OnceLock<Job>,
}

struct Job {
    number: u32,
    /// The session it is of.
    left: CancellationToken,
    /// A restart would lose it.
    _busy: TaskTrackerToken,
}

tokio::task_local! {
    /// The one that this task runs.
    static CALL: Arc<Call>;
}

impl Call {
    pub fn in_script(&self) -> bool {
        self.script.is_some()
    }

    pub fn take_made(&self) -> Vec<String> {
        std::mem::take(&mut self.made.lock().unwrap())
    }

    /// It, or the script it is in, if that is a job.
    fn job(&self) -> Option<&Job> {
        successors(Some(self), |call| call.script.as_deref()).find_map(|call| call.job.get())
    }

    /// Tell the model, as it would else take the user to have stopped it.
    pub fn say_why_stopped(&self, output: &mut ToolOutput) {
        // It may have ended by itself just before.
        if let Some(why) = self.stopped.get().filter(|_| output.is_error) {
            output.text.push_str(&format!("\n[{why}]"));
        }
    }

    fn is_part_of(&self, other: &Self) -> bool {
        successors(Some(self), |call| call.script.as_deref()).any(|call| std::ptr::eq(call, other))
    }
}

/// The model does not wait for the current call, or for the script that makes it.
pub(crate) fn go_to_background() {
    let _ = CALL.try_with(|call| {
        let outermost = successors(Some(call), |call| call.script.as_ref()).last();
        outermost.unwrap_or(call).background.cancel();
    });
}

/// The current call, if any, cannot go on until the result is dropped. This is for the
/// user to see; what the model is told of is [`Host::waiting`].
pub(crate) fn hold() -> Held {
    let call = CALL.try_with(Arc::clone).ok();
    if let Some(call) = &call {
        call.held.fetch_add(1, Ordering::Relaxed);
    }
    Held(call)
}

/// From [`hold`].
#[must_use = "the call goes on once this is dropped"]
pub(crate) struct Held(Option<Arc<Call>>);

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(call) = &self.0 {
            call.held.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// The call runs until this is dropped.
pub(crate) struct Running {
    host: Host,
    pub call: Arc<Call>,
}

impl Running {
    /// Do the `work` of the call.
    pub async fn during<T>(&self, work: impl Future<Output = T>) -> T {
        CALL.scope(Arc::clone(&self.call), work).await
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.host.shared.calls.lock().unwrap().running.retain(|call| !Arc::ptr_eq(call, &self.call));
        if self.call.job.get().is_some() {
            self.host.show_jobs();
        }
    }
}

/// From [`Host::waiting`]. Dropping it says that the wait is over.
#[must_use = "the wait is over once this is dropped"]
pub struct Waiting(Option<(Weak<Call>, Arc<str>)>);

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some((call, about)) = &self.0 && let Some(call) = call.upgrade() {
            call.waits.lock().unwrap().retain(|other| !Arc::ptr_eq(other, about));
        }
    }
}

/// A call and how it is doing, from [`Host::calls`].
#[derive(Clone, Debug)]
pub struct RunningCall {
    /// As in [`Event::ToolStart`]. For a call in a script, `<id of the script>/<number>`.
    pub id: String,
    pub tool: String,
    /// The tool and its first argument, as in the list of jobs.
    pub about: String,
    /// Before any extension looked at it.
    pub since: Instant,
    /// Its number once it is a job, or the script that it is in.
    pub job: Option<u32>,
    /// `None` for a tool that does not say, such as a script itself, and before it runs.
    pub output: Option<Printed>,
    /// The name of the extension that asked.
    by: &'static str,
    call: Weak<Call>,
}

impl RunningCall {
    /// Stop it, and tell the model `why`. For a script, this stops all in it; a script
    /// whose call is stopped gets an error from that, and can go on. `false` if it
    /// already ended.
    pub fn stop(&self, why: &str) -> bool {
        let Some(call) = self.call.upgrade().filter(|call| !call.stop.is_cancelled()) else { return false };
        let _ = call.stopped.set(format!("Stopped by the extension {}: {why}", self.by));
        call.stop.cancel();
        true
    }
}

impl Host {
    /// `call` runs from now on, as a part of the script that makes it, if one does.
    pub(crate) fn start_call(&self, call: &ToolCall) -> Running {
        let script = CALL.try_with(Arc::clone).ok();
        let tool = call.function.name.to_string();
        let call = Arc::new(Call {
            id: call.id.to_string(),
            about: label(&tool, &call.function.arguments_value()),
            tool,
            since: Instant::now(),
            stop: script.as_ref().map_or_else(|| self.left(), |script| script.stop.clone()).child_token(),
            background: CancellationToken::new(),
            stopped: OnceLock::new(),
            script,
            made: Mutex::default(),
            waits: Mutex::default(),
            held: AtomicUsize::new(0),
            printed: Live::default(),
            job: OnceLock::new(),
        });
        self.shared.calls.lock().unwrap().running.push(Arc::clone(&call));
        Running { host: self.clone(), call }
    }

    /// The call goes on in the background from now on. Gives its number.
    pub(crate) fn make_job(&self, call: &Call) -> u32 {
        let (left, busy) = (self.left(), self.busy());
        let number = {
            let mut calls = self.shared.calls.lock().unwrap();
            calls.last += 1;
            let _ = call.job.set(Job { number: calls.last, left, _busy: busy });
            calls.last
        };
        self.show_jobs();
        number
    }

    /// Tell the agent there is now, which may be another one than made the call.
    pub(crate) fn job_ended(&self, call: &Call, output: ToolOutput) {
        let Some(job) = call.job.get().filter(|job| !job.left.is_cancelled()) else { return };
        let how = if output.is_error { "failed" } else { "ended" };
        let text = format!("Job {} ({}) {how} after {}. Its result:\n\n{}", job.number, call.about, lasted(call.since.elapsed()), output.text);
        self.command(Command::JobEnded { text: from(JOBS, &text), images: output.images, calls: call.take_made() });
    }

    /// The calls that run now, with jobs and the calls in scripts, and what they
    /// printed so far. To watch one, look again from time to time.
    pub fn calls(&self) -> Vec<RunningCall> {
        let calls = self.shared.calls.lock().unwrap();
        calls.running.iter().map(|call| RunningCall {
            id: call.id.clone(),
            tool: call.tool.clone(),
            about: call.about.clone(),
            since: call.since,
            job: call.job().map(|job| job.number),
            output: call.printed.read(),
            by: self.name,
            call: Arc::downgrade(call),
        }).collect()
    }

    /// The ids of the calls that cannot go on now, as they wait for the user, for another
    /// call that changes the same file, or for what an extension said with [`Self::waiting`].
    pub fn held_up(&self) -> Vec<String> {
        let calls = self.shared.calls.lock().unwrap();
        let is_held = |call: &&Arc<Call>| call.held.load(Ordering::Relaxed) > 0 || !call.waits.lock().unwrap().is_empty();
        calls.running.iter().filter(is_held).map(|call| call.id.clone()).collect()
    }

    /// What still runs in the background, and the last line that each printed.
    pub fn list_jobs(&self) -> String {
        let calls = self.shared.calls.lock().unwrap();
        let line = |(call, job): (&Arc<Call>, &Job)| {
            let waits = calls.waits(call).map(|about| format!(", waits for {about}")).unwrap_or_default();
            // A script can run several commands at once.
            let printed = calls.parts(call).filter_map(|part| part.printed.read()).max_by_key(|printed| printed.last);
            let printed = printed.map(|printed| format!("\n  {}", last_line(&printed))).unwrap_or_default();
            format!("Job {} ({}) for {}{waits}{printed}", job.number, call.about, lasted(call.since.elapsed()))
        };
        let lines: Vec<_> = calls.jobs().map(line).collect();
        if lines.is_empty() { "No jobs are running.".into() } else { lines.join("\n") }
    }

    pub fn has_jobs(&self) -> bool {
        self.shared.calls.lock().unwrap().jobs().next().is_some()
    }

    /// `false` if there is none with this number. The agent is told once it stopped.
    pub fn stop_job(&self, number: u32) -> bool {
        let calls = self.shared.calls.lock().unwrap();
        let job = calls.jobs().find(|(_, job)| job.number == number);
        job.inspect(|(call, _)| call.stop.cancel()).is_some()
    }

    fn show_jobs(&self) {
        let count = self.shared.calls.lock().unwrap().jobs().count();
        let text = match count {
            0 => None,
            1 => Some("1 job".into()),
            count => Some(format!("{count} jobs").into()),
        };
        self.emit(Event::Status { extension: JOBS, text });
    }

    /// Say that the current call waits for something outside this terminal, such as
    /// "approval in #ops", until the result is dropped. It becomes a job like any
    /// other, but the model and the list of jobs are told what it waits for. Call this
    /// where the call runs, as in [`Extension::tool_call`] or a tool: in a task of your
    /// own, there is no current call, and it does nothing.
    pub fn waiting(&self, about: impl Into<String>) -> Waiting {
        let about: Arc<str> = about.into().into();
        Waiting(CALL.try_with(|call| {
            call.waits.lock().unwrap().push(Arc::clone(&about));
            (Arc::downgrade(call), about)
        }).ok())
    }

    /// Whether a script of the model made the current call, not the model itself. Like
    /// [`Self::waiting`], this has to be asked where the call runs; else it is `false`.
    pub fn in_script(&self) -> bool {
        CALL.try_with(|call| call.in_script()).unwrap_or(false)
    }

    /// What the call waits for, or those in it.
    pub(crate) fn waits(&self, call: &Call) -> Option<String> {
        self.shared.calls.lock().unwrap().waits(call)
    }
}

impl Calls {
    fn jobs(&self) -> impl Iterator<Item = (&Arc<Call>, &Job)> {
        self.running.iter().filter_map(|call| Some((call, call.job.get()?)))
    }

    /// The call and, for a script, those in it.
    fn parts(&self, call: &Call) -> impl Iterator<Item = &Arc<Call>> {
        self.running.iter().filter(move |part| part.is_part_of(call))
    }

    fn waits(&self, call: &Call) -> Option<String> {
        let waits: Vec<_> = self.parts(call).flat_map(|part| part.waits.lock().unwrap().clone()).collect();
        (!waits.is_empty()).then(|| waits.join(" and "))
    }
}

/// What a call printed last, and when.
fn last_line(printed: &Printed) -> String {
    // A progress bar goes back to the start of its line.
    let line = printed.tail.split(['\n', '\r']).map(str::trim).rfind(|line| !line.is_empty());
    match line {
        Some(line) => format!("printed {} ago: {}", lasted(printed.last.elapsed()), line.chars().take(200).collect::<String>()),
        None => "printed nothing so far".into(),
    }
}

fn lasted(time: Duration) -> String {
    match time.as_secs() {
        seconds @ ..120 => format!("{seconds} s"),
        seconds @ ..7200 => format!("{} min", seconds / 60),
        seconds => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}
