//! Waits in the place of an idle odla, with 1 MB instead of 4: it has the process, the
//! terminal and the open files of that odla, and becomes one again at the first key, or
//! when another odla wants more than to know who is there.
//!
//! `odla-ghost <socket> <question> <answer> <program> <argument>...`
//!
//! It knows nothing of the agent: `question` is the line that it can answer itself, and
//! `program` is what to become. It takes nothing that is for that one: a key stays in
//! the terminal, and a request in its connection, passed on as `--caller`.

use std::io::{Error, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Command, exit};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// How long a connection may take to say something.
const PATIENCE: Duration = Duration::from_secs(1);

/// How long the size must stay the same before odla is woken to wrap again for it,
/// as in odla itself. A drag of the pane sends a signal for every step.
const SETTLE: Duration = Duration::from_millis(100);

/// The write end of the pipe that a change of size is reported on. A signal
/// handler may do no more than write to it.
static WINCH: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_winch(_: libc::c_int) {
    let fd = WINCH.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: one byte to the pipe it was made for.
        let _ = unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
    }
}

pub fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let mut text = || arguments.next().and_then(|text| text.into_string().ok()).unwrap_or_default();
    let (socket, question, answer) = (text(), text(), text());
    let Some(program) = arguments.next() else {
        eprintln!("odla starts this in its place when it sleeps.");
        exit(2);
    };
    // SAFETY: odla opened it for this, and nothing else here has it.
    let socket = socket.parse().ok().map(|socket| UnixListener::from(unsafe { OwnedFd::from_raw_fd(socket) }));
    // Keys must neither show nor wait for Enter. Then odla starts in the terminal as it was.
    let before = raw();
    let (caller, resized) = match wait(socket.as_ref(), &question, &answer) {
        Wake::Caller(caller) => (Some(caller), false),
        Wake::Resize => (None, true),
        Wake::Key => (None, false),
    };
    if let Some(before) = &before {
        // SAFETY: `before` came from `tcgetattr`.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, before) };
    }
    let mut command = Command::new(program);
    command.args(arguments);
    if resized {
        command.arg("--resized");
    }
    if let Some(caller) = &caller {
        // SAFETY: it is open. The other files are passed on already.
        unsafe { libc::fcntl(caller.as_raw_fd(), libc::F_SETFD, 0) };
        command.arg(format!("--caller={}", caller.as_raw_fd()));
    }
    let error = command.exec();
    eprintln!("\r\nodla could not wake up: {error}");
    exit(1);
}

fn raw() -> Option<libc::termios> {
    // SAFETY: `termios` is plain data, which `tcgetattr` fills in.
    unsafe {
        let mut before = std::mem::zeroed::<libc::termios>();
        if libc::tcgetattr(0, &mut before) != 0 {
            return None;
        }
        let mut raw = before;
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
        Some(before)
    }
}

/// Why odla is woken.
enum Wake {
    /// A key.
    Key,
    /// Who wants something, in its connection.
    Caller(UnixStream),
    /// The size of the terminal changed and then stayed, so odla wraps again for it
    /// and sleeps again.
    Resize,
}

/// Returns at a key, with who wants something, or when a new size has settled.
fn wait(socket: Option<&UnixListener>, question: &str, answer: &str) -> Wake {
    // A pipe for a change of size, which the signal handler writes to.
    let mut pipe = [-1, -1];
    // SAFETY: pipe fills both ends.
    unsafe { libc::pipe(pipe.as_mut_ptr()) };
    for fd in pipe {
        // SAFETY: the ends are open, or -1, which fcntl refuses. Neither is to wait
        // or to be odla's, and the read end is drained without waiting.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        }
    }
    WINCH.store(pipe[1], Ordering::Relaxed);
    // SAFETY: on_winch does no more than write to the pipe.
    unsafe { libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t) };
    let on = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // One below 0 is left out.
    let mut files = [on(0), on(socket.map_or(-1, AsRawFd::as_raw_fd)), on(pipe[0])];
    let mut settled: Option<Instant> = None;
    loop {
        let timeout = settled.map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_millis() as i32);
        // SAFETY: the array is as long as it says.
        let ready = unsafe { libc::poll(files.as_mut_ptr(), 3, timeout) };
        if ready < 0 {
            if Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return Wake::Key;
        }
        if files[0].revents & libc::POLLIN != 0 {
            return Wake::Key;
        }
        if files[0].revents != 0 {
            // The terminal is gone.
            exit(0);
        }
        if ready == 0 {
            // The size has stayed since the last change.
            return Wake::Resize;
        }
        if files[2].revents & libc::POLLIN != 0 {
            let mut byte = [0u8; 64];
            // SAFETY: pipe[0] is open and not blocking; 0 or less is no more.
            while unsafe { libc::read(pipe[0], byte.as_mut_ptr().cast(), byte.len()) } > 0 {}
            settled = Some(Instant::now() + SETTLE);
            continue;
        }
        let Some(Ok((mut caller, _))) = socket.map(UnixListener::accept) else { continue };
        // On macOS it is as the socket, which odla does not wait on.
        let _ = caller.set_nonblocking(false);
        let _ = caller.set_read_timeout(Some(PATIENCE));
        let _ = caller.set_write_timeout(Some(PATIENCE));
        match peek(&caller, question.len() + 1) {
            None => {}
            Some(said) if said == question.as_bytes() => drop(caller.write_all(answer.as_bytes())),
            Some(_) => return Wake::Caller(caller),
        }
    }
}

/// Up to `most` bytes of what `caller` said, which stay there. `None` if it said nothing.
fn peek(caller: &UnixStream, most: usize) -> Option<Vec<u8>> {
    let mut said = vec![0; most];
    // SAFETY: the buffer is as long as it says.
    let length = unsafe { libc::recv(caller.as_raw_fd(), said.as_mut_ptr().cast(), most, libc::MSG_PEEK) };
    said.truncate(usize::try_from(length).ok().filter(|length| *length > 0)?);
    Some(said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn pair(wait: Duration) -> (UnixStream, UnixStream) {
        let (said, heard) = UnixStream::pair().unwrap();
        heard.set_read_timeout(Some(wait)).unwrap();
        (said, heard)
    }

    #[test]
    fn peek_sees_what_was_said_without_taking_it() {
        let (mut said, mut heard) = pair(Duration::from_secs(2));
        said.write_all(b"who is there?").unwrap();
        assert_eq!(peek(&heard, 14).unwrap(), b"who is there?");
        // It stays for whoever is woken by it, as `wait` passes its connection on.
        let mut taken = vec![0; 13];
        heard.read_exact(&mut taken).unwrap();
        assert_eq!(taken, b"who is there?");
    }

    #[test]
    fn peek_stops_at_what_fits() {
        let (mut said, mut heard) = pair(Duration::from_secs(2));
        said.write_all(b"0123456789").unwrap();
        assert_eq!(peek(&heard, 4).unwrap(), b"0123");
        let mut taken = vec![0; 10];
        heard.read_exact(&mut taken).unwrap();
        assert_eq!(taken, b"0123456789");
    }

    #[test]
    fn peek_is_none_when_nothing_was_said() {
        let (_said, heard) = pair(Duration::from_millis(20));
        assert_eq!(peek(&heard, 8), None);
    }

    #[test]
    fn peek_is_none_when_the_caller_has_gone() {
        let (said, heard) = pair(Duration::from_secs(2));
        drop(said);
        assert_eq!(peek(&heard, 8), None);
    }
}
