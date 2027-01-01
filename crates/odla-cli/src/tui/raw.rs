//! The terminal while the interface has it: its modes, and what is typed in it.

use std::io::{Write, stdout};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(unix)]
use crossterm::event::read;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event as Input, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, poll,
};
use crossterm::{cursor, execute, terminal};
use tokio::sync::mpsc;

#[cfg(windows)]
use super::console;

/// How often to look whether keys are still listened for, and whether pausing was asked for.
const LISTEN: Duration = Duration::from_millis(50);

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

/// What is typed, and whether the thread that reads it may pause.
///
/// Pausing is for replacing this process, as sleep does: a thread that goes on
/// reading takes keys out of the terminal for a channel that the replacement
/// (odla-ghost) never sees, because the `exec` replaces the process they are
/// in. Paused, the thread first hands over everything it has already read, so
/// the caller then sees all that was taken; after that it reads no more, and
/// keys typed meanwhile stay in the terminal for whoever runs next.
pub struct Inputs {
    rx: mpsc::UnboundedReceiver<std::io::Result<Input>>,
    control: Arc<Control>,
}

impl Inputs {
    pub async fn recv(&mut self) -> Option<std::io::Result<Input>> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Result<std::io::Result<Input>, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Stop the thread that reads keys, once it has handed over all that it
    /// has read. The guard held lets it read again when dropped, unless this
    /// process has been replaced by then, as sleep replaces it with odla-ghost.
    pub async fn pause(&self) -> Paused {
        self.control.paused.store(true, Ordering::SeqCst);
        while !self.control.parked.load(Ordering::SeqCst) && !self.control.done.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Paused { control: Arc::clone(&self.control) }
    }
}

/// Keys are paused while this is held.
pub struct Paused {
    control: Arc<Control>,
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.control.paused.store(false, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Control {
    /// The reader is asked to hand over what it has read and then stop.
    paused: AtomicBool,
    /// It has handed over all it had read and reads no more until resumed.
    parked: AtomicBool,
    /// The reader thread has ended.
    done: AtomicBool,
}

/// Marks the reader done when it ends, so pausing it does not wait for ever.
struct Done(Arc<Control>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::SeqCst);
        self.0.parked.store(false, Ordering::SeqCst);
    }
}

/// Read what is typed on a thread of its own. Once the terminal is gone, crossterm
/// never returns from reading it, and here that must not keep a signal from ending
/// odla. Its `EventStream` reads on the thread that polls it.
pub fn read_inputs() -> (Inputs, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let control = Arc::new(Control::default());
    let reading = Arc::clone(&control);
    let reader = std::thread::spawn(move || {
        #[cfg(windows)]
        {
            let mut console = console::Console::default();
            read_loop(tx, reading, poll, move || console.next())
        }
        #[cfg(unix)]
        {
            read_loop(tx, reading, poll, || read().map(|input| vec![input]))
        }
    });
    (Inputs { rx, control }, reader)
}

/// Read keys into `tx` until nobody listens any more: `has` waits at most the
/// given time for one, and `next` reads what is there (on Windows, what one
/// read batches together, as a paste).
///
/// While paused, all that is there to read is handed over first, and only
/// then is the reader parked: a caller that sees it parked knows the channel
/// holds all that was taken from the terminal, and that nothing more will be
/// taken until the reader is resumed.
fn read_loop(
    tx: mpsc::UnboundedSender<std::io::Result<Input>>,
    control: Arc<Control>,
    mut has: impl FnMut(Duration) -> std::io::Result<bool>,
    mut next: impl FnMut() -> std::io::Result<Vec<Input>>,
) {
    let _done = Done(Arc::clone(&control));
    loop {
        if control.paused.load(Ordering::SeqCst) {
            loop {
                match has(Duration::ZERO) {
                    Ok(true) => {
                        if !deliver(&tx, next()) {
                            return;
                        }
                    }
                    Ok(false) => break,
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        return;
                    }
                }
            }
            control.parked.store(true, Ordering::SeqCst);
            while control.paused.load(Ordering::SeqCst) && !tx.is_closed() {
                std::thread::sleep(Duration::from_millis(1));
            }
            control.parked.store(false, Ordering::SeqCst);
            continue;
        }
        if tx.is_closed() {
            return;
        }
        match has(LISTEN) {
            Ok(true) => {
                if !deliver(&tx, next()) {
                    return;
                }
            }
            Ok(false) => {}
            Err(error) => {
                let _ = tx.send(Err(error));
                return;
            }
        }
    }
}

/// Hand one read result over. `false` ends the reader: nobody listens, or reading failed.
fn deliver(tx: &mpsc::UnboundedSender<std::io::Result<Input>>, input: std::io::Result<Vec<Input>>) -> bool {
    match input {
        Ok(inputs) => inputs.into_iter().all(|input| tx.send(Ok(input)).is_ok()),
        Err(error) => {
            let _ = tx.send(Err(error));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Instant;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(typed: char) -> Input {
        Input::Key(KeyEvent::new(KeyCode::Char(typed), KeyModifiers::NONE))
    }

    /// A terminal whose keys are there until read, as in a real one.
    #[derive(Default)]
    struct Fake {
        queued: Mutex<VecDeque<Input>>,
    }

    impl Fake {
        fn type_keys(&self, keys: &str) {
            self.queued.lock().unwrap().extend(keys.chars().map(key));
        }

        fn has(&self, timeout: Duration) -> bool {
            if self.queued.lock().unwrap().is_empty() {
                std::thread::sleep(timeout);
            }
            !self.queued.lock().unwrap().is_empty()
        }

        fn next(&self) -> Input {
            self.queued.lock().unwrap().pop_front().unwrap()
        }

        fn left(&self) -> usize {
            self.queued.lock().unwrap().len()
        }
    }

    fn taken(inputs: &mut Inputs) -> Option<char> {
        match inputs.try_recv() {
            Ok(Ok(Input::Key(key))) => match key.code {
                KeyCode::Char(typed) => Some(typed),
                _ => None,
            },
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_paused_reader_hands_over_what_it_read_and_takes_no_more() {
        let fake = Arc::new(Fake::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let control = Arc::new(Control::default());
        let mut inputs = Inputs { rx, control: Arc::clone(&control) };
        let reader = std::thread::spawn({
            let fake = Arc::clone(&fake);
            move || {
                let polling = Arc::clone(&fake);
                read_loop(tx, control, move |timeout| Ok(polling.has(timeout)), move || Ok(vec![fake.next()]))
            }
        });
        fake.type_keys("ab");
        let paused = inputs.pause().await;
        // All that was there to read is in the channel now.
        assert_eq!(taken(&mut inputs), Some('a'));
        assert_eq!(taken(&mut inputs), Some('b'));
        assert!(matches!(inputs.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        // What is typed while paused is not read: it stays in the terminal.
        fake.type_keys("c");
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(inputs.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(fake.left(), 1);
        // Resumed, it is read again.
        drop(paused);
        let deadline = Instant::now() + Duration::from_secs(5);
        while taken(&mut inputs).is_none() {
            assert!(Instant::now() < deadline, "the resumed reader never read c");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fake.left(), 0);
        drop(inputs);
        reader.join().unwrap();
    }
}
