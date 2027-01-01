//! `/sleep` and `sleep_after`: leave this process to `odla-ghost`, which becomes this
//! session again when there is something to do.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom, Write, stdout};
use std::io::Stdout;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use anyhow::{Context, ensure};
#[cfg(unix)]
use crossterm::event::{DisableMouseCapture, PopKeyboardEnhancementFlags};
#[cfg(unix)]
use crossterm::{execute, terminal};
#[cfg(unix)]
use odla_core::paths;
use odla_core::sleep::Left;
#[cfg(unix)]
use odla_core::sleep::leave;
use serde::{Deserialize, Serialize};

use super::raw::{Inputs, RawMode};
#[cfg(unix)]
use super::run::until;
use super::{App, Screen};
#[cfg(unix)]
use super::reload;

/// How long what came before others were held off may take to show.
#[cfg(unix)]
const LAST: Duration = Duration::from_millis(50);

/// What the odla that wakes up has to know, as `--woken`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Woken {
    pub left: Left,
    /// The terminal as it is, to draw over it and not below.
    pub seen: Seen,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Seen {
    pub width: u16,
    pub live: Vec<usize>,
}

/// A draft, in a file with no name, to hand to the next process as `--draft-fd`.
///
/// Not on the command line, where any local user could read it while a session
/// sleeps, and not in a pipe: a draft may be larger than any pipe that nobody
/// reads yet, where `leave` keeps the keys in chunks (see `odla_core::sleep`),
/// which would take a pipe per chunk. The file
/// is unlinked as soon as it is written, so only whoever holds this file can
/// read it, and it is gone when the next odla has read it or this one ends.
/// It must stay open until the process replaces itself, and be inheritable:
/// the file descriptor survives the `exec` into `odla-ghost` and out again.
#[cfg(unix)]
pub fn draft_file(text: &str) -> std::io::Result<File> {
    let mut file = tempfile::Builder::new().prefix("odla-draft-").tempfile()?;
    file.write_all(text.as_bytes())?;
    file.seek(SeekFrom::Start(0))?;
    std::fs::remove_file(file.path())?;
    set_cloexec(file.as_file(), false)?;
    Ok(file.into_file())
}

/// Read back what `draft_file` wrote, and close it. Only the process that
/// replaced the one that wrote it passes this, with a file open for it alone.
///
/// # Safety
/// `fd` must be open, and nothing else here must have it.
#[cfg(not(unix))]
pub unsafe fn take_draft(_fd: i32) -> anyhow::Result<String> {
    anyhow::bail!("--draft-fd is not supported on Windows")
}

#[cfg(unix)]
pub unsafe fn take_draft(fd: i32) -> anyhow::Result<String> {
    // SAFETY: as above.
    let mut file = unsafe { File::from_raw_fd(fd) };
    // Not for the commands that we run.
    set_cloexec(&file, true)?;
    file.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(unix)]
fn set_cloexec(file: &File, on: bool) -> std::io::Result<()> {
    // SAFETY: `file` is open.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, i32::from(on) * libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Whether an idle session may sleep: nothing put aside, no reload or restart
/// waiting, and a session that has a file yet to come back to.
fn nothing_in_the_way(idle: bool, stashed: bool, reloading: bool, restarting: bool, saved: bool) -> bool {
    idle && !stashed && !reloading && !restarting && saved
}

impl App {
    /// What this process alone knows would be lost. A draft is not: it goes along
    /// as --draft-fd, as /reload keeps it.
    pub fn can_sleep(&self) -> bool {
        if cfg!(not(unix)) {
            return false;
        }
        nothing_in_the_way(self.is_idle(), self.stash.is_some(), self.reload.is_some(), self.restart.is_some(), self.session.exists())
    }

    /// Returns only if there is something to do instead, or with why it cannot be.
    #[cfg(not(unix))]
    pub async fn sleep(&mut self, _raw: &RawMode, _screen: &mut Screen<Stdout>, _inputs: &mut Inputs) -> anyhow::Result<()> {
        anyhow::bail!("sleep is not supported on Windows")
    }

    #[cfg(unix)]
    pub async fn sleep(&mut self, raw: &RawMode, screen: &mut Screen<Stdout>, inputs: &mut Inputs) -> anyhow::Result<()> {
        ensure!(self.can_sleep(), "there is something open, or nothing in this session yet");
        let odla = paths::executable()?;
        let ghost = reload::ghost(&odla);
        ensure!(ghost.exists(), "{} is not there; /reload installs it", ghost.display());
        // Made before anything is closed, so failing to carry the draft leaves
        // this odla as it was, instead of failing only at the `exec` below.
        let draft = if self.editor.is_empty() { None } else { Some(draft_file(&self.editor.text())?) };
        let host = self.setup.shared.host.clone();
        let leaving = leave(&host).await?;
        // A message may have come just before.
        if let Ok(event) = tokio::time::timeout(LAST, self.agent.next()).await {
            self.event(event.context("the agent stopped unexpectedly")?);
            return Ok(());
        }
        // From here on nothing more may be taken from the terminal: pausing
        // the reader hands over all it had read, so a key taken before is
        // seen just below, and one typed after waits in the terminal for
        // odla-ghost. The guard resumes the reader if this odla goes on
        // instead; it is never dropped when the exec below replaces it.
        let _paused = inputs.pause().await;
        if let Ok(input) = inputs.try_recv() {
            return self.input(input?);
        }
        // They start again when they are needed. Only now, once leaving has
        // succeeded: were it to fail, nothing may have been stopped yet.
        self.setup.shared.mcp.close().await;
        host.close().await;
        self.asleep = true;
        // A width another process stopped at is only in Seen once the text is
        // wrapped again for it, or the next waking would not wrap it at all.
        while self.reflow_at.is_some() {
            until(self.reflow_at).await;
            self.draw(screen)?;
        }
        self.draw(screen)?;
        screen.title(None)?;
        let woken = Woken { left: leaving.left.clone(), seen: Seen { width: self.width, live: screen.live().to_vec() } };
        let mut command = Command::new(ghost);
        command.current_dir(&self.setup.cwd);
        command.arg(leaving.left.socket.map_or("none".into(), |socket| socket.to_string()));
        command.args([&leaving.question, &leaving.answer]).arg(odla);
        command.args(reload::arguments(&self.setup, &self.session));
        if let Some(draft) = &draft {
            command.arg(format!("--draft-fd={}", draft.as_raw_fd()));
        }
        command.arg(format!("--woken={}", serde_json::to_string(&woken)?));
        // It serves both, and saves the odla after it from starting twice.
        #[cfg(target_os = "macos")]
        command.env(crate::memory::SPARING, "1");
        raw.pause()?;
        let error = command.exec();
        raw.go_on()?;
        self.asleep = false;
        Err(error).with_context(|| format!("running {}", command.get_program().display()))
    }
}

#[cfg(unix)]
impl RawMode {
    /// For `odla-ghost`. Pasted text stays marked as such, or its first line would be sent
    /// when odla wakes up. The cursor stays hidden.
    fn pause(&self) -> std::io::Result<()> {
        if !self.tmux {
            execute!(stdout(), PopKeyboardEnhancementFlags)?;
        }
        stdout().flush()?;
        let _ = execute!(stdout(), DisableMouseCapture);
        terminal::disable_raw_mode()
    }

    fn go_on(&self) -> std::io::Result<()> {
        // The guard there is puts the terminal back.
        std::mem::forget(Self::enter()?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_woken_from_before_keys_were_a_list_still_parses() {
        // A ghost put to sleep by an odla whose `keys` was one fd carries that
        // shape still, and wakes whatever binary now sits at its path.
        let woken: Woken = serde_json::from_str(r#"{"left":{"lock":35,"socket":32,"keys":36},"seen":{"width":46,"live":[34,40]}}"#).unwrap();
        assert_eq!(woken.left.socket, Some(32));
        assert_eq!(woken.seen.width, 46);
    }

    #[test]
    fn only_nothing_in_the_way_lets_it_sleep() {
        assert!(nothing_in_the_way(true, false, false, false, true));
        // One thing in the way at a time: still working or in front of the
        // session, a prompt put aside, a reload or restart waiting, or a
        // session that has not been written yet.
        for way in [
            (false, false, false, false, true),
            (true, true, false, false, true),
            (true, false, true, false, true),
            (true, false, false, true, true),
            (true, false, false, false, false),
        ] {
            assert!(!nothing_in_the_way(way.0, way.1, way.2, way.3, way.4), "{way:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_draft_comes_back_from_its_file() {
        // Larger than any pipe, and starting with a dash, as a draft may.
        let text = format!("- {}", "one two\n".repeat(20_000));
        let file = draft_file(&text).unwrap();
        let fd = file.as_raw_fd();
        // Inheritable, or `exec` into the ghost would close it.
        // SAFETY: `fd` is open.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
        // `take_draft` closes it, so it takes over this handle.
        std::mem::forget(file);
        // SAFETY: as in `take_draft`.
        assert_eq!(unsafe { take_draft(fd) }.unwrap(), text);
    }
}
