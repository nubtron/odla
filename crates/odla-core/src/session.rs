//! Conversations on disk: one JSON object per line, appended as they happen.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::agent::CallKind;
use crate::cache::{CacheMiss, Previous};
use crate::config::SCOUT;
use crate::extension::{from, woken};
use crate::message::{Message, UserContent};
use crate::model::{Cost, Effort, Pricing, Usage};
use crate::{paths, skills, sys};

pub const VERSION: u32 = 1;

const SUMMARY: &str = "[Summary of the conversation so far]\n\n";

/// The message that stands for the messages `text` sums up.
pub fn summary_message(text: &str) -> Message {
    Message::user(format!("{SUMMARY}{text}"))
}

const BRANCH: &str = "[Summary of a branch of this conversation that the user left to go back to this point. \
Files changed there are still changed.]\n\n";

/// The message that tells the model of a branch that was left.
pub fn branch_message(summary: &str) -> Message {
    Message::user(format!("{BRANCH}{summary}"))
}

/// The summary, if [`branch_message`] made this text.
pub fn branch_summary(text: &str) -> Option<&str> {
    text.strip_prefix(BRANCH)
}

/// Whether the text of a user message is a summary, of either kind.
pub fn is_summary(text: &str) -> bool {
    text.starts_with(SUMMARY) || branch_summary(text).is_some()
}

const RAN: &str = "<command-run-by-user>\n";
const PRINTED: &str = "\n</command-run-by-user>\n<output>\n";

/// The message that tells the model of a command that the user ran.
pub fn ran_message(command: &str, output: &str) -> Message {
    Message::user(format!("{RAN}{command}{PRINTED}{}\n</output>", output.trim_end()))
}

/// The command and its output, if [`ran_message`] made this text.
pub fn ran(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix(RAN)?.strip_suffix("\n</output>")?.split_once(PRINTED)
}

/// What a part of a conversation was made with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Used {
    /// `provider/model`, as in the settings.
    pub model: String,
    pub effort: Effort,
}

/// Who started the agent that has a session, so that it can be opened again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Starter {
    /// The session of that one.
    pub session: String,
    /// The type of the agent; `None` if it is one like its starter. It was `scout`
    /// or not before there were others.
    #[serde(default, alias = "scout", deserialize_with = "agent_type", skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

fn agent_type<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Is {
        Scout(bool),
        Type(String),
    }
    Ok(match Is::deserialize(from)? {
        Is::Scout(scout) => scout.then(|| SCOUT.into()),
        Is::Type(name) => Some(name),
    })
}

/// The session of an agent that another one started.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AgentSession {
    pub path: PathBuf,
    pub cwd: PathBuf,
    /// See [`Starter::agent`].
    pub agent: Option<String>,
    /// See [`Session::fork`].
    pub fork: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Entry {
    Session {
        version: u32,
        id: String,
        cwd: PathBuf,
        /// The last entry that is from another session; see [`Session::fork`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forked: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        starter: Option<Box<Starter>>,
    },
    /// Moving without sending a message must survive a restart, too.
    Branch { parent: Option<Uuid> },
    Message {
        id: Uuid,
        parent: Option<Uuid>,
        message: Message,
        /// If it is not the same as for the message before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        used: Option<Used>,
        /// What the provider counted for a reply and its request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Box<Usage>>,
        /// Those that scripts made, whose results are in the message, a line for each.
        /// The model does not get them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        calls: Vec<String>,
    },
    /// `message` sums up everything before `first_kept`, or everything so far.
    Compaction { id: Uuid, parent: Option<Uuid>, message: Message, first_kept: Option<Uuid> },
    /// A call of a model that made no message, for the cost.
    Spent { kind: CallKind, model: String, usage: Box<Usage> },
    /// What the session is called from now on, on all branches. `None`: by its first
    /// prompt again.
    Name { title: Option<String> },
}

/// An [`Entry`] without what the message says.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Link {
    Session { version: u32, id: String, cwd: PathBuf, forked: Option<Uuid> },
    Branch { parent: Option<Uuid> },
    #[serde(alias = "compaction")]
    Message { id: Uuid, parent: Option<Uuid>, usage: Option<Paid> },
    Spent { usage: Paid },
    Name {},
}

/// What is needed of a [`Usage`] to add up the cost.
#[derive(Deserialize)]
struct Paid {
    cost: Option<Cost>,
}

#[derive(Debug)]
pub struct Session {
    pub id: String,
    pub path: PathBuf,
    cwd: PathBuf,
    /// Written with the first message.
    pub starter: Option<Box<Starter>>,
    /// Opened by the first message, so an unused session leaves no file. It is
    /// locked; see [`lock`].
    file: Option<Arc<File>>,
    last: Option<Uuid>,
    /// The entry of each message in use, oldest first.
    ids: Vec<Uuid>,
    /// What the next message is made with. After opening, what the last one was.
    pub used: Option<Used>,
    /// That of the last message in the file.
    saved: Option<Used>,
    /// The last request since the messages before it were summed up.
    previous: Option<Box<Previous>>,
    /// When it was opened: the context size that the last reply reported, and how many
    /// messages that covers. `None` if older ones were summed up since.
    pub(crate) reported: Option<(u64, usize)>,
    /// When it was opened: what all calls until then cost, in dollars, also on other
    /// branches. A fork does not count what the session it is from had spent.
    pub(crate) cost: Option<f64>,
}

/// A safe continuation point. Tool calls are grouped with their results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeNode {
    target: Option<Uuid>,
    pub parent: Option<usize>,
    pub current: bool,
    pub label: String,
    pub prompt: Option<String>,
}

impl TreeNode {
    pub fn select(&self, path: &Path) -> anyhow::Result<(Session, Vec<Message>)> {
        Session::load(path, Some(self))
    }

    /// The entries of the conversation up to here.
    pub(crate) fn entries(&self, path: &Path) -> anyhow::Result<HashSet<Uuid>> {
        #[derive(Deserialize)]
        struct Link { id: Uuid, parent: Option<Uuid> }
        let mut parents = HashMap::new();
        for line in whole_lines(path)? {
            let (_, line) = line?;
            // The others are no messages.
            if let Ok(Link { id, parent }) = serde_json::from_slice(&line) {
                parents.insert(id, parent);
            }
        }
        let mut entries = HashSet::new();
        let mut cursor = self.target;
        while let Some(at) = cursor {
            cursor = parents.remove(&at).context("Missing or cyclic session parent")?;
            entries.insert(at);
        }
        Ok(entries)
    }
}

/// A saved session, for choosing one to resume.
#[derive(Clone, Debug)]
pub struct Summary {
    pub path: PathBuf,
    pub modified: SystemTime,
    /// The name it was given, or else what the user first asked.
    pub title: String,
}

/// The directory holding the sessions started in `cwd`.
fn directory(root: &Path, cwd: &Path) -> PathBuf {
    let name = cwd.to_string_lossy().replace(['/', '\\', ':'], "-");
    root.join(name.trim_start_matches('-'))
}

/// The session files of `cwd`, oldest first.
fn files(root: &Path, cwd: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory(root, cwd)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// What the list shows, saved beside the session file: the first prompt, and the last
/// name given to it. Listing every session then reads this instead of every file.
/// Not an entry of the session, so it is only a cache: [`Session::set_name`] removes
/// it when the name changes, and a missing or unreadable one is found by reading.
#[derive(Serialize, Deserialize)]
struct SavedTitle {
    prompt: String,
    name: Option<String>,
}

impl SavedTitle {
    fn path(session: &Path) -> PathBuf {
        session.with_extension("title")
    }

    fn read(session: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(Self::path(session)).ok()?).ok()
    }

    fn write(&self, session: &Path) -> anyhow::Result<()> {
        let mut file = sys::private(OpenOptions::new().write(true).create(true).truncate(true)).open(Self::path(session))?;
        Ok(file.write_all(&serde_json::to_vec(self)?)?)
    }

    fn remove(session: &Path) {
        let _ = fs::remove_file(Self::path(session));
    }
}

/// The first prompt of the session and the last name given to it. Of a fork, only what
/// it was asked itself counts as its prompt. Whole lines only, as in [`whole_lines`]:
/// a last line cut short -- by another odla writing it, or a crash in a multibyte
/// character -- is left out, and a line that cannot be decoded is skipped.
fn title_parts(file: impl Read) -> (Option<String>, Option<String>) {
    let (mut before, mut prompt, mut name) = (None, None, None);
    for line in read_whole_lines(file) {
        let Ok((_, line)) = line else { break };
        // The last name counts, so all lines are read, but few are decoded.
        if prompt.is_some() && !line.starts_with(NAME.as_bytes()) {
            continue;
        }
        let (id, message) = match serde_json::from_slice(&line) {
            Ok(Entry::Name { title }) => {
                name = title;
                continue;
            }
            Ok(Entry::Session { forked, .. }) => {
                before = forked;
                continue;
            }
            Ok(Entry::Message { id, message, .. }) => (id, message),
            _ => continue,
        };
        if before.is_some() {
            before = before.filter(|last| *last != id);
            continue;
        }
        let Message::User { content } = message else { continue };
        if let Some(UserContent::Text(text)) = content.first() {
            prompt = Some(match ran(&text.text) {
                Some((command, _)) => format!("!{command}"),
                None => skills::typed(&text.text).to_owned(),
            });
        }
    }
    (prompt, name)
}

/// The welcome screen only needs a preview. Don't scan a large transcript or
/// cache a partial result: a later name may be beyond the part we read.
fn preview_title(path: &Path) -> Option<String> {
    if let Some(saved) = SavedTitle::read(path) {
        return Some(saved.name.unwrap_or(saved.prompt));
    }
    let (prompt, name) = title_parts(File::open(path).ok()?.take(64 * 1024));
    name.or(prompt)
}

/// The title for the list: the saved one beside the session if there is one, else what
/// reading the file finds, saved for the next list. `None` when the file holds no
/// prompt or cannot be read; the list leaves such a session out rather than fail.
fn listed_title(path: &Path) -> Option<String> {
    if let Some(saved) = SavedTitle::read(path) {
        return Some(saved.name.unwrap_or(saved.prompt));
    }
    let before = fs::metadata(path).ok().map(|meta| meta.len());
    let (prompt, name) = title_parts(File::open(path).ok()?);
    let prompt = prompt?;
    // Save only what the scan saw. If the file grew while it was read, another odla
    // appended to it, and a name it gave may not be in what was saved.
    if before.is_some() && fs::metadata(path).is_ok_and(|meta| Some(meta.len()) == before) {
        let _ = SavedTitle { prompt: prompt.clone(), name: name.clone() }.write(path);
    }
    Some(name.unwrap_or(prompt))
}

/// The name the session at `path` was given, or else what the user first asked.
/// `None` when the file holds no prompt or cannot be read.
pub(crate) fn title(path: &Path) -> Option<String> {
    let (prompt, name) = title_parts(File::open(path).ok()?);
    name.or(prompt)
}

/// How the line of an [`Entry::Name`] starts.
const NAME: &str = r#"{"type":"name""#;

/// All messages in the file at `path`, summed up or not, read one by one.
/// Another process may be writing it, so a last line cut short is left alone.
pub fn messages(path: &Path) -> anyhow::Result<impl Iterator<Item = Message>> {
    Ok(whole_lines(path)?.map_while(Result::ok).filter_map(|(_, line)| match serde_json::from_slice(&line) {
        Ok(Entry::Message { message, .. }) => Some(message),
        _ => None,
    }))
}

/// What the file of a session says, for reports on it. See [`entries`].
#[derive(Clone, Debug)]
pub struct EntryInfo {
    /// The number of its line in the file, from 1. The tool `history` calls entries by it.
    pub line: usize,
    /// The line of the entry before it in its branch. `None` for the first, and for
    /// [`EntryKind::Spent`], which is on no branch.
    pub parent: Option<usize>,
    /// When it was made. Not known for [`EntryKind::Spent`].
    pub time: Option<SystemTime>,
    /// Whether it is in the conversation as it is now, summed up or not, rather than on
    /// a branch that was left.
    pub current: bool,
    /// Whether it was there when this session was forked from another. What it cost is
    /// in the file of that one, too.
    pub copied: bool,
    /// The calls that scripts made whose results are in the message, a line for each.
    pub calls: Vec<String>,
    pub kind: EntryKind,
}

#[derive(Clone, Debug)]
pub enum EntryKind {
    Message {
        message: Message,
        /// The model and effort at that time, also for messages of the user.
        used: Option<Used>,
        /// What the provider counted for a reply and its request.
        usage: Option<Usage>,
    },
    /// The summary that stands for older messages from here on.
    Compaction(Message),
    /// A call of a model that made no message, such as for a summary or `ask`.
    Spent { kind: CallKind, model: String, usage: Usage },
}

/// The whole lines of the file at `path`, with their numbers from 1. Another process
/// may be writing it, so a last line cut short is left out.
fn whole_lines(path: &Path) -> anyhow::Result<impl Iterator<Item = anyhow::Result<(usize, Vec<u8>)>> + use<>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(read_whole_lines(file))
}

/// The first line of `path`, read through the handle this process has it
/// open with, position restored. None when it is not open here.
fn first_line_registered(path: &Path) -> Option<Vec<u8>> {
    let own = crate::sys::identity_at(path)?;
    let open = OPEN.lock().unwrap();
    let mut file = open.iter().filter_map(Weak::upgrade).find(|file| crate::sys::identity_of(file) == Some(own))?.try_clone().ok()?;
    drop(open);
    let at = file.stream_position().ok()?;
    file.seek(std::io::SeekFrom::Start(0)).ok()?;
    let mut line = Vec::new();
    let mut chunk = [0u8; 4096];
    let read = loop {
        match file.read(&mut chunk) {
            Ok(0) => break Ok(()),
            Ok(read) => {
                line.extend_from_slice(&chunk[..read]);
                if line.contains(&b'\n') || line.len() > 65536 {
                    break Ok(());
                }
            }
            Err(error) => break Err(error),
        }
    };
    file.seek(std::io::SeekFrom::Start(at)).ok()?;
    match read {
        Ok(()) => {
            let first = line.iter().position(|byte| *byte == b'\n').map(|at| at + 1);
            first.map(|at| line[..at].to_vec())
        }
        _ => None,
    }
}

fn read_whole_lines(file: impl Read) -> impl Iterator<Item = anyhow::Result<(usize, Vec<u8>)>> {
    let (mut file, mut at) = (BufReader::new(file), 0);
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        at += 1;
        match file.read_until(b'\n', &mut line) {
            Ok(_) => line.ends_with(b"\n").then_some(Ok((at, line))),
            Err(error) => Some(Err(error.into())),
        }
    })
}

/// All messages, summaries and other calls in the file at `path`, oldest first and on all
/// branches, read one by one. The session can be in use: what is added meanwhile is left
/// out. This reads the file twice, so not on the thread of the interface.
pub fn entries(path: &Path) -> anyhow::Result<impl Iterator<Item = anyhow::Result<EntryInfo>> + use<>> {
    let name = path.display().to_string();
    let place = move |at: usize| format!("{name}:{at}");
    // Where the conversation is now is only known at the end.
    let (mut links, mut head, mut before, mut end) = (HashMap::new(), None, None, 0);
    for line in whole_lines(path)? {
        let (at, line) = line?;
        end = at;
        if line == b"\n" {
            continue;
        }
        match serde_json::from_slice(&line).with_context(|| place(at))? {
            Link::Session { version, forked, .. } => {
                if version != VERSION {
                    bail!("{} is session version {version}; this odla reads {VERSION}", path.display());
                }
                before = forked;
            }
            Link::Spent { .. } | Link::Name {} => {}
            Link::Branch { parent } => head = parent,
            Link::Message { id, parent, .. } => {
                links.insert(id, (parent, at));
                head = Some(id);
            }
        }
    }
    let mut current = HashSet::new();
    while let Some(id) = head {
        let (parent, at) = links.remove(&id).context("Missing or cyclic session parent")?;
        current.insert(at);
        head = parent;
    }
    drop(links);

    // The line of each entry, and what it was made with: the file only has changes of that.
    let mut seen: HashMap<Uuid, (usize, Option<Arc<Used>>)> = HashMap::new();
    let mut read = move |at: usize, line: &[u8]| -> anyhow::Result<Option<EntryInfo>> {
        if line == b"\n" {
            return Ok(None);
        }
        let (id, parent, own, calls, kind) = match serde_json::from_slice(line).with_context(|| place(at))? {
            Entry::Session { .. } | Entry::Branch { .. } | Entry::Name { .. } => return Ok(None),
            Entry::Spent { kind, model, usage } => {
                let kind = EntryKind::Spent { kind, model, usage: *usage };
                return Ok(Some(EntryInfo { line: at, parent: None, time: None, current: false, copied: false, calls: Vec::new(), kind }));
            }
            Entry::Message { id, parent, message, used, usage, calls } => {
                (id, parent, used, calls, EntryKind::Message { message, used: None, usage: usage.map(|usage| *usage) })
            }
            Entry::Compaction { id, parent, message, .. } => (id, parent, None, Vec::new(), EntryKind::Compaction(message)),
        };
        let (parent, inherited) = match parent {
            Some(parent) => {
                let (at, used) = seen.get(&parent).context("Missing or cyclic session parent")?;
                (Some(*at), used.clone())
            }
            None => (None, None),
        };
        let made_with = own.map(Arc::new).or(inherited);
        let kind = match kind {
            EntryKind::Message { message, usage, .. } => EntryKind::Message { message, used: made_with.as_deref().cloned(), usage },
            kind => kind,
        };
        seen.insert(id, (at, made_with));
        let copied = before.is_some();
        before = before.filter(|last| *last != id);
        Ok(Some(EntryInfo { line: at, parent, time: time(id), current: current.contains(&at), copied, calls, kind }))
    };
    Ok(whole_lines(path)?.take(end).filter_map(move |line| line.and_then(|(at, line)| read(at, &line)).transpose()))
}

/// The conversation in the file at `path` up to now, also what was summed up, but no
/// branches that were left and no summaries. `each` gets the number of the line of a
/// message, when it was made, the message, and the calls of its scripts.
pub(crate) fn conversation(path: &Path, mut each: impl FnMut(usize, Option<SystemTime>, Message, Vec<String>)) -> anyhow::Result<()> {
    for entry in entries(path)? {
        let entry = entry?;
        if entry.current && let EntryKind::Message { message, .. } = entry.kind {
            each(entry.line, entry.time, message, entry.calls);
        }
    }
    Ok(())
}

/// The text of the last reply in the file at `path`.
pub fn last_reply(path: &Path) -> anyhow::Result<String> {
    let replies = messages(path)?.filter_map(|message| match message {
        Message::Assistant(message) => Some(message.text()),
        _ => None,
    });
    Ok(replies.last().unwrap_or_default())
}

/// When the entry was made: version 7 ids say so.
pub fn time(entry: Uuid) -> Option<SystemTime> {
    let (seconds, nanos) = entry.get_timestamp()?.to_unix();
    Some(SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos))
}

/// The entries of a session file, not decoded: where each line is, not its text,
/// so opening a session holds its links, not the file.
struct Index {
    id: String,
    cwd: PathBuf,
    /// Each message or compaction: its parent, and its line without the newline.
    links: HashMap<Uuid, (Option<Uuid>, Range<u64>)>,
    /// Where the conversation is.
    last: Option<Uuid>,
    /// See [`Session::cost`].
    cost: Option<f64>,
    /// The line of the last [`Entry::Name`].
    name: Option<Range<u64>>,
    /// How much of the file is whole lines; a last line cut short is beyond it.
    complete: u64,
}

impl Index {
    /// Read `read` line by line. A last line cut short is left out, as no whole
    /// line follows it and another process may still be writing it.
    fn new(mut read: impl BufRead, path: &Path) -> anyhow::Result<Self> {
        let (mut header, mut links, mut last) = (None, HashMap::new(), None);
        let (mut before, mut cost, mut name) = (None, None, None);
        let mut pay = |paid: Paid| if let Some(paid) = paid.cost { *cost.get_or_insert(0.0) += paid.total };
        let (mut line, mut number, mut at, mut complete) = (Vec::new(), 0, 0, 0);
        loop {
            line.clear();
            if read.read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\n") {
                break;
            }
            number += 1;
            let range = at..at + line.len() as u64 - 1;
            at += line.len() as u64;
            complete = at;
            let text = &line[..line.len() - 1];
            if text.is_empty() {
                continue;
            }
            let link: Link = serde_json::from_slice(text)
                .with_context(|| format!("{}:{}", path.display(), number))?;
            match link {
                Link::Session { version, id, cwd, forked } => {
                    if version != VERSION {
                        bail!("{} is session version {version}; this odla reads {VERSION}", path.display());
                    }
                    header = Some((id, cwd));
                    before = forked;
                }
                Link::Branch { parent } => last = parent,
                Link::Message { id, parent, usage } => {
                    links.insert(id, (parent, range));
                    last = Some(id);
                    if before.is_some() {
                        before = before.filter(|last| *last != id);
                    } else {
                        usage.map(&mut pay);
                    }
                }
                Link::Spent { usage } => pay(usage),
                Link::Name {} => name = Some(range),
            }
        }
        let (id, cwd) = header.with_context(|| format!("{} has no session header", path.display()))?;
        Ok(Self { id, cwd, links, last, cost, name, complete })
    }

    /// Where the lines of the entries up to `head` are, oldest first.
    fn chain(&mut self, head: Option<Uuid>) -> anyhow::Result<Vec<Range<u64>>> {
        let mut chain = Vec::new();
        let mut cursor = head;
        while let Some(at) = cursor {
            let (parent, range) = self.links.remove(&at).context("Missing or cyclic session parent")?;
            chain.push(range);
            cursor = parent;
        }
        chain.reverse();
        Ok(chain)
    }
}

/// The line at `range` in `file`, without its newline.
fn line_at(file: &File, range: &Range<u64>) -> anyhow::Result<Vec<u8>> {
    let mut file = file;
    file.seek(SeekFrom::Start(range.start))?;
    let mut line = Vec::with_capacity((range.end - range.start) as usize);
    file.take(range.end - range.start).read_to_end(&mut line)?;
    Ok(line)
}

/// Copy the line at `range` in `source` to `into`, without holding it in memory.
fn copy_range(source: &File, range: &Range<u64>, into: &mut impl Write) -> anyhow::Result<()> {
    let mut source = source;
    source.seek(SeekFrom::Start(range.start))?;
    std::io::copy(&mut source.take(range.end - range.start), into)?;
    Ok(())
}

/// Why a session cannot be opened, for those who can offer a [`Session::copy`].
#[derive(Debug)]
pub struct InUse;

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Another odla has this session open. Go on there, or close it first.")
    }
}

impl std::error::Error for InUse {}

/// The session files that this process has open.
static OPEN: Mutex<Vec<Weak<File>>> = Mutex::new(Vec::new());

/// Lock `file`, also if it was unlocked only just now: a program that is being started
/// has all files open for a moment, and with them their locks.
fn try_lock(file: &File) -> Result<(), TryLockError> {
    for _ in 0..20 {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            done => return done,
        }
    }
    file.try_lock()
}

/// Keep other odlas from writing to the session in `file`, as two would each go on
/// without what the other adds. The system ends the lock with the process, however
/// that ends. Here, a session is opened again before the agent that had it is gone,
/// as for another model, so all in this process share one lock.
fn lock(file: File) -> anyhow::Result<Arc<File>> {
    let own = sys::identity_of(&file);
    let mut open = OPEN.lock().unwrap();
    open.retain(|file| file.strong_count() > 0);
    if let Some(file) = open.iter().filter_map(Weak::upgrade).find(|file| sys::identity_of(file) == own) {
        return Ok(file);
    }
    match try_lock(&file) {
        Err(TryLockError::WouldBlock) => return Err(InUse.into()),
        // Some file systems have no locks. The session is worth more than this.
        Ok(()) | Err(TryLockError::Error(_)) => {}
    }
    let file = Arc::new(file);
    open.push(Arc::downgrade(&file));
    Ok(file)
}

/// The session in the file at `path` as it is open here, with its lock.
#[cfg(unix)]
pub(crate) fn locked(path: &Path) -> Option<OwnedFd> {
    let own = sys::identity_at(path)?;
    let open = OPEN.lock().unwrap();
    let file = open.iter().filter_map(Weak::upgrade).find(|file| sys::identity_of(file) == Some(own))?;
    Some(file.try_clone().ok()?.into())
}

/// Use this one, which is locked, when its session is opened while the result is there.
#[cfg(unix)]
pub(crate) fn take_back(file: OwnedFd) -> Arc<File> {
    let file = Arc::new(File::from(file));
    OPEN.lock().unwrap().push(Arc::downgrade(&file));
    file
}

impl Session {
    pub fn create(cwd: &Path) -> Self {
        Self::create_in(&paths::sessions(), cwd)
    }

    pub fn create_in(root: &Path, cwd: &Path) -> Self {
        // Version 7 ids sort by creation time, so file names do too.
        let id = Uuid::now_v7().to_string();
        let path = directory(root, cwd).join(format!("{id}.jsonl"));
        Self { id, path, cwd: cwd.into(), starter: None, file: None, last: None, ids: Vec::new(), used: None, saved: None, previous: None, reported: None, cost: None }
    }

    /// A session at `path` that has no file yet, with the id in its name: what a
    /// reload starts when the session it replaces had not received a prompt.
    pub fn fresh_at(path: &Path, cwd: &Path) -> Self {
        let id = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        Self { id, path: path.into(), cwd: cwd.into(), starter: None, file: None, last: None, ids: Vec::new(), used: None, saved: None, previous: None, reported: None, cost: None }
    }

    /// Whether another odla has `path` locked, without opening the session.
    pub fn in_use(path: &Path) -> bool {
        let Ok(file) = File::open(path) else { return false };
        matches!(try_lock(&file), Err(TryLockError::WouldBlock))
    }

    /// The directory it was started in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The entry of the last message.
    pub(crate) fn last(&self) -> Option<Uuid> {
        self.last
    }

    /// The entry of each message in use, oldest first.
    pub fn ids(&self) -> &[Uuid] {
        &self.ids
    }

    /// The most recently started session in `cwd`.
    pub fn latest(cwd: &Path) -> anyhow::Result<Option<PathBuf>> {
        Self::latest_in(&paths::sessions(), cwd)
    }

    pub fn latest_in(root: &Path, cwd: &Path) -> anyhow::Result<Option<PathBuf>> {
        // A file with no whole header was never saved to: a crash between
        // creating it and its first write, or a fork cut short.
        Ok(files(root, cwd)?.into_iter().rev().find(|path| Self::has_header(path)))
    }

    /// Whether the file at `path` starts with a whole session header.
    pub fn has_header(path: &Path) -> bool {
        let Ok(mut lines) = whole_lines(path) else { return false };
        matches!(lines.next(), Some(Ok((_, line))) if matches!(serde_json::from_slice::<Link>(&line), Ok(Link::Session { .. })))
    }

    /// What finds the session at `path` again from `cwd`: its id if it was started
    /// there, else the path.
    pub fn name(cwd: &Path, path: &Path) -> PathBuf {
        Self::name_in(&paths::sessions(), cwd, path)
    }

    fn name_in(root: &Path, cwd: &Path, path: &Path) -> PathBuf {
        match path.file_stem() {
            Some(id) if path.parent() == Some(&directory(root, cwd)) => id.into(),
            _ => path.into(),
        }
    }

    /// The file of the session with this [`name`](Self::name).
    pub fn find(cwd: &Path, name: &Path) -> anyhow::Result<PathBuf> {
        Self::find_in(&paths::sessions(), cwd, name)
    }

    fn find_in(root: &Path, cwd: &Path, name: &Path) -> anyhow::Result<PathBuf> {
        if name.exists() {
            return Ok(name.into());
        }
        // A reload carries the path of a session that has no file yet.
        if name.parent() == Some(directory(root, cwd).as_path()) {
            return Ok(name.into());
        }
        let path = directory(root, cwd).join(name).with_extension("jsonl");
        if !path.exists() {
            bail!("{} is neither a file nor the id of a session started in this directory", name.display());
        }
        Ok(path)
    }

    /// The session `id`, in any directory, if it is of an agent that `starter` started.
    pub(crate) fn started_by(starter: &str, id: &str) -> anyhow::Result<Option<AgentSession>> {
        Self::started_by_in(&paths::sessions(), starter, id)
    }

    pub(crate) fn started_by_in(root: &Path, starter: &str, id: &str) -> anyhow::Result<Option<AgentSession>> {
        // Nothing else, such as a path, is part of a file's name.
        if Uuid::parse_str(id).is_err() || !root.exists() {
            return Ok(None);
        }
        for directory in fs::read_dir(root)? {
            let path = directory?.path().join(format!("{id}.jsonl"));
            // A header that cannot be read hides only this file, not the others.
            // Ours, if it is open here, is read through its locked handle:
            // opening it by path is refused on Windows while it is locked.
            let header = match whole_lines(&path) {
                Ok(mut lines) => match lines.next() {
                    Some(Ok((_, header))) => Some(header),
                    _ => None,
                },
                Err(_) => None,
            };
            // Opening can succeed where reading the locked region cannot
            // (Windows), which is the same Err arm of the iterator.
            let header = match header {
                Some(header) => header,
                None => match first_line_registered(&path) {
                    Some(header) => header,
                    None => continue,
                },
            };
            if let Ok(Entry::Session { cwd, forked, starter: Some(by), .. }) = serde_json::from_slice(&header)
                && by.session == starter
            {
                return Ok(Some(AgentSession { path, cwd, agent: by.agent, fork: forked.is_some() }));
            }
        }
        Ok(None)
    }

    /// The sessions started in `cwd`, last used first.
    pub fn list(cwd: &Path) -> anyhow::Result<Vec<Summary>> {
        Self::list_in(&paths::sessions(), cwd)
    }

    pub fn list_in(root: &Path, cwd: &Path) -> anyhow::Result<Vec<Summary>> {
        Ok(Self::by_date(root, cwd)?.filter_map(|(path, modified)| {
            Some(Summary { title: listed_title(&path)?, path, modified })
        }).collect())
    }

    /// The welcome screen must not read whole transcripts just to find a title.
    pub fn recent(cwd: &Path) -> anyhow::Result<Vec<Summary>> {
        Ok(Self::by_date(&paths::sessions(), cwd)?.take(3).filter_map(|(path, modified)| {
            Some(Summary { title: preview_title(&path)?, path, modified })
        }).collect())
    }

    fn by_date(root: &Path, cwd: &Path) -> anyhow::Result<impl Iterator<Item = (PathBuf, SystemTime)> + use<>> {
        let mut found: Vec<_> = files(root, cwd)?.into_iter().filter_map(|path| {
            let modified = fs::metadata(&path).ok()?.modified().ok()?;
            Some((path, modified))
        }).collect();
        found.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
        Ok(found.into_iter())
    }

    /// Read one entry at a time; the picker needs no raw tool results.
    pub fn tree(path: &Path) -> anyhow::Result<Vec<TreeNode>> {
        let mut nodes: Vec<TreeNode> = Vec::new();
        let mut positions = HashMap::new();
        let mut tools = HashMap::new();
        let mut groups = HashMap::new();
        let mut last = None;
        for line in whole_lines(path)? {
            let (at, line) = line?;
            if line == b"\n" { continue; }
            let (id, mut parent, label, prompt) = match serde_json::from_slice(&line).with_context(|| format!("{}:{at}", path.display()))? {
                Entry::Session { .. } | Entry::Spent { .. } | Entry::Name { .. } => continue,
                Entry::Branch { parent } => {
                    last = parent;
                    continue;
                }
                Entry::Compaction { id, parent, .. } => (id, parent, "Summary".into(), None),
                Entry::Message { id, parent, message: Message::User { content }, .. } => {
                    if let Some(UserContent::Text(text)) = content.first() {
                        if let Some((extension, text)) = woken(&text.text) {
                            // Not from the user, so not theirs to edit.
                            (id, parent, format!("{extension}: {text}"), None)
                        } else if let Some((command, _)) = ran(&text.text) {
                            (id, parent, format!("!{command}"), None)
                        } else if let Some(summary) = branch_summary(&text.text) {
                            (id, parent, format!("Summary of a branch: {summary}"), None)
                        } else {
                            let prompt = skills::typed(&text.text).to_owned();
                            (id, parent, format!("You: {prompt}"), Some(prompt))
                        }
                    } else {
                        (id, parent, "Tool result".into(), None)
                    }
                }
                Entry::Message { id, parent, message: Message::Assistant(reply), .. } => {
                    let calls: Vec<_> = reply.tool_calls().map(|call| call.function.name.to_string()).collect();
                    if !calls.is_empty() {
                        // Offer the completed call, never a dangling call.
                        tools.insert(id, (parent, calls));
                        continue;
                    }
                    (id, parent, format!("Odla: {}", reply.text()), None)
                }
                Entry::Message { id, parent, message: Message::System { .. }, .. } => (id, parent, "System".into(), None),
            };
            last = Some(id);
            if let Some((before, calls)) = parent.and_then(|id| tools.remove(&id)) {
                parent = before;
                groups.insert(nodes.len(), calls);
            }
            let above = parent.and_then(|p| positions.get(&p).copied());
            positions.insert(id, nodes.len());
            let target = if prompt.is_some() { parent } else { Some(id) };
            nodes.push(TreeNode { target, parent: above, current: false, label, prompt });
        }
        if let Some(at) = last.and_then(|id| positions.get(&id)) {
            nodes[*at].current = true;
        }
        // A later fork may split a run of calls. Keep the last result of each run, never hiding the current entry.
        let mut children = vec![0; nodes.len()];
        for parent in nodes.iter().filter_map(|node| node.parent) { children[parent] += 1; }
        let mut rows: Vec<TreeNode> = Vec::new();
        let mut indices: Vec<usize> = Vec::new();
        let mut counts = HashMap::<usize, indexmap::IndexMap<String, usize>>::new();
        for (i, mut node) in nodes.into_iter().enumerate() {
            let only_child = node.parent.is_some_and(|p| children[p] == 1);
            node.parent = node.parent.map(|p| indices[p]);
            if let Some(calls) = groups.remove(&i) {
                let earlier = node.parent.filter(|p| only_child && counts.contains_key(p) && !rows[*p].current);
                let row = earlier.unwrap_or(rows.len());
                let names = counts.entry(row).or_default();
                for name in calls { *names.entry(name).or_default() += 1; }
                if earlier.is_some() {
                    rows[row].target = node.target;
                    rows[row].current = node.current;
                    indices.push(row);
                    continue;
                }
            }
            indices.push(rows.len());
            rows.push(node);
        }
        for (row, names) in counts {
            let labels: Vec<_> = names.into_iter().map(|(name, n)| if n == 1 { name } else { format!("{name} ×{n}") }).collect();
            rows[row].label = format!("Tools: {}", labels.join(", "));
        }
        Ok(rows)
    }

    /// Reopen a session. A last line cut short by a crash is removed.
    pub fn open(path: &Path) -> anyhow::Result<(Self, Vec<Message>)> {
        Self::load(path, None)
    }

    fn load(path: &Path, target: Option<&TreeNode>) -> anyhow::Result<(Self, Vec<Message>)> {
        let file = OpenOptions::new().read(true).append(true).open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        // Before the last line is looked at: another odla may be writing it.
        let locked = lock(file)?;
        let mut file = &*locked;
        file.seek(SeekFrom::Start(0))?;
        // Index only links, recording where each line is. Decode message bodies
        // on the chosen path, never keeping tool output from sibling branches
        // -- or the file itself -- in the running session.
        let mut index = Index::new(BufReader::new(file), path)?;
        if index.complete < locked.metadata()?.len() {
            locked.set_len(index.complete)?;
        }
        let last = index.last;
        let head = target.map_or(last, |node| node.target);
        let chain = index.chain(head)?;
        let Index { id, cwd, cost, .. } = index;
        let mut ids = Vec::new();
        let mut messages = Vec::new();
        let mut last_used: Option<Used> = None;
        let mut previous = None;
        let mut reported = None;
        for range in &chain {
            match serde_json::from_slice(&line_at(&locked, range)?)? {
                Entry::Message { id, message, used, usage, .. } => {
                    last_used = used.or(last_used);
                    if let Some(usage) = usage {
                        reported = usage.context_tokens().map(|tokens| (tokens, messages.len() + 1));
                        let model = last_used.as_ref().map(|used| used.model.as_str());
                        previous = Previous::new(previous.as_deref(), &usage, model, &id).map(Box::new).or(previous);
                    }
                    ids.push(id);
                    messages.push(message);
                }
                Entry::Compaction { id, message, first_kept, .. } => {
                    let kept = first_kept.and_then(|first| ids.iter().position(|id| *id == first)).unwrap_or(ids.len());
                    ids.splice(..kept, [id]);
                    messages.splice(..kept, [message]);
                    // Kept, unlike in compact(): reopening, as /reload does, should
                    // still notice what the next request re-reads after a summary.
                    reported = None;
                }
                _ => unreachable!(),
            }
        }
        file.seek(SeekFrom::End(0))?;
        let mut session = Self { id, path: path.into(), cwd, starter: None, file: Some(locked), last: head, ids, used: last_used.clone(), saved: last_used, previous, reported, cost };
        if head != last {
            session.write(&Entry::Branch { parent: head })?;
        }
        Ok((session, messages))
    }

    /// Start another session in `cwd` with the conversation in the file at `path`, and
    /// then `note`. A last reply whose calls have no results yet is left out. Returns
    /// the new file; the other one can be in use.
    pub fn fork(path: &Path, cwd: &Path, note: &Message) -> anyhow::Result<PathBuf> {
        Self::fork_in(&paths::sessions(), path, cwd, Some(note))
    }

    /// The same for the user to go on in, so nobody started it.
    pub fn copy(path: &Path, cwd: &Path) -> anyhow::Result<PathBuf> {
        Self::fork_in(&paths::sessions(), path, cwd, None)
    }

    /// `note` is for an agent that the session at `path` starts.
    fn fork_in(root: &Path, path: &Path, cwd: &Path, note: Option<&Message>) -> anyhow::Result<PathBuf> {
        let source = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        // Only links are indexed; the lines copied below are read again from
        // `source`, whose whole lines an append cannot move. A last line cut
        // short is left out, and the file is not touched: it may be in use.
        let mut index = Index::new(BufReader::new(&source), path)?;
        let mut chain = index.chain(index.last)?;
        let tail: Option<Entry> = match chain.last() {
            Some(range) => Some(serde_json::from_slice(&line_at(&source, range)?)?),
            None => None,
        };
        if let Some(Entry::Message { message: Message::Assistant(reply), .. }) = tail
            && reply.tool_calls().next().is_some()
        {
            chain.pop();
        }
        let parent = match chain.last() {
            Some(range) => match serde_json::from_slice::<Link>(&line_at(&source, range)?)? {
                Link::Message { id, .. } => Some(id),
                _ => None,
            },
            None => None,
        };
        let new = Self::create_in(root, cwd);
        let id = Uuid::now_v7();
        let copied = || Message::user(from("fork", &format!(
            "This session is a copy of {} up to this point. The original may still be running and editing the same files, so \
             do not interfere with its work unless the user asks you to. Its background jobs and triggers stay with the \
             original; they are not part of this copy and will not be reported here.", index.id)));
        let message = note.cloned().unwrap_or_else(copied);
        let starter = note.map(|_| Box::new(Starter { session: index.id, agent: None }));
        let header = Entry::Session { version: VERSION, id: new.id, cwd: new.cwd, forked: Some(id), starter };
        let note = Entry::Message { id, parent, message, used: None, usage: None, calls: Vec::new() };
        let (header, note) = (serde_json::to_vec(&header)?, serde_json::to_vec(&note)?);
        if let Some(directory) = new.path.parent() {
            fs::create_dir_all(directory).with_context(|| format!("creating {}", directory.display()))?;
        }
        let file = sys::private(OpenOptions::new().append(true).create_new(true)).open(&new.path)
            .with_context(|| format!("creating {}", new.path.display()))?;
        let mut file = std::io::BufWriter::new(file);
        let written = (|| -> anyhow::Result<()> {
            file.write_all(&header)?;
            file.write_all(b"\n")?;
            for range in &chain {
                copy_range(&source, range, &mut file)?;
                file.write_all(b"\n")?;
            }
            if let Some(range) = &index.name {
                copy_range(&source, range, &mut file)?;
                file.write_all(b"\n")?;
            }
            file.write_all(&note)?;
            file.write_all(b"\n")?;
            file.flush()?;
            Ok(())
        })();
        // A cut-short fork is no session to open again; leave no file behind.
        if written.is_err() {
            drop(file);
            let _ = fs::remove_file(&new.path);
        }
        written?;
        Ok(new.path)
    }

    pub fn append(&mut self, message: &Message) -> anyhow::Result<()> {
        self.append_with(message, Vec::new())
    }

    /// Append a message with results of scripts, which made these `calls`.
    pub(crate) fn append_with(&mut self, message: &Message, calls: Vec<String>) -> anyhow::Result<()> {
        self.add(message, None, calls).map(drop)
    }

    /// Append a reply of the model. Tells if its request missed the cache.
    pub fn append_reply(&mut self, message: &Message, usage: &Usage, price: Option<Pricing>) -> anyhow::Result<Option<CacheMiss>> {
        let id = self.add(message, usage.input_tokens.and(Some(*usage)), Vec::new())?;
        let model = self.used.as_ref().map(|used| used.model.as_str());
        let Some(now) = Previous::new(self.previous.as_deref(), usage, model, &id) else { return Ok(None) };
        let miss = self.previous.as_ref().and_then(|previous| previous.miss(&now, usage, price));
        self.previous = Some(Box::new(now));
        Ok(miss)
    }

    fn add(&mut self, message: &Message, usage: Option<Usage>, calls: Vec<String>) -> anyhow::Result<Uuid> {
        let id = Uuid::now_v7();
        let used = self.used.clone().filter(|used| self.saved.as_ref() != Some(used));
        self.write(&Entry::Message { id, parent: self.last, message: message.clone(), used, usage: usage.map(Box::new), calls })?;
        self.saved.clone_from(&self.used);
        self.last = Some(id);
        self.ids.push(id);
        Ok(id)
    }

    /// Use `message` in place of the first `count` messages. The file keeps
    /// them all.
    pub fn compact(&mut self, message: &Message, count: usize) -> anyhow::Result<()> {
        let id = Uuid::now_v7();
        let first_kept = self.ids.get(count).copied();
        self.write(&Entry::Compaction { id, parent: self.last, message: message.clone(), first_kept })?;
        self.last = Some(id);
        self.ids.splice(..count, [id]);
        // What comes next is new to the cache, so nothing is missed.
        self.previous = None;
        Ok(())
    }

    /// Save a call that made no message in the file at `path`, for the next time it is
    /// opened. It is one that this process has open: see [`lock`].
    pub(crate) fn spent(path: &Path, kind: CallKind, model: &str, usage: &Usage) -> anyhow::Result<()> {
        Self::write_beside(path, &Entry::Spent { kind, model: model.into(), usage: Box::new(*usage) }).map(drop)
    }

    /// Call the session in the file at `path` this in the list, or `None` for its first
    /// prompt. `false` if there is no file yet. This process has it open: see [`lock`].
    pub(crate) fn set_name(path: &Path, name: Option<&str>) -> anyhow::Result<bool> {
        // Removed first, so a crash between this and the writing leaves no saved
        // title to be stale, only none to be found by reading again.
        SavedTitle::remove(path);
        Self::write_beside(path, &Entry::Name { title: name.map(str::to_owned) })
    }

    /// Add an entry that is no part of the conversation, without the [`Session`]. `false`
    /// if there is no file, which comes with the first message.
    fn write_beside(path: &Path, entry: &Entry) -> anyhow::Result<bool> {
        let file = match OpenOptions::new().read(true).append(true).open(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            file => file.with_context(|| format!("opening {}", path.display()))?,
        };
        // It is just being made, and the header has to be first: a header cut
        // short has no whole first line, and writing after it would garble it.
        let mut first = Vec::new();
        BufReader::new(&file).read_until(b'\n', &mut first)?;
        if !first.ends_with(b"\n") {
            return Ok(false);
        }
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        Self::append_line(&file, &line).with_context(|| format!("writing {}", path.display()))?;
        Ok(true)
    }

    /// Append `line` to `file`, the session file opened for appending.
    fn append_line(file: &File, line: &[u8]) -> anyhow::Result<()> {
        Self::append_line_with(file, |mut file| file.write_all(line))
    }

    /// Append to `file` with `write`, removing again what was written if that fails
    /// part-way. Otherwise the next append goes onto the partial line, and the file
    /// holds a corrupt line in its middle, which opening cannot drop as a torn last
    /// line. The error of `write` is kept even if removing fails too.
    fn append_line_with(file: &File, write: impl FnOnce(&File) -> std::io::Result<()>) -> anyhow::Result<()> {
        let len = file.metadata()?.len();
        if let Err(error) = write(file) {
            let _ = file.set_len(len);
            return Err(error.into());
        }
        Ok(())
    }

    fn write(&mut self, entry: &Entry) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        if self.file.is_none() {
            self.file = Some(self.start()?);
        }
        let file = &**self.file.as_ref().expect("just opened");
        Self::append_line(file, &line).with_context(|| format!("writing {}", self.path.display()))
    }

    /// Create the file with its header line.
    fn start(&self) -> anyhow::Result<Arc<File>> {
        if let Some(directory) = self.path.parent() {
            fs::create_dir_all(directory).with_context(|| format!("creating {}", directory.display()))?;
        }
        let header = Entry::Session { version: VERSION, id: self.id.clone(), cwd: self.cwd.clone(), forked: None, starter: self.starter.clone() };
        let mut line = serde_json::to_vec(&header)?;
        line.push(b'\n');
        // Not created here only if an earlier attempt, or a crash in one, left
        // the file before its header was written whole. [`write`](Session::write)
        // retries from `file: None`, so that alone must not block every later try.
        let (file, created) = match sys::private(OpenOptions::new().read(true).append(true).create_new(true)).open(&self.path) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let file = sys::private(OpenOptions::new().read(true).append(true)).open(&self.path)
                    .with_context(|| format!("creating {}", self.path.display()))?;
                (file, false)
            }
            Err(error) => return Err(error).with_context(|| format!("creating {}", self.path.display())),
        };
        // Not locked means another odla has it: not ours to take over or remove.
        let locked = lock(file)?;
        if !created {
            let mut file = &*locked;
            file.seek(SeekFrom::Start(0))?;
            let mut first = Vec::new();
            BufReader::new(file.try_clone()?).read_until(b'\n', &mut first)?;
            if first.ends_with(b"\n") {
                // A whole line is there already, header or not: never ours to take.
                return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "File exists"))
                    .with_context(|| format!("creating {}", self.path.display()));
            }
            file.set_len(0)?;
        }
        if let Err(error) = Self::append_line(&locked, &line) {
            // Ours and empty: take it away so the next try can create it again,
            // as a partial header must not stay. If even that fails, the next
            // try finds it empty and starts here.
            let _ = fs::remove_file(&self.path);
            return Err(error);
        }
        Ok(locked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn reopens_and_drops_a_torn_last_line() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/some/project");
        let mut session = Session::create_in(root.path(), cwd);
        assert!(Session::latest_in(root.path(), cwd).unwrap().is_none());
        session.append(&Message::user("one")).unwrap();
        OpenOptions::new().append(true).open(&session.path).unwrap()
            .write_all(b"{\"type\":\"mess").unwrap();

        let path = Session::latest_in(root.path(), cwd).unwrap().unwrap();
        let (mut session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages, [Message::user("one")]);
        session.append(&Message::assistant("two")).unwrap();
        let (_, messages) = Session::open(&path).unwrap();
        assert_eq!(messages, [Message::user("one"), Message::assistant("two")]);
        assert_eq!(Session::list_in(root.path(), cwd).unwrap()[0].title, "one");
    }

    #[cfg(unix)]
    #[test]
    fn every_reader_leaves_out_a_torn_last_line() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        session.append(&Message::user("one")).unwrap();
        session.append(&Message::assistant("two")).unwrap();
        drop(session);
        // Torn two ways: cut short, and cut inside a multibyte character.
        let whole = fs::read(&path).unwrap();
        for torn in [&b"{\"type\":\"mess"[..], &b"{\"type\":\"\xc3"[..]] {
            OpenOptions::new().append(true).open(&path).unwrap().write_all(torn).unwrap();
            assert_eq!(messages(&path).unwrap().collect::<Vec<_>>(), [Message::user("one"), Message::assistant("two")]);
            assert_eq!(title(&path).as_deref(), Some("one"));
            assert!(Session::has_header(&path));
            let nodes = Session::tree(&path).unwrap();
            assert_eq!(nodes.len(), 2);
            assert_eq!(nodes[1].entries(&path).unwrap().len(), 2);
            assert_eq!(entries(&path).unwrap().count(), 2);
            fs::write(&path, &whole).unwrap();
        }
        // A header cut short is not a header; whole, it is.
        let header = root.path().join("header.jsonl");
        fs::write(&header, br#"{"type":"session","version":1,"id":"x","cwd":"/p"}"#).unwrap();
        assert!(!Session::has_header(&header));
        OpenOptions::new().append(true).open(&header).unwrap().write_all(b"\n").unwrap();
        assert!(Session::has_header(&header));
        // A whole line that cannot be read is told by the strict readers, skipped by the others.
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{}\n");
        fs::write(&path, text).unwrap();
        assert!(Session::tree(&path).unwrap_err().to_string().ends_with(".jsonl:4"));
        assert!(entries(&path).is_err());
        assert_eq!(messages(&path).unwrap().count(), 2);
    }

    #[test]
    fn a_corrupt_header_does_not_hide_an_agent_session() {
        let root = tempfile::tempdir().unwrap();
        let mut one = Session::create_in(root.path(), Path::new("/p"));
        one.append(&Message::user("one")).unwrap();
        let mut scout = Session::create_in(root.path(), Path::new("/other"));
        scout.starter = Some(Box::new(Starter { session: one.id.clone(), agent: Some("scout".into()) }));
        scout.append(&Message::user("two")).unwrap();
        // The same file name, in another directory, with a header that cannot be read.
        let elsewhere = root.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join(format!("{}.jsonl", scout.id)), "not a header\n").unwrap();
        let found = AgentSession { path: scout.path.clone(), cwd: "/other".into(), agent: Some("scout".into()), fork: false };
        assert_eq!(Session::started_by_in(root.path(), &one.id, &scout.id).unwrap(), Some(found));
    }

    #[cfg(unix)]
    #[test]
    fn a_fork_copies_only_the_current_branch_and_leaves_the_source_alone() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        let path = session.path.clone();
        session.append(&Message::user("one")).unwrap();
        session.append(&Message::assistant("two")).unwrap();
        Session::set_name(&path, Some("kept")).unwrap();
        // A branch that is left behind, with a payload the fork must not carry.
        let (mut branch, _) = Session::tree(&path).unwrap()[0].select(&path).unwrap();
        branch.append(&Message::user("elsewhere-sentinel")).unwrap();
        branch.append(&Message::assistant("off branch")).unwrap();
        drop(branch);
        // Back on the first branch, then a last line cut short by a crash.
        drop(Session::tree(&path).unwrap()[1].select(&path).unwrap().0);
        OpenOptions::new().append(true).open(&path).unwrap()
            .write_all(b"{\"type\":\"cut short").unwrap();
        let before = fs::read(&path).unwrap();

        let fork = Session::fork_in(root.path(), &path, cwd, None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        let text = fs::read_to_string(&fork).unwrap();
        assert!(!text.contains("elsewhere-sentinel") && !text.contains("cut short"), "{text}");
        let (mut forked, messages) = Session::open(&fork).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[..2], [Message::user("one"), Message::assistant("two")]);
        forked.append(&Message::user("mine")).unwrap();
        drop(forked);
        // The name comes along with the copy.
        let titles: Vec<_> = Session::list_in(root.path(), cwd).unwrap()
            .into_iter().filter(|s| s.path == fork).map(|s| s.title).collect();
        assert_eq!(titles, ["kept"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_leaves_no_partial_line_for_the_next_one() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/some/project");
        let mut session = Session::create_in(root.path(), cwd);
        session.append(&Message::user("one")).unwrap();
        let path = session.path.clone();
        let before = fs::read(&path).unwrap();
        // A write that gets part of its line out and then fails, as a full disk does.
        let partial = |mut file: &File| -> std::io::Result<()> {
            file.write_all(b"{\"type\":\"mess")?;
            Err(std::io::ErrorKind::Other.into())
        };
        assert!(Session::append_line_with(session.file.as_ref().unwrap(), partial).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        // write_beside writes through its own handle, so it is rolled back too.
        let beside = OpenOptions::new().append(true).open(&path).unwrap();
        assert!(Session::append_line_with(&beside, partial).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);

        Session::set_name(&path, Some("named")).unwrap();
        session.append(&Message::assistant("two")).unwrap();
        assert_eq!(Session::open(&path).unwrap().1, [Message::user("one"), Message::assistant("two")]);
        assert_eq!(Session::list_in(root.path(), cwd).unwrap()[0].title, "named");
    }

    #[cfg(unix)]
    #[test]
    fn a_torn_last_line_that_is_not_utf8_does_not_break_the_list() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        session.append(&Message::user("héllo 🌍")).unwrap();
        // Cut off in the middle of a character that takes several bytes.
        OpenOptions::new().append(true).open(&session.path).unwrap()
            .write_all(b"\\xff\\xf0\\x9f").unwrap();
        let mut other = Session::create_in(root.path(), cwd);
        other.append(&Message::user("other")).unwrap();

        let list = Session::list_in(root.path(), cwd).unwrap();
        assert_eq!(list.len(), 2);
        let title = |path: &Path| list.iter().find(|one| one.path == path).map(|one| one.title.as_str());
        assert_eq!(title(&session.path), Some("héllo 🌍"));
        assert_eq!(title(&other.path), Some("other"));
        // The scan that found it saved it, so the next list need not read the file.
        assert!(session.path.with_extension("title").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_does_not_break_the_list() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        session.append(&Message::user("one")).unwrap();
        let dir = directory(root.path(), cwd);
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("nothing", dir.join("missing.jsonl")).unwrap();
        fs::create_dir(dir.join("folder.jsonl")).unwrap();

        let list = Session::list_in(root.path(), cwd).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].path.as_path(), list[0].title.as_str()), (session.path.as_path(), "one"));
    }

    #[cfg(unix)]
    #[test]
    fn a_bad_line_in_the_middle_does_not_hide_a_later_name() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        let path = session.path.clone();
        session.append(&Message::user("one")).unwrap();
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"\\xff garbage\\n").unwrap();
        session.append(&Message::assistant("two")).unwrap();
        Session::set_name(&path, Some("named")).unwrap();

        assert_eq!(Session::list_in(root.path(), cwd).unwrap()[0].title, "named");
    }

    #[cfg(unix)]
    #[test]
    fn a_preview_does_not_save_a_partial_title() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        session.append(&Message::user("one")).unwrap();
        session.append(&Message::assistant("x".repeat(100_000))).unwrap();
        let path = &session.path;
        Session::set_name(path, Some("named")).unwrap();
        assert_eq!(preview_title(path).as_deref(), Some("one"));
        assert_eq!(listed_title(path).as_deref(), Some("named"));
        assert_eq!(preview_title(path).as_deref(), Some("named"));
    }

    // Listing reads the locked file by path, which Windows refuses.
    #[cfg(unix)]
    #[test]
    fn a_saved_title_saves_reading_the_file_and_a_name_clears_it() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        let path = session.path.clone();
        session.append(&Message::user("one")).unwrap();
        let title = || Session::list_in(root.path(), cwd).unwrap()[0].title.clone();
        let saved = path.with_extension("title");
        assert_eq!(title(), "one");
        let saved_title = SavedTitle::read(&path).unwrap();
        assert_eq!((saved_title.prompt.as_str(), saved_title.name), ("one", None));

        // A name replaces the saved title, and clearing it brings the prompt back.
        session.append(&Message::assistant("two")).unwrap();
        Session::set_name(&path, Some("named")).unwrap();
        assert!(!saved.exists());
        assert_eq!(title(), "named");
        assert!(saved.exists());
        Session::set_name(&path, None).unwrap();
        assert_eq!(title(), "one");

        // An unreadable saved title falls back to reading the file.
        fs::write(&saved, b"junk").unwrap();
        assert_eq!(title(), "one");
        assert_eq!(SavedTitle::read(&path).unwrap().prompt, "one");
    }

    #[cfg(unix)]
    #[test]
    fn who_started_an_agent_finds_its_session() {
        let root = tempfile::tempdir().unwrap();
        let mut one = Session::create_in(root.path(), Path::new("/p"));
        one.append(&Message::user("one")).unwrap();
        let mut scout = Session::create_in(root.path(), Path::new("/other"));
        scout.starter = Some(Box::new(Starter { session: one.id.clone(), agent: Some("scout".into()) }));
        scout.append(&Message::user("two")).unwrap();
        let fork = Session::fork_in(root.path(), &one.path, Path::new("/p"), Some(&Message::user("note"))).unwrap();

        let find = |starter: &str, id: &str| Session::started_by_in(root.path(), starter, id).unwrap();
        let found = AgentSession { path: scout.path.clone(), cwd: "/other".into(), agent: Some("scout".into()), fork: false };
        assert_eq!(find(&one.id, &scout.id), Some(found));
        let found = AgentSession { path: fork.clone(), cwd: "/p".into(), agent: None, fork: true };
        assert_eq!(find(&one.id, fork.file_stem().unwrap().to_str().unwrap()), Some(found));
        assert_eq!((find("another", &scout.id), find(&one.id, &one.id), find(&one.id, "%5")), (None, None, None));

        let read = |text: &str| serde_json::from_str::<Starter>(text).unwrap().agent;
        assert_eq!(read(r#"{"session": "a", "scout": true}"#).as_deref(), Some("scout"));
        assert_eq!((read(r#"{"session": "a", "scout": false}"#), read(r#"{"session": "a"}"#)), (None, None));
    }

    #[cfg(unix)]
    #[test]
    fn only_one_odla_writes_to_a_session() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        // Its lock counts as that of another process.
        let other = || File::open(&path).unwrap();
        session.append(&Message::user("one")).unwrap();
        assert!(matches!(other().try_lock(), Err(TryLockError::WouldBlock)));
        // The same odla can open it again, and has it until both are gone.
        let (again, _) = Session::open(&path).unwrap();
        drop(session);
        assert!(other().try_lock().is_err());
        drop(again);
        let lock = other();
        try_lock(&lock).unwrap();
        // Not even the end is cut, which the other may be writing.
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"type\"").unwrap();
        let before = fs::read(&path).unwrap();
        assert!(Session::open(&path).unwrap_err().to_string().starts_with("Another odla has this session open"));
        assert_eq!(fs::read(&path).unwrap(), before);
        drop(lock);
        assert_eq!(Session::open(&path).unwrap().1, [Message::user("one")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_fork_has_the_conversation_without_the_reply_that_asks_for_it() {
        use crate::message::{AssistantContent, AssistantMessage, ToolCall, ToolFunction};
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        session.used = Some(Used { model: "a/one".into(), effort: Effort::Low });
        for text in ["old", "kept"] {
            session.append(&Message::user(text)).unwrap();
        }
        session.compact(&summary_message("S"), 1).unwrap();
        let call = ToolCall::from_wire("1", ToolFunction::new("agent".try_into().unwrap(), serde_json::json!({})));
        session.append(&Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(call)]))).unwrap();
        let before = fs::read(&path).unwrap();

        let note = Message::user("you are another");
        let fork = Session::fork_in(root.path(), &path, Path::new("/q"), Some(&note)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        let (mut forked, messages) = Session::open(&fork).unwrap();
        assert_eq!(messages, [summary_message("S"), Message::user("kept"), note]);
        assert_eq!((forked.used.as_ref(), forked.cwd()), (session.used.as_ref(), Path::new("/q")));
        assert_ne!(forked.id, session.id);
        forked.append(&Message::user("the task")).unwrap();
        // What was summed up can still be looked up, and the list shows its own task.
        assert!(self::messages(&fork).unwrap().any(|message| message == Message::user("old")));
        assert_eq!(Session::list_in(root.path(), Path::new("/q")).unwrap()[0].title, "the task");
        assert_eq!(Session::list_in(root.path(), Path::new("/p")).unwrap()[0].title, "old");
    }

    #[test]
    fn a_fileless_session_in_the_directory_is_found_and_fresh() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let path = directory(root.path(), cwd).join("abc.jsonl");
        assert_eq!(Session::find_in(root.path(), cwd, &path).unwrap(), path);
        let session = Session::fresh_at(&path, cwd);
        assert_eq!((session.id.as_str(), session.path.as_path(), session.cwd()), ("abc", path.as_path(), cwd));
        assert!(Session::find_in(root.path(), cwd, Path::new("/elsewhere/abc.jsonl")).is_err());
    }

    #[test]
    fn a_held_session_is_in_use() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        session.append(&Message::user("one")).unwrap();
        let (path, lock) = (session.path.clone(), File::open(&session.path).unwrap());
        drop(session);
        try_lock(&lock).unwrap();
        assert!(Session::in_use(&path));
        drop(lock);
        assert!(!Session::in_use(&path));
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_of_a_session_in_use_is_nobodys_agent() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        session.append(&Message::user("one")).unwrap();
        let lock = File::open(&session.path).unwrap();
        let (id, path) = (session.id.clone(), session.path.clone());
        drop(session);
        try_lock(&lock).unwrap();
        assert!(Session::open(&path).unwrap_err().is::<InUse>());

        let copy = Session::fork_in(root.path(), &path, Path::new("/p"), None).unwrap();
        let (session, messages) = Session::open(&copy).unwrap();
        assert_ne!(session.id, id);
        assert_eq!(messages[0], Message::user("one"));
        let Message::User { content } = &messages[1] else { panic!("{messages:?}") };
        let Some(UserContent::Text(note)) = content.first() else { panic!("{content:?}") };
        let (name, text) = woken(&note.text).unwrap();
        assert!(name == "fork" && text.contains(&id), "{text}");
        assert_eq!(Session::started_by_in(root.path(), &id, &session.id).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_name_comes_before_the_first_prompt_and_goes_along_with_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        let path = session.path.clone();
        assert!(!Session::set_name(&path, Some("early")).unwrap() && !path.exists());
        session.append(&Message::user("one")).unwrap();
        let title = |path: &Path| {
            let all = Session::list_in(root.path(), cwd).unwrap();
            all.into_iter().find(|summary| summary.path == path).map(|summary| summary.title)
        };
        for name in ["first", "second"] {
            assert!(Session::set_name(&path, Some(name)).unwrap());
            assert_eq!(title(&path).as_deref(), Some(name));
        }
        session.append(&Message::assistant("two")).unwrap();
        // It is no part of the conversation.
        let (session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages, [Message::user("one"), Message::assistant("two")]);
        assert_eq!(Session::tree(&path).unwrap().len(), 2);
        conversation(&path, |_, _, message, _| assert!(messages.contains(&message))).unwrap();

        let copy = Session::fork_in(root.path(), &path, cwd, None).unwrap();
        let (mut copied, _) = Session::open(&copy).unwrap();
        copied.append(&Message::user("three")).unwrap();
        assert_eq!(title(&copy).as_deref(), Some("second"));
        // Each has its own from then on.
        Session::set_name(&copy, None).unwrap();
        assert_eq!((title(&copy).as_deref(), title(&session.path).as_deref()), (Some("three"), Some("second")));
    }

    #[cfg(unix)]
    #[test]
    fn a_session_knows_what_each_branch_used() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        let used = |model: &str, effort| Some(Used { model: model.into(), effort });
        session.used = used("a/one", Effort::Low);
        session.append(&Message::user("first")).unwrap();
        session.append(&Message::assistant("reply")).unwrap();
        session.used = used("b/two", Effort::Max);
        session.append(&Message::user("second")).unwrap();
        session.compact(&summary_message("all"), 3).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().matches("\"used\"").count(), 2);
        assert_eq!(Session::open(&path).unwrap().0.used, used("b/two", Effort::Max));

        let reply = &Session::tree(&path).unwrap()[1];
        let (mut branch, _) = reply.select(&path).unwrap();
        assert_eq!(branch.used, used("a/one", Effort::Low));
        branch.append(&Message::user("other")).unwrap();
        assert_eq!(Session::open(&path).unwrap().0.used, used("a/one", Effort::Low));
    }

    #[test]
    fn a_reply_that_misses_the_cache_is_noticed() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let used = |model: &str| Some(Used { model: model.into(), effort: Effort::Low });
        let reply = |session: &mut Session, input, cached| {
            let usage = Usage::new().input_tokens(input).cached_input_tokens(cached);
            session.append_reply(&Message::assistant("reply"), &usage, None).unwrap().map(|miss| (miss.tokens, miss.model_changed))
        };
        session.used = used("a/one");
        // The first has nothing to read, and this provider may not have a cache.
        assert_eq!(reply(&mut session, 50_000, 0), None);
        assert_eq!(reply(&mut session, 60_000, 0), None);
        assert_eq!(reply(&mut session, 70_000, 59_000), None);
        assert_eq!(reply(&mut session, 80_000, 10_000), Some((60_000, false)));
        // Also after reopening, and with another model.
        let (mut session, _) = Session::open(&session.path).unwrap();
        session.used = used("b/two");
        assert_eq!(reply(&mut session, 90_000, 0), Some((80_000, true)));
        // A summary is new to the cache in this session, so nothing is missed;
        // reopening still compares with the request before the summary.
        session.compact(&summary_message("all"), 5).unwrap();
        let (mut reopened, _) = Session::open(&session.path).unwrap();
        assert_eq!(reply(&mut session, 40_000, 0), None);
        assert_eq!(reply(&mut reopened, 40_000, 0), Some((40_000, false)));
    }

    #[cfg(unix)]
    #[test]
    fn a_session_knows_its_context_and_cost() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        let usage = |tokens, cost| Usage::new().input_tokens(tokens).cost(Cost::from_total(cost));
        let known = |path: &Path| Session::open(path).map(|(session, _)| (session.reported, session.cost)).unwrap();
        // Without a message, there is no file.
        Session::spent(&path, CallKind::Decision, "a/b", &usage(1, 0.5)).unwrap();
        assert!(!path.exists());
        session.append(&Message::user("one")).unwrap();
        assert_eq!(known(&path), (None, None));
        session.append_reply(&Message::assistant("two"), &usage(100, 0.5), None).unwrap();
        session.append(&Message::user("three")).unwrap();
        Session::spent(&path, CallKind::Ask, "a/b", &usage(7, 0.25)).unwrap();
        assert_eq!(known(&path), (Some((100, 2)), Some(0.75)));

        // Another branch has its own context, but the cost is of all.
        let (mut branch, _) = Session::tree(&path).unwrap()[0].select(&path).unwrap();
        assert_eq!((branch.reported, branch.cost), (None, Some(0.75)));
        branch.append(&Message::user("other")).unwrap();
        branch.append_reply(&Message::assistant("reply"), &usage(60, 1.0), None).unwrap();
        assert_eq!(known(&path), (Some((60, 2)), Some(1.75)));

        // A fork starts with the context, and pays only for itself.
        let fork = Session::fork_in(root.path(), &path, Path::new("/p"), None).unwrap();
        assert_eq!(known(&fork), (Some((60, 2)), None));
        Session::spent(&fork, CallKind::Reply, "a/b", &usage(1, 0.125)).unwrap();
        assert_eq!(known(&fork).1, Some(0.125));

        branch.compact(&summary_message("all"), 1).unwrap();
        assert_eq!(known(&path), (None, Some(1.75)));
        let mut lines = 0;
        conversation(&path, |_, _, _, _| lines += 1).unwrap();
        assert_eq!(lines, 2);
    }

    #[cfg(unix)]
    #[test]
    fn the_entries_tell_of_time_use_and_branches() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        let usage = |cost| Usage::new().input_tokens(1).cost(Cost::from_total(cost));
        let model = |name: &str| Some(Used { model: name.into(), effort: Effort::Low });
        session.used = model("a/one");
        session.append(&Message::user("one")).unwrap(); // Line 2, after the header.
        session.append_reply(&Message::assistant("two"), &usage(0.5), None).unwrap();
        session.used = model("a/two");
        session.append(&Message::user("left")).unwrap();
        session.append_reply(&Message::assistant("too"), &usage(1.0), None).unwrap();
        Session::spent(&path, CallKind::Branch, "a/b", &usage(2.0)).unwrap();
        // Back to the first reply, which is a line in the file, too.
        let (mut session, _) = Session::tree(&path).unwrap()[1].select(&path).unwrap();
        session.append(&Message::user("other")).unwrap();
        Session::set_name(&path, Some("name")).unwrap();
        session.compact(&summary_message("S"), 3).unwrap();
        session.append_reply(&Message::assistant("last"), &usage(4.0), None).unwrap();
        // Another odla is writing this.
        OpenOptions::new().append(true).open(&path).unwrap().write_all("{\"type\":\"é".as_bytes().split_last().unwrap().1).unwrap();

        let read = |path: &Path| entries(path).unwrap().collect::<anyhow::Result<Vec<_>>>().unwrap();
        let short = |entry: &EntryInfo| {
            let (what, cost) = match &entry.kind {
                EntryKind::Message { used, usage, .. } => (used.as_ref().unwrap().model.clone(), *usage),
                EntryKind::Compaction(message) => {
                    assert_eq!(*message, summary_message("S"));
                    ("summary".into(), None)
                }
                EntryKind::Spent { kind, model, usage } => (format!("{kind:?} {model}"), Some(*usage)),
            };
            (entry.line, entry.parent, entry.current, what, cost.map_or(0.0, |usage| usage.cost.unwrap().total))
        };
        let all = read(&path);
        assert_eq!(all.iter().map(short).collect::<Vec<_>>(), [
            (2, None, true, "a/one".into(), 0.0),
            (3, Some(2), true, "a/one".into(), 0.5),
            (4, Some(3), false, "a/two".into(), 0.0),
            (5, Some(4), false, "a/two".into(), 1.0),
            (6, None, false, "Branch a/b".into(), 2.0),
            (8, Some(3), true, "a/one".into(), 0.0),
            (10, Some(8), true, "summary".into(), 0.0),
            (11, Some(10), true, "a/one".into(), 4.0),
        ]);
        assert!(all.iter().all(|entry| !entry.copied && entry.time.is_none() == matches!(entry.kind, EntryKind::Spent { .. })));

        // What a fork has from the other session is not paid twice.
        let fork = Session::fork_in(root.path(), &path, Path::new("/p"), None).unwrap();
        let (mut forked, _) = Session::open(&fork).unwrap();
        forked.append_reply(&Message::assistant("own"), &usage(8.0), None).unwrap();
        let own: Vec<_> = read(&fork).iter().filter(|entry| !entry.copied).map(|entry| short(entry).4).collect();
        assert_eq!(own, [8.0]);

        // A line that cannot be read is told, not skipped.
        fs::write(&fork, "{}\n").unwrap();
        assert!(entries(&fork).err().unwrap().to_string().ends_with(".jsonl:1"));
    }

    #[cfg(unix)]
    #[test]
    fn a_compacted_session_reopens_compacted() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        for text in ["a", "b", "c"] {
            session.append(&Message::user(text)).unwrap();
        }
        session.compact(&summary_message("ab"), 2).unwrap();
        session.append(&Message::user("d")).unwrap();
        let expected = [summary_message("ab"), Message::user("c"), Message::user("d")];
        let (mut session, messages) = Session::open(&session.path).unwrap();
        assert_eq!(messages, expected);
        session.compact(&summary_message("all"), 3).unwrap();
        assert_eq!(Session::open(&session.path).unwrap().1, [summary_message("all")]);
        assert_eq!(listed_title(&session.path).as_deref(), Some("a"));
        assert_eq!(last_reply(&session.path).unwrap(), "");
        session.append(&Message::assistant("the reply")).unwrap();
        session.append(&Message::user("e")).unwrap();
        assert_eq!(last_reply(&session.path).unwrap(), "the reply");
    }

    #[cfg(unix)]
    #[test]
    fn the_tree_groups_calls_up_to_a_fork_and_selects_the_last_result() {
        use crate::message::{AssistantContent, AssistantMessage, ToolCall, ToolResultContent};
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        session.append(&Message::user("start")).unwrap();
        let mut fork = None;
        for name in ["read", "bash", "read", "edit"] {
            let function = rig_core::message::ToolFunction::new(name.try_into().unwrap(), serde_json::json!({}));
            let call = ToolCall::from_wire("1", function);
            let result = call.result(vec![ToolResultContent::text("ok")]);
            session.append(&Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(call)]))).unwrap();
            session.append(&Message::User { content: vec![UserContent::ToolResult(result)] }).unwrap();
            if name == "bash" { fork = Session::tree(&path).unwrap().pop(); }
        }
        let tree = Session::tree(&path).unwrap();
        assert_eq!(tree.len(), 2);
        assert!(tree[1].current);
        assert_eq!(tree[1].label, "Tools: read ×2, bash, edit");
        assert_eq!(tree[1].select(&path).unwrap().1.len(), 9);
        let (mut branch, history) = fork.unwrap().select(&path).unwrap();
        assert_eq!(history.len(), 5);
        assert!(Session::tree(&path).unwrap()[1].current);
        branch.append(&Message::user("another way")).unwrap();
        let tree = Session::tree(&path).unwrap();
        assert_eq!(tree[1].label, "Tools: read, bash");
        assert_eq!(tree[2].label, "Tools: read, edit");
        assert_eq!((tree[2].parent, tree[3].parent), (Some(1), Some(1)));
    }

    #[cfg(unix)]
    #[test]
    fn branches_reopen_with_only_their_own_history() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        let start = [Message::user("start"), Message::assistant("ready")];
        for message in &start { session.append(message).unwrap(); }
        session.append(&Message::user("first")).unwrap();
        session.compact(&summary_message("old"), 2).unwrap();
        session.append(&Message::assistant("one")).unwrap();
        let tree = Session::tree(&path).unwrap();
        assert_eq!(tree[2].prompt.as_deref(), Some("first"));
        let (mut branch, history) = tree[2].select(&path).unwrap();
        assert_eq!(history, start);
        assert_eq!(Session::open(&path).unwrap().1, start);
        branch.append(&Message::user("second")).unwrap();
        branch.append(&Message::assistant("two")).unwrap();
        let tree = Session::tree(&path).unwrap();
        assert_eq!(tree[5].parent, Some(1));
        assert!(tree[6].current);
        assert_eq!(Session::open(&path).unwrap().1[2..], [Message::user("second"), Message::assistant("two")]);
        tree[4].select(&path).unwrap();
        assert_eq!(Session::open(&path).unwrap().1,
            [summary_message("old"), Message::user("first"), Message::assistant("one")]);
        tree[0].select(&path).unwrap();
        assert!(Session::open(&path).unwrap().1.is_empty());
        assert_eq!(Session::tree(&path).unwrap().len(), 7);
    }

    #[cfg(unix)]
    #[test]
    fn the_tree_shows_the_summary_of_a_branch_on_the_other() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        for message in [Message::user("start"), Message::assistant("ready"), Message::user("try"), Message::assistant("tried")] {
            session.append(&message).unwrap();
        }
        let ids = session.ids().to_vec();
        let tree = Session::tree(&path).unwrap();
        assert_eq!(tree[2].entries(&path).unwrap(), ids[..2].iter().copied().collect());
        assert!(tree[0].entries(&path).unwrap().is_empty());
        let (mut branch, _) = tree[2].select(&path).unwrap();
        branch.append(&branch_message("it failed")).unwrap();
        let tree = Session::tree(&path).unwrap();
        assert_eq!((tree[4].label.as_str(), &tree[4].prompt, tree[4].parent), ("Summary of a branch: it failed", &None, Some(1)));
        assert!(tree[4].current);
        assert_eq!(tree[4].select(&path).unwrap().1[2..], [branch_message("it failed")]);
    }

    #[cfg(unix)]
    #[test]
    fn the_tree_does_not_offer_an_extensions_message_as_a_prompt() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        session.append(&Message::user("<from extension=\"monitor\">\nCI passed\n</from>")).unwrap();
        let tree = Session::tree(&session.path).unwrap();
        assert_eq!((tree[0].label.as_str(), &tree[0].prompt), ("monitor: CI passed", &None));
    }

    #[test]
    fn a_session_is_found_by_its_id_only_where_it_started() {
        let root = tempfile::tempdir().unwrap();
        let (here, elsewhere) = (Path::new("/x"), Path::new("/y"));
        let mut session = Session::create_in(root.path(), here);
        session.append(&Message::user("one")).unwrap();
        let id = Session::name_in(root.path(), here, &session.path);
        assert_eq!(id, Path::new(&session.id));
        assert_eq!(Session::find_in(root.path(), here, &id).unwrap(), session.path);
        assert!(Session::find_in(root.path(), elsewhere, &id).is_err());
        let path = Session::name_in(root.path(), elsewhere, &session.path);
        assert_eq!(Session::find_in(root.path(), elsewhere, &path).unwrap(), session.path);
    }

    #[cfg(unix)]
    #[test]
    fn a_header_that_will_not_write_leaves_no_file_behind() {
        // A cwd that is not UTF-8 cannot be written into the header.
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let bad = std::ffi::OsStr::from_bytes(&[0xff]);
        let mut session = Session::create_in(root.path(), Path::new(bad));
        let path = session.path.clone();
        let first = session.append(&Message::user("one")).unwrap_err();
        assert!(!first.to_string().contains("File exists"), "{first}");
        assert!(!path.exists());
        // Tried again, it fails the same way, not with "File exists".
        let second = session.append(&Message::user("one")).unwrap_err();
        assert_eq!(second.to_string(), first.to_string());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_left_before_its_header_is_started_anyway() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        for initial in [&b""[..], &b"{\"type\":\"sess"[..]] {
            let mut session = Session::create_in(root.path(), cwd);
            fs::create_dir_all(session.path.parent().unwrap()).unwrap();
            fs::write(&session.path, initial).unwrap();
            // Nothing may be written beside a header that is not whole.
            assert!(!Session::set_name(&session.path, Some("x")).unwrap());
            assert_eq!(fs::read(&session.path).unwrap(), initial);
            session.append(&Message::user("one")).unwrap();
            assert_eq!(Session::open(&session.path).unwrap().1, [Message::user("one")]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn latest_passes_over_a_file_with_no_whole_header() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/p");
        let mut session = Session::create_in(root.path(), cwd);
        session.append(&Message::user("one")).unwrap();
        let directory = directory(root.path(), cwd);
        fs::write(directory.join("zzzz-empty.jsonl"), "").unwrap();
        fs::write(directory.join("zzzzz-torn.jsonl"), "{\"type\":\"mess").unwrap();
        assert_eq!(Session::latest_in(root.path(), cwd).unwrap(), Some(session.path.clone()));
        // And a directory with only such a file has no latest.
        let alone = Session::create_in(root.path(), Path::new("/q"));
        fs::create_dir_all(alone.path.parent().unwrap()).unwrap();
        fs::write(&alone.path, "").unwrap();
        assert!(Session::latest_in(root.path(), Path::new("/q")).unwrap().is_none());
    }

    #[test]
    fn a_directory_without_sessions_has_no_latest() {
        let root = tempfile::tempdir().unwrap();
        assert!(Session::latest_in(root.path(), Path::new("/x")).unwrap().is_none());
    }
}
