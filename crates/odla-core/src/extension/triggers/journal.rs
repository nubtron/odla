//! What happened to the triggers of a session, one JSON object per line in a
//! file next to the session's. It is the only place where triggers are kept:
//! they are as they were after applying each line.
//!
//! It is not in the session's file, as going back in `/tree` must not bring
//! deleted triggers back.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use super::filter::{OnlyIf, Verdict, check_allow};
use super::when::Schedule;

/// Longer files are cut to the last [`KEEP`] lines when they are opened.
const LONG: usize = 400;
/// How many recent records a Journal keeps in memory for `/triggers log`.
const RECENT: usize = 64;
const KEEP: usize = 100;
/// The longest `within`: far enough for any use, and near enough for the clock.
pub const YEAR: u64 = 365 * 24 * 3600;
/// The longest one look may take, however long its script needs.
pub const LOOK_MAX: u64 = 3600;
/// So many judgments from before those stay too, to try another question on them.
const JUDGED: usize = 200;
/// How many lines of what is watched are remembered, at least.
const KNOWN: usize = 5000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    At(Schedule),
    /// Until `script` exits with 0. With `within`, only for so many seconds without it.
    WaitFor {
        script: String,
        every: u64,
        within: Option<u64>,
        again: bool,
        /// Seconds one look may take; the session's `check_timeout` if absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<u64>,
        /// Exits with 0 when what is waited for has failed. Checked only while `script` has not succeeded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fail_for: Option<String>,
        /// Why there is no `fail_for`: it cannot fail, only arrive or not.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cant_fail: Option<String>,
    },
    /// Until `script` prints a line that it did not print before. It is for bash, or Lua.
    /// With `within`, it ends after that many seconds without a new line.
    Watch {
        script: String,
        every: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        lua: bool,
        /// Seconds one look may take; the session's `check_timeout` if absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<u64>,
        /// Seconds without a new line before it gives up; absent if it goes on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        within: Option<u64>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub when: When,
    /// Lua that says which lines of a `Watch` may reach the agent or the command, by
    /// `event`, the line's JSON. What it does not clearly allow is dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<String>,
    /// A filter for what the script printed. Without one, each time counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_if: Option<OnlyIf>,
    /// Seconds one look can spend filtering. Uses the configured default if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<u64>,
    /// Events filtered in one look. Uses the configured default if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged: Option<usize>,
    /// What the agent is told to do.
    pub prompt: Option<String>,
    /// What is run instead of telling the agent.
    pub run: Option<String>,
    /// Lua that makes a view for the user after each look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<String>,
    /// Only the user sees what comes of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
    /// What the trigger looks after, so that no other open session does. They see this
    /// for as long as the trigger is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<String>,
}

impl Spec {
    /// What is wrong with it, whoever made it.
    pub(super) fn check(&self) -> anyhow::Result<()> {
        let (within, timeout) = match &self.when {
            When::WaitFor { within, timeout, .. } | When::Watch { within, timeout, .. } => (*within, *timeout),
            When::At(_) => (None, None),
        };
        ensure!(within.is_none_or(|within| (1..=YEAR).contains(&within)), "`within` has to be from 1 second to a year");
        ensure!(timeout.is_none_or(|timeout| (1..=LOOK_MAX).contains(&timeout)), "`timeout` has to be from 1 second to an hour");
        match &self.when {
            When::At(schedule) => {
                ensure!(self.prompt.is_some() || self.run.is_some(), "say what to do then, with `prompt` or `run`");
                ensure!(self.only_if.is_none(), "`only_if` is about what a script printed, and `at` has none");
                ensure!(self.panel.is_none() && !self.quiet, "`panel` and `quiet` are for `wait_for` or `watch`");
                ensure!(schedule.next(Timestamp::now(), &TimeZone::system()).is_some(), "this schedule never comes: {schedule:?}");
            }
            When::WaitFor { every, fail_for, cant_fail, .. } => {
                ensure!(*every > 0, "`every` has to be 1 or more");
                ensure!(fail_for.is_none() || cant_fail.is_none(), "give `fail_for` or why it cannot fail, not both");
                ensure!(fail_for.as_deref().is_none_or(|script| !script.trim().is_empty()), "the `fail_for` script is empty");
                ensure!(cant_fail.as_deref().is_none_or(|why| !why.trim().is_empty()), "say why `fail_for` cannot be given");
            }
            When::Watch { every, .. } => ensure!(*every > 0, "`every` has to be 1 or more"),
        }
        if let Some(allow) = &self.allow {
            ensure!(matches!(self.when, When::Watch { .. }), "`allow` is for `watch`");
            ensure!(!self.quiet, "nothing is told or run with `quiet`, so leave out `allow`");
            check_allow(allow)?;
        }
        check_budget(self.judging, self.judged)?;
        if let Some(filter) = &self.only_if {
            filter.check()?;
        } else {
            ensure!(self.judging.is_none() && self.judged.is_none(), "`judging` and `judged` need an `only_if` filter");
        }
        ensure!(self.prompt.is_none() || self.run.is_none(), "give only one of `prompt` and `run`");
        if self.quiet {
            ensure!(self.prompt.is_none() && self.run.is_none() && self.only_if.is_none(), "nothing is told or run with `quiet`, so leave out `prompt`, `run` and `only_if`");
            ensure!(self.panel.is_some() || self.is_once(), "`quiet` needs a `panel`, as nothing else shows what comes");
        }
        Ok(())
    }

    /// What decides who can reach the agent: the rule, and the script, as that says who
    /// each line is from. `None` without a rule.
    pub(super) fn guard(&self) -> Option<(&str, &str, bool)> {
        match (&self.allow, &self.when) {
            (Some(allow), When::Watch { script, lua, .. }) => Some((allow, script, *lua)),
            _ => None,
        }
    }

    /// Seconds one look may take: this trigger's `timeout`, or `default`.
    pub(super) fn look_timeout(&self, default: u64) -> u64 {
        match &self.when {
            When::WaitFor { timeout, .. } | When::Watch { timeout, .. } => timeout.unwrap_or(default),
            When::At(_) => default,
        }
    }

    /// Whether it is over once it has fired.
    pub fn is_once(&self) -> bool {
        matches!(self.when, When::At(Schedule::Once(_)) | When::WaitFor { again: false, .. })
    }
}

pub(super) fn check_budget(judging: Option<u64>, judged: Option<usize>) -> anyhow::Result<()> {
    ensure!(judging.is_none_or(|seconds| (1..=YEAR).contains(&seconds)), "`judging` has to be from 1 second to a year");
    ensure!(judged != Some(0), "`judged` has to be 1 or more");
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// It may have changed when its turn comes, so the script looks again.
    Look,
    Plain,
    /// About the trigger itself. The agent is told also when there is a command.
    Report,
}

/// What there is to do or to tell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Due {
    pub kind: Kind,
    pub why: String,
    /// What the script printed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// The lines that are known once this is told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen: Vec<u64>,
    /// The trigger ends after this, whatever it is.
    #[serde(default)]
    pub last: bool,
    /// Not told before this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Timestamp>,
    /// How many turns for this have failed.
    #[serde(default)]
    pub failed: usize,
}

impl Due {
    pub fn new(kind: Kind, why: impl Into<String>) -> Self {
        Self { kind, why: why.into(), text: String::new(), seen: Vec::new(), last: false, after: None, failed: 0 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Waiting,
    Due(Due),
    /// Holds whether the trigger ends after it.
    Running { last: bool },
    Paused,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Trigger {
    pub spec: Spec,
    pub phase: Phase,
    /// When it began to wait.
    pub since: Timestamp,
    /// Whether a `WaitFor` was seen not to be there since it last fired.
    pub armed: bool,
    /// The lines that a `Watch` has seen, as [`hash`]es. `None` before the first look.
    /// Of a `WaitFor`, the outputs that were left out since it was last not there.
    pub known: Option<Vec<u64>>,
    /// How much was left out since it last fired.
    #[serde(default)]
    pub left_out: usize,
    /// How many lines `allow` has refused.
    #[serde(default)]
    pub refused: usize,
    /// What was due when it was paused, for when it goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<Due>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum What {
    Created { spec: Spec },
    /// Where it was when the file was cut.
    Kept { state: Box<Trigger> },
    /// These lines are known from now on.
    Seen { lines: Vec<u64> },
    /// What was waited for is not there any more, so it can come again.
    Armed,
    /// What the filter did with `text`.
    Judged {
        #[serde(flatten)]
        verdict: Verdict,
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        there_for: Option<i64>,
        left_out: bool,
        /// Of the whole line or output.
        hash: u64,
    },
    /// `allow` did not let these lines through. Not what they say, as the agent can read this.
    Refused {
        lines: Vec<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        broken: Option<String>,
    },
    Due(Due),
    /// Told to the agent, or its command runs. It will not be repeated.
    Started { seen: Vec<u64> },
    Done,
    Failed { why: String },
    Cancelled,
    /// It was due, and on another look there was nothing any more.
    Gone,
    /// Odla ended before the work did.
    Interrupted,
    Paused,
    Resumed,
    Ended,
    /// How it ended stays to be seen, until the user goes on.
    Left { view: serde_json::Value },
    Cleared,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub at: Timestamp,
    pub name: String,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct All {
    triggers: BTreeMap<String, Trigger>,
    /// Of triggers that are over: when that was, and what is still shown of them.
    pub left: BTreeMap<String, (Timestamp, serde_json::Value)>,
}

impl Deref for All {
    type Target = BTreeMap<String, Trigger>;

    fn deref(&self) -> &Self::Target {
        &self.triggers
    }
}

impl DerefMut for All {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.triggers
    }
}

/// Do what `record` says to `all`.
pub fn apply(all: &mut All, record: &Record) {
    let Record { at, name, what } = record;
    match what {
        What::Left { view } => {
            all.left.insert(name.clone(), (*at, view.clone()));
            return;
        }
        What::Cleared => {
            all.left.remove(name);
            return;
        }
        What::Created { spec } => {
            all.left.remove(name);
            all.insert(name.clone(), Trigger { spec: spec.clone(), phase: Phase::Waiting, since: *at, armed: true, known: None, left_out: 0, refused: 0, held: None });
            return;
        }
        What::Kept { state } => {
            all.insert(name.clone(), (**state).clone());
            return;
        }
        What::Ended => {
            all.remove(name);
            return;
        }
        _ => {}
    }
    let Some(trigger) = all.get_mut(name) else { return };
    match what {
        What::Seen { lines } => learn(trigger, lines),
        What::Refused { lines, .. } => {
            learn(trigger, lines);
            trigger.refused += lines.len();
        }
        What::Armed => {
            trigger.armed = true;
            trigger.known = None;
        }
        What::Judged { left_out, hash, .. } => if *left_out {
            learn(trigger, &[*hash]);
            trigger.left_out += 1;
        },
        What::Due(due) => {
            trigger.phase = Phase::Due(due.clone());
            trigger.held = None;
        }
        What::Started { seen } => {
            if !seen.is_empty() {
                learn(trigger, seen);
            }
            let last = matches!(&trigger.phase, Phase::Due(due) if due.last) || trigger.spec.is_once();
            trigger.phase = Phase::Running { last };
            trigger.armed = !matches!(trigger.spec.when, When::WaitFor { .. });
            trigger.left_out = 0;
        }
        What::Done | What::Failed { .. } | What::Cancelled | What::Gone => {
            trigger.phase = Phase::Waiting;
            trigger.since = *at;
        }
        What::Interrupted => {
            let last = matches!(trigger.phase, Phase::Running { last: true });
            let why = "odla ended while this was being worked on. See what was done before going on";
            trigger.phase = Phase::Due(Due { last, ..Due::new(Kind::Report, why) });
        }
        What::Paused => if let Phase::Due(due) = std::mem::replace(&mut trigger.phase, Phase::Paused) {
            trigger.held = Some(due);
        },
        What::Resumed => {
            trigger.phase = trigger.held.take().map_or(Phase::Waiting, Phase::Due);
            trigger.since = *at;
        }
        What::Created { .. } | What::Kept { .. } | What::Ended | What::Left { .. } | What::Cleared => {}
    }
}

fn learn(trigger: &mut Trigger, lines: &[u64]) {
    let old = trigger.known.take().unwrap_or_default();
    let mut have = HashSet::new();
    // The last ones come first, so that the oldest are forgotten.
    let known = lines.iter().copied().chain(old).filter(|line| have.insert(*line));
    trigger.known = Some(known.take(lines.len().max(KNOWN)).collect());
}

/// FNV-1a. It must stay the same from one version to the next, as it is saved.
pub fn hash(line: &str) -> u64 {
    line.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

/// The file, which only one odla has open.
pub struct Journal {
    file: File,
    recent: std::collections::VecDeque<Record>,
}

pub enum Opened {
    Here(Journal, All),
    /// Another odla has it open. These are its triggers.
    Elsewhere(All, bool),
}

/// Not `.jsonl`, as that would be a session.
pub fn beside(session: &Path) -> PathBuf {
    session.with_extension("triggers")
}

/// The lines that can be read, and how many there are. A last one may be cut short.
pub fn read(path: &Path, last: usize) -> anyhow::Result<(Vec<Record>, All)> {
    let all = All::default();
    let file = match File::open(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((Vec::new(), all)),
        file => file.with_context(|| format!("opening {}", path.display()))?,
    };
    parse(BufReader::new(file), last, all)
}

/// The records in what was read, keeping the last `last` of them.
fn parse(reader: impl Read, last: usize, mut all: All) -> anyhow::Result<(Vec<Record>, All)> {
    let mut records = std::collections::VecDeque::new();
    for line in BufReader::new(reader).split(b'\n') {
        let Ok(record) = serde_json::from_slice::<Record>(&line?) else { continue };
        apply(&mut all, &record);
        records.push_back(record);
        if records.len() > last {
            records.pop_front();
        }
    }
    Ok((records.into(), all))
}

fn lock(path: &Path) -> anyhow::Result<Option<File>> {
    let file = crate::sys::private(OpenOptions::new().read(true).append(true).create(true)).open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    for _ in 0..20 {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            // A script that is just being started has all files open for a moment.
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            // Windows reports a held lock as ERROR_LOCK_VIOLATION here,
            // where Unix says it would block: same meaning, keep waiting.
            Err(TryLockError::Error(error)) if error.raw_os_error() == Some(33) => std::thread::sleep(Duration::from_millis(10)),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    Ok(None)
}

/// [`lock`], once only, for whoever must not wait: `Ok(None)` when the file
/// is held, which may only be a program that is just being started.
fn lock_once(path: &Path) -> anyhow::Result<Option<File>> {
    let file = crate::sys::private(OpenOptions::new().read(true).append(true).create(true)).open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) if error.raw_os_error() == Some(33) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Whether `error` is Windows refusing access to a locked region
/// (os error 33), which is how a held journal lock shows there.
pub(crate) fn locked_by_other(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<std::io::Error>().is_some_and(|io| io.raw_os_error() == Some(33)))
}

impl Journal {
    pub fn open(path: &Path) -> anyhow::Result<Opened> {
        let Some(file) = lock(path)? else {
            // On Windows the holder's lock bars even reading, so the state
            // another odla has is simply not there to read.
            let (all, readable) = match read(path, 0) {
                Ok((_, all)) => (all, true),
                Err(error) if locked_by_other(&error) => (All::default(), false),
                Err(error) => return Err(error),
            };
            return Ok(Opened::Elsewhere(all, readable));
        };
        Self::open_locked(path, file)
    }

    /// [`Self::open`], without waiting for the lock: `Ok(None)` when held.
    /// For the interface thread, which the retry in [`lock`] must not stall;
    /// whoever calls this can finish the job on another thread.
    pub fn open_try(path: &Path) -> anyhow::Result<Option<Opened>> {
        let Some(file) = lock_once(path)? else { return Ok(None) };
        Self::open_locked(path, file).map(Some)
    }

    fn open_locked(path: &Path, mut file: File) -> anyhow::Result<Opened> {
        // Read through the locked handle: on Windows the lock is mandatory,
        // so opening the path again here would be refused as locked.
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut bytes)?;
        let (records, all) = parse(bytes.as_slice(), LONG + 1, All::default())?;
        if records.len() > LONG {
            // The lock is on the file, so the new one needs its own before it is there.
            let new = path.with_extension("triggers-new");
            let _ = fs::remove_file(&new);
            let Some(cut) = lock(&new)? else { return Ok(Opened::Elsewhere(all, true)) };
            let mut journal = Self { file: cut, recent: std::collections::VecDeque::new() };
            let (old, last) = records.split_at(records.len() - KEEP);
            let judged: Vec<_> = old.iter().filter(|record| matches!(record.what, What::Judged { .. })).collect();
            for record in judged[judged.len().saturating_sub(JUDGED)..].iter().copied().chain(last) {
                journal.write(record)?;
            }
            for (name, (at, view)) in &all.left {
                journal.write(&Record { at: *at, name: name.clone(), what: What::Left { view: view.clone() } })?;
            }
            for (name, state) in all.iter() {
                journal.write(&Record { at: Timestamp::now(), name: name.clone(), what: What::Kept { state: Box::new(state.clone()) } })?;
            }
            // The file being replaced must not be open on Windows.
            drop(file);
            fs::rename(&new, path)?;
            return Ok(Opened::Here(journal, all));
        }
        // Do not go on in a line that was cut short.
        if bytes.last().is_some_and(|byte| *byte != b'\n') {
            file.write_all(b"\n")?;
        }
        Ok(Opened::Here(Self { file, recent: records.iter().rev().take(RECENT).rev().cloned().collect() }, all))
    }

    pub fn write(&mut self, record: &Record) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.file.write_all(&line).context("writing down what happened to a trigger")?;
        self.recent.push_back(record.clone());
        if self.recent.len() > RECENT {
            self.recent.pop_front();
        }
        Ok(())
    }

    /// The last records written or read, for `/triggers log` without
    /// re-reading a file this journal holds locked.
    pub fn recent(&self) -> Vec<Record> {
        self.recent.iter().cloned().collect()
    }

    /// All that is in the file, through the handle that has it locked.
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut text = String::new();
        (&self.file).seek(SeekFrom::Start(0)).unwrap();
        (&self.file).read_to_string(&mut text).unwrap();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, what: What) -> Record {
        Record { at: Timestamp::now(), name: name.into(), what }
    }

    fn watch() -> What {
        What::Created { spec: Spec { when: When::Watch { script: "ls".into(), every: 5, lua: false, timeout: None, within: None }, allow: None, only_if: None, judging: None, judged: None, prompt: None, run: None, panel: None, quiet: false, claim: None } }
    }

    fn due() -> What {
        What::Due(Due { text: "b".into(), seen: vec![3], ..Due::new(Kind::Look, "new") })
    }

    fn open(path: &Path) -> (Journal, All) {
        match Journal::open(path).unwrap() {
            Opened::Here(journal, all) => (journal, all),
            Opened::Elsewhere(..) => panic!("it is locked"),
        }
    }

    #[test]
    fn records_from_before_timeout_and_watch_within_still_read() {
        for (line, want) in [
            (
                r#"{"at":"2026-01-01T00:00:00Z","name":"w","event":"created","spec":{"when":{"watch":{"script":"ls","every":5}},"prompt":"x"}}"#,
                When::Watch { script: "ls".into(), every: 5, lua: false, timeout: None, within: None },
            ),
            (
                r#"{"at":"2026-01-01T00:00:00Z","name":"w","event":"created","spec":{"when":{"wait_for":{"script":"ls","every":5,"within":null,"again":false}},"prompt":"x"}}"#,
                When::WaitFor { script: "ls".into(), every: 5, within: None, again: false, timeout: None, fail_for: None, cant_fail: None },
            ),
        ] {
            let record: Record = serde_json::from_str(line).unwrap();
            let mut all = All::default();
            apply(&mut all, &record);
            assert_eq!(all["w"].spec.when, want);
        }
    }

    #[test]
    fn triggers_are_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.triggers");
        let mut live = All::default();
        for what in [
            watch(), What::Seen { lines: vec![1, 2] }, due(), What::Started { seen: vec![3] }, What::Done,
            due(), What::Gone, What::Paused, What::Resumed, due(),
        ] {
            let (mut journal, all) = open(&path);
            assert_eq!(all, live);
            let record = record("w", what);
            journal.write(&record).unwrap();
            apply(&mut live, &record);
        }
        let known: HashSet<u64> = live["w"].known.clone().unwrap().into_iter().collect();
        assert_eq!(known, HashSet::from([1, 2, 3]));
        assert!(matches!(live["w"].phase, Phase::Due(Due { kind: Kind::Look, .. })));
    }

    #[test]
    fn a_long_journal_is_cut_and_loses_no_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.triggers");
        let (mut journal, _) = open(&path);
        journal.write(&record("old", watch())).unwrap();
        journal.write(&record("old", What::Seen { lines: vec![7] })).unwrap();
        for _ in 0..LONG {
            journal.write(&record("gone", watch())).unwrap();
            journal.write(&record("gone", What::Ended)).unwrap();
        }
        journal.write(&record("gone", What::Left { view: "bye".into() })).unwrap();
        for _ in 0..KEEP {
            journal.write(&record("old", What::Armed)).unwrap();
        }
        drop(journal);
        let (journal, all) = open(&path);
        assert_eq!(all.left["gone"].1, "bye");
        assert_eq!(all.keys().collect::<Vec<_>>(), ["old"]);
        drop(journal);
        assert_eq!(read(&path, LONG).unwrap().0.len(), KEEP + 2);
        // The new file is locked, too. (Elsewhere state itself cannot be
        // read back through the lock on Windows, only on Unix.)
        #[cfg(not(windows))]
        {
            let journal = open(&path).0;
            assert!(matches!(Journal::open(&path).unwrap(), Opened::Elsewhere(others, _) if others == all));
            drop(journal);
        }
        assert_eq!(open(&path).1, all);
    }

    #[test]
    fn judgments_stay_longer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.triggers");
        let (mut journal, _) = open(&path);
        journal.write(&record("w", watch())).unwrap();
        for hash in 0..LONG as u64 {
            let what = What::Judged {
                verdict: Verdict::Cutoff { question: crate::decision::Question::Plain("q".into()), yes: 0.1, sure_no: None, model: None },
                text: "t".into(), model: "m".into(), there_for: None, left_out: true, hash,
            };
            journal.write(&record("w", what)).unwrap();
        }
        drop(journal);
        let (_, all) = open(&path);
        assert_eq!((all["w"].left_out, all["w"].known.as_ref().unwrap().len()), (LONG, LONG));
        assert_eq!(read(&path, LONG).unwrap().0.len(), JUDGED + KEEP + 1);
        assert_eq!(open(&path).1, all);
    }

    #[test]
    fn a_line_cut_short_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.triggers");
        open(&path).0.write(&record("w", watch())).unwrap();
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"at\":").unwrap();
        open(&path).0.write(&record("w", What::Paused)).unwrap();
        assert_eq!(open(&path).1["w"].phase, Phase::Paused);
    }

    #[test]
    fn work_that_was_interrupted_is_told_and_not_repeated() {
        let mut all = All::default();
        for what in [watch(), due(), What::Started { seen: vec![1] }, What::Interrupted] {
            apply(&mut all, &record("w", what));
        }
        let Phase::Due(due) = &all["w"].phase else { panic!() };
        assert!(due.kind == Kind::Report && !due.last && due.why.contains("ended while"));
        assert_eq!(all["w"].known, Some(vec![1]));
    }
}
