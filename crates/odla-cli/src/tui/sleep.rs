//! `/sleep` and `sleep_after`: leave this process to `odla-ghost`, which becomes this
//! session again when there is something to do.

use std::io::{Stdout, Write, stdout};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, ensure};
use crossterm::event::PopKeyboardEnhancementFlags;
use crossterm::{execute, terminal};
use odla_core::paths;
use odla_core::sleep::{Left, leave};
use serde::{Deserialize, Serialize};

use super::{App, Inputs, RawMode, Screen, reload, until};

/// How long what came before others were held off may take to show.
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

impl App {
    /// What this process alone knows would be lost. A draft is not: it goes along
    /// as --draft, as /reload keeps it.
    pub fn can_sleep(&self) -> bool {
        if cfg!(not(unix)) {
            return false;
        }
        self.is_idle() && self.stash.is_none() && self.reload.is_none() && self.restart.is_none() && self.session.exists()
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
        let host = self.setup.shared.host.clone();
        // They start again when they are needed.
        self.setup.shared.mcp.close().await;
        let leaving = leave(&host).await?;
        // A message may have come just before.
        if let Ok(event) = tokio::time::timeout(LAST, self.agent.next()).await {
            self.event(event.context("the agent stopped unexpectedly")?);
            return Ok(());
        }
        if let Ok(input) = inputs.try_recv() {
            return self.input(input?);
        }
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
        if !self.editor.is_empty() {
            // In one argument, as a draft may start with a dash.
            command.arg(format!("--draft={}", self.editor.text()));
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

impl RawMode {
    /// For `odla-ghost`. Pasted text stays marked as such, or its first line would be sent
    /// when odla wakes up. The cursor stays hidden.
    fn pause(&self) -> std::io::Result<()> {
        if !self.tmux {
            execute!(stdout(), PopKeyboardEnhancementFlags)?;
        }
        stdout().flush()?;
        terminal::disable_raw_mode()
    }

    fn go_on(&self) -> std::io::Result<()> {
        // The guard there is puts the terminal back.
        std::mem::forget(Self::enter()?);
        Ok(())
    }
}
