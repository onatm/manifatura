//! Signing in to servers that ask for OAuth, as the MCP specification describes: the server's
//! authorization server is discovered, the app registers itself with it (or uses a
//! `client_id` from the config), the user signs in in the browser, and the tokens are kept in a
//! [`TokenStore`] of the app's choosing ([`Tokens`]: one file), refreshed as they expire.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use manifatura_mcp::oauth::{self, Tokens};
//! use manifatura_mcp::{McpServer, ServerConfig};
//!
//! let tokens = Tokens::new("/home/me/.local/share/app/mcp-tokens.json");
//! let linear = ServerConfig::http("https://mcp.linear.app/mcp");
//! let login = oauth::login("linear", &linear, &tokens, "my app").await?;
//! println!("Sign in at {}", login.url());
//! login.finish().await?;
//! let server = McpServer::start_signed_in("linear", linear, &tokens).await?;
//! # Ok(()) }
//! ```

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession, CredentialStore,
    StoredCredentials,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::ServerConfig;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);
const CALLBACK: &str = "/callback";

/// Checks that the configured redirect is an absolute URL path that round-trips unchanged.
pub fn validate_redirect_path(path: &str) -> Result<(), Error> {
    if path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains(['?', '#', '\\'])
        && reqwest::Url::parse(&format!("http://127.0.0.1{path}"))
            .is_ok_and(|url| url.path() == path)
    {
        Ok(())
    } else {
        Err(Error::new(
            "redirect_path must be an absolute path such as /mcp/oauth/callback, without a host, query or fragment",
        ))
    }
}

/// Why signing in, or keeping tokens, failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    /// An error saying `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self(e.to_string())
    }
}

impl From<Error> for String {
    fn from(e: Error) -> Self {
        e.0
    }
}

/// Where the tokens of servers signed in to are kept, by server name and with the URL they are
/// for. [`Tokens`] keeps them in a file; implement it to keep them in a keychain or a database.
#[manifatura_agent::async_trait]
pub trait TokenStore: Send + Sync {
    /// `name`'s tokens, when there are some for `url`.
    async fn load(&self, name: &str, url: &str) -> Result<Option<StoredCredentials>, Error>;
    /// Keeps `credentials` as `name`'s tokens for `url`.
    async fn save(
        &self,
        name: &str,
        url: &str,
        credentials: StoredCredentials,
    ) -> Result<(), Error>;
    /// Forgets `name`'s tokens; `false` when there were none.
    async fn remove(&self, name: &str) -> Result<bool, Error>;
}

#[manifatura_agent::async_trait]
impl<S: TokenStore + ?Sized> TokenStore for Arc<S> {
    async fn load(&self, name: &str, url: &str) -> Result<Option<StoredCredentials>, Error> {
        (**self).load(name, url).await
    }
    async fn save(
        &self,
        name: &str,
        url: &str,
        credentials: StoredCredentials,
    ) -> Result<(), Error> {
        (**self).save(name, url, credentials).await
    }
    async fn remove(&self, name: &str) -> Result<bool, Error> {
        (**self).remove(name).await
    }
}

/// The tokens of every server signed in to, in one owner-only JSON file, by server name. A
/// server's tokens are kept with its URL; when the URL changes they are not used.
#[derive(Clone, Debug)]
pub struct Tokens {
    path: Arc<PathBuf>,
    // One writer at a time within the process; the file is replaced whole.
    lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    #[serde(default)]
    servers: BTreeMap<String, Entry>,
}

#[derive(Deserialize, Serialize)]
struct Entry {
    url: String,
    credentials: StoredCredentials,
}

impl Tokens {
    /// Tokens kept at `path`, which need not exist yet.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Arc::new(path.into()),
            lock: Arc::default(),
        }
    }

    /// Where they are kept.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether there are tokens for `name` at `url`.
    pub fn signed_in(&self, name: &str, url: &str) -> bool {
        self.read().is_ok_and(|saved| {
            saved
                .servers
                .get(name)
                .is_some_and(|e| e.url == url && e.credentials.token_response.is_some())
        })
    }

    fn read(&self) -> io::Result<Saved> {
        match std::fs::read(&*self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Saved::default()),
            Err(e) => Err(e),
        }
    }

    fn write(&self, saved: &Saved) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(saved).map_err(io::Error::other)?;
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&tmp)?;
            std::io::Write::write_all(&mut file, &bytes)?;
        }
        std::fs::rename(&tmp, &*self.path)
    }
}

#[manifatura_agent::async_trait]
impl TokenStore for Tokens {
    async fn load(&self, name: &str, url: &str) -> Result<Option<StoredCredentials>, Error> {
        Ok(self
            .read()?
            .servers
            .get(name)
            .filter(|e| e.url == url)
            .map(|e| e.credentials.clone()))
    }

    async fn save(
        &self,
        name: &str,
        url: &str,
        credentials: StoredCredentials,
    ) -> Result<(), Error> {
        let _g = self.lock.lock().await;
        let mut saved = self.read()?;
        saved.servers.insert(
            name.to_owned(),
            Entry {
                url: url.to_owned(),
                credentials,
            },
        );
        Ok(self.write(&saved)?)
    }

    async fn remove(&self, name: &str) -> Result<bool, Error> {
        let _g = self.lock.lock().await;
        let mut saved = self.read()?;
        let had = saved.servers.remove(name).is_some();
        if had {
            self.write(&saved)?;
        }
        Ok(had)
    }
}

/// One server's tokens in a [`TokenStore`], as rmcp's credential store.
struct ServerTokens<S> {
    tokens: S,
    name: String,
    url: String,
}

fn store_error(e: Error) -> AuthError {
    AuthError::CredentialStoreError(e.to_string())
}

#[manifatura_agent::async_trait]
impl<S: TokenStore + 'static> CredentialStore for ServerTokens<S> {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.tokens
            .load(&self.name, &self.url)
            .await
            .map_err(store_error)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.tokens
            .save(&self.name, &self.url, credentials)
            .await
            .map_err(store_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.tokens
            .remove(&self.name)
            .await
            .map(|_| ())
            .map_err(store_error)
    }
}

fn server_tokens<S: TokenStore + Clone>(tokens: &S, name: &str, url: &str) -> ServerTokens<S> {
    ServerTokens {
        tokens: tokens.clone(),
        name: name.to_owned(),
        url: url.to_owned(),
    }
}

fn url_of<'a>(name: &str, config: &'a ServerConfig) -> Result<&'a str, Error> {
    match (&config.url, &config.command) {
        (Some(url), None) => Ok(url),
        (None, Some(_)) => Err(Error(format!(
            "mcp {name}: only servers reached at a URL sign in; this one runs a command"
        ))),
        (None, None) => Err(Error(format!(
            "mcp {name}: missing server URL; set `url` under [mcp.{name}], outside its oauth table"
        ))),
        (Some(_), Some(_)) => Err(Error(format!(
            "mcp {name}: give a command or a url, not both"
        ))),
    }
}

/// An authorization manager for `name`, with its tokens from `tokens`; `None` when it has none.
pub(crate) async fn manager<S: TokenStore + Clone + 'static>(
    name: &str,
    config: &ServerConfig,
    tokens: &S,
) -> Result<Option<AuthorizationManager>, Error> {
    let Ok(url) = url_of(name, config) else {
        return Ok(None);
    };
    let signed_in = tokens
        .load(name, url)
        .await?
        .is_some_and(|c| c.token_response.is_some());
    if !signed_in {
        return Ok(None);
    }
    crate::install_tls();
    let fail = |e: AuthError| Error(format!("mcp {name}: signing in: {e}"));
    let mut manager = AuthorizationManager::new(url).await.map_err(fail)?;
    manager.set_credential_store(server_tokens(tokens, name, url));
    Ok(manager
        .initialize_from_store()
        .await
        .map_err(fail)?
        .then_some(manager))
}

/// Starts signing in to `name`: finds its authorization server, registers `client_name` with
/// it unless the config gives a `client_id`, and listens on a loopback port for the browser to
/// come back. Open [`Login::url`], then [`Login::finish`].
pub async fn login<S: TokenStore + Clone + 'static>(
    name: &str,
    config: &ServerConfig,
    tokens: &S,
    client_name: &str,
) -> Result<Login, Error> {
    let url = url_of(name, config)?;
    let path = config.oauth.redirect_path.as_deref().unwrap_or(CALLBACK);
    validate_redirect_path(path)?;
    crate::install_tls();
    let fail = |e: AuthError| Error(format!("mcp {name}: signing in: {e}"));
    let listener = TcpListener::bind(("127.0.0.1", config.oauth.callback_port.unwrap_or(0)))
        .await
        .map_err(|e| Error(format!("mcp {name}: cannot listen for the sign-in: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| Error(format!("mcp {name}: {e}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}{path}");
    let mut manager = AuthorizationManager::new(url).await.map_err(fail)?;
    let metadata = manager.resolve_metadata().await.map_err(|e| {
        Error(format!(
            "mcp {name}: the server does not say how to sign in to it ({e})"
        ))
    })?;
    let needs_client_identity = config.oauth.client_id.is_none()
        && config.oauth.client_metadata_url.is_none()
        && metadata.metadata.registration_endpoint.is_none();
    manager.set_metadata(metadata.metadata);
    manager.set_credential_store(server_tokens(tokens, name, url));
    let mut request = AuthorizationRequest::new(&redirect_uri).with_client_name(client_name);
    if let Some(id) = &config.oauth.client_id {
        request = request.with_preregistered_client(id);
    }
    if let Some(url) = &config.oauth.client_metadata_url {
        let parsed = reqwest::Url::parse(url).ok().filter(|u| {
            u.scheme() == "https"
                && u.host().is_some()
                && u.path() != "/"
                && u.fragment().is_none()
                && u.username().is_empty()
                && u.password().is_none()
        });
        if parsed.is_none() {
            return Err(Error(format!(
                "mcp {name}: oauth.client_metadata_url must be an HTTPS document URL"
            )));
        }
        request = request.with_client_metadata_url(url);
    }
    if !config.oauth.scopes.is_empty() {
        request = request.with_scopes(config.oauth.scopes.iter());
    }
    let session = AuthorizationSession::new(manager, request)
        .await
        .map_err(|(_, e)| {
            if needs_client_identity && matches!(e, AuthError::RegistrationFailed(_)) {
                Error(format!("mcp {name}: no dynamic registration endpoint; configure oauth.client_metadata_url for CIMD or an approved oauth.client_id"))
            } else {
                fail(e)
            }
        })?;
    let state = reqwest::Url::parse(session.get_authorization_url())
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.into_owned())
        })
        .ok_or_else(|| Error(format!("mcp {name}: the sign-in address has no state")))?;
    let (paste, pasted) = mpsc::unbounded_channel();
    Ok(Login {
        name: name.to_owned(),
        session,
        listener,
        redirect_uri,
        state,
        paste,
        pasted,
    })
}

/// A sign-in in progress, from [`login`].
pub struct Login {
    name: String,
    session: AuthorizationSession,
    listener: TcpListener,
    redirect_uri: String,
    state: String,
    paste: mpsc::UnboundedSender<String>,
    pasted: mpsc::UnboundedReceiver<String>,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// The address to open in the browser.
    pub fn url(&self) -> &str {
        self.session.get_authorization_url()
    }

    /// Where to hand in the address the browser ended on, when it cannot reach this machine.
    pub fn paste(&self) -> Paste {
        Paste {
            state: self.state.clone(),
            redirect_uri: self.redirect_uri.clone(),
            send: self.paste.clone(),
        }
    }

    /// Waits (up to 10 minutes) for the browser to come back, or for a pasted address, and
    /// saves the tokens.
    pub async fn finish(mut self) -> Result<(), Error> {
        let name = self.name.clone();
        let back = tokio::time::timeout(LOGIN_TIMEOUT, async {
            tokio::select! {
                r = wait_callback(&self.listener, &self.redirect_uri, &self.state) => r.map(|(url, sock)| (url, Some(sock))),
                Some(url) = self.pasted.recv() => Ok((url, None)),
            }
        })
        .await
        .map_err(|_| Error(format!("mcp {name}: the sign-in timed out")))?;
        let (url, sock) = back.map_err(Error)?;
        let done = self
            .session
            .handle_callback_url(&url)
            .await
            .map(|_| ())
            .map_err(|e| Error(format!("mcp {name}: signing in: {e}")));
        if let Some(mut sock) = sock {
            let page = if done.is_ok() {
                "Signed in. You can close this tab."
            } else {
                "Signing in failed. Return to the terminal for details."
            };
            respond(&mut sock, if done.is_ok() { 200 } else { 500 }, page).await;
        }
        done
    }
}

/// Hands a sign-in the address the browser ended on, from [`Login::paste`].
#[derive(Clone, Debug)]
pub struct Paste {
    state: String,
    redirect_uri: String,
    send: mpsc::UnboundedSender<String>,
}

impl Paste {
    /// Finishes the sign-in with `url`. An error means it is not this sign-in's answer, so the
    /// user can paste again.
    pub fn submit(&self, url: &str) -> Result<(), Error> {
        let url = url.trim();
        let parsed = reqwest::Url::parse(url)
            .ok()
            .filter(|u| {
                u.as_str()
                    .split_once('?')
                    .is_some_and(|(base, _)| base == self.redirect_uri)
            })
            .ok_or_else(|| {
                Error::new("that is not the address the browser was sent to after signing in")
            })?;
        let state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned());
        if state.as_deref() != Some(self.state.as_str()) {
            return Err(Error::new("that address is from another sign-in"));
        }
        if let Some((_, error)) = parsed.query_pairs().find(|(k, _)| k == "error") {
            return Err(Error(format!("the sign-in failed: {error}")));
        }
        self.send
            .send(url.to_owned())
            .map_err(|_| Error::new("the sign-in has already finished"))
    }
}

/// Waits at the registered path with our `state`; other paths get a 404.
async fn wait_callback(
    listener: &TcpListener,
    redirect_uri: &str,
    state: &str,
) -> Result<(String, TcpStream), String> {
    let base = reqwest::Url::parse(redirect_uri).map_err(|e| e.to_string())?;
    loop {
        let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let target = read_target(&mut sock).await;
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        if path != base.path() {
            respond(&mut sock, 404, "Not found.").await;
            continue;
        }
        let mut parsed = base.clone();
        parsed.set_query(Some(query));
        let q = |key: &str| {
            parsed
                .query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        };
        if q("state").as_deref() != Some(state) {
            respond(&mut sock, 400, "This sign-in link has expired.").await;
            continue;
        }
        if let Some(error) = q("error") {
            respond(
                &mut sock,
                400,
                "Signing in was cancelled. You can close this tab.",
            )
            .await;
            return Err(format!(
                "the sign-in failed: {error}{}",
                q("error_description")
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            ));
        }
        return Ok((parsed.into(), sock));
    }
}

/// The request target of an HTTP request line.
async fn read_target(sock: &mut TcpStream) -> String {
    let mut buf = vec![0; 16 * 1024];
    let mut n = 0;
    while n < buf.len() {
        match sock.read(&mut buf[n..]).await {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned()
}

async fn respond(sock: &mut TcpStream, status: u16, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Sign-in</title><p style=\"font:16px system-ui;margin:3em\">{text}</p>"
    );
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        400 => "Bad Request",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body.as_bytes()).await;
    let _ = sock.shutdown().await;
}
