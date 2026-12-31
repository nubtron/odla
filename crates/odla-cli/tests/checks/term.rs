//! A terminal to run odla in: a pseudo-terminal, and as much of an emulator as odla's
//! output needs. Like tmux, it wraps its rows again when the width changes.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

/// Wait until `is` holds of something other than the terminal.
#[track_caller]
pub fn eventually(what: &str, is: impl Fn() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !is() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long something may take to show before a check fails. Nothing waits this long
/// when all is well.
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
struct Row {
    /// What each column has. The second one of a wide character is empty.
    cells: Vec<String>,
    /// Whether the next row goes on with the same line.
    wraps: bool,
}

pub struct Grid {
    width: usize,
    height: usize,
    /// The scrollback, and from `top` on what is on the screen.
    rows: Vec<Row>,
    top: usize,
    row: usize,
    column: usize,
    pub cursor_shown: bool,
    /// All that was written, for what only shows for a moment.
    pub raw: Vec<u8>,
    /// What is not yet a whole sequence or character.
    rest: Vec<u8>,
    ended: bool,
}

impl Grid {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width, height, rows: vec![Row::default()], top: 0, row: 0, column: 0,
            cursor_shown: true, raw: Vec::new(), rest: Vec::new(), ended: false,
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.raw.extend_from_slice(bytes);
        self.rest.extend_from_slice(bytes);
        let bytes = std::mem::take(&mut self.rest);
        let mut at = 0;
        while at < bytes.len() {
            match self.step(&bytes[at..]) {
                Some(used) => at += used,
                None => break,
            }
        }
        self.rest = bytes[at..].to_vec();
    }

    /// Take one character or sequence, and say how long it was, unless its end is missing.
    fn step(&mut self, bytes: &[u8]) -> Option<usize> {
        match bytes[0] {
            b'\x1b' => self.escape(bytes),
            b'\r' => {
                self.column = 0;
                Some(1)
            }
            b'\n' => {
                self.down();
                Some(1)
            }
            b'\x08' => {
                self.column = self.column.saturating_sub(1);
                Some(1)
            }
            0..0x20 | 0x7f => Some(1),
            first => {
                let length = match first {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => 1,
                };
                let text = String::from_utf8_lossy(bytes.get(..length)?).into_owned();
                text.chars().for_each(|char| self.put(char));
                Some(length)
            }
        }
    }

    fn escape(&mut self, bytes: &[u8]) -> Option<usize> {
        match bytes.get(1)? {
            b'[' => {
                let end = 2 + bytes[2..].iter().position(|byte| (0x40..0x7f).contains(byte))?;
                let arguments = String::from_utf8_lossy(&bytes[2..end]).into_owned();
                self.control(&arguments, bytes[end]);
                Some(end + 1)
            }
            // The title and links, up to BEL or ST.
            b']' => (2..bytes.len()).find_map(|at| match &bytes[at..] {
                [b'\x07', ..] => Some(at + 1),
                [b'\x1b', b'\\', ..] => Some(at + 2),
                _ => None,
            }),
            // The set of characters, of which it knows one.
            b'(' => bytes.get(2).map(|_| 3),
            _ => Some(2),
        }
    }

    fn control(&mut self, arguments: &str, last: u8) {
        let number = |at: usize, or: usize| arguments.split(';').nth(at).and_then(|text| text.parse().ok()).unwrap_or(or);
        match last {
            b'A' => self.row = self.row.saturating_sub(number(0, 1)).max(self.top),
            b'B' => {
                self.row = (self.row + number(0, 1)).min(self.top + self.height - 1);
                self.fill();
            }
            b'C' => self.column = (self.column + number(0, 1)).min(self.width - 1),
            b'D' => self.column = self.column.saturating_sub(number(0, 1)),
            b'G' => self.column = number(0, 1).max(1) - 1,
            b'H' => {
                self.row = self.top + (number(0, 1).max(1) - 1).min(self.height - 1);
                self.column = (number(1, 1).max(1) - 1).min(self.width - 1);
                self.fill();
            }
            b'K' => {
                let row = &mut self.rows[self.row];
                match number(0, 0) {
                    0 => row.cells.truncate(self.column),
                    _ => row.cells.clear(),
                }
                row.wraps = false;
            }
            b'J' => match number(0, 0) {
                0 => {
                    self.rows[self.row].cells.truncate(self.column);
                    self.rows[self.row].wraps = false;
                    self.rows.truncate(self.row + 1);
                }
                3 => {
                    self.rows.drain(..self.top);
                    self.row -= self.top;
                    self.top = 0;
                }
                _ => self.rows[self.top..].fill(Row::default()),
            },
            b'h' if arguments == "?25" => self.cursor_shown = true,
            b'l' if arguments == "?25" => self.cursor_shown = false,
            _ => {}
        }
    }

    fn put(&mut self, char: char) {
        let width = char.width().unwrap_or(0);
        if width == 0 {
            if let Some(cell) = self.column.checked_sub(1).and_then(|at| self.rows[self.row].cells.get_mut(at)) {
                cell.push(char);
            }
            return;
        }
        if self.column + width > self.width {
            self.rows[self.row].wraps = true;
            self.down();
            self.column = 0;
        }
        let cells = &mut self.rows[self.row].cells;
        if cells.len() < self.column + width {
            cells.resize(self.column + width, " ".into());
        }
        cells[self.column] = char.into();
        cells[self.column + 1..self.column + width].fill(String::new());
        self.column += width;
    }

    fn down(&mut self) {
        self.row += 1;
        self.fill();
        self.top = self.top.max((self.row + 1).saturating_sub(self.height));
    }

    fn fill(&mut self) {
        if self.rows.len() <= self.row {
            self.rows.resize(self.row + 1, Row::default());
        }
    }

    fn resize(&mut self, width: usize, height: usize) {
        if width != self.width {
            let mut rows: Vec<Row> = Vec::new();
            let mut row = 0;
            let mut column = 0;
            let mut line: Vec<String> = Vec::new();
            let mut cursor = None;
            for (at, old) in std::mem::take(&mut self.rows).into_iter().enumerate() {
                if at == self.row {
                    cursor = Some(line.len() + self.column);
                }
                line.extend(old.cells);
                if old.wraps {
                    continue;
                }
                let first = rows.len();
                let cells = std::mem::take(&mut line);
                let mut chunks = cells.chunks(width).peekable();
                if chunks.peek().is_none() {
                    rows.push(Row::default());
                }
                while let Some(chunk) = chunks.next() {
                    rows.push(Row { cells: chunk.to_vec(), wraps: chunks.peek().is_some() });
                }
                if let Some(cursor) = cursor.take() {
                    row = (first + cursor / width).min(rows.len() - 1);
                    column = cursor % width;
                }
            }
            (self.rows, self.row, self.column) = (rows, row, column);
        }
        (self.width, self.height) = (width, height);
        // The rows below the cursor go first, then those at the top scroll away.
        self.top = self.rows.len().saturating_sub(height).min(self.row);
        self.top = self.top.max((self.row + 1).saturating_sub(height));
    }

    fn text_from(&self, first: usize, join: bool) -> String {
        let mut text = String::new();
        for row in &self.rows[first..] {
            text += &row.cells.concat();
            if !(join && row.wraps) {
                text.truncate(text.trim_end_matches(' ').len());
                text.push('\n');
            }
        }
        text
    }

    /// All there is, with the scrollback, and rows that the terminal wrapped as one.
    pub fn all(&self) -> String {
        self.text_from(0, true)
    }

    /// The same with the rows as they are.
    pub fn rows(&self) -> String {
        self.text_from(0, false)
    }

    /// Only what is on the screen.
    pub fn screen(&self) -> String {
        self.text_from(self.top, true)
    }
}

struct Shared {
    grid: Mutex<Grid>,
    changed: Condvar,
}

pub struct Term {
    shared: Arc<Shared>,
    pty: File,
    child: Child,
}

fn set_size(pty: &impl AsRawFd, width: u16, height: u16) {
    let size = libc::winsize { ws_row: height, ws_col: width, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: the descriptor is open, and `size` is what this call reads.
    assert_eq!(unsafe { libc::ioctl(pty.as_raw_fd(), libc::TIOCSWINSZ, &size) }, 0);
}

fn open_pty() -> (File, OwnedFd) {
    let (mut pty, mut tty) = (0, 0);
    // SAFETY: both are written before they are used, and nothing else has them.
    unsafe {
        assert_eq!(libc::openpty(&mut pty, &mut tty, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
        libc::fcntl(pty, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(tty, libc::F_SETFD, libc::FD_CLOEXEC);
        (File::from_raw_fd(pty), OwnedFd::from_raw_fd(tty))
    }
}

impl Term {
    pub fn spawn(mut command: Command, width: u16, height: u16) -> Self {
        let (pty, tty) = open_pty();
        set_size(&pty, width, height);
        let end = || Stdio::from(tty.try_clone().unwrap());
        command.stdin(end()).stdout(end()).stderr(end());
        // SAFETY: only calls that are allowed between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        drop(command);
        drop(tty);
        let shared = Arc::new(Shared { grid: Mutex::new(Grid::new(width.into(), height.into())), changed: Condvar::new() });
        let (reads, into) = (pty.try_clone().unwrap(), Arc::clone(&shared));
        std::thread::spawn(move || read_all(reads, &into));
        Self { shared, pty, child }
    }

    pub fn grid(&self) -> MutexGuard<'_, Grid> {
        self.shared.grid.lock().unwrap()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn resize(&self, width: u16, height: u16) {
        // Together, so that nothing drawn for the new size goes into the old one.
        let mut grid = self.grid();
        grid.resize(width.into(), height.into());
        set_size(&self.pty, width, height);
    }

    /// Type `keys`, in the bytes that a terminal sends.
    pub fn keys(&self, keys: &str) {
        (&self.pty).write_all(keys.as_bytes()).unwrap();
    }

    pub fn paste(&self, text: &str) {
        self.keys(&format!("\x1b[200~{text}\x1b[201~"));
    }

    /// Wait until `is` holds of what is shown, and fail with all of it otherwise.
    #[track_caller]
    pub fn until(&self, what: &str, is: impl Fn(&Grid) -> bool) {
        let end = Instant::now() + PATIENCE;
        let mut grid = self.grid();
        while !is(&grid) {
            let left = end.saturating_duration_since(Instant::now());
            // Nothing more comes once odla has ended.
            assert!(!left.is_zero() && !grid.ended, "{what}{}\n--- the terminal has:\n{}", if grid.ended { " (odla has ended)" } else { "" }, grid.all());
            grid = self.shared.changed.wait_timeout(grid, left).unwrap().0;
        }
    }

    /// Wait until as many lines have each text as is said.
    #[track_caller]
    pub fn shows(&self, counts: &[(&str, usize)]) {
        let of = |grid: &Grid| {
            let all = grid.all();
            counts.iter().map(|(text, _)| all.lines().filter(|line| line.contains(text)).count()).collect::<Vec<_>>()
        };
        self.until(&format!("lines that have each text: want {counts:?}"), |grid| {
            of(grid).iter().zip(counts).all(|(found, (_, want))| found == want)
        });
    }

    /// Wait for the process to end, having said `text`.
    #[track_caller]
    pub fn shows_at_the_end(&mut self, text: &str) {
        self.ends();
        let all = self.grid().all();
        assert!(all.contains(text), "{text}\n--- the terminal has:\n{all}");
    }

    /// Wait until it reads single keys. Before that, the terminal itself changes them.
    #[track_caller]
    pub fn listens(&self) {
        eventually("odla reads keys", || {
            let mut modes = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: the descriptor is open, and `modes` is written when this gives 0.
            unsafe { libc::tcgetattr(self.pty.as_raw_fd(), modes.as_mut_ptr()) == 0 && modes.assume_init().c_lflag & libc::ICANON == 0 }
        });
    }

    /// Wait until so many lines are as `is` says.
    #[track_caller]
    pub fn lines(&self, what: &str, want: usize, is: impl Fn(&str) -> bool) {
        self.until(&format!("{want} lines: {what}"), |grid| grid.all().lines().filter(|line| is(line)).count() == want);
    }

    /// The command line of the process, which changes when it goes on as another.
    pub fn arguments(&self) -> String {
        let output = Command::new("ps").args(["-ww", "-o", "command=", "-p", &self.pid().to_string()]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Wait for the process to end.
    #[track_caller]
    pub fn ends(&mut self) -> std::process::ExitStatus {
        self.until("odla ends", |grid| grid.ended);
        self.child.wait().unwrap()
    }
}

fn read_all(mut pty: File, shared: &Shared) {
    let mut buffer = [0; 65536];
    loop {
        // Linux gives an error once nobody has the other end open.
        let read = pty.read(&mut buffer).unwrap_or(0);
        // The test has failed if not, and has said why.
        let Ok(mut grid) = shared.grid.lock() else { return };
        if read == 0 {
            grid.ended = true;
        } else {
            let asks = buffer[..read].windows(4).any(|part| part == b"\x1b[6n");
            grid.write(&buffer[..read]);
            if asks {
                let place = format!("\x1b[{};{}R", grid.row - grid.top + 1, grid.column + 1);
                let _ = pty.write_all(place.as_bytes());
            }
        }
        drop(grid);
        shared.changed.notify_all();
        if read == 0 {
            return;
        }
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        // It leads a session of its own, so this takes what it started too.
        // SAFETY: the child was not waited for, or its number is no longer in use by us.
        if self.child.try_wait().ok().flatten().is_none() {
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
}

mod tests {
    use super::Grid;

    fn grid(width: usize, height: usize, text: &str) -> Grid {
        let mut grid = Grid::new(width, height);
        grid.write(text.as_bytes());
        grid
    }

    #[test]
    fn rows_wrap_and_wrap_again() {
        let mut grid = grid(4, 3, "abcdef\r\nx");
        assert_eq!((grid.rows().as_str(), grid.all().as_str()), ("abcd\nef\nx\n", "abcdef\nx\n"));
        grid.resize(3, 3);
        assert_eq!(grid.rows(), "abc\ndef\nx\n");
        grid.resize(10, 3);
        assert_eq!(grid.rows(), "abcdef\nx\n");
    }

    #[test]
    fn a_full_screen_scrolls_and_can_be_cleared() {
        let mut grid = grid(9, 2, "one\r\ntwo\r\nthree");
        assert_eq!((grid.screen().as_str(), grid.all().as_str()), ("two\nthree\n", "one\ntwo\nthree\n"));
        grid.write(b"\x1b[2J\x1b[H\x1b[3Jnew");
        assert_eq!(grid.all().trim_end(), "new");
    }

    #[test]
    fn a_character_in_two_parts_is_one() {
        let mut grid = grid(9, 2, "");
        grid.write(&"é".as_bytes()[..1]);
        grid.write(&"é".as_bytes()[1..]);
        assert_eq!(grid.all(), "é\n");
    }
}
