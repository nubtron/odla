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
pub(crate) fn undeleted(path: PathBuf) -> PathBuf {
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
/// on Unix; volume serial and file index from the handle on Windows.
pub fn identity_of(file: &File) -> Option<u128> {
    #[cfg(windows)]
    {
        return by_handle(file);
    }
    #[cfg(not(windows))]
    {
        identity(file.metadata().ok()?)
    }
}

/// [`identity_of`] for a path.
pub fn identity_at(path: &Path) -> Option<u128> {
    #[cfg(windows)]
    {
        return File::open(path).ok().and_then(|file| by_handle(&file));
    }
    #[cfg(not(windows))]
    {
        identity(path.metadata().ok()?)
    }
}

#[cfg(windows)]
fn by_handle(file: &File) -> Option<u128> {
    use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut information: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is open, and `information` is valid for the call.
    let shown = unsafe { GetFileInformationByHandle(file.as_handle().as_raw_handle(), &mut information) };
    if shown == 0 {
        return None;
    }
    Some(((information.dwVolumeSerialNumber as u128) << 64) | ((information.nFileIndexHigh as u128) << 32) | information.nFileIndexLow as u128)
}

#[cfg(not(windows))]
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

/// The parent of the process with this pid, where the OS says.
pub fn parent_pid(pid: u32) -> Option<u32> {
    #[cfg(unix)]
    {
        parent_pid_unix(pid)
    }
    #[cfg(windows)]
    {
        return parent_pid_windows(pid);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        return None;
    }
}

#[cfg(unix)]
fn parent_pid_unix(pid: u32) -> Option<u32> {
    if pid == std::process::id() {
        return Some(std::os::unix::process::parent_id());
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(windows)]
fn parent_pid_windows(pid: u32) -> Option<u32> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
    };
    // SAFETY: asking for a process snapshot, closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: `entry` is valid and sized for the call, and `snapshot` is closed below.
    let mut shown = unsafe { Process32FirstW(snapshot, &mut entry) };
    let mut found = None;
    while shown != 0 && found.is_none() {
        if entry.th32ProcessID == pid {
            found = Some(entry.th32ParentProcessID);
        }
        // SAFETY: `entry` is valid and sized for the call.
        shown = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    // SAFETY: `snapshot` came from CreateToolhelp32Snapshot just above.
    unsafe { CloseHandle(snapshot) };
    found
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
    #[cfg(windows)]
    {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION}};
        // SAFETY: a pid and read-only access; the handle is closed below.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        // SAFETY: `handle` came from `OpenProcess` just above and `code` is valid.
        let shown = unsafe { GetExitCodeProcess(handle, &mut code) };
        // SAFETY: `handle` came from `OpenProcess` just above.
        unsafe { CloseHandle(handle) };
        shown != 0 && code == 259 // STILL_ACTIVE
    }
    #[cfg(not(any(unix, windows)))]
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
/// socket where there are such, a named pipe on Windows. The pipe name
/// is a hash of the path the Unix socket would have had, so both ends
/// of a conversation agree on it from the path alone.
pub mod ipc {
    use std::fmt;
    use std::io;
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    #[cfg(windows)]
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    pub struct Listener {
        kind: ListenerKind,
        #[cfg(windows)]
        name: String,
    }

    enum ListenerKind {
        #[cfg(unix)]
        Unix(tokio::net::UnixListener),
        #[cfg(windows)]
        Pipe(tokio::sync::Mutex<Option<tokio::net::windows::named_pipe::NamedPipeServer>>),
        #[cfg(not(any(unix, windows)))]
        None,
    }

    pub struct Stream {
        kind: StreamKind,
    }

    enum StreamKind {
        #[cfg(unix)]
        Unix(tokio::net::UnixStream),
        #[cfg(windows)]
        Server(tokio::net::windows::named_pipe::NamedPipeServer),
        #[cfg(windows)]
        Client(tokio::net::windows::named_pipe::NamedPipeClient),
        #[cfg(not(any(unix, windows)))]
        None,
    }

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "local sockets are not available on this platform"))
    }

    #[cfg(windows)]
    fn pipe_name(path: &Path) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(path.to_string_lossy().as_bytes());
        let hex: String = digest[..16].iter().map(|byte| format!("{byte:02x}")).collect();
        format!(r"\\.\pipe\odla-{hex}")
    }

    impl Listener {
        pub fn bind(path: &Path) -> io::Result<Self> {
            #[cfg(unix)]
            {
                Ok(Self { kind: ListenerKind::Unix(tokio::net::UnixListener::bind(path)?) })
            }
            #[cfg(windows)]
            {
                use tokio::net::windows::named_pipe::ServerOptions;
                let name = pipe_name(path);
                let server = ServerOptions::new().create(&name)?;
                // Peers are found by listing the socket files a listener
                // left in the run directory; a named pipe is not one, so
                // leave the file it would have had as the marker instead.
                let _ = std::fs::File::create(path);
                Ok(Self { kind: ListenerKind::Pipe(tokio::sync::Mutex::new(Some(server))), name })
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = path;
                unsupported()
            }
        }

        pub async fn accept(&self) -> io::Result<(Stream, ())> {
            #[cfg(unix)]
            {
                match &self.kind {
                    ListenerKind::Unix(listener) => Ok((Stream { kind: StreamKind::Unix(listener.accept().await?.0) }, ())),
                    #[allow(unreachable_patterns)]
                    _ => unsupported(),
                }
            }
            #[cfg(windows)]
            {
                use tokio::net::windows::named_pipe::ServerOptions;
                let ListenerKind::Pipe(pending) = &self.kind else { return unsupported() };
                // One instance at a time: take it, connect it, and only
                // create the next one when the next accept asks, once this
                // one is safely handed off. (Creating it early can both
                // hand a client to an instance nobody is connecting and,
                // past the instance limit, lose the connected stream.)
                let mut server = {
                    let mut pending = pending.lock().await;
                    if pending.is_none() {
                        *pending = Some(ServerOptions::new().create(&self.name)?);
                    }
                    pending.take().expect("just filled")
                };
                server.connect().await?;
                Ok((Stream { kind: StreamKind::Server(server) }, ()))
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = self.kind;
                unsupported()
            }
        }

        #[cfg(unix)]
        pub fn from_std(socket: std::os::unix::net::UnixListener) -> io::Result<Self> {
            Ok(Self { kind: ListenerKind::Unix(tokio::net::UnixListener::from_std(socket)?) })
        }
    }

    #[cfg(unix)]
    impl std::os::fd::AsFd for Listener {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            match &self.kind {
                ListenerKind::Unix(listener) => listener.as_fd(),
                #[allow(unreachable_patterns)]
                _ => panic!("a Listener from nowhere"),
            }
        }
    }

    impl Stream {
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            #[cfg(unix)]
            {
                Ok(Self { kind: StreamKind::Unix(tokio::net::UnixStream::connect(path).await?) })
            }
            #[cfg(windows)]
            {
                use tokio::net::windows::named_pipe::ClientOptions;
                // No kernel backlog queue as with sockets: the listener may
                // be between instances, so retry briefly before failing.
                let name = pipe_name(path.as_ref());
                let mut last = None;
                for _ in 0..50 {
                    match ClientOptions::new().open(&name) {
                        Ok(client) => return Ok(Self { kind: StreamKind::Client(client) }),
                        Err(error) => last = Some(error),
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(last.expect("a failed open sets it"))
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = path;
                unsupported()
            }
        }

        pub fn pair() -> io::Result<(Self, Self)> {
            #[cfg(unix)]
            {
                let (client, server) = tokio::net::UnixStream::pair()?;
                Ok((Self { kind: StreamKind::Unix(client) }, Self { kind: StreamKind::Unix(server) }))
            }
            #[cfg(not(unix))]
            {
                unsupported()
            }
        }

        #[cfg(unix)]
        pub fn from_std(socket: std::os::unix::net::UnixStream) -> io::Result<Self> {
            Ok(Self { kind: StreamKind::Unix(tokio::net::UnixStream::from_std(socket)?) })
        }
    }

    impl fmt::Debug for Listener {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Listener")
        }
    }

    impl fmt::Debug for Stream {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Stream")
        }
    }

    impl AsyncRead for Stream {
        fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            match &mut self.get_mut().kind {
                #[cfg(unix)]
                StreamKind::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
                #[cfg(windows)]
                StreamKind::Server(server) => Pin::new(server).poll_read(cx, buf),
                #[cfg(windows)]
                StreamKind::Client(client) => Pin::new(client).poll_read(cx, buf),
                #[cfg(not(any(unix, windows)))]
                StreamKind::None => Poll::Ready(Err(io::ErrorKind::Unsupported.into())),
            }
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            match &mut self.get_mut().kind {
                #[cfg(unix)]
                StreamKind::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
                #[cfg(windows)]
                StreamKind::Server(server) => Pin::new(server).poll_write(cx, buf),
                #[cfg(windows)]
                StreamKind::Client(client) => Pin::new(client).poll_write(cx, buf),
                #[cfg(not(any(unix, windows)))]
                StreamKind::None => Poll::Ready(Err(io::ErrorKind::Unsupported.into())),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match &mut self.get_mut().kind {
                #[cfg(unix)]
                StreamKind::Unix(stream) => Pin::new(stream).poll_flush(cx),
                #[cfg(windows)]
                StreamKind::Server(server) => Pin::new(server).poll_flush(cx),
                #[cfg(windows)]
                StreamKind::Client(client) => Pin::new(client).poll_flush(cx),
                #[cfg(not(any(unix, windows)))]
                StreamKind::None => Poll::Ready(Ok(())),
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match &mut self.get_mut().kind {
                #[cfg(unix)]
                StreamKind::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
                #[cfg(windows)]
                StreamKind::Server(server) => Pin::new(server).poll_shutdown(cx),
                #[cfg(windows)]
                StreamKind::Client(client) => Pin::new(client).poll_shutdown(cx),
                #[cfg(not(any(unix, windows)))]
                StreamKind::None => Poll::Ready(Ok(())),
            }
        }
    }
}
