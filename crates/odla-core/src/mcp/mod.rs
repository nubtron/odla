//! MCP servers: programs and sites that offer tools of their own.
//!
//! Nothing runs or connects until a tool of a server is wanted, and a server
//! that is not used for a while is stopped: each one can take more memory than
//! all of odla, and many odlas are open at once.
//!
//! What other crates call returns boxed futures: otherwise all of rmcp would be
//! compiled a second time for them, which is 2 MB.

pub(crate) mod auth;
pub mod broker;
mod config;
pub(crate) mod keys;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use futures::FutureExt;
use futures::future::BoxFuture;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ErrorCode, ErrorData, Implementation, JsonObject,
    ProtocolVersion, Tool,
};
use rmcp::service::{ClientInitializeError, ClientLifecycleMode, RunningService, ServiceError, serve_client_with_lifecycle};
use rmcp::transport::auth::AuthClient;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::RoleClient;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStderr;
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

pub use config::ServerConfig;
pub(crate) use config::entries;
use config::expand;

use crate::paths;

/// Whether a server in the file at `path` that `agent`, of the `types` there are,
/// gets uses `command` as a `!` command; see `ServerConfig::allows_key`.
pub(crate) fn key_allowed_at(path: &Path, command: &str, agent: &str, types: &[&str]) -> bool {
    config::load(path).0.values().any(|server| server.allows_key(command, agent, types))
}

#[cfg(test)]
pub(crate) fn load_names(path: &Path) -> Vec<String> {
    config::load(path).0.into_keys().collect()
}

/// How long to wait for a server to start; `npx` may have to download it.
const STARTING: Duration = Duration::from_secs(60);
/// How much of what a program says about its problems is kept.
const COMPLAINTS: usize = 2000;

type Client = RunningService<RoleClient, ClientConfig>;

/// What sign-ins are offered to, once the host sets it: the extensions. See
/// `extension::Extension::mcp_sign_in`.
pub type SignInHook = Arc<dyn Fn(&mut auth::McpSignIn) + Send + Sync>;

/// The servers in `mcp.json`.
#[derive(Default)]
pub struct Servers {
    servers: BTreeMap<String, Arc<Server>>,
    /// What is wrong with the file.
    pub problems: Vec<String>,
    sign_in_hook: Arc<std::sync::Mutex<Option<SignInHook>>>,
}

pub struct Server {
    pub name: String,
    pub config: ServerConfig,
    /// How long it may be idle before it is stopped; `None` is never.
    idle: Option<Duration>,
    /// The idle time all servers were loaded with, for a broker's own load.
    idle_after: Option<Duration>,
    /// Whether a local server goes through a broker shared with other odlas
    /// of this build. False in the broker itself, which connects directly.
    broker: bool,
    /// The lease on its broker, and what its tools were when last listed.
    broker_lease: Mutex<Option<broker::Lease>>,
    broker_tools: Mutex<Option<Arc<Vec<Tool>>>>,
    /// Do not try the broker again until this, after it failed to answer.
    broker_retry: Mutex<Option<Instant>>,
    cwd: PathBuf,
    connection: Mutex<Option<Connection>>,
    /// The last of what the program wrote to stderr.
    complaints: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Why its last start failed, if it has not run since.
    last_error: std::sync::Mutex<Option<String>>,
    /// Shared with the other servers of its load: set once, on `Servers`.
    sign_in_hook: Arc<std::sync::Mutex<Option<SignInHook>>>,
}

struct Connection {
    client: Arc<Client>,
    tools: Arc<Vec<Tool>>,
    used: Instant,
    /// An extension asked that it not be stopped before this, if ever.
    held: Option<Instant>,
}

impl Connection {
    /// Whether the server is still there to talk to.
    fn alive(&self) -> bool {
        !self.client.is_closed() && !self.client.is_transport_closed()
    }
}

/// A server that is running, for one call.
pub struct Connected {
    backend: Backend,
    /// Those that the user does not hide.
    pub tools: Arc<Vec<Tool>>,
}

enum Backend {
    Direct(Arc<Client>),
    Broker { from: broker::FromServer, instructions: Option<String> },
}

impl Servers {
    /// `idle_after`: how long a server may be idle before it is stopped, if ever;
    /// a server's own `idleMinutes` goes over it. See [`ServerConfig::idle`].
    pub fn load(cwd: &Path, idle_after: Option<Duration>) -> Self {
        Self::load_with(cwd, idle_after, true)
    }

    /// As [`load`](Self::load), for the broker process: its servers connect
    /// directly, as there is nobody further to share them with.
    pub(crate) fn load_for_broker(cwd: &Path, idle_after: Option<Duration>) -> Self {
        Self::load_with(cwd, idle_after, false)
    }

    fn load_with(cwd: &Path, idle_after: Option<Duration>, broker: bool) -> Self {
        let (servers, problems) = config::load(&paths::mcp());
        let sign_in_hook = Arc::default();
        let server = |(name, config): (String, ServerConfig)| {
            let idle = config.idle(idle_after);
            (name.clone(), Arc::new(Server { name, config, idle, idle_after, broker, broker_lease: Mutex::default(), broker_tools: Mutex::default(), broker_retry: Mutex::default(), cwd: cwd.to_owned(), connection: Mutex::default(), complaints: Arc::default(), last_error: std::sync::Mutex::default(), sign_in_hook: Arc::clone(&sign_in_hook) }))
        };
        Self { servers: servers.into_iter().map(server).collect(), problems, sign_in_hook }
    }

    /// Offer sign-ins to this, which the host sets to its extensions. Each
    /// server keeps the same one, also when it moves to another set.
    pub fn set_sign_in_hook(&self, hook: SignInHook) {
        *self.sign_in_hook.lock().unwrap() = Some(hook);
    }

    /// Take out those that the `agent` does not get. One that excludes a type that is
    /// not in `types` is for nobody: it may be misspelled, and an agent that reads what
    /// strangers write would get what it should not have.
    pub fn split(&mut self, agent: &str, types: &[&str]) -> Self {
        let mut excluded = Self::default();
        for (name, server) in std::mem::take(&mut self.servers) {
            if let Some(unknown) = server.config.exclude_agents.iter().find(|name| !types.contains(&name.as_str())) {
                self.problems.push(format!("MCP server `{name}`: there is no type of agent `{unknown}`; there is {}", types.join(", ")));
            } else if server.config.excludes(agent) {
                excluded.servers.insert(name, server);
            } else {
                self.servers.insert(name, server);
            }
        }
        excluded
    }

    /// A line for each, for the model: its name and what it is for.
    pub fn describe<'a>(servers: impl Iterator<Item = &'a Arc<Server>>) -> String {
        let line = |server: &Arc<Server>| match &server.config.description {
            Some(about) => format!("\n  {}: {about}", server.name),
            None => format!("\n  {}", server.name),
        };
        servers.map(line).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Server>> {
        self.servers.values()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Also finds `my-server` as `my_server`, which is easier to write in Lua.
    pub fn get(&self, name: &str) -> anyhow::Result<&Arc<Server>> {
        let found = self.servers.get(name).or_else(|| self.iter().find(|server| same(&server.name, name)));
        found.with_context(|| {
            let names: Vec<&str> = self.servers.keys().map(String::as_str).collect();
            format!("there is no MCP server `{name}`; there is {}", if names.is_empty() { "none".into() } else { names.join(", ") })
        })
    }

    /// Stop all that run.
    pub fn close(&self) -> BoxFuture<'_, ()> {
        futures::future::join_all(self.iter().map(|server| server.close())).map(|_| ()).boxed()
    }
}

/// Whether two names differ at most in `-` and the like against `_`.
pub fn same(a: &str, b: &str) -> bool {
    let plain = |c: char| if c.is_alphanumeric() { c } else { '_' };
    a.chars().map(plain).eq(b.chars().map(plain))
}

impl Server {
    /// Where it is, to show.
    pub fn place(&self) -> String {
        match (&self.config.url, &self.config.command) {
            (Some(url), _) => url.clone(),
            (_, Some(command)) => format!("{command} {}", self.config.args.join(" ")).trim_end().to_owned(),
            _ => String::new(),
        }
    }

    pub fn is_signed_in(&self) -> bool {
        self.config.url.as_ref().is_some_and(|url| auth::Store::new(&self.name, url).is_signed_in())
    }

    /// Whether the user would have to sign in first: a remote server, no key in
    /// its header, and no sign-in yet. It may not ask for one in the end.
    pub fn needs_sign_in(&self) -> bool {
        self.config.url.is_some() && !self.config.has_key() && !self.is_signed_in()
    }

    /// Why its last start failed, if it has not run since.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    /// The names and first lines of their descriptions of the tools it offers,
    /// if it is running.
    pub fn tool_list(&self) -> Option<Vec<(String, String)>> {
        let held = self.connection.try_lock().ok()?;
        let Some(connection) = held.as_ref().filter(|connection| connection.alive()) else {
            drop(held);
            let cached = self.broker_tools.try_lock().ok()?;
            let tools = cached.as_ref()?;
            return Some(tools.iter().map(|tool| {
                let about = tool.description.as_deref().or(tool.title.as_deref()).unwrap_or_default();
                (tool.name.to_string(), about.split_whitespace().collect::<Vec<_>>().join(" "))
            }).collect());
        };
        Some(connection.tools.iter().map(|tool| {
            let about = tool.description.as_deref().or(tool.title.as_deref()).unwrap_or_default();
            (tool.name.to_string(), about.split_whitespace().collect::<Vec<_>>().join(" "))
        }).collect())
    }

    /// How many tools it has, if it runs.
    pub fn running(&self) -> Option<usize> {
        if let Some(held) = self.connection.try_lock().ok().and_then(|held| held.as_ref().filter(|connection| connection.alive()).map(|connection| connection.tools.len())) {
            return Some(held);
        }
        self.broker_tools.try_lock().ok().and_then(|tools| tools.as_ref().map(|tools| tools.len()))
    }

    /// Sign in, in the browser. See [`auth::login`].
    pub fn login<'a>(&'a self, show: &'a mut (dyn FnMut(&str) + Send), pasted: BoxFuture<'a, String>) -> BoxFuture<'a, anyhow::Result<()>> {
        self.sign_in(show, pasted).boxed()
    }

    async fn sign_in(&self, show: &mut (dyn FnMut(&str) + Send), pasted: BoxFuture<'_, String>) -> anyhow::Result<()> {
        let url = self.config.url.as_ref().with_context(|| format!("`{}` runs on this computer and has no sign-in", self.name))?;
        if self.config.has_key() {
            bail!("`{}` signs in with the header in mcp.json", self.name);
        }
        let hook = self.sign_in_hook.lock().unwrap().clone();
        let name = self.name.clone();
        let carried = hook.map(|hook| {
            Box::new(move |page: &str| {
                let (answer, receiver) = oneshot::channel();
                let mut sign_in = auth::McpSignIn::new(&name, page, answer);
                hook(&mut sign_in);
                sign_in.into_receiver(receiver)
            }) as auth::SignInOffer
        });
        auth::login(&self.name, url, &self.config.oauth, show, pasted, carried).await?;
        self.close().await;
        Ok(())
    }

    /// `false` if there was no sign-in.
    pub fn logout(self: &Arc<Self>) -> anyhow::Result<bool> {
        let server = Arc::clone(self);
        tokio::spawn(async move { server.close().await });
        self.config.url.as_ref().map_or(Ok(false), |url| auth::Store::new(&self.name, url).remove())
    }

    async fn close(&self) {
        // Dropping the lease tells the broker this odla has stopped using it;
        // the server itself is the broker's to stop when its clients are done.
        let _ = self.broker_lease.lock().await.take();
        *self.last_error.lock().unwrap() = None;
        if let Some(connection) = self.connection.lock().await.take() {
            stop(connection.client).await;
        }
    }

    /// Keep the server running for `seconds` from now, if it runs, however long it
    /// has been idle; 0 undoes a hold. It does not start it: that is a tool call.
    pub async fn hold(&self, seconds: u64) {
        if let Some(from) = self.broker_from().await {
            let _ = broker::request(&from, broker::Op::Hold { server: self.name.clone(), seconds }, Duration::from_secs(5)).await;
            return;
        }
        let mut held = self.connection.lock().await;
        let Some(connection) = held.as_mut().filter(|connection| connection.alive()) else { return };
        let now = Instant::now();
        // A year is more than a hold is for.
        connection.held = (seconds > 0).then(|| now + Duration::from_secs(seconds.min(60 * 60 * 24 * 365)));
    }

    /// Stop the server now, if it runs and nothing is using it, as after its idle
    /// time. False if it does not run, or a call uses it: then it is stopped in the
    /// usual way. The next tool call starts it again.
    pub async fn stop_if_idle(&self) -> bool {
        if let Some(from) = self.broker_from().await {
            return matches!(broker::request(&from, broker::Op::StopIfIdle { server: self.name.clone() }, Duration::from_secs(5)).await, Ok(broker::Reply::Stopped { stopped: true }));
        }
        let connection = {
            let mut held = self.connection.lock().await;
            let unused = held.as_ref().is_some_and(|connection| connection.alive() && Arc::strong_count(&connection.client) == 1);
            // The connection's own Arc is the only one left when nothing uses it.
            if unused { held.take() } else { None }
        };
        match connection {
            Some(connection) => {
                stop(connection.client).await;
                true
            }
            None => false,
        }
    }

    /// The running server, started if it is not.
    pub fn connect(self: &Arc<Self>) -> BoxFuture<'_, anyhow::Result<Connected>> {
        self.connected().boxed()
    }

    async fn connected(self: &Arc<Self>) -> anyhow::Result<Connected> {
        let mut held = self.connection.lock().await;
        if held.as_ref().is_some_and(|connection| !connection.alive()) {
            *held = None;
        }
        if held.is_none()
            && let Some(connected) = self.broker_connected().await?
        {
            return Ok(connected);
        }
        if held.is_none() {
            let mut started = timeout(STARTING, self.start()).await;
            if matches!(started, Ok(Err(_))) && self.config.doubt_keys() {
                started = timeout(STARTING, self.start()).await;
            }
            let started = started
                .unwrap_or_else(|_| Err(anyhow!("it was not ready within {} s", STARTING.as_secs())))
                .with_context(|| format!("connecting to `{}`", self.name));
            let (client, tools) = match started {
                Ok(started) => {
                    *self.last_error.lock().unwrap() = None;
                    started
                }
                Err(error) => {
                    *self.last_error.lock().unwrap() = Some(format!("{error:#}"));
                    return Err(error);
                }
            };
            let client = Arc::new(client);
            if let Some(idle) = self.idle {
                tokio::spawn(stop_when_idle(Arc::downgrade(self), Arc::downgrade(&client), idle));
            }
            *held = Some(Connection { client, tools: Arc::new(tools), used: Instant::now(), held: None });
        }
        let connection = held.as_mut().expect("just set");
        connection.used = Instant::now();
        Ok(Connected { backend: Backend::Direct(Arc::clone(&connection.client)), tools: Arc::clone(&connection.tools) })
    }

    /// The broker this server leases, if it is connected through one.
    async fn broker_from(&self) -> Option<broker::FromServer> {
        self.broker_lease.lock().await.as_ref().map(|lease| lease.from.clone())
    }

    async fn broker_suppress(&self) {
        *self.broker_retry.lock().await = Some(Instant::now() + Duration::from_secs(60));
    }

    /// This server through its broker, started if it is not running there.
    /// `None` when there is no broker to use, or it did not answer: the
    /// caller then connects directly. A failure of the server itself,
    /// reported by the broker, is an error either way.
    async fn broker_connected(&self) -> anyhow::Result<Option<Connected>> {
        if !self.broker || self.config.url.is_some() || self.config.command.is_none() {
            return Ok(None);
        }
        if self.broker_retry.lock().await.is_some_and(|until| until > Instant::now()) {
            return Ok(None);
        }
        let Some(from) = broker::from_server(&self.cwd, &self.name, self.idle_after, self.broker) else {
            return Ok(None);
        };
        if broker::connect(&from).await.is_err() {
            self.broker_suppress().await;
            return Ok(None);
        }
        {
            let mut lease = self.broker_lease.lock().await;
            if lease.is_none() {
                let mut opened = broker::lease(&from).await;
                if opened.is_err() {
                    // The broker may have stopped between being found and this lease.
                    let _ = broker::connect(&from).await;
                    opened = broker::lease(&from).await;
                }
                match opened {
                    Ok(stream) => *lease = Some(broker::Lease { stream, from: from.clone() }),
                    Err(_) => {
                        drop(lease);
                        self.broker_suppress().await;
                        return Ok(None);
                    }
                }
            }
        }
        let reply = broker::request(&from, broker::Op::List { server: self.name.clone() }, STARTING + Duration::from_secs(15)).await;
        match reply {
            Ok(broker::Reply::Listed { tools, instructions }) => {
                let tools = Arc::new(tools);
                *self.broker_tools.lock().await = Some(Arc::clone(&tools));
                *self.last_error.lock().unwrap() = None;
                Ok(Some(Connected { backend: Backend::Broker { from, instructions }, tools }))
            }
            Ok(broker::Reply::Error { message: error }) => {
                *self.last_error.lock().unwrap() = Some(error.clone());
                Err(anyhow!(error).context(format!("connecting to `{}`", self.name)))
            }
            Ok(_) | Err(_) => {
                let _ = self.broker_lease.lock().await.take();
                self.broker_suppress().await;
                Ok(None)
            }
        }
    }

    async fn start(&self) -> anyhow::Result<(Client, Vec<Tool>)> {
        // Ask for the newest version that still has a handshake, not rmcp's
        // default: that is 2026-07-28, which has none, and servers that only
        // speak the handshake -- Datadog's, among others -- reject a version
        // they do not know instead of answering with one they do.
        let mut opened =
            self.open(ClientLifecycleMode::Initialize, ProtocolVersion::LATEST_WITH_INITIALIZE).await?;
        // Such a server says which versions it does support, so ask again
        // for the newest of those that still has a handshake.
        if let Some(version) = newest_supported_legacy(&opened, ProtocolVersion::LATEST_WITH_INITIALIZE) {
            opened = self.open(ClientLifecycleMode::Initialize, version).await?;
        }
        // The protocol of 2026-07-28 has no handshake. Older servers may hang
        // when they are asked for it, so it comes second.
        if let Err(error) = &opened
            && !error.is_authorization_required()
            && (self.config.url.is_some() || matches!(error, ClientInitializeError::JsonRpcError(_)))
        {
            let newer = ClientLifecycleMode::Discover { preferred_versions: vec![ProtocolVersion::V_2026_07_28] };
            if let Ok(client) = self.open(newer, ProtocolVersion::V_2026_07_28).await? {
                opened = Ok(client);
            }
        }
        let client = opened.map_err(|error| {
            if error.is_authorization_required() { self.sign_in_first() } else { self.explain(error.into()) }
        })?;
        let mut tools = client.list_all_tools().await.map_err(|error| self.failure(error))?;
        tools.retain(|tool| !self.config.hides(&tool.name));
        Ok((client, tools))
    }

    async fn open(
        &self,
        mode: ClientLifecycleMode,
        version: ProtocolVersion,
    ) -> anyhow::Result<Result<Client, ClientInitializeError>> {
        let Some(url) = &self.config.url else {
            return Ok(serve_client_with_lifecycle(about_us(version), self.spawn().await?, mode).await);
        };
        let http = reqwest::Client::builder()
            .user_agent(concat!("odla/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        let config = StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(self.headers().await?);
        // Without a sign-in, this sends requests as they are.
        let manager = auth::manager(&self.name, url, &self.config.oauth, !self.config.has_key()).await?;
        let transport = StreamableHttpClientTransport::with_client(AuthClient::new(http, manager), config);
        Ok(serve_client_with_lifecycle(about_us(version), transport, mode).await)
    }

    async fn headers(&self) -> anyhow::Result<HashMap<HeaderName, HeaderValue>> {
        let headers = self.config.headers.clone();
        // A value may come from a command.
        tokio::task::spawn_blocking(move || {
            let one = |(name, value): (String, String)| -> anyhow::Result<_> {
                let mut value = HeaderValue::from_str(&expand(&value)?)?;
                value.set_sensitive(true);
                Ok((HeaderName::from_bytes(name.as_bytes())?, value))
            };
            headers.into_iter().map(|header| {
                let name = header.0.clone();
                one(header).with_context(|| format!("the header {name}"))
            }).collect()
        })
        .await?
    }

    async fn spawn(&self) -> anyhow::Result<TokioChildProcess> {
        let config = self.config.clone();
        let cwd = self.cwd.clone();
        let command = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut command = tokio::process::Command::new(at_home(&expand(config.command.as_deref().unwrap_or_default())?));
            for arg in &config.args {
                command.arg(at_home(&expand(arg)?));
            }
            for (name, value) in &config.env {
                command.env(name, expand(value).with_context(|| format!("the variable {name}"))?);
            }
            command.current_dir(cwd.join(at_home(config.cwd.as_deref().unwrap_or_default())));
            Ok(command)
        })
        .await??;
        self.complaints.lock().unwrap().clear();
        let (process, stderr) = TokioChildProcess::builder(command)
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting `{}`", self.place()))?;
        if let Some(stderr) = stderr {
            tokio::spawn(keep_last(stderr, Arc::clone(&self.complaints)));
        }
        Ok(process)
    }

    fn sign_in_first(&self) -> anyhow::Error {
        anyhow!("the user has to sign in first: ask them to run /mcp login {}", self.name)
    }

    /// `error`, with what the program said last, which often tells the reason.
    fn explain(&self, error: anyhow::Error) -> anyhow::Error {
        let complaints = String::from_utf8_lossy(&self.complaints.lock().unwrap()).trim().to_owned();
        if complaints.is_empty() { error } else { anyhow!("{error:#}\n{complaints}") }
    }

    fn failure(&self, error: ServiceError) -> anyhow::Error {
        match error {
            error if error.is_authorization_required() => self.sign_in_first(),
            ServiceError::McpError(error) => anyhow!("{}", error.message),
            ServiceError::TransportClosed => self.explain(anyhow!("the server stopped")),
            error => error.into(),
        }
    }

    /// Call `tool` of this server.
    pub async fn call(&self, connected: &Connected, tool: &str, arguments: JsonObject) -> anyhow::Result<CallToolResult> {
        let limit = self.config.timeout();
        if let Backend::Broker { from, .. } = &connected.backend {
            let reply = broker::request(from, broker::Op::Call { server: self.name.clone(), tool: tool.to_owned(), arguments }, limit + Duration::from_secs(15)).await;
            return match reply {
                Ok(broker::Reply::Called { result }) => Ok(result),
                Ok(broker::Reply::Error { message }) => Err(anyhow!(message)),
                Ok(_) => Err(anyhow!("the MCP broker refused the call")),
                Err(error) => Err(anyhow!("the MCP broker: {error:#}; it may still have been done")),
            };
        }
        let Backend::Direct(client) = &connected.backend else { unreachable!() };
        let request = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        // Not tried again when it fails: the server may have done it already.
        let result = timeout(limit, client.call_tool(request)).await;
        if let Some(connection) = &mut *self.connection.lock().await {
            connection.used = Instant::now();
        }
        result
            .map_err(|_| anyhow!("no answer within {} s; it may still have been done", limit.as_secs()))?
            .map_err(|error| self.failure(error))
    }
}

impl Connected {
    /// What the server says about how to use it.
    pub fn instructions(&self) -> Option<String> {
        match &self.backend {
            Backend::Direct(client) => client.peer_info().and_then(|info| info.instructions.clone()),
            Backend::Broker { instructions, .. } => instructions.clone(),
        }
    }
}

fn about_us(version: ProtocolVersion) -> ClientConfig {
    ClientConfig::new(ClientCapabilities::default(), Implementation::new("odla", env!("CARGO_PKG_VERSION")))
        .with_protocol_version(version)
}

/// The newest version with a handshake in the versions `error` says the
/// server supports, when it rejected `asked` as one it does not know.
fn newest_supported_legacy(
    opened: &Result<Client, ClientInitializeError>,
    asked: ProtocolVersion,
) -> Option<ProtocolVersion> {
    let Err(ClientInitializeError::JsonRpcError(error)) = opened else { return None };
    let supported = supported(error)?;
    supported
        .into_iter()
        .filter(|version| version.has_initialize() && version.as_str() < asked.as_str())
        .max_by(|a, b| a.as_str().cmp(b.as_str()))
}

fn supported(error: &ErrorData) -> Option<Vec<ProtocolVersion>> {
    if error.code != ErrorCode::UNSUPPORTED_PROTOCOL_VERSION {
        return None;
    }
    serde_json::from_value(error.data.as_ref()?.get("supported")?.clone()).ok()
}

/// `path` with a leading `~/` expanded.
fn at_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => path.into(),
    }
}

/// Keep the end of what comes from `stderr`, which must be read in any case: a
/// program waits when nobody does.
async fn keep_last(mut stderr: ChildStderr, last: Arc<std::sync::Mutex<Vec<u8>>>) {
    let mut buffer = [0; 1024];
    while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
        let mut last = last.lock().unwrap();
        last.extend_from_slice(&buffer[..read]);
        let extra = last.len().saturating_sub(COMPLAINTS);
        last.drain(..extra);
    }
}

async fn stop_when_idle(server: Weak<Server>, client: Weak<Client>, idle: Duration) {
    let mut at = Instant::now() + idle;
    loop {
        sleep_until(at).await;
        let (Some(server), Some(client)) = (server.upgrade(), client.upgrade()) else { return };
        let mut held = server.connection.lock().await;
        // Another one may run by now.
        let Some(connection) = held.as_ref().filter(|connection| Arc::ptr_eq(&connection.client, &client)) else { return };
        at = deadline(connection.used, connection.held, Some(idle)).expect("an idle time was given");
        // Two are this and the connection's own; more are calls.
        if Arc::strong_count(&client) > 2 {
            at = Instant::now() + idle;
        } else if at <= Instant::now() {
            *held = None;
            return stop(client).await;
        }
    }
}

/// When a connection is stopped: `idle` after it was last used, or later if an
/// extension held it; never, without an idle time.
fn deadline(used: Instant, held: Option<Instant>, idle: Option<Duration>) -> Option<Instant> {
    let by_idle = idle.map(|idle| used + idle);
    match (by_idle, held) {
        (Some(at), Some(held)) => Some(at.max(held)),
        (at, _) => at,
    }
}

/// Ask the server to end, and see to it. A call that still uses it goes on.
async fn stop(client: Arc<Client>) {
    if let Some(client) = Arc::into_inner(client) {
        let _ = client.cancel().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_is_stopped_after_its_idle_time_unless_held() {
        let now = Instant::now();
        let idle = Some(Duration::from_secs(600));
        assert_eq!(deadline(now, None, idle), Some(now + Duration::from_secs(600)));
        assert_eq!(deadline(now, Some(now + Duration::from_secs(3600)), idle), Some(now + Duration::from_secs(3600)));
        // A hold never makes it stop sooner.
        assert_eq!(deadline(now, Some(now + Duration::from_secs(60)), idle), Some(now + Duration::from_secs(600)));
        // Without an idle time it is never stopped, held or not.
        assert_eq!(deadline(now, None, None), None);
        assert_eq!(deadline(now, Some(now + Duration::from_secs(60)), None), None);
    }
}
