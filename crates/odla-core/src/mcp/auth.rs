//! Signing in to a server with OAuth. The protocol is rmcp's; what is here is
//! where sign-ins are kept, and how the answer gets back from the browser.

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use anyhow::{Context, bail};
use async_trait::async_trait;
use reqwest::Url;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession, CredentialRefreshGuard, CredentialStore,
    OAuthClientConfig, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use tokio::net::{TcpListener, TcpStream};

use super::config::{OAuth, expand};
use crate::{paths, secrets};

/// How this program is known to a server that it registers with.
#[derive(Clone, Serialize, Deserialize)]
struct Client {
    id: String,
    secret: Option<String>,
}

/// What is in a file.
#[derive(Serialize, Deserialize)]
struct Entry {
    /// A sign-in is for one address: it must not go to another one that gets
    /// the same name.
    url: String,
    /// A [`Saved`] as [`secrets::seal`] gives it.
    #[serde(default)]
    secret: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    client: Option<Client>,
    credentials: StoredCredentials,
}

/// The file with one server's sign-in. All running odlas share it.
#[derive(Clone)]
pub struct Store {
    name: String,
    url: String,
    /// Saved along with the next credentials.
    client: Option<Client>,
}

impl Store {
    pub fn new(name: &str, url: &str) -> Self {
        Self { name: name.into(), url: url.into(), client: None }
    }

    fn path(&self, extension: &str) -> PathBuf {
        paths::mcp_auth().join(format!("{}.{extension}", self.name))
    }

    fn entry(&self) -> anyhow::Result<Option<Entry>> {
        let path = self.path("json");
        let entry: Entry = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Some(entry).filter(|entry| entry.url == self.url))
    }

    /// May wait for the keychain, as may `write`.
    fn read(&self) -> anyhow::Result<Option<Saved>> {
        let Some(entry) = self.entry()? else { return Ok(None) };
        let text = secrets::open(&entry.secret, &self.url)?;
        Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
    }

    /// Do `work` where it may wait.
    async fn apart<T: Send + 'static>(&self, work: impl FnOnce(Self) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || work(store)).await?
    }

    fn write(&self, credentials: StoredCredentials) -> anyhow::Result<()> {
        crate::sys::private_dir(&paths::mcp_auth())?;
        let client = self.client.clone().or(self.read()?.and_then(|saved| saved.client));
        let secret = secrets::seal(&serde_json::to_string(&Saved { client, credentials })?, &self.url)?;
        // Another odla never sees half a file. Only the user can read it.
        let mut file = tempfile::NamedTempFile::new_in(paths::mcp_auth())?;
        file.write_all(&serde_json::to_vec(&Entry { url: self.url.clone(), secret })?)?;
        file.persist(self.path("json"))?;
        Ok(())
    }

    /// The interface asks this, so it does not wait for the keychain.
    pub fn is_signed_in(&self) -> bool {
        self.entry().is_ok_and(|entry| entry.is_some_and(|entry| secrets::is_usable(&entry.secret)))
    }

    /// Forget the sign-in. `false` if there was none.
    pub fn remove(&self) -> anyhow::Result<bool> {
        match fs::remove_file(self.path("json")) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

fn failed(error: impl Into<anyhow::Error>) -> AuthError {
    AuthError::CredentialStoreError(format!("{:#}", error.into()))
}

#[async_trait]
impl CredentialStore for Store {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.apart(|store| store.read()).await.map_err(failed)?.map(|saved| saved.credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.apart(|store| store.write(credentials)).await.map_err(failed)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.remove().map(|_| ()).map_err(failed)
    }

    async fn on_refresh_token_rejected(&self, credentials: &StoredCredentials) -> Result<(), AuthError> {
        let rejected = credentials.token_response.as_ref().and_then(|token| serde_json::to_string(token).ok());
        self.apart(move |store| {
            // Forget the sign-in, if it is still the one that was rejected: a
            // dead grant must not keep /mcp saying signed in, with no Sign in
            // offered. One saved meanwhile, by a fresh sign-in, is left alone.
            // The token response as saved stands for it: a fresh sign-in brings a new one.
            // The refresh guard is still held here; apart does not take it again.
            let current = store.read()?.and_then(|saved| saved.credentials.token_response).and_then(|token| serde_json::to_string(&token).ok());
            if rejected.is_some() && current == rejected {
                store.remove()?;
            }
            Ok(())
        }).await.map_err(failed)
    }

    /// One odla renews at a time. Many servers replace the renewal token
    /// each time, and take a second use of the old one for a theft. The system
    /// releases the lock when its holder ends in any way.
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let path = self.path("lock");
        let lock = move || -> std::io::Result<File> {
            let file = crate::sys::private(OpenOptions::new().create(true).append(true)).open(path)?;
            file.lock()?;
            Ok(file)
        };
        let file = tokio::task::spawn_blocking(lock).await.map_err(failed)?.map_err(failed)?;
        Ok(Some(CredentialRefreshGuard::new(file)))
    }
}

/// The app in the settings, if there is one.
async fn own_client(oauth: &OAuth) -> anyhow::Result<Option<Client>> {
    let Some(id) = oauth.client_id.clone() else { return Ok(None) };
    let secret = oauth.client_secret.clone();
    // The secret may come from a command.
    tokio::task::spawn_blocking(move || {
        let secret = secret.map(|secret| expand(&secret)).transpose().context("the clientSecret")?;
        Ok(Some(Client { id: expand(&id).context("the clientId")?, secret }))
    })
    .await?
}

async fn new_manager(url: &str, store: Store) -> anyhow::Result<AuthorizationManager> {
    // A company's sign-in is often at a private address.
    let mut manager = AuthorizationManager::new_allowing_private_addresses(url).await?;
    manager.set_credential_store(store);
    // A sign-in page need not be where the rest is (Slack's and Datadog's are
    // not), and its answer may carry no iss saying whose it is. Letting one
    // pass still refuses a wrong iss, and a server that says it sends iss is
    // still made to.
    manager.set_allow_missing_response_issuer(true);
    Ok(manager)
}

/// What signs requests in, if the user has signed in and `use_saved` is set.
pub async fn manager(name: &str, url: &str, oauth: &OAuth, use_saved: bool) -> anyhow::Result<AuthorizationManager> {
    let without = || async { Ok(AuthorizationManager::new_allowing_private_addresses(url).await?) };
    let store = Store::new(name, url);
    let saved = if use_saved { store.apart(|store| store.read()).await? } else { None };
    let Some(Saved { client, credentials }) = saved else { return without().await };
    let client = own_client(oauth).await?.or(client);
    let Some(client) = client.filter(|client| client.id == credentials.client_id) else { return without().await };
    let mut manager = new_manager(url, store).await?;
    if manager.initialize_from_store().await? {
        // That knows only the client's id; renewing may take its secret too.
        let mut config = OAuthClientConfig::new(client.id, url);
        config.client_secret = client.secret;
        manager.configure_client(config)?;
    }
    Ok(manager)
}

/// A sign-in waiting for its answer from a browser, offered to extensions.
/// One that takes the answer may carry the sign-in to a browser on another
/// computer and hand back the address it ends at. See `Extension::mcp_sign_in`.
/// Offered a sign-in's page, returns the channel to take its answer through, if it wants it.
pub(crate) type SignInOffer = Box<dyn FnOnce(&str) -> Option<oneshot::Receiver<String>> + Send>;

pub struct McpSignIn<'a> {
    server: &'a str,
    page: &'a str,
    answer: Option<oneshot::Sender<String>>,
}

impl<'a> McpSignIn<'a> {
    pub(crate) fn new(server: &'a str, page: &'a str, answer: oneshot::Sender<String>) -> Self {
        Self { server, page, answer: Some(answer) }
    }

    /// The server being signed in to.
    pub fn server(&self) -> &str {
        self.server
    }

    /// The page to open in a browser.
    pub fn page(&self) -> &str {
        self.page
    }

    /// Take the answer, if an earlier extension has not. Send it the address
    /// the browser ends at, whole or from the path: the path and query are enough.
    pub fn answer(&mut self) -> Option<oneshot::Sender<String>> {
        self.answer.take()
    }

    pub(crate) fn claimed(&self) -> bool {
        self.answer.is_none()
    }

    /// The receiver, if the sender was taken.
    pub(crate) fn into_receiver(self, receiver: oneshot::Receiver<String>) -> Option<oneshot::Receiver<String>> {
        if self.answer.is_some() { None } else { Some(receiver) }
    }
}

/// Sign in. `show` gets the page to open. The answer comes from the browser,
/// or from `pasted`: the address that the browser ended at, for when it runs on
/// another computer. An extension may instead take it (`extension` is offered
/// the page and returns the channel to take, if it wants the sign-in).
pub async fn login(
    name: &str,
    url: &str,
    oauth: &OAuth,
    show: &mut (dyn FnMut(&str) + Send),
    pasted: impl Future<Output = String>,
    extension: Option<SignInOffer>,
) -> anyhow::Result<()> {
    let mut callback: Url = match &oauth.callback_url {
        Some(url) => url.parse().context("the callbackUrl is not an address")?,
        None => "http://127.0.0.1/callback".parse()?,
    };
    if callback.scheme() != "http" || !matches!(callback.host_str(), Some("localhost" | "127.0.0.1")) {
        bail!("the callbackUrl has to start with http://localhost or http://127.0.0.1");
    }
    let port = callback.port().or(oauth.callback_port).unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", port)).await.with_context(|| format!("listening on port {port} for the answer"))?;
    if callback.port().is_none() {
        let _ = callback.set_port(Some(listener.local_addr()?.port()));
    }

    let mut store = Store::new(name, url);
    let own = own_client(oauth).await?;
    let is_own = own.is_some();
    let mut manager = new_manager(url, store.clone()).await?;
    let found = manager.resolve_metadata().await.context("finding out how to sign in")?;
    manager.set_metadata(found.metadata);
    let scopes: Vec<String> = match &oauth.scope {
        Some(scope) => scope.split_whitespace().map(str::to_owned).collect(),
        None => manager.select_initial_scopes(&[]).await,
    };
    let client = match own {
        Some(client) => client,
        None => {
            let scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();
            let registered = manager.register_client(oauth.client_name.as_deref().unwrap_or("odla"), callback.as_str(), &scopes).await;
            let config = registered.context(
                "this server takes only apps that it knows. Register one, or ask who runs the server for one, and put \
                 its clientId and clientSecret under `oauth`",
            )?;
            Client { id: config.client_id, secret: config.client_secret }
        }
    };
    if !is_own {
        store.client = Some(client.clone());
        manager.set_credential_store(store);
    }
    let mut request = AuthorizationRequest::new(callback.as_str()).with_scopes(scopes).with_preregistered_client(client.id);
    request.client_secret = client.secret;
    let session = AuthorizationSession::new(manager, request).await.map_err(|(_, error)| error)?;

    let mut page: Url = session.get_authorization_url().parse()?;
    if page.host_str() == Some("accounts.google.com") {
        // Without these, Google signs in for one hour.
        page.query_pairs_mut().append_pair("access_type", "offline").append_pair("prompt", "consent");
    }
    let state = parameter(&page, "state").context("the sign-in page has no state")?;
    show(page.as_str());
    // An extension may carry the sign-in to a browser elsewhere and hand the
    // answer back. It races the listener and a paste, as they race each other:
    // dropping its sender without sending only stops its branch.
    let mut carried: futures::future::BoxFuture<'static, Option<String>> = match extension.and_then(|offer| offer(page.as_str())) {
        Some(receiver) => Box::pin(async move { receiver.await.ok() }),
        None => Box::pin(std::future::pending()),
    };
    let answer = tokio::select! {
        answer = answer(&listener, &callback, &state) => answer?,
        pasted = pasted => checked_answer(&callback, &state, &pasted)?,
        Some(sent) = carried.as_mut() => checked_answer(&callback, &state, &sent)?,
    };
    if let Some(error) = parameter(&answer, "error") {
        bail!("{}", parameter(&answer, "error_description").unwrap_or(error));
    }
    session.handle_callback_url(answer.as_str()).await?;
    Ok(())
}

/// An answer handed in from outside the browser on this computer: the address
/// it ends at, whole or from the path. Only the one from this sign-in counts.
fn checked_answer(callback: &Url, state: &str, text: &str) -> anyhow::Result<Url> {
    let text = text.trim();
    let answer: Url = text.parse().or_else(|_| callback.join(text)).context("that is not an address")?;
    if parameter(&answer, "state").as_deref() != Some(state) {
        bail!("that address is not from this sign-in");
    }
    Ok(answer)
}

fn parameter(url: &Url, name: &str) -> Option<String> {
    url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned())
}

/// Wait for the browser to come back with the answer.
async fn answer(listener: &TcpListener, callback: &Url, state: &str) -> anyhow::Result<Url> {
    loop {
        let (stream, _) = listener.accept().await?;
        // Browsers open connections that they do not use, so none may hold up
        // the others for long.
        let asked = tokio::time::timeout(std::time::Duration::from_secs(5), asked(stream, callback, state)).await;
        if let Ok(Ok(Some(answer))) = asked {
            return Ok(answer);
        }
    }
}

async fn asked(mut stream: TcpStream, callback: &Url, state: &str) -> anyhow::Result<Option<Url>> {
    let mut line = String::new();
    let mut request = BufReader::new(&mut stream).take(16 * 1024);
    request.read_line(&mut line).await?;
    // The headers too: closing with some of it unread resets the connection, and the
    // browser may then show an error instead of our answer.
    let mut header = String::new();
    while request.read_line(&mut header).await? > "\r\n".len() {
        header.clear();
    }
    let path = line.split(' ').nth(1).unwrap_or_default();
    let answer = callback.join(path).ok().filter(|url| {
        url.origin() == callback.origin() && url.path() == callback.path() && parameter(url, "state").as_deref() == Some(state)
    });
    let (status, text) = match &answer {
        Some(_) => ("200 OK", "You can close this page and go back to odla."),
        None => ("404 Not Found", "There is nothing here."),
    };
    let reply = format!("HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
    stream.write_all(reply.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(answer)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_checked() {
        let callback: Url = "http://127.0.0.1:3000/callback".parse().unwrap();
        let whole = checked_answer(&callback, "s", "http://127.0.0.1:3000/callback?code=c&state=s").unwrap();
        assert_eq!(checked_answer(&callback, "s", "/callback?code=c&state=s").unwrap(), whole);
        assert!(checked_answer(&callback, "s", "/callback?code=c&state=other").is_err());
        assert!(checked_answer(&callback, "s", "/callback?code=c").is_err());
    }

    #[tokio::test]
    async fn the_browser_is_answered_after_all_it_sends() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let callback: Url = format!("http://{}/callback", listener.local_addr().unwrap()).parse().unwrap();
        let mut browser = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let talk = async {
            browser.write_all(b"GET /callback?code=c&state=s HTTP/1.1\r\n").await.unwrap();
            let early = tokio::time::timeout(std::time::Duration::from_millis(50), browser.read_u8()).await;
            assert!(early.is_err(), "answered before the headers: {early:?}");
            browser.write_all(b"host: localhost\r\n\r\n").await.unwrap();
            let mut page = String::new();
            browser.read_to_string(&mut page).await.unwrap();
            page
        };
        let (page, answer) = tokio::join!(talk, answer(&listener, &callback, "s"));
        assert!(page.contains("You can close this page"), "{page}");
        assert_eq!(parameter(&answer.unwrap(), "code").as_deref(), Some("c"));
    }

    #[test]
    fn a_sign_in_is_claimed_once() {
        let (sender, receiver) = oneshot::channel();
        let mut sign_in = McpSignIn::new("srv", "http://page", sender);
        assert_eq!((sign_in.server(), sign_in.page()), ("srv", "http://page"));
        assert!(sign_in.answer().is_some());
        assert!(sign_in.answer().is_none());
        assert!(sign_in.into_receiver(receiver).is_some());
        let (sender, receiver) = oneshot::channel();
        let sign_in = McpSignIn::new("srv", "http://page", sender);
        assert!(!sign_in.claimed());
        assert!(sign_in.into_receiver(receiver).is_none());
    }
}
