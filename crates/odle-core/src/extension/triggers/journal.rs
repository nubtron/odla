//! What happened to the triggers of a session, one JSON object per line in a
//! file next to the session's. It is the only place where triggers are kept:
//! they are as they were after applying each line.
//!
//! It is not in the session's file, as going back in `/tree` must not bring
//! deleted triggers back.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::when::Schedule;

/// Longer files are cut to the last [`KEEP`] lines when they are opened.
const LONG: usize = 400;
const KEEP: usize = 100;
/// How many lines of what is watched are remembered, at least.
const KNOWN: usize = 5000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    At(Schedule),
    /// Until `script` exits with 0. With `within`, only for so many seconds.
    WaitFor { script: String, every: u64, within: Option<u64>, again: bool },
    /// Until `script` prints a line that it did not print before.
    Watch { script: String, every: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub when: When,
    /// What the agent is told to do.
    pub prompt: Option<String>,
    /// What is run instead of telling the agent.
    pub run: Option<String>,
}

impl Spec {
    /// Whether it is over once it has fired.
    pub fn is_once(&self) -> bool {
        matches!(self.when, When::At(Schedule::Once(_)) | When::WaitFor { again: false, .. })
    }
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
    pub known: Option<Vec<u64>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum What {
    Created { spec: Spec },
    /// Where it was when the file was cut.
    Kept { state: Trigger },
    /// These lines are known from now on.
    Seen { lines: Vec<u64> },
    /// What was waited for is not there any more, so it can come again.
    Armed,
    Due(Due),
    /// Told to the agent, or its command runs. It will not be repeated.
    Started { seen: Vec<u64> },
    Done,
    Failed { why: String },
    Cancelled,
    /// It was due, and on another look there was nothing any more.
    Gone,
    /// Odle ended before the work did.
    Interrupted,
    Paused,
    Resumed,
    Ended,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub at: Timestamp,
    pub name: String,
    #[serde(flatten)]
    pub what: What,
}

pub type All = BTreeMap<String, Trigger>;

/// Do what `record` says to `all`.
pub fn apply(all: &mut All, record: &Record) {
    let Record { at, name, what } = record;
    match what {
        What::Created { spec } => {
            all.insert(name.clone(), Trigger { spec: spec.clone(), phase: Phase::Waiting, since: *at, armed: true, known: None });
            return;
        }
        What::Kept { state } => {
            all.insert(name.clone(), state.clone());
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
        What::Armed => trigger.armed = true,
        What::Due(due) => trigger.phase = Phase::Due(due.clone()),
        What::Started { seen } => {
            if !seen.is_empty() {
                learn(trigger, seen);
            }
            let last = matches!(&trigger.phase, Phase::Due(due) if due.last) || trigger.spec.is_once();
            trigger.phase = Phase::Running { last };
            trigger.armed = !matches!(trigger.spec.when, When::WaitFor { .. });
        }
        What::Done | What::Failed { .. } | What::Cancelled | What::Gone => {
            trigger.phase = Phase::Waiting;
            trigger.since = *at;
        }
        What::Interrupted => {
            let last = matches!(trigger.phase, Phase::Running { last: true });
            let why = "odle ended while this was being worked on. See what was done before going on";
            trigger.phase = Phase::Due(Due { last, ..Due::new(Kind::Report, why) });
        }
        What::Paused => trigger.phase = Phase::Paused,
        What::Resumed => {
            trigger.phase = Phase::Waiting;
            trigger.since = *at;
        }
        What::Created { .. } | What::Kept { .. } | What::Ended => {}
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

/// The file, which only one odle has open.
pub struct Journal(File);

pub enum Opened {
    Here(Journal, All),
    /// Another odle has it open. These are its triggers.
    Elsewhere(All),
}

/// Not `.jsonl`, as that would be a session.
pub fn beside(session: &Path) -> PathBuf {
    session.with_extension("triggers")
}

/// The lines that can be read, and how many there are. A last one may be cut short.
pub fn read(path: &Path, last: usize) -> anyhow::Result<(Vec<Record>, All)> {
    let (mut all, mut records) = (All::new(), std::collections::VecDeque::new());
    let file = match File::open(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((Vec::new(), all)),
        file => file.with_context(|| format!("opening {}", path.display()))?,
    };
    for line in BufReader::new(file).split(b'\n') {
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
    let file = OpenOptions::new().append(true).create(true).mode(0o600).open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    for _ in 0..20 {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            // A script that is just being started has all files open for a moment.
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    Ok(None)
}

impl Journal {
    pub fn open(path: &Path) -> anyhow::Result<Opened> {
        let Some(mut file) = lock(path)? else {
            return Ok(Opened::Elsewhere(read(path, 0)?.1));
        };
        let (records, all) = read(path, LONG + 1)?;
        if records.len() > LONG {
            // The lock is on the file, so the new one needs its own before it is there.
            let new = path.with_extension("triggers-new");
            let _ = fs::remove_file(&new);
            let Some(cut) = lock(&new)? else { return Ok(Opened::Elsewhere(all)) };
            let mut journal = Self(cut);
            for record in &records[records.len() - KEEP..] {
                journal.write(record)?;
            }
            for (name, state) in &all {
                journal.write(&Record { at: Timestamp::now(), name: name.clone(), what: What::Kept { state: state.clone() } })?;
            }
            fs::rename(&new, path)?;
            return Ok(Opened::Here(journal, all));
        }
        // Do not go on in a line that was cut short.
        if fs::read(path)?.last().is_some_and(|byte| *byte != b'\n') {
            file.write_all(b"\n")?;
        }
        Ok(Opened::Here(Self(file), all))
    }

    pub fn write(&mut self, record: &Record) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.0.write_all(&line).context("writing down what happened to a trigger")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, what: What) -> Record {
        Record { at: Timestamp::now(), name: name.into(), what }
    }

    fn watch() -> What {
        What::Created { spec: Spec { when: When::Watch { script: "ls".into(), every: 5 }, prompt: None, run: None } }
    }

    fn due() -> What {
        What::Due(Due { text: "b".into(), seen: vec![3], ..Due::new(Kind::Look, "new") })
    }

    fn open(path: &Path) -> (Journal, All) {
        match Journal::open(path).unwrap() {
            Opened::Here(journal, all) => (journal, all),
            Opened::Elsewhere(_) => panic!("it is locked"),
        }
    }

    #[test]
    fn triggers_are_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.triggers");
        let mut live = All::new();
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
        drop(journal);
        let (journal, all) = open(&path);
        assert_eq!(all.keys().collect::<Vec<_>>(), ["old"]);
        assert_eq!(read(&path, LONG).unwrap().0.len(), KEEP + 1);
        // The new file is locked, too.
        assert!(matches!(Journal::open(&path).unwrap(), Opened::Elsewhere(others) if others == all));
        drop(journal);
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
        let mut all = All::new();
        for what in [watch(), due(), What::Started { seen: vec![1] }, What::Interrupted] {
            apply(&mut all, &record("w", what));
        }
        let Phase::Due(due) = &all["w"].phase else { panic!() };
        assert!(due.kind == Kind::Report && !due.last && due.why.contains("ended while"));
        assert_eq!(all["w"].known, Some(vec![1]));
    }
}
