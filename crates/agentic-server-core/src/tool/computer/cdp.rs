//! A minimal typed client for the Chrome debugging protocol (CDP) over one WebSocket.
//!
//! One task owns the socket. It sends the commands queued on a bounded channel, routes each reply to its waiting
//! caller, and answers the browser's own events itself: every paused request is continued or refused by the URL
//! policy, every frame or worker is held until the browser confirms request interception in it, and a popup page is
//! closed. Nothing is queued for later, so no event channel exists. Only the commands this tool uses are typed.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use url::Url;

use super::browser_events::{BrowserEvents, OwnedContexts, PageIdentity, UrlPolicy};
use super::responder::Responder;

/// Largest message the browser may send; a JPEG screenshot is at most a few MiB as base64.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Commands waiting to be written to the socket.
const COMMAND_QUEUE: usize = 16;
/// Commands written and still waiting for their reply.
const MAX_PENDING: usize = 64;
/// The largest message id: the protocol takes a 32-bit integer id, and Chrome answers any other with an error that
/// carries no id.
const MAX_MESSAGE_ID: u64 = 2_147_483_647;

/// Why a browser command did not produce its result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CdpError {
    #[error("browser endpoint discovery failed: {0}")]
    Discovery(String),
    #[error("browser endpoint named a WebSocket URL on another host or port")]
    ForeignEndpoint,
    #[error("could not connect to the browser: {0}")]
    Connect(String),
    #[error("browser command {method} failed: {message}")]
    Protocol { method: &'static str, message: String },
    #[error("browser command {0} timed out")]
    Timeout(&'static str),
    #[error("browser connection closed")]
    Closed,
    #[error("the browser stopped responding; the session will be replaced")]
    Unresponsive,
    #[error("browser returned an unexpected reply to {0}")]
    Decode(&'static str),
}

/// Message ids, shared by the callers and the connection task's own commands. A reply whose id has no waiting caller
/// answers the task's own command, and goes to its [`Responder`].
#[derive(Clone, Debug, Default)]
pub(super) struct MessageIds(pub(super) Arc<AtomicU64>);

impl MessageIds {
    /// The next id, from 1 to [`MAX_MESSAGE_ID`], wrapping.
    pub(super) fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) % MAX_MESSAGE_ID + 1
    }
}

/// A CDP command and the shape of its result.
pub(crate) trait CdpCommand: Serialize + Sync {
    const METHOD: &'static str;
    type Response: DeserializeOwned;
}

/// A command result with no fields this tool reads.
#[derive(Debug, Deserialize)]
pub(crate) struct Empty {}

struct Outgoing {
    id: u64,
    method: &'static str,
    text: String,
    reply: oneshot::Sender<Result<Value, CdpError>>,
}

/// One WebSocket to the browser and the task that owns it. Dropping it stops the task, which closes the socket;
/// a browser context created with `disposeOnDetach` closes with it.
pub(crate) struct CdpConnection {
    outgoing: mpsc::Sender<Outgoing>,
    task: Option<JoinHandle<()>>,
    ids: MessageIds,
    command_timeout: Duration,
    pub(crate) events: Arc<BrowserEvents>,
    pub(crate) identity: Arc<PageIdentity>,
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// How to reach the browser.
#[derive(Clone)]
pub(crate) struct CdpEndpoint {
    pub(crate) url: Url,
    pub(crate) auth_token: Option<String>,
    /// TLS settings for a `wss://` socket, built once when the configuration is read.
    pub(crate) tls: Arc<rustls::ClientConfig>,
}

impl CdpEndpoint {
    /// An endpoint whose TLS trusts the public web roots and the system's own, with the `ring` provider chosen
    /// explicitly: the workspace builds rustls with two providers, so it cannot pick one itself and would panic.
    ///
    /// # Errors
    /// [`CdpError::Connect`] when the TLS settings cannot be built.
    pub(crate) fn new(url: Url, auth_token: Option<String>) -> Result<Self, CdpError> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let native = rustls_native_certs::load_native_certs();
        let (added, _) = roots.add_parsable_certificates(native.certs);
        tracing::debug!(added, "system certificates trusted for the computer browser endpoint");
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| CdpError::Connect("TLS settings".to_owned()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            url,
            auth_token,
            tls: Arc::new(tls),
        })
    }
}

impl CdpConnection {
    /// Connects to the browser, resolving an `http(s)` endpoint through `/json/version` first.
    ///
    /// # Errors
    /// [`CdpError`] when discovery, the handshake, or the endpoint's host check fails. Messages never include the
    /// token.
    /// With `watch`, the connection is the pool's watcher: it answers for every new page and shared or service worker
    /// of the browser on behalf of the sessions whose contexts `watch` holds. Without it, it is a session's.
    pub(crate) async fn connect(
        endpoint: &CdpEndpoint,
        client: &reqwest::Client,
        policy: UrlPolicy,
        command_timeout: Duration,
        watch: Option<Arc<OwnedContexts>>,
    ) -> Result<Self, CdpError> {
        let socket_url = match endpoint.url.scheme() {
            "ws" | "wss" => endpoint.url.clone(),
            _ => discover(endpoint, client, command_timeout).await?,
        };
        let mut request = socket_url
            .as_str()
            .into_client_request()
            .map_err(|_| CdpError::Connect("invalid endpoint URL".to_owned()))?;
        if let Some(token) = &endpoint.auth_token {
            let value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| CdpError::Connect("invalid token".to_owned()))?;
            request.headers_mut().insert("authorization", value);
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (socket, _) = tokio::time::timeout(
            command_timeout,
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(config),
                true,
                Some(Connector::Rustls(Arc::clone(&endpoint.tls))),
            ),
        )
        .await
        .map_err(|_| CdpError::Timeout("connect"))?
        .map_err(|error| CdpError::Connect(connect_error_kind(&error)))?;
        let (outgoing, commands) = mpsc::channel(COMMAND_QUEUE);
        let events = Arc::new(BrowserEvents::default());
        let identity = Arc::new(PageIdentity::default());
        let ids = MessageIds::default();
        let responder = match watch {
            Some(contexts) => Responder::watcher(policy, Arc::clone(&events), contexts, ids.clone()),
            None => Responder::session(policy, Arc::clone(&events), Arc::clone(&identity), ids.clone()),
        };
        let task = tokio::spawn(run_connection(socket, commands, responder));
        Ok(Self {
            outgoing,
            task: Some(task),
            ids,
            command_timeout,
            events,
            identity,
        })
    }

    /// Sends one command, on the page session when `session_id` is set, and waits for its result.
    ///
    /// # Errors
    /// [`CdpError`] when the browser refuses the command, the reply does not decode, the connection closes, or no
    /// reply arrives within the command timeout.
    pub(crate) async fn call<C: CdpCommand>(
        &self,
        session_id: Option<&str>,
        params: &C,
    ) -> Result<C::Response, CdpError> {
        let id = self.ids.next();
        let text = encode(id, C::METHOD, session_id, params).ok_or(CdpError::Decode(C::METHOD))?;
        let (reply, response) = oneshot::channel();
        let outgoing = Outgoing {
            id,
            method: C::METHOD,
            text,
            reply,
        };
        let exchange = async {
            self.outgoing.send(outgoing).await.map_err(|_| CdpError::Closed)?;
            response.await.map_err(|_| CdpError::Closed)?
        };
        let value = tokio::time::timeout(self.command_timeout, exchange)
            .await
            .map_err(|_| {
                // A page that does not answer in time is hung (a busy script, say): the session is retired.
                self.events.mark_unresponsive();
                CdpError::Timeout(C::METHOD)
            })??;
        serde_json::from_value(value).map_err(|_| CdpError::Decode(C::METHOD))
    }

    /// Stops the connection and waits briefly for its task to end.
    pub(crate) async fn close(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

/// The handshake failure's kind, without the URL or headers that may carry credentials.
fn connect_error_kind(error: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::Http(response) => format!("HTTP {}", response.status()),
        Error::Io(error) => error.kind().to_string(),
        Error::Tls(_) => "TLS error".to_owned(),
        Error::Url(_) => "invalid endpoint URL".to_owned(),
        _ => "handshake failed".to_owned(),
    }
}

#[derive(Deserialize)]
struct VersionInfo {
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: String,
}

/// The browser's WebSocket URL from `/json/version`, which must keep the endpoint's host and port.
async fn discover(endpoint: &CdpEndpoint, client: &reqwest::Client, timeout: Duration) -> Result<Url, CdpError> {
    let mut version_url = endpoint.url.clone();
    version_url.set_query(None);
    let path = format!("{}/json/version", version_url.path().trim_end_matches('/'));
    version_url.set_path(&path);
    let mut request = client.get(version_url).timeout(timeout);
    if let Some(token) = &endpoint.auth_token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(|error| {
        CdpError::Discovery(
            if error.is_timeout() {
                "timed out"
            } else {
                "request failed"
            }
            .into(),
        )
    })?;
    if !response.status().is_success() {
        return Err(CdpError::Discovery(format!("HTTP {}", response.status())));
    }
    let body = response
        .bytes()
        .await
        .map_err(|_| CdpError::Discovery("unreadable /json/version body".into()))?;
    let info: VersionInfo =
        serde_json::from_slice(&body).map_err(|_| CdpError::Discovery("unexpected /json/version body".into()))?;
    let socket_url =
        Url::parse(&info.web_socket_debugger_url).map_err(|_| CdpError::Discovery("invalid WebSocket URL".into()))?;
    if socket_url.host_str() != endpoint.url.host_str() {
        return Err(CdpError::ForeignEndpoint);
    }
    // Chrome names the socket after the request's `Host` header, as `ws://`. Behind a TLS proxy that is the proxy's
    // host on plain `ws`, so an `https` endpoint's socket is the same URL on `wss` at the endpoint's port.
    let mut socket_url = socket_url;
    match (endpoint.url.scheme(), socket_url.scheme()) {
        ("https", "ws" | "wss") => {
            socket_url
                .set_scheme("wss")
                .and_then(|()| socket_url.set_port(endpoint.url.port()))
                .map_err(|()| CdpError::Discovery("invalid WebSocket URL".into()))?;
        }
        ("http", "ws") if socket_url.port_or_known_default() == endpoint.url.port_or_known_default() => {}
        _ => return Err(CdpError::ForeignEndpoint),
    }
    Ok(socket_url)
}

#[derive(Serialize)]
struct Envelope<'a, P> {
    id: u64,
    method: &'a str,
    params: &'a P,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

pub(super) fn encode<P: Serialize>(id: u64, method: &str, session_id: Option<&str>, params: &P) -> Option<String> {
    serde_json::to_string(&Envelope {
        id,
        method,
        params,
        session_id,
    })
    .ok()
}

#[derive(Deserialize)]
pub(super) struct Incoming {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<ProtocolError>,
    pub(super) method: Option<String>,
    #[serde(default)]
    pub(super) params: Value,
    #[serde(rename = "sessionId")]
    pub(super) session_id: Option<String>,
}

#[derive(Deserialize)]
struct ProtocolError {
    #[serde(default)]
    message: String,
}

/// Where a command's reply goes.
type Reply = oneshot::Sender<Result<Value, CdpError>>;
/// Commands written and waiting for a reply, by id, with their method for error messages.
type Pending = HashMap<u64, (&'static str, Reply)>;

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The connection task: writes queued commands, routes replies, and answers browser events in place.
async fn run_connection(socket: Socket, mut commands: mpsc::Receiver<Outgoing>, mut responder: Responder) {
    let (mut sink, mut stream) = socket.split();
    let mut pending: Pending = HashMap::new();
    loop {
        tokio::select! {
            () = responder.events.retired() => break,
            command = commands.recv() => {
                let Some(command) = command else { break };
                // A caller that timed out dropped its reply channel; its entry waits for a reply that may never come.
                pending.retain(|_, (_, reply)| !reply.is_closed());
                if pending.len() >= MAX_PENDING {
                    let _ = command.reply.send(Err(CdpError::Protocol {
                        method: command.method,
                        message: "too many commands in flight".to_owned(),
                    }));
                    continue;
                }
                pending.insert(command.id, (command.method, command.reply));
                if sink.send(Message::Text(Utf8Bytes::from(command.text))).await.is_err() {
                    break;
                }
            }
            message = stream.next() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Binary(bytes))) => match Utf8Bytes::try_from(bytes) {
                        Ok(text) => text,
                        Err(_) => continue,
                    },
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                };
                let Ok(incoming) = serde_json::from_str::<Incoming>(text.as_str()) else { continue };
                let replies = match incoming.id {
                    Some(id) => match pending.remove(&id) {
                        Some((method, reply)) => {
                            let result = match (incoming.result, incoming.error) {
                                (_, Some(error)) => Err(CdpError::Protocol { method, message: error.message }),
                                (Some(result), None) => Ok(result),
                                (None, None) => Ok(Value::Object(serde_json::Map::new())),
                            };
                            let _ = reply.send(result);
                            continue;
                        }
                        // A reply to the task's own command.
                        None => responder.answered(id, incoming.error.is_none()),
                    },
                    None => responder.answer(&incoming),
                };
                let mut sent = true;
                for reply in replies {
                    sent = sink.send(Message::Text(Utf8Bytes::from(reply))).await.is_ok();
                    if !sent {
                        break;
                    }
                }
                if !sent {
                    break;
                }
            }
        }
    }
    responder.closed();
    for (_, (_, reply)) in pending.drain() {
        let _ = reply.send(Err(CdpError::Closed));
    }
    let _ = sink.close().await;
}
