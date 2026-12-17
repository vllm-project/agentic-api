//! An in-process CDP (browser debugging protocol) endpoint that answers the commands the computer tool sends, for tests that must not
//! start a browser.
//!
//! Each WebSocket is one browser connection. The fake records every command it receives, can report a request to a
//! URL when the page is clicked (so the client's interception policy answers it), and can leave one method
//! unanswered to test timeouts and cancellation.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// The largest message id Chrome accepts.
const MAX_MESSAGE_ID: u64 = 2_147_483_647;

/// The bytes a fake screenshot decodes to.
pub const FAKE_SCREENSHOT_BYTES: &[u8] = b"fake-jpeg";

/// One command the fake received.
#[derive(Debug, Clone)]
pub struct ReceivedCommand {
    /// The connection it arrived on, counted from 1.
    pub connection: usize,
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

#[derive(Default)]
struct FakeState {
    connections: usize,
    commands: Vec<ReceivedCommand>,
    page_url: String,
    request_on_click: Option<String>,
    hang_on: Option<String>,
    fail_on: Option<String>,
    /// Connections open now.
    open: usize,
    /// Connections the test asked to drop.
    dropped: HashSet<usize>,
}

/// The fake endpoint; dropping it stops it.
pub struct FakeBrowser {
    url: String,
    state: Arc<Mutex<FakeState>>,
    /// Wakes every connection to check whether the test dropped it.
    drop_signal: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Drop for FakeBrowser {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeBrowser {
    /// Starts the endpoint on a local port.
    ///
    /// # Panics
    /// Panics when no local port can be bound.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fake browser");
        let url = format!(
            "ws://{}/devtools/browser/fake",
            listener.local_addr().expect("local address")
        );
        let state = Arc::new(Mutex::new(FakeState {
            page_url: "about:blank".to_owned(),
            ..FakeState::default()
        }));
        let accept_state = Arc::clone(&state);
        let drop_signal = Arc::new(Notify::new());
        let accept_signal = Arc::clone(&drop_signal);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&accept_state);
                let drop_signal = Arc::clone(&accept_signal);
                tokio::spawn(async move {
                    if let Ok(socket) = tokio_tungstenite::accept_async(stream).await {
                        serve(socket, state, drop_signal).await;
                    }
                });
            }
        });
        Self {
            url,
            state,
            drop_signal,
            task,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The endpoint's `ws://` URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Browser sessions opened so far: the browser contexts created. The pool's watcher connection opens none.
    #[must_use]
    pub fn sessions(&self) -> usize {
        self.lock()
            .commands
            .iter()
            .filter(|command| command.method == "Target.createBrowserContext")
            .count()
    }

    /// Connections open now: the pool's watcher and one per open session.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.lock().open
    }

    /// Closes connection `connection` (counted from 1; the pool's watcher is the first), as a dropped socket would.
    pub fn disconnect(&self, connection: usize) {
        self.lock().dropped.insert(connection);
        self.drop_signal.notify_waiters();
    }

    /// Every command received, in order.
    #[must_use]
    pub fn commands(&self) -> Vec<ReceivedCommand> {
        self.lock().commands.clone()
    }

    /// The methods received, in order.
    #[must_use]
    pub fn methods(&self) -> Vec<String> {
        self.lock()
            .commands
            .iter()
            .map(|command| command.method.clone())
            .collect()
    }

    /// On each mouse press, the page requests `url`, reported as a paused request before the press is answered.
    pub fn request_on_click(&self, url: &str) {
        self.lock().request_on_click = Some(url.to_owned());
    }

    /// Leaves every later `method` command unanswered.
    pub fn hang_on(&self, method: &str) {
        self.lock().hang_on = Some(method.to_owned());
    }

    /// Answers every later `method` command with a protocol error.
    pub fn fail_on(&self, method: &str) {
        self.lock().fail_on = Some(method.to_owned());
    }
}

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn serve(socket: Socket, state: Arc<Mutex<FakeState>>, drop_signal: Arc<Notify>) {
    let connection = {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        state.connections += 1;
        state.open += 1;
        state.connections
    };
    let (mut sink, stream) = socket.split();
    let dropped = async {
        loop {
            let notified = drop_signal.notified();
            if state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .dropped
                .contains(&connection)
            {
                return;
            }
            notified.await;
        }
    };
    tokio::select! {
        () = dropped => {}
        () = answer(&mut sink, stream, connection, &state) => {}
    }
    let _ = sink.close().await;
    state.lock().unwrap_or_else(PoisonError::into_inner).open -= 1;
}

type Sink = SplitSink<Socket, Message>;

async fn answer(sink: &mut Sink, mut stream: SplitStream<Socket>, connection: usize, state: &Mutex<FakeState>) {
    while let Some(Ok(message)) = stream.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(command) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        // As Chrome does: an id outside the protocol's 32-bit range is refused with an error that has no id, and the
        // command is not run.
        if !command["id"]
            .as_u64()
            .is_some_and(|id| (1..=MAX_MESSAGE_ID).contains(&id))
        {
            let refusal = json!({"error": {"code": -32600, "message": "Message must have integer 'id' property"}});
            if sink.send(Message::text(refusal.to_string())).await.is_err() {
                break;
            }
            continue;
        }
        let method = command["method"].as_str().unwrap_or_default().to_owned();
        let session_id = command["sessionId"].as_str().map(str::to_owned);
        let params = command["params"].clone();
        let (result, event, hang, fail) = {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.commands.push(ReceivedCommand {
                connection,
                method: method.clone(),
                params: params.clone(),
                session_id: session_id.clone(),
            });
            let hang = state.hang_on.as_deref() == Some(method.as_str());
            let event = (method == "Input.dispatchMouseEvent" && params["type"] == "mousePressed")
                .then(|| state.request_on_click.clone())
                .flatten()
                .map(|url| {
                    json!({"method": "Fetch.requestPaused", "sessionId": session_id,
                        "params": {"requestId": format!("request-{}", state.commands.len()), "request": {"url": url}}})
                });
            let fail = state.fail_on.as_deref() == Some(method.as_str());
            (respond(&method, &params, connection, &mut state), event, hang, fail)
        };
        if hang {
            continue;
        }
        if let Some(event) = event
            && sink.send(Message::text(event.to_string())).await.is_err()
        {
            break;
        }
        let reply = if fail {
            json!({"id": command["id"], "error": {"code": -32000, "message": "refused by the test"}})
        } else {
            json!({"id": command["id"], "result": result})
        };
        if sink.send(Message::text(reply.to_string())).await.is_err() {
            break;
        }
    }
}

fn respond(method: &str, params: &Value, connection: usize, state: &mut FakeState) -> Value {
    match method {
        "Target.createBrowserContext" => json!({"browserContextId": format!("context-{connection}")}),
        "Target.createTarget" => json!({"targetId": format!("target-{connection}")}),
        "Target.attachToTarget" => json!({"sessionId": format!("page-{connection}")}),
        "Page.navigate" => {
            params["url"]
                .as_str()
                .unwrap_or_default()
                .clone_into(&mut state.page_url);
            json!({"frameId": "frame"})
        }
        "Runtime.evaluate" => match params["expression"].as_str() {
            Some("document.readyState") => json!({"result": {"type": "string", "value": "complete"}}),
            Some("location.href") => json!({"result": {"type": "string", "value": state.page_url}}),
            _ => json!({"result": {"type": "undefined"}}),
        },
        "Page.captureScreenshot" => {
            json!({"data": base64::engine::general_purpose::STANDARD.encode(FAKE_SCREENSHOT_BYTES)})
        }
        _ => json!({}),
    }
}
