//! What an odla that sleeps leaves to the small program that waits in its place, and
//! the odla after that gets back. These are open files, as they stay with the process
//! when it becomes another program: nobody else can open the session meanwhile, and who
//! connects at the wrong moment only waits a little. Keys are in a pipe, so on no disk.

use std::fs::File;
use std::io::{Read, Write, pipe};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(not(unix))]
type RawFd = i32;
use std::sync::Arc;

use anyhow::ensure;
#[cfg(unix)]
use rustix::io::{FdFlags, fcntl_setfd};
use serde::{Deserialize, Serialize};

use crate::extension::{Agents, Host, agents};
use crate::mcp::keys;
use crate::session;

/// What fits into any pipe that nobody reads yet.
const PIPE: usize = 4096;

/// The numbers of the open files.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Left {
    lock: Option<RawFd>,
    pub socket: Option<RawFd>,
    keys: RawFd,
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
    let (keys, mut writer) = pipe()?;
    let kept = keys::save()?;
    ensure!(kept.len() <= PIPE, "there are too many keys to keep");
    writer.write_all(&kept)?;
    let mut files = vec![OwnedFd::from(keys)];
    let left = Left {
        keys: files[0].as_raw_fd(),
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
    File::from(take(left.keys)?).read_to_end(&mut kept)?;
    keys::restore(&kept)?;
    if let Some(socket) = left.socket {
        agents::take_back(take(socket)?, caller.map(take).transpose()?);
    }
    left.lock.map(|lock| Ok(session::take_back(take(lock)?))).transpose()
}
