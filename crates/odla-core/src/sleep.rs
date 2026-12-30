//! What an odla that sleeps leaves to the small program that waits in its place, and
//! the odla after that gets back. These are open files, as they stay with the process
//! when it becomes another program: nobody else can open the session meanwhile, and who
//! connects at the wrong moment only waits a little. Keys are in pipes, so on no disk.

use std::fs::File;
use std::io::{Read, Write, pipe};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(not(unix))]
type RawFd = i32;
use std::sync::Arc;

#[cfg(unix)]
use rustix::io::{FdFlags, fcntl_setfd};
use serde::{Deserialize, Deserializer, Serialize};

use crate::extension::{Agents, Host, agents};
use crate::mcp::keys;
use crate::session;

/// What fits into any pipe that nobody reads yet. More than this goes over
/// several pipes, one chunk of this size in each: a pipe that nobody reads
/// yet takes no more than this without the writer waiting for a reader that
/// only comes after the next program is running.
const PIPE: usize = 4096;

/// The read ends of pipes holding `data`, already written into them.
#[cfg(unix)]
fn piped(data: &[u8]) -> anyhow::Result<Vec<OwnedFd>> {
    let mut files = Vec::new();
    if data.is_empty() {
        let (read, _writer) = pipe()?;
        files.push(read.into());
        return Ok(files);
    }
    for chunk in data.chunks(PIPE) {
        let (read, mut writer) = pipe()?;
        writer.write_all(chunk)?;
        files.push(read.into());
    }
    Ok(files)
}

/// The numbers of the open files. Before keys went over several pipes, `keys`
/// was the one fd; a ghost put to sleep by that odla still carries the single
/// number in its `--woken`, and wakes whatever binary now sits at its path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Left {
    lock: Option<RawFd>,
    pub socket: Option<RawFd>,
    #[serde(deserialize_with = "one_or_many")]
    keys: Vec<RawFd>,
}

fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<RawFd>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(RawFd),
        Many(Vec<RawFd>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(fd) => vec![fd],
        OneOrMany::Many(fds) => fds,
    })
}

/// Dropped if odla does not sleep in the end, and goes on as before.
#[cfg(unix)]
pub struct Leaving {
    pub left: Left,
    /// What others ask to know who is there, and the answer.
    pub question: String,
    pub answer: String,
    _files: Vec<OwnedFd>,
    _held: Option<agents::Held>,
}

#[cfg(not(unix))]
pub struct Leaving {
    pub left: Left,
    pub question: String,
    pub answer: String,
}

/// Fails with the reason when there is something to look after. From here on, others
/// that connect wait. What came before may still have to be dealt with.
#[cfg(unix)]
pub async fn leave(host: &Host) -> anyhow::Result<Leaving> {
    host.rests().await?;
    let held = match host.extension::<Agents>() {
        Some(agents) => Some(agents.hold().await?),
        None => None,
    };
    let lock = host.session().and_then(|(_, file)| session::locked(&file));
    let kept = keys::save()?;
    let mut files = piped(&kept)?;
    let left = Left {
        keys: files.iter().map(AsRawFd::as_raw_fd).collect(),
        lock: lock.as_ref().map(AsRawFd::as_raw_fd),
        socket: held.as_ref().map(|held| held.socket.as_raw_fd()),
    };
    files.extend(lock);
    for file in files.iter().chain(held.as_ref().map(|held| &held.socket)) {
        fcntl_setfd(file, FdFlags::empty())?;
    }
    let (question, answer) = held.as_ref().map(|held| (held.question.clone(), held.answer.clone())).unwrap_or_default();
    Ok(Leaving { left, question, answer, _files: files, _held: held })
}

/// Take back what was `left`, and `caller`, whose request woke this odla. Keep the
/// result until the session is open.
///
/// # Safety
/// These have to be files that are open and that nothing else here has.
#[cfg(not(unix))]
pub async fn leave(_host: &Host) -> anyhow::Result<Leaving> {
    anyhow::bail!("sleep is not supported on Windows")
}

#[cfg(not(unix))]
pub unsafe fn wake(_left: &Left, _caller: Option<RawFd>) -> anyhow::Result<Option<Arc<File>>> {
    anyhow::bail!("sleep is not supported on Windows")
}

/// Take back what was `left`, and `caller`, whose request woke this odla. Keep the
/// result until the session is open.
///
/// # Safety
/// These have to be files that are open and that nothing else here has.
#[cfg(unix)]
pub unsafe fn wake(left: &Left, caller: Option<RawFd>) -> anyhow::Result<Option<Arc<File>>> {
    // Not for the commands that we run.
    let take = |file: RawFd| -> anyhow::Result<OwnedFd> {
        // SAFETY: as above.
        let file = unsafe { OwnedFd::from_raw_fd(file) };
        fcntl_setfd(file.as_fd(), FdFlags::CLOEXEC)?;
        Ok(file)
    };
    let mut kept = Vec::new();
    for key in &left.keys {
        File::from(take(*key)?).read_to_end(&mut kept)?;
    }
    keys::restore(&kept)?;
    if let Some(socket) = left.socket {
        agents::take_back(take(socket)?, caller.map(take).transpose()?);
    }
    left.lock.map(|lock| Ok(session::take_back(take(lock)?))).transpose()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn read_all(files: Vec<OwnedFd>) -> Vec<u8> {
        let mut got = Vec::new();
        for file in files {
            File::from(file).read_to_end(&mut got).unwrap();
        }
        got
    }

    #[test]
    fn more_than_one_pipe_goes_over_several_pipes() {
        let data: Vec<u8> = (0..9000).map(|i| (i % 251) as u8).collect();
        assert_eq!(read_all(piped(&data).unwrap()), data);
        assert_eq!(read_all(piped(&vec![7; PIPE]).unwrap()).len(), PIPE);
        assert!(read_all(piped(&[]).unwrap()).is_empty());
    }

    #[test]
    fn a_large_key_survives_waking() {
        let command = "sleep-keys-test-command-61";
        let value = "x".repeat(5000);
        let kept = serde_json::to_vec(&serde_json::json!({ command: value })).unwrap();
        let files = piped(&kept).unwrap();
        assert!(files.len() > 1);
        let left = Left { lock: None, socket: None, keys: files.iter().map(AsRawFd::as_raw_fd).collect() };
        // `wake` takes ownership of these numbers.
        std::mem::forget(files);
        // SAFETY: the numbers above are open and this test has no other copy of them.
        unsafe { wake(&left, None).unwrap() };
        assert_eq!(keys::get(command, None).unwrap(), value);
    }
}
