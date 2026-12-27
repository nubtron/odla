//! Waits in the place of an idle odle, with 1 MB instead of 4: it has the process, the
//! terminal and the open files of that odle, and becomes one again at the first key, or
//! when another odle wants more than to know who is there.
//!
//! `odle-ghost <socket> <question> <answer> <program> <argument>...`
//!
//! It knows nothing of odle: `question` is the line that it can answer itself, and
//! `program` is what to become. It takes nothing that is for that one: a key stays in
//! the terminal, and a request in its connection, passed on as `--caller`.

use std::io::{Error, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Command, exit};
use std::time::Duration;

/// How long a connection may take to say something.
const PATIENCE: Duration = Duration::from_secs(1);

fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let mut text = || arguments.next().and_then(|text| text.into_string().ok()).unwrap_or_default();
    let (socket, question, answer) = (text(), text(), text());
    let Some(program) = arguments.next() else {
        eprintln!("odle starts this in its place when it sleeps.");
        exit(2);
    };
    // SAFETY: odle opened it for this, and nothing else here has it.
    let socket = socket.parse().ok().map(|socket| UnixListener::from(unsafe { OwnedFd::from_raw_fd(socket) }));
    // Keys must neither show nor wait for Enter. Then odle starts in the terminal as it was.
    let before = raw();
    let caller = wait(socket.as_ref(), &question, &answer);
    if let Some(before) = &before {
        // SAFETY: `before` came from `tcgetattr`.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, before) };
    }
    let mut command = Command::new(program);
    command.args(arguments);
    if let Some(caller) = &caller {
        // SAFETY: it is open. The other files are passed on already.
        unsafe { libc::fcntl(caller.as_raw_fd(), libc::F_SETFD, 0) };
        command.arg(format!("--caller={}", caller.as_raw_fd()));
    }
    let error = command.exec();
    eprintln!("\r\nodle could not wake up: {error}");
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

/// Returns at a key, or with who wants something.
fn wait(socket: Option<&UnixListener>, question: &str, answer: &str) -> Option<UnixStream> {
    let on = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // One below 0 is left out.
    let mut files = [on(0), on(socket.map_or(-1, AsRawFd::as_raw_fd))];
    loop {
        // SAFETY: the array is as long as it says.
        if unsafe { libc::poll(files.as_mut_ptr(), 2, -1) } < 0 {
            if Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if files[0].revents & libc::POLLIN != 0 {
            return None;
        }
        if files[0].revents != 0 {
            // The terminal is gone.
            exit(0);
        }
        let Some(Ok((mut caller, _))) = socket.map(UnixListener::accept) else { continue };
        // On macOS it is as the socket, which odle does not wait on.
        let _ = caller.set_nonblocking(false);
        let _ = caller.set_read_timeout(Some(PATIENCE));
        let _ = caller.set_write_timeout(Some(PATIENCE));
        match peek(&caller, question.len() + 1) {
            None => {}
            Some(said) if said == question.as_bytes() => drop(caller.write_all(answer.as_bytes())),
            Some(_) => return Some(caller),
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
