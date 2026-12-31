//! Authenticated ACP v1 over WebSocket and Streamable HTTP.

mod streamable;

use super::{
    serve_connection, Conn, RemoteAttachment, RemoteScope, MAX_FRAME_BYTES, SHUTDOWN_GRACE,
};
use crate::config::Loaded;
use crate::{build_engine_with, permitted_workspace, EngineOptions, HarnessError};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::FromRequestParts;
use axum::http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, ORIGIN, TRANSFER_ENCODING, WWW_AUTHENTICATE,
};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::SinkExt;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_CONNECTIONS: u32 = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT: Duration = Duration::from_secs(20);
const CHANNEL_SLOTS: usize = 2;
const MAX_REQUEST_IDS: usize = 16_384;
const MAX_OUTSTANDING: usize = 64;
const MAX_OUTSTANDING_BYTES: usize = 16 * 1024 * 1024;
const MAX_QUEUED_UPDATES: usize = 8_192;
const MAX_QUEUED_UPDATE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MESSAGES_PER_SECOND: usize = 256;
const MAX_TOKEN_BYTES: usize = 128;

struct Listener {
    loaded: Arc<Loaded>,
    home: PathBuf,
    scope: Arc<RemoteScope>,
    token_hash: [u8; 32],
    http: Mutex<HashMap<Uuid, Arc<streamable::Client>>>,
    clients: Arc<Semaphore>,
    posts: Semaphore,
    stop: CancellationToken,
}

fn config(message: impl Into<String>) -> HarnessError {
    HarnessError::Config(message.into())
}

/// Start the explicit listener. Cleartext binds are loopback-only.
pub async fn serve_remote(
    loaded: Loaded,
    home: PathBuf,
    bind: SocketAddr,
    token_file: PathBuf,
    tls: Option<(PathBuf, PathBuf)>,
) -> Result<(), HarnessError> {
    if loaded
        .config
        .agent
        .context
        .as_ref()
        .is_some_and(|c| c.private_memory)
    {
        return Err(config(
            "[agent.context] private_memory is unavailable over remote ACP",
        ));
    }
    if tls.is_none() && !bind.ip().is_loopback() {
        return Err(config("Remote ACP requires TLS on non-loopback listeners"));
    }

    let workspace = loaded
        .config
        .grants
        .workspace
        .as_ref()
        .ok_or_else(|| config("Remote ACP requires an explicit grants.workspace"))?;
    let workspace = permitted_workspace(&loaded, workspace)?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    crate::private::create_dir_all(&home)?;
    let home = home.canonicalize()?;
    let state = home.metadata()?;
    if state.uid() != uid || state.mode() & 0o077 != 0 {
        return Err(config("Remote ACP requires an owner-only state home"));
    }
    if workspace.starts_with(&home) || home.starts_with(&workspace) {
        return Err(config(
            "Remote ACP state home and workspace must be disjoint",
        ));
    }
    let config_path = loaded.config_file.canonicalize()?;
    if config_path.starts_with(&workspace) {
        return Err(config(
            "Remote ACP configuration must be outside the workspace",
        ));
    }
    let cfg = &loaded.config;
    if cfg.delegation.as_ref().is_some_and(|d| d.enabled)
        || cfg.jobs_config().is_some()
        || cfg.grants.tools.iter().any(|tool| {
            matches!(
                tool.as_str(),
                "delegate"
                    | "delegate_group"
                    | "child_start"
                    | "child_status"
                    | "child_wait"
                    | "child_cancel"
            )
        })
    {
        return Err(config(
            "Remote ACP cannot use delegation or background command jobs",
        ));
    }
    if cfg.trusted_launch.is_some() {
        return Err(config("Remote ACP does not support [trusted_launch]"));
    }
    if cfg.grants_commands() {
        return Err(config(
            "Remote ACP does not support foreground run_command grants",
        ));
    }

    let token = crate::tls::private_bytes(
        &token_file,
        Some(&workspace),
        MAX_TOKEN_BYTES + 2,
        "bearer token",
    )?;
    let token = token.strip_suffix(b"\n").unwrap_or(&token);
    let token = token.strip_suffix(b"\r").unwrap_or(token);
    if !(32..=MAX_TOKEN_BYTES).contains(&token.len())
        || !token
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(b))
    {
        return Err(config(
            "Remote ACP token must contain 32 to 128 bearer characters",
        ));
    }
    let token_hash = Sha256::digest(token).into();
    let tls = tls
        .map(|(cert, key)| crate::tls::acceptor(Some(&workspace), &cert, &key, true))
        .transpose()?;
    build_engine_with(
        &loaded,
        &home,
        Arc::new(crate::events::NullSink),
        EngineOptions::default(),
    )?;

    crate::skill_sync::on_start(&loaded, &CancellationToken::new()).await?;
    let listener = TcpListener::bind(bind).await?;
    let local = listener.local_addr()?;
    let scheme = if tls.is_some() { "wss" } else { "ws" };
    let state = Arc::new(Listener {
        loaded: Arc::new(loaded),
        home,
        scope: Arc::new(RemoteScope {
            workspace,
            attachments: Mutex::new(HashMap::new()),
        }),
        token_hash,
        http: Mutex::new(HashMap::new()),
        clients: Arc::new(Semaphore::new(MAX_CONNECTIONS as usize)),
        posts: Semaphore::new(MAX_CONNECTIONS as usize),
        stop: CancellationToken::new(),
    });
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS as usize));
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    eprintln!("acp websocket: listening on {scheme}://{local}/acp");
    let http = if tls.is_some() { "https" } else { "http" };
    eprintln!("acp http: listening on {http}://{local}/acp");
    let result = loop {
        let accepted = tokio::select! {
            _ = &mut interrupt => break Ok(()),
            _ = terminate.recv() => break Ok(()),
            accepted = listener.accept() => accepted,
        };
        let (socket, _) = match accepted {
            Ok(socket) => socket,
            Err(error) => break Err(error),
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let state = state.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let permit = Arc::new(permit);
            if let Some(acceptor) = tls {
                let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(socket));
                if let Ok(Ok(stream)) = handshake.await {
                    serve_http(stream, state, permit).await;
                }
            } else {
                serve_http(socket, state, permit).await;
            }
        });
    };
    drop(listener);
    state.stop.cancel();
    // Wait for both physical sockets and logical ACP connections to drain.
    if tokio::time::timeout(SHUTDOWN_GRACE + HANDSHAKE_TIMEOUT + WRITE_TIMEOUT, async {
        let _sockets = permits.acquire_many(MAX_CONNECTIONS).await;
        let _clients = state.clients.acquire_many(MAX_CONNECTIONS).await;
    })
    .await
    .is_err()
    {
        return Err(HarnessError::Io(
            "Remote ACP shutdown did not drain all connections".into(),
        ));
    }
    result.map_err(Into::into)
}

async fn serve_http(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    state: Arc<Listener>,
    permit: Arc<OwnedSemaphorePermit>,
) {
    let stop = state.stop.clone();
    let first = Arc::new(Notify::new());
    let started = first.clone();
    let service = hyper::service::service_fn(move |request: Request<Incoming>| {
        started.notify_one();
        let version = request.version();
        let state = state.clone();
        let permit = permit.clone();
        async move {
            let mut response = dispatch(request, state, permit).await;
            if version != hyper::Version::HTTP_2
                && response.status() != StatusCode::SWITCHING_PROTOCOLS
            {
                response
                    .headers_mut()
                    .insert(CONNECTION, axum::http::HeaderValue::from_static("close"));
            }
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HANDSHAKE_TIMEOUT)
        .max_headers(32)
        .max_buf_size(16 * 1024);
    builder
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(64)
        .max_header_list_size(16 * 1024)
        .keep_alive_interval(HEARTBEAT)
        .keep_alive_timeout(HEARTBEAT);
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    // Protocol detection happens before the HTTP/1 header deadline starts.
    let idle = async {
        if tokio::time::timeout(HANDSHAKE_TIMEOUT, first.notified())
            .await
            .is_ok()
        {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        _ = stop.cancelled() => {}
        _ = idle => {}
        _ = connection => {}
    }
}

async fn dispatch(
    request: Request<Incoming>,
    state: Arc<Listener>,
    permit: Arc<OwnedSemaphorePermit>,
) -> Response {
    let (mut parts, body) = request.into_parts();
    if parts.uri.path() != "/acp"
        || (parts.version != hyper::Version::HTTP_2
            && (parts.uri.scheme().is_some() || parts.uri.authority().is_some()))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if parts.uri.query().is_some()
        || (parts.method != Method::POST
            && (parts.headers.contains_key(TRANSFER_ENCODING)
                || parts
                    .headers
                    .get(CONTENT_LENGTH)
                    .is_some_and(|length| length != "0")))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if parts.headers.contains_key(ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut headers = parts.headers.get_all(AUTHORIZATION).iter();
    let authorization = headers.next().map(|h| h.as_bytes());
    if headers.next().is_some()
        || !authorization.is_some_and(|header| {
            let Some((scheme, token)) = header.split_at_checked(7) else {
                return false;
            };
            scheme.eq_ignore_ascii_case(b"Bearer ")
                && (32..=MAX_TOKEN_BYTES).contains(&token.len())
                && state
                    .token_hash
                    .ct_eq(Sha256::digest(token).as_slice())
                    .into()
        })
    {
        return (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, "Bearer")]).into_response();
    }
    if !parts.headers.contains_key(hyper::header::UPGRADE) {
        if parts.version != hyper::Version::HTTP_2 {
            return StatusCode::HTTP_VERSION_NOT_SUPPORTED.into_response();
        }
        return streamable::handle(state, parts, body)
            .await
            .unwrap_or_else(|status| status.into_response());
    }
    let Ok(client) = state.clients.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade,
        Err(error) => return error.into_response(),
    };
    let id = Uuid::new_v4();
    let mut response = upgrade
        .read_buffer_size(16 * 1024)
        .write_buffer_size(16 * 1024)
        .max_write_buffer_size(MAX_FRAME_BYTES + 32 * 1024)
        .max_frame_size(MAX_FRAME_BYTES)
        .max_message_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = (permit, client);
            serve_socket(socket, state, id).await;
        });
    response
        .headers_mut()
        .insert("acp-connection-id", id.to_string().parse().unwrap());
    response
}

async fn serve_socket(socket: WebSocket, listener: Arc<Listener>, id: Uuid) {
    let (to_acp, from_socket) = mpsc::channel(CHANNEL_SLOTS);
    let (to_socket, from_acp) = mpsc::channel(CHANNEL_SLOTS);
    let wire = new_wire(&listener);
    let driver = drive_socket(socket, to_acp, from_acp, wire.clone());
    let agent = run_agent(&listener, id, wire, from_socket, to_socket);
    tokio::join!(driver, agent);
}

fn new_wire(listener: &Listener) -> Arc<Wire> {
    Arc::new(Wire {
        cancel: listener.stop.child_token(),
        updates: Mutex::new(QueuedUpdates::default()),
        capacity: Notify::new(),
        turns: Mutex::new(ActiveTurns::default()),
    })
}

async fn run_agent(
    listener: &Listener,
    id: Uuid,
    wire: Arc<Wire>,
    from_socket: mpsc::Receiver<String>,
    to_socket: mpsc::Sender<String>,
) {
    let recv = futures::stream::unfold(from_socket, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|line| (Ok::<_, io::Error>(line), receiver))
    });
    let send = futures::sink::unfold(to_socket, |sender, line: String| async move {
        sender
            .send(line)
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok::<_, io::Error>(sender)
    });
    let attachment = RemoteAttachment {
        id,
        scope: listener.scope.clone(),
        wire: wire.clone(),
    };
    let _ = serve_connection(
        listener.loaded.clone(),
        listener.home.clone(),
        agent_client_protocol::Lines::new(Box::pin(send), Box::pin(recv)),
        super::Surface::Remote(attachment),
    )
    .await;
}

async fn drive_socket(
    mut socket: WebSocket,
    to_acp: mpsc::Sender<String>,
    mut from_acp: mpsc::Receiver<String>,
    wire: Arc<Wire>,
) {
    let init_at = Instant::now() + INITIALIZE_TIMEOUT;
    let mut heartbeats = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeats.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut awaits_pong = false;
    let mut requests = Requests::default();
    let mut rate_reset = Instant::now() + Duration::from_secs(1);
    let mut frame_count = 0;
    loop {
        let response = tokio::select! {
            _ = wire.cancel.cancelled() => break,
            _ = tokio::time::sleep_until(init_at), if !requests.initialized => break,
            _ = heartbeats.tick() => {
                if awaits_pong { break; }
                awaits_pong = true;
                Some(Message::Ping("acp".into()))
            }
            line = from_acp.recv() => {
                let Some(line) = line else { break };
                if line.len() > MAX_FRAME_BYTES { break; }
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    requests.complete(&value);
                    wire.sent(&value);
                }
                Some(Message::Text(line.into()))
            }
            message = socket.recv() => {
                let now = Instant::now();
                if now >= rate_reset {
                    rate_reset = now + Duration::from_secs(1);
                    frame_count = 0;
                }
                frame_count += 1;
                if frame_count > MAX_MESSAGES_PER_SECOND { break; }
                match message {
                Some(Ok(Message::Text(text))) => match requests.admit(text.as_str()) {
                    Admission::Forward(value) => {
                        wire.received(&value);
                        if tokio::time::timeout(WRITE_TIMEOUT, to_acp.send(value.to_string())).await
                            .ok().and_then(Result::ok).is_none()
                        {
                            break;
                        }
                        None
                    }
                    Admission::Reject(code, message) => Some(Message::Text(
                        json!({"jsonrpc":"2.0","id":null,"error":{"code":code,"message":message}})
                            .to_string().into(),
                    )),
                    Admission::Close => break,
                },
                Some(Ok(Message::Pong(payload))) => {
                    if payload.as_ref() == b"acp" { awaits_pong = false; }
                    None
                }
                Some(Ok(Message::Ping(_) | Message::Binary(_))) => None,
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                }
            },
        };
        if let Some(message) = response {
            if !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, socket.send(message)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    }
    // Cancel before closing the SDK bridge so an EOF in an approval callback
    // cannot be mistaken for a refusal followed by another model step.
    wire.cancel.cancel();
    drop(to_acp);
    drop(from_acp);
    let _ = tokio::time::timeout(WRITE_TIMEOUT, socket.close()).await;
}

#[derive(Default)]
struct Requests {
    initialize_id: Option<String>,
    initialized: bool,
    ids: HashMap<String, Option<usize>>,
    pending: usize,
    pending_bytes: usize,
}

enum Admission {
    Forward(Value),
    Reject(i32, &'static str),
    Close,
}

fn request_id(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if text.len() <= 256 => Some(value.to_string()),
        Value::Number(number) if number.is_i64() => Some(number.to_string()),
        _ => None,
    }
}

impl Requests {
    fn admit(&mut self, text: &str) -> Admission {
        let value: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(_) => return Admission::Reject(-32700, "Parse error"),
        };
        self.admit_json(value, text.len())
    }

    fn admit_json(&mut self, value: Value, size: usize) -> Admission {
        let invalid = Admission::Reject(-32600, "Invalid Request");
        let Some(object) = value.as_object() else {
            return invalid;
        };
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return invalid;
        }

        let id = match object.get("id") {
            Some(value) => match request_id(value) {
                Some(id) => Some(id),
                None => return invalid,
            },
            None => None,
        };
        if let Some(method) = object.get("method") {
            let Some(method) = method.as_str() else {
                return invalid;
            };
            if object.contains_key("result") || object.contains_key("error") {
                return invalid;
            }
            if method == "initialize" {
                if self.initialized || self.initialize_id.is_some() || id.is_none() {
                    return invalid;
                }
            } else if !self.initialized {
                return Admission::Reject(-32600, "initialize must be the first request");
            }
            if let Some(id) = id {
                if self.ids.contains_key(&id) {
                    return Admission::Reject(-32600, "request id already used on this connection");
                }
                if self.ids.len() >= MAX_REQUEST_IDS
                    || self.pending >= MAX_OUTSTANDING
                    || self.pending_bytes + size > MAX_OUTSTANDING_BYTES
                {
                    return Admission::Close;
                }
                if method == "initialize" {
                    self.initialize_id = Some(id.clone());
                }
                self.ids.insert(id, Some(size));
                self.pending += 1;
                self.pending_bytes += size;
            }
        } else if !self.initialized
            || id.is_none()
            || object.contains_key("result") == object.contains_key("error")
        {
            return invalid;
        }
        // The SDK sees the same request identity and method we validated, even
        // if a sender originally used duplicate JSON object fields.
        Admission::Forward(value)
    }

    fn complete(&mut self, value: &Value) {
        if value.get("method").is_some() {
            return;
        }
        let Some(id) = value.get("id").and_then(request_id) else {
            return;
        };
        if self.initialize_id.as_ref() == Some(&id) {
            self.initialize_id.take();
            self.initialized = value.pointer("/result/protocolVersion").is_some();
        }
        if let Some(bytes) = self.ids.get_mut(&id).and_then(Option::take) {
            self.pending -= 1;
            self.pending_bytes -= bytes;
        }
    }
}

/// The SDK accepts notifications into an unbounded internal queue. Charge
/// updates before sending and release the charge when the socket takes each
/// update in wire order. A stalled peer cannot grow that queue indefinitely.
pub(super) struct Wire {
    pub(super) cancel: CancellationToken,
    updates: Mutex<QueuedUpdates>,
    capacity: Notify,
    turns: Mutex<ActiveTurns>,
}

#[derive(Default)]
struct ActiveTurns {
    explicit: HashMap<String, CancellationToken>,
    callbacks: HashMap<String, String>,
}

#[derive(Default)]
struct QueuedUpdates {
    sizes: VecDeque<usize>,
    bytes: usize,
}

impl Wire {
    pub(super) fn start_turn(&self, session: &str) -> CancellationToken {
        let explicit = CancellationToken::new();
        self.turns
            .lock()
            .unwrap()
            .explicit
            .insert(session.into(), explicit.clone());
        explicit
    }

    pub(super) fn finish_turn(&self, session: &str) {
        let mut turns = self.turns.lock().unwrap();
        turns.explicit.remove(session);
        turns.callbacks.retain(|_, owner| owner != session);
    }

    pub(super) fn cancel_explicitly(&self, session: &str) {
        if let Some(explicit) = self.turns.lock().unwrap().explicit.get(session) {
            explicit.cancel();
        }
    }

    fn received(&self, value: &Value) {
        // Mark an accepted cancel before a following socket EOF wakes the
        // engine. An already admitted explicit cancel wins that race.
        if value.get("method").and_then(Value::as_str) == Some("session/cancel")
            && value.get("id").is_none()
        {
            if let Some(session) = value.pointer("/params/sessionId").and_then(Value::as_str) {
                self.cancel_explicitly(session);
            }
        } else if value.get("method").is_none() {
            if let Some(id) = value.get("id").and_then(request_id) {
                let mut turns = self.turns.lock().unwrap();
                if let Some(session) = turns.callbacks.remove(&id) {
                    if value
                        .pointer("/result/outcome/outcome")
                        .and_then(Value::as_str)
                        == Some("cancelled")
                    {
                        if let Some(explicit) = turns.explicit.get(&session) {
                            explicit.cancel();
                        }
                    }
                }
            }
        }
    }

    pub(super) fn notify<N: agent_client_protocol::JsonRpcNotification>(
        &self,
        cx: &Conn,
        notification: N,
    ) -> Result<(), agent_client_protocol::Error> {
        use agent_client_protocol::Error;
        if self.cancel.is_cancelled() {
            return Err(super::rpc(
                Error::internal_error(),
                "Remote ACP connection is closing",
                Value::Null,
            ));
        }
        let notification = notification.to_untyped_message()?;
        let bytes = serde_json::to_vec(&notification.params)
            .map_err(|_| {
                super::rpc(
                    Error::internal_error(),
                    "could not encode ACP notification",
                    Value::Null,
                )
            })?
            .len()
            + 128;

        let mut queue = self.updates.lock().unwrap();
        if bytes > MAX_FRAME_BYTES
            || queue.bytes + bytes > MAX_QUEUED_UPDATE_BYTES
            || queue.sizes.len() >= MAX_QUEUED_UPDATES
        {
            self.cancel.cancel();
            return Err(super::rpc(
                Error::internal_error(),
                "Remote ACP outgoing queue limit reached",
                Value::Null,
            ));
        }
        cx.send_notification(notification)?;
        queue.sizes.push_back(bytes);
        queue.bytes += bytes;
        Ok(())
    }

    /// Session history may legitimately exceed the outgoing window. The load
    /// task waits for capacity without blocking SDK request/response traffic.
    pub(super) async fn notify_replay<N: agent_client_protocol::JsonRpcNotification>(
        &self,
        cx: &Conn,
        notification: N,
    ) -> Result<(), agent_client_protocol::Error> {
        use agent_client_protocol::Error;
        let notification = notification.to_untyped_message()?;
        let bytes = serde_json::to_vec(&notification.params)
            .map_err(|_| {
                super::rpc(
                    Error::internal_error(),
                    "could not encode ACP replay notification",
                    Value::Null,
                )
            })?
            .len()
            + 128;
        if bytes > MAX_FRAME_BYTES || bytes > MAX_QUEUED_UPDATE_BYTES {
            return Err(super::rpc(
                Error::internal_error(),
                "ACP history contains an update too large to replay",
                Value::Null,
            ));
        }
        let closed = || {
            super::rpc(
                Error::internal_error(),
                "Remote ACP connection is closing",
                Value::Null,
            )
        };
        loop {
            let changed = self.capacity.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut queue = self.updates.lock().unwrap();
                if self.cancel.is_cancelled() {
                    return Err(closed());
                }
                if queue.sizes.len() < MAX_QUEUED_UPDATES
                    && queue.bytes + bytes <= MAX_QUEUED_UPDATE_BYTES
                {
                    cx.send_notification(notification)?;
                    queue.sizes.push_back(bytes);
                    queue.bytes += bytes;
                    return Ok(());
                }
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Err(closed()),
                _ = &mut changed => {}
            }
        }
    }

    fn sent(&self, value: &Value) {
        if value.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            if let (Some(id), Some(session)) = (
                value.get("id").and_then(request_id),
                value.pointer("/params/sessionId").and_then(Value::as_str),
            ) {
                let mut turns = self.turns.lock().unwrap();
                if turns.explicit.contains_key(session) {
                    turns.callbacks.insert(id, session.into());
                }
            }
            return;
        }
        if value.get("id").is_some()
            || !matches!(
                value.get("method").and_then(Value::as_str),
                Some("session/update" | "_soulsteads/goal-status")
            )
        {
            return;
        }
        let mut queue = self.updates.lock().unwrap();
        if let Some(bytes) = queue.sizes.pop_front() {
            queue.bytes -= bytes;
            drop(queue);
            self.capacity.notify_waiters();
        }
    }
}
