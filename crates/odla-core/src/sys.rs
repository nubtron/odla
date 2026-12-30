//! What differs between the operating systems, in one place.
//!
//! Everything else is written against these names only, so a port adds a
//! `cfg` arm here instead of spreading them through the agent. What is not
//! here yet, and still Unix-only in place: process groups and the pipe in
//! the bash tool, the sockets of `extension::agents` and the MCP broker,
//! tmux panes, and sleep/reload across a process replacement.

use std::fs::{File, Metadata, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

pub mod process;

/// The running binary's path, as it can be started again by that path.
pub fn executable() -> io::Result<PathBuf> {
    std::env::current_exe().map(undeleted)
}

#[cfg(unix)]
pub(crate) fn undeleted(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let bytes = path.as_os_str().as_bytes();
    let Some(stripped) = bytes.strip_suffix(b" (deleted)") else {
        return path;
    };
    PathBuf::from(std::ffi::OsString::from_vec(stripped.to_vec()))
}

#[cfg(not(unix))]
fn undeleted(path: PathBuf) -> PathBuf {
    path
}

/// The user's home directory: `$HOME`, or `%USERPROFILE%` on Windows.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("USERPROFILE").filter(|dir| !dir.is_empty()) {
        return Some(dir.into());
    }
    std::env::var_os("HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// A directory only its owner can enter; on Windows the profile's own
/// access rules are what there is.
pub fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)
}

/// A file only its owner can read, created when `options` is opened; scopes
/// to nothing on Windows, as with [`private_dir`].
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600)
    }
    #[cfg(not(unix))]
    options
}

/// Which file this is, so two names for it compare equal. Device and inode
/// on Unix. On Windows, for now, creation time and length (a copy can share
/// both); the file index from the handle replaces it.
pub fn identity_of(file: &File) -> Option<u128> {
    identity(file.metadata().ok()?)
}

/// [`identity_of`] for a path.
pub fn identity_at(path: &Path) -> Option<u128> {
    identity(path.metadata().ok()?)
}

fn identity(data: Metadata) -> Option<u128> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(((data.dev() as u128) << 64) | data.ino() as u128)
    }
    #[cfg(not(unix))]
    {
        let created = data.created().or_else(|_| data.modified()).ok()?;
        let ticks = created.duration_since(std::time::UNIX_EPOCH).ok()?;
        let when = (ticks.as_secs() as u128) << 64 | ticks.subsec_nanos() as u128;
        Some(when ^ data.len() as u128)
    }
}

/// Whether `data` is this user's, or root's: what an approval may run from.
pub fn owned_by_current_user(data: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        data.uid() == 0 || data.uid() == rustix::process::getuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = data;
        true
    }
}

/// Whether others can write to `data`, unless a sticky directory is what
/// keeps its entries theirs alone.
pub fn others_can_write(data: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        data.mode() & 0o022 != 0 && !(data.is_dir() && data.mode() & 0o1000 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = data;
        false
    }
}

/// Whether a process with this pid is there. On Windows this still says no;
/// `sysinfo` is what answers it there.
pub fn is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, test_kill_process};
        let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            return false;
        };
        !matches!(test_kill_process(pid), Err(rustix::io::Errno::SRCH))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// The POSIX shell a configured command runs under: `sh`, or Git Bash on
/// Windows, where the commands in `init.lua` are written for it either way.
pub fn sh() -> PathBuf {
    #[cfg(windows)]
    return git_bash("sh.exe");
    #[cfg(not(any(unix, windows)))]
    return PathBuf::from("sh");
    #[allow(unreachable_code)]
    PathBuf::from("sh")
}

/// The `bash` the bash tool runs commands with; Git Bash on Windows.
pub fn bash() -> PathBuf {
    #[cfg(windows)]
    return git_bash("bash.exe");
    PathBuf::from("bash")
}

/// Git for Windows installs its shell where its installer put it; the
/// `PATH` name is the fallback, which is where a portable Git put it.
#[cfg(windows)]
fn git_bash(name: &str) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(dir) = std::env::var_os(var) {
            candidates.push(PathBuf::from(dir).join("Git\\bin\\").join(name));
        }
    }
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(dir).join("Programs\\Git\\bin\\").join(name));
    }
    candidates
        .into_iter()
        .find(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("bash"))
}

/// Hangup and termination, as futures that finish when they arrive. A
/// hangup never arrives on Windows, where there is nothing to hang up.
pub struct Signals {
    pub hangup: Pin<Box<dyn Future<Output = ()> + Send>>,
    pub terminate: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Signals {
    pub fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut hangup = signal(SignalKind::hangup())?;
            let mut terminate = signal(SignalKind::terminate())?;
            Ok(Self {
                hangup: Box::pin(async move {
                    hangup.recv().await;
                }),
                terminate: Box::pin(async move {
                    terminate.recv().await;
                }),
            })
        }
        #[cfg(not(unix))]
        Ok(Self {
            hangup: Box::pin(std::future::pending()),
            terminate: Box::pin(async {
                tokio::signal::ctrl_c().await;
            }),
        })
    }
}
/// A local socket, as the agents and the MCP broker talk over: a Unix
/// socket where there are such, and (for now) nothing on Windows, where
/// both already fall back to working without one being there. Named pipes
/// (`interprocess`) replace the Windows stub.
pub mod ipc {
    #[cfg(not(unix))]
    use std::io;
    #[cfg(not(unix))]
    use std::path::Path;
    #[cfg(not(unix))]
    use std::pin::Pin;
    #[cfg(not(unix))]
    use std::task::Poll;
    #[cfg(not(unix))]
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    #[cfg(unix)]
    pub type Listener = tokio::net::UnixListener;
    #[cfg(unix)]
    pub type Stream = tokio::net::UnixStream;
    #[cfg(not(unix))]
    pub struct Listener;
    #[cfg(not(unix))]
    pub struct Stream;
    #[cfg(not(unix))]
    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "local sockets are not available on Windows yet"))
    }
    #[cfg(not(unix))]
    impl Listener {
        pub fn bind(_path: &Path) -> io::Result<Self> { unsupported() }
        pub async fn accept(&self) -> io::Result<(Stream, ())> { unsupported() }
    }
    #[cfg(not(unix))]
    impl Stream {
        pub async fn connect(_path: impl AsRef<Path>) -> io::Result<Self> { unsupported() }
    }
    #[cfg(not(unix))]
    impl std::fmt::Debug for Stream {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Stream(unsupported on Windows)")
        }
    }

    #[cfg(not(unix))]
    impl AsyncRead for Stream {
        fn poll_read(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>, _buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
        }
    }
    #[cfg(not(unix))]
    impl AsyncWrite for Stream {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>, _buf: &[u8]) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> { Poll::Ready(Ok(())) }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> { Poll::Ready(Ok(())) }
    }
}
