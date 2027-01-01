//! The terminal while the interface has it: its modes, and what is typed in it.

use std::io::{Write, stdout};
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use crossterm::event::poll;
#[cfg(unix)]
use crossterm::event::read;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event as Input, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{cursor, execute, terminal};
use tokio::sync::mpsc;

#[cfg(windows)]
use super::console;

/// How often to look whether keys are still listened for.
#[cfg(windows)]
const LISTEN: Duration = Duration::from_millis(250);

/// Puts the terminal back, also when the program panics.
pub struct RawMode {
    pub tmux: bool,
}

impl RawMode {
    pub fn enter() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self { tmux: std::env::var_os("TMUX").is_some() };
        let mut out = stdout().lock();
        execute!(out, EnableBracketedPaste, cursor::Hide)?;
        // Request distinct modified Enter keys without waiting for a terminal
        // response. Older terminals ignore this; Ctrl+J still works there.
        if guard.tmux {
            out.write_all(b"\x1b[>4;1m")?;
            out.flush()?;
        } else if cfg!(unix) {
            // On Windows crossterm refuses this. Keys come with all their modifiers there.
            execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        }
        Ok(guard)
    }
}

impl RawMode {
    /// What `enter` turned on, off again.
    fn restore(tmux: bool) {
        let mut out = stdout().lock();
        if tmux {
            let _ = out.write_all(b"\x1b[>4;0m");
        } else if cfg!(unix) {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, DisableBracketedPaste, DisableMouseCapture, cursor::Show);
        drop(out);
        let _ = terminal::disable_raw_mode();
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        Self::restore(self.tmux);
        println!();
    }
}

/// A woken odla starts in the terminal its sleeping self left: cursor hidden and
/// bracketed paste on, as the ghost waited. If it ends before the interface
/// starts and puts the terminal back itself, this does it instead.
pub struct WakeGuard {
    tmux: bool,
    armed: bool,
}

impl WakeGuard {
    pub fn new() -> Self {
        Self { tmux: std::env::var_os("TMUX").is_some(), armed: true }
    }

    /// The interface has the terminal now, and puts it back itself.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        if self.armed {
            RawMode::restore(self.tmux);
            println!();
        }
    }
}

pub type Inputs = mpsc::UnboundedReceiver<std::io::Result<Input>>;

/// Read what is typed on a thread of its own. Once the terminal is gone, crossterm
/// never returns from reading it, and here that must not keep a signal from ending
/// odla. Its `EventStream` reads on the thread that polls it.
pub fn read_inputs() -> (Inputs, std::thread::JoinHandle<()>) {
    let (tx, inputs) = mpsc::unbounded_channel();
    let reader = std::thread::spawn(move || {
        #[cfg(windows)]
        let mut console = console::Console::default();
        loop {
            // Ends once nobody listens: an odla that waits for the next one must not
            // take its keys.
            #[cfg(windows)]
            while matches!(poll(LISTEN), Ok(false)) {
                if tx.is_closed() {
                    return;
                }
            }
            #[cfg(windows)]
            let input = console.next();
            #[cfg(unix)]
            let input = read().map(|input| [input]);
            let sent = match input {
                Ok(inputs) => inputs.into_iter().all(|input| tx.send(Ok(input)).is_ok()),
                Err(error) => tx.send(Err(error)).is_ok_and(|()| false),
            };
            if !sent {
                break;
            }
        }
    });
    (inputs, reader)
}
