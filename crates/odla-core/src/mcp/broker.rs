//! A broker for local MCP servers: one process per odla build, config and
//! working directory, shared by every odla that wants the same servers.
//!
//! A server program can take more memory than odla itself, and many odlas are
//! open at once, so each odla spawning its own copy multiplies that. The broker
//! is the same binary (`__mcp-broker`), keyed by a hash of the executable
//! itself: odlas of different builds never share one, so there is no protocol
//! to negotiate. It runs until its clients go away, then stops the servers and
//! exits, as an odla closing them would. Any failure to reach or start it
//! falls back to connecting directly, as before.

use std::fs::DirBuilder;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use rmcp::model::{CallToolResult, JsonObject, Tool};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};

use super::Servers;
use crate::paths;

/// Largest message either way. Tool results can be pictures or files, but a
/// broker holding unbounded ones would defeat its purpose.
const LIMIT: u32 = 64 * 1024 * 1024;
/// How long a broker with no clients may linger, so a client that only
/// peeked does not leave one behind.
const UNHELD: Duration = Duration::from_secs(10);
/// How long after the last client goes away before the broker stops the
/// servers and exits. Its clients are gone, but one may be restarting.
const GRACE: Duration = Duration::from_millis(250);

/// What a client says about itself with every request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    /// Hash of the client's executable: the broker must be of the same build.
    pub exe: String,
    /// Hash of its `mcp.json`.
    pub config: String,
    /// Where its servers run.
    pub cwd: PathBuf,
    /// Its global idle time for servers, in seconds.
    pub idle_secs: Option<u64>,
    /// The servers it may use: the ones it was loaded with.
    pub allowed: Vec<String>,
}

/// One request to the broker.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Op {
    Ping,
    /// Held open until the client goes away: the broker stops without clients.
    Lease,
    List { server: String },
    Call { server: String, tool: String, arguments: JsonObject },
    Hold { server: String, seconds: u64 },
    StopIfIdle { server: String },
}

/// What the broker answers. `Error` is the server's own failure, which a
/// direct connection would have reported too; `Refused` is the broker
/// declining (key mismatch, server not allowed), where the client falls back.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "ok", rename_all = "snake_case")]
pub(crate) enum Reply {
    Pong { exe: String },
    Listed { tools: Vec<Tool>, instructions: Option<String> },
    Called { result: CallToolResult },
    Held,
    Stopped { stopped: bool },
    Error { message: String },
    Refused { message: String },
}

/// How to reach one broker. The socket name carries only hashes: paths with
/// spaces or a long home stay out of it, and Unix sockets are short.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    exe: String,
    config: String,
    cwd: PathBuf,
}

impl Key {
    fn socket(&self) -> PathBuf {
        // One short hash of the whole key: a Unix socket path is limited
        // (~104 bytes on macOS), and a home directory can be long. The
        // broker still checks the full hashes in every hello.
        let key = format!("{}:{}:{}", self.exe, self.config, self.cwd.display());
        broker_dir().join(format!("m-{}.sock", &hash(key.as_bytes())[..24]))
    }
}

/// Where broker sockets live: the temp directory, which stays short even
/// when the odla home does not, in a folder only this user can enter.
fn broker_dir() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("odla-broker-{uid}"))
}

fn create_dir(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    Ok(())
}

/// A client's lease on a broker, held while it uses the broker.
#[derive(Debug)]
pub(crate) struct Lease {
    /// Held for its life: dropping the stream ends the lease.
    #[allow(dead_code)]
    pub stream: UnixStream,
    pub from: FromServer,
}

/// What the broker process is started with.
pub struct Args {
    pub socket: PathBuf,
    pub exe: String,
    pub config: String,
    pub cwd: PathBuf,
    pub idle_secs: Option<u64>,
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash_file(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return None,
        }
    }
    Some(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The running binary's path, without the ` (deleted)` a replaced one gets
/// on Linux: it cannot be executed or read by that name.
fn exe_path() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    let text = path.to_string_lossy().into_owned();
    Some(text.strip_suffix(" (deleted)").map_or_else(|| path.clone(), |stripped| stripped.into()))
}

static EXE_HASH: OnceLock<Option<String>> = OnceLock::new();

/// Hash of this binary, or `None` when this is not the `odla` program (tests
/// run in a harness binary, which has no `__mcp-broker` to spawn) or it
/// cannot be read. Hashing is what keys brokers to a build.
fn exe_hash() -> Option<String> {
    EXE_HASH
        .get_or_init(|| {
            let path = exe_path()?;
            let named = std::env::var_os("ODLA_MCP_BROKER_EXE").is_some()
                || path.file_name().is_some_and(|name| name == "odla");
            named.then(|| hash_file(&path).or_else(|| hash_file(Path::new("/proc/self/exe"))))?
        })
        .clone()
}

/// Hash of `mcp.json` as it is now: a changed file reaches a new broker.
fn config_hash() -> String {
    hash_file(&paths::mcp()).unwrap_or_else(|| hash(b""))
}

/// Whether direct connections are wanted anyway.
fn disabled() -> bool {
    std::env::var_os("ODLA_NO_MCP_BROKER").is_some_and(|value| !value.is_empty() && value != "0")
}

// The broker, in the process that serves. --------------------------------

struct Shared {
    servers: Servers,
    clients: AtomicUsize,
    active: AtomicUsize,
    /// A client has held a lease: only then may the short grace apply. A
    /// broker only ever pinged is still being found by its first client.
    leased: AtomicBool,
    started: Instant,
    last: Mutex<Instant>,
}

impl Shared {
    async fn touched(&self) {
        *self.last.lock().await = Instant::now();
    }
    fn idle(&self) -> bool {
        self.clients.load(Ordering::SeqCst) == 0 && self.active.load(Ordering::SeqCst) == 0
    }
    /// Whether the broker may stop: no clients, nothing in flight, and no
    /// server that must never stop while it runs.
    async fn finished(&self) -> bool {
        if !self.idle() {
            return false;
        }
        if self.leased.load(Ordering::SeqCst) {
            if self.last.lock().await.elapsed() < GRACE {
                return false;
            }
        } else if self.started.elapsed() < UNHELD {
            return false;
        }
        !self.servers.iter().any(|server| server.idle.is_none() && server.running().is_some())
    }
}

/// Serve until the clients go away. Started by an odla that needed a broker
/// and found none; another starting at the same moment finds the socket (or
/// the lock) taken and exits at once.
pub async fn run(args: Args) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    create_dir(&args.socket.parent().map_or_else(paths::run, Path::to_path_buf))?;
    let lock_path = args.socket.with_extension("lock");
    let _lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(&lock_path)?;
    match _lock.try_lock() {
        Ok(()) | Err(std::fs::TryLockError::Error(_)) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
    }
    if connectable(&args.socket).await {
        return Ok(());
    }
    let _ = std::fs::remove_file(&args.socket);
    let listener = UnixListener::bind(&args.socket).with_context(|| format!("listening on {}", args.socket.display()))?;
    let _ = std::fs::set_permissions(&args.socket, std::fs::Permissions::from_mode(0o600));
    let shared = Arc::new(Shared {
        servers: Servers::load_for_broker(&args.cwd, args.idle_secs.map(Duration::from_secs)),
        clients: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
        leased: AtomicBool::new(false),
        started: Instant::now(),
        last: Mutex::new(Instant::now()),
    });
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let shared = Arc::clone(&shared);
                let args = Args { socket: args.socket.clone(), exe: args.exe.clone(), config: args.config.clone(), cwd: args.cwd.clone(), idle_secs: args.idle_secs };
                tokio::spawn(async move { handle(stream, shared, &args).await });
            }
            () = tokio::time::sleep(Duration::from_millis(50)) => {
                if shared.finished().await { break }
            }
        }
    }
    shared.servers.close().await;
    let _ = std::fs::remove_file(&args.socket);
    let _ = std::fs::remove_file(&lock_path);
    Ok(())
}

async fn connectable(socket: &Path) -> bool {
    timeout(Duration::from_millis(250), UnixStream::connect(socket)).await.is_ok_and(|connected| connected.is_ok())
}

async fn handle(mut stream: UnixStream, shared: Arc<Shared>, args: &Args) {
    shared.active.fetch_add(1, Ordering::SeqCst);
    let outcome = serve(&mut stream, &shared, args).await;
    shared.active.fetch_sub(1, Ordering::SeqCst);
    shared.touched().await;
    if let Err(error) = outcome {
        let _ = write_reply(&mut stream, &Reply::Error { message: format!("{error:#}") }).await;
    }
}

async fn serve(stream: &mut UnixStream, shared: &Arc<Shared>, args: &Args) -> anyhow::Result<()> {
    let bytes = read_frame(stream, LIMIT).await?;
    let message: MessageIn = serde_json::from_slice(&bytes)?;
    let MessageIn { hello, op } = message;
    if hello.exe != args.exe || hello.config != args.config {
        return write_reply(stream, &Reply::Refused { message: "a broker of another build or configuration".into() }).await;
    }
    shared.touched().await;
    match op {
        Op::Lease => {
            shared.leased.store(true, Ordering::SeqCst);
            shared.clients.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0_u8; 1024];
            while matches!(stream.read(&mut buffer).await, Ok(read) if read > 0) {}
            shared.clients.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
        Op::Ping => write_reply(stream, &Reply::Pong { exe: args.exe.clone() }).await,
        Op::List { server } => {
            let reply = match server_in(shared, &hello, &server) {
                Ok(server) => match server.connect().await {
                    Ok(connected) => Reply::Listed { tools: (*connected.tools).clone(), instructions: connected.instructions() },
                    Err(error) => Reply::Error { message: format!("{error:#}") },
                },
                Err(reply) => reply,
            };
            write_reply(stream, &reply).await
        }
        Op::Call { server, tool, arguments } => {
            let reply = match server_in(shared, &hello, &server) {
                Ok(server) => match server.connect().await {
                    Ok(connected) => match server.call(&connected, &tool, arguments).await {
                        Ok(result) => Reply::Called { result },
                        Err(error) => Reply::Error { message: format!("{error:#}") },
                    },
                    Err(error) => Reply::Error { message: format!("{error:#}") },
                },
                Err(reply) => reply,
            };
            write_reply(stream, &reply).await
        }
        Op::Hold { server, seconds } => {
            let reply = match server_in(shared, &hello, &server) {
                Ok(server) => { server.hold(seconds).await; Reply::Held }
                Err(reply) => reply,
            };
            write_reply(stream, &reply).await
        }
        Op::StopIfIdle { server } => {
            let reply = match server_in(shared, &hello, &server) {
                Ok(server) => Reply::Stopped { stopped: server.stop_if_idle().await },
                Err(reply) => reply,
            };
            write_reply(stream, &reply).await
        }
    }
}

fn server_in(shared: &Shared, hello: &Hello, name: &str) -> Result<Arc<super::Server>, Reply> {
    if !hello.allowed.iter().any(|allowed| allowed == name) {
        return Err(Reply::Refused { message: format!("`{name}` is not a server this odla may use") });
    }
    shared.servers.get(name).map(Arc::clone).map_err(|error| Reply::Error { message: format!("{error:#}") })
}

// The wire: one length-prefixed JSON message each way. --------------------

#[derive(Serialize, Deserialize)]
struct MessageIn {
    hello: Hello,
    op: Op,
}

#[derive(Serialize, Deserialize)]
struct MessageOut {
    reply: Reply,
}

async fn write_frame(stream: &mut UnixStream, bytes: &[u8]) -> anyhow::Result<()> {
    ensure!(bytes.len() <= LIMIT as usize, "message too large");
    stream.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    stream.write_all(bytes).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_frame(stream: &mut UnixStream, limit: u32) -> anyhow::Result<Vec<u8>> {
    let mut head = [0_u8; 4];
    stream.read_exact(&mut head).await?;
    let len = u32::from_le_bytes(head);
    ensure!(len <= limit, "message too large");
    let mut bytes = vec![0_u8; len as usize];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn write_reply(stream: &mut UnixStream, reply: &Reply) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(&MessageOut { reply: reply.clone() })?;
    write_frame(stream, &bytes).await
}

// The client, in an odla.

/// What a server needs to reach its broker and ask as itself.
#[derive(Clone, Debug)]
pub(crate) struct FromServer {
    pub key: Key,
    pub hello: Hello,
}

/// Whether this server could go through a broker, and what it would ask
/// with. `None` in a broker process itself, when the broker is turned off,
/// or when this binary cannot be hashed.
pub(crate) fn from_server(cwd: &Path, name: &str, idle_after: Option<Duration>, via_broker: bool) -> Option<FromServer> {
    if !via_broker || disabled() {
        return None;
    }
    let exe = exe_hash()?;
    let config = config_hash();
    Some(FromServer {
        key: Key { exe: exe.clone(), config: config.clone(), cwd: cwd.to_path_buf() },
        hello: Hello { exe, config, cwd: cwd.to_path_buf(), idle_secs: idle_after.map(|idle| idle.as_secs()), allowed: vec![name.to_owned()] },
    })
}

/// A broker for `key`, started if none answers. Pinging it is also how a
/// client knows the socket is live rather than left by a dead broker.
async fn ensure(from: &FromServer) -> anyhow::Result<()> {
    if ping(from, Duration::from_millis(500)).await.is_ok() {
        return Ok(());
    }
    create_dir(&broker_dir())?;
    let exe = exe_path().context("this odla's own program")?;
    let socket = from.key.socket();
    let mut command = std::process::Command::new(&exe);
    command
        .arg("__mcp-broker")
        .arg(format!("--socket={}", socket.display()))
        .arg(format!("--exe={}", from.hello.exe))
        .arg(format!("--config={}", from.hello.config))
        .arg(format!("--cwd={}", from.hello.cwd.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(idle) = from.hello.idle_secs {
        command.arg(format!("--idle-secs={idle}"));
    }
    let mut child = command.spawn().with_context(|| format!("starting a broker beside {}", exe.display()))?;
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("a broker beside {} exited at once ({status})", exe.display());
        }
        if ping(from, Duration::from_millis(500)).await.is_ok() {
            return Ok(());
        }
        ensure!(Instant::now() < until, "a broker did not come up within 10 s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn ping(from: &FromServer, within: Duration) -> anyhow::Result<String> {
    match request(from, Op::Ping, within).await? {
        Reply::Pong { exe } => Ok(exe),
        Reply::Refused { message } => bail!("{message}"),
        reply => bail!("a broker answered unexpectedly: {reply:?}"),
    }
}

/// One request, on its own connection. The lease, held open separately, is
/// what tells the broker this odla is still here.
pub(crate) async fn request(from: &FromServer, op: Op, within: Duration) -> anyhow::Result<Reply> {
    let mut stream = timeout(Duration::from_secs(5).min(within), UnixStream::connect(from.key.socket())).await
        .map_err(|_| anyhow::anyhow!("connecting to the MCP broker timed out"))?
        .context("connecting to the MCP broker")?;
    let bytes = serde_json::to_vec(&MessageIn { hello: from.hello.clone(), op })?;
    timeout(within, write_frame(&mut stream, &bytes)).await
        .map_err(|_| anyhow::anyhow!("writing to the MCP broker timed out"))??;
    let bytes = timeout(within, read_frame(&mut stream, LIMIT)).await
        .map_err(|_| anyhow::anyhow!("the MCP broker did not answer in time"))??;
    let out: MessageOut = serde_json::from_slice(&bytes).context("the MCP broker answered something unreadable")?;
    Ok(out.reply)
}

/// A lease connection, held until dropped.
pub(crate) async fn lease(from: &FromServer) -> anyhow::Result<UnixStream> {
    let mut stream = UnixStream::connect(from.key.socket()).await.context("connecting to the MCP broker")?;
    let bytes = serde_json::to_vec(&MessageIn { hello: from.hello.clone(), op: Op::Lease })?;
    write_frame(&mut stream, &bytes).await?;
    Ok(stream)
}

/// Make sure a broker answers for `from`, and return it ready to use.
pub(crate) async fn connect(from: &FromServer) -> anyhow::Result<()> {
    ensure(from).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_is_the_sha256_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("odla");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(hash_file(&path).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(hash_file(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn a_key_names_a_short_socket_in_the_run_directory() {
        let key = Key { exe: "a".repeat(64), config: "b".repeat(64), cwd: PathBuf::from("/some/where") };
        let socket = key.socket();
        assert_eq!(socket.parent(), Some(broker_dir().as_path()));
        let name = socket.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("m-") && name.ends_with(".sock"), "{name}");
        assert!(name.len() < 40, "{name}");
    }

    #[test]
    fn every_reply_serializes() {
        // An internally tagged enum cannot hold a tuple variant: such a
        // reply must reach the client, not close its connection.
        for reply in [
            Reply::Pong { exe: "x".into() },
            Reply::Listed { tools: vec![], instructions: None },
            Reply::Held,
            Reply::Stopped { stopped: true },
            Reply::Error { message: "it broke".into() },
            Reply::Refused { message: "not yours".into() },
        ] {
            let bytes = serde_json::to_vec(&MessageOut { reply: reply.clone() }).unwrap();
            let got: MessageOut = serde_json::from_slice(&bytes).unwrap();
            assert!(matches!(got.reply, Reply::Error { .. } | Reply::Held | Reply::Listed { .. } | Reply::Pong { .. } | Reply::Refused { .. } | Reply::Stopped { .. }));
            let _ = &reply;
        }
    }

    #[tokio::test]
    async fn a_frame_round_trips_and_a_large_one_is_refused() {
        let (mut client, mut broker) = UnixStream::pair().unwrap();
        let reply = Reply::Listed { tools: vec![], instructions: Some("hi".into()) };
        let bytes = serde_json::to_vec(&MessageOut { reply: reply.clone() }).unwrap();
        write_frame(&mut client, &bytes).await.unwrap();
        let got: Vec<u8> = read_frame(&mut broker, LIMIT).await.unwrap();
        let out: MessageOut = serde_json::from_slice(&got).unwrap();
        assert!(matches!(out.reply, Reply::Listed { instructions: Some(ref text), .. } if text == "hi"));
        client.write_all(&u32::MAX.to_le_bytes()).await.unwrap();
        assert!(read_frame(&mut broker, LIMIT).await.is_err());
    }
}
