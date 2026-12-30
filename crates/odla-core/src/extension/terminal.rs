//! Terminal operations provided by an adapter and shared by extensions.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::bail;
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::settings::Settings;
use crate::tools::Env;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Starting,
    Working,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneResult {
    Done(PathBuf),
    Failed(String),
}

/// A terminal surface. The adapter supplies stable identifiers within its instance.
#[derive(Clone, Debug, Default)]
pub struct Pane {
    pub id: String,
    /// The session or workspace this pane is in.
    pub group: String,
    /// The pane that opened this one, when it supplied an owner.
    pub owner: Option<String>,
    pub label: Option<String>,
    /// What the session in this pane is about, in a line, when it supplied one.
    pub topic: Option<String>,
    /// The Odla process ID, when the adapter can identify it.
    pub pid: Option<u32>,
    pub running: bool,
    pub visible: bool,
    pub status: Status,
    pub result: Option<PaneResult>,
    pub seen: Option<u128>,
}

#[derive(Debug)]
pub struct SessionLocation {
    pub id: String,
    pub file: PathBuf,
    pub cwd: PathBuf,
}

#[derive(Clone, Copy)]
pub enum PaneChange<'a> {
    Ready { clear_result: bool },
    Working,
    Idle,
    Result(&'a PaneResult),
    Seen(u128),
    /// What the session is about, in a line; `None` takes it away.
    Topic(Option<&'a str>),
    /// The session has left this pane. Its topic goes with it; its result
    /// stays unless `clear_result` says otherwise.
    Clear { clear_result: bool },
}

#[derive(Clone, Copy)]
pub enum Placement {
    /// Part of the user's current view, with focus.
    Foreground,
    /// A pane where work can go on independently of the current view.
    Background,
}

/// A Bash command and the terminal resources needed to launch it.
pub struct OpenPane<'a> {
    pub cwd: &'a Path,
    pub command: &'a [u8],
    /// Changes to Odla's environment. A `None` value unsets a variable.
    pub env: &'a Env,
    pub placement: Placement,
    pub owner: Option<&'a str>,
    pub label: Option<&'a str>,
    /// If present, save terminal output to `output` and the exit status to `code`
    /// in this directory. Publish the code after the output is available.
    pub capture_to: Option<&'a Path>,
    pub cancel: &'a CancellationToken,
}

/// A terminal adapter may map panes to tabs or other surfaces. Calls run on
/// the interface thread, so use async I/O or move blocking calls off it.
#[async_trait]
pub trait TerminalWorkspace: Send + Sync {
    /// A stable identifier across reloads. Include the adapter name and distinguish
    /// independent instances so stored work cannot be mistaken for another pane.
    fn instance(&self) -> &str;
    fn current_pane(&self) -> &str;

    /// `None` when this adapter cannot tell whether the instance still exists.
    fn instance_running(&self, instance: &str) -> Option<bool> {
        (instance == self.instance()).then_some(true)
    }

    fn can_capture(&self) -> bool {
        false
    }

    fn can_show_popup(&self) -> bool {
        false
    }

    /// Stop before launching if cancelled and return `None`. Once opening has
    /// started, return the actual outcome so the caller can keep or discard state.
    /// The caller should await the result after signalling cancellation.
    async fn open(&self, request: OpenPane<'_>) -> anyhow::Result<Option<String>>;

    /// Panes in creation order, including kept panes where the process ended.
    async fn panes(&self) -> anyhow::Result<Vec<Pane>>;
    async fn close(&self, pane: &str) -> anyhow::Result<()>;
    /// Make `pane` the active pane, switching to its window where the terminal has them.
    async fn focus(&self, _pane: &str) -> anyhow::Result<()> {
        bail!("this terminal cannot focus a pane")
    }
    /// Record changes so `panes` can see them from other Odla processes. Starting
    /// work clears the last result and acknowledgment. A new result is unseen.
    /// Clearing a pane also takes away its topic.
    async fn update(&self, pane: &str, change: PaneChange<'_>) -> anyhow::Result<()>;

    async fn screen(&self, _pane: &str) -> anyhow::Result<String> {
        bail!("this terminal cannot read the screen of another pane")
    }

    async fn popup(&self, _title: &str, _cwd: &Path, _command: &[u8]) -> anyhow::Result<()> {
        bail!("this terminal cannot open a popup")
    }

    async fn previous_session(&self) -> Option<SessionLocation> {
        None
    }

    /// Set the session marker, or clear it at exit.
    async fn remember_session(&self, _session: Option<&SessionLocation>) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Register a detector in `extension/local` for a terminal used by a fork.
pub type Detect = fn(&Settings) -> BoxFuture<'_, Option<Arc<dyn TerminalWorkspace>>>;
