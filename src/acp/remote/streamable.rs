//! ACP Streamable HTTP. One SDK connection per initialize, independent of
//! the TCP connection(s) carrying its POSTs and SSE streams.
use super::*;
use crate::journal::{valid_session_id, SessionStore};
use axum::http::{header, request::Parts};
use axum::response::{
    sse::{Event, KeepAlive},
    Sse,
};
use std::convert::Infallible;

const CONNECTION_ID: &str = "acp-connection-id";
const SESSION_ID: &str = "acp-session-id";
const CONTROL: &str = "";

pub(super) struct Client {
    input: mpsc::Sender<String>,
    wire: Arc<Wire>,
    routes: Mutex<Routes>,
}

struct Routes {
    requests: Requests,
    replies: HashMap<String, Reply>,
    streams: HashMap<String, Stream>,
    rate_reset: Instant,
    count: usize,
}

struct Reply {
    destination: String,
    close: bool,
}

// The SDK may emit command advertisements immediately after session/new,
// before the client has had a chance to open the session stream.
struct Stream {
    tx: mpsc::Sender<String>,
    rx: Option<mpsc::Receiver<String>>,
}

impl Default for Stream {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(CHANNEL_SLOTS);
        Self { tx, rx: Some(rx) }
    }
}

impl Routes {
    fn listening(&self, key: &str) -> bool {
        self.streams.get(key).is_some_and(|s| s.rx.is_none())
    }

    fn destination(&mut self, value: &Value) -> Option<mpsc::Sender<String>> {
        self.requests.complete(value);
        if value.get("method").is_some() {
            let key = value
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                .unwrap_or(CONTROL);
            return Some(self.streams.entry(key.to_owned()).or_default().tx.clone());
        }
        let reply = self.replies.remove(&request_id(value.get("id")?)?)?;
        if reply.close && value.get("result").is_some() {
            return self
                .streams
                .remove(&reply.destination)
                .map(|stream| stream.tx);
        }
        Some(self.streams.get(&reply.destination)?.tx.clone())
    }
}

fn header(parts: &Parts, name: &str) -> Result<Option<String>, StatusCode> {
    let mut values = parts.headers.get_all(name).iter();
    let first = values
        .next()
        .map(|v| v.to_str().map(str::to_owned))
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(first)
}

fn json_response(value: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn rejected(code: i32, message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        json_response(json!({
            "jsonrpc":"2.0", "id":null, "error":{"code":code,"message":message}
        })),
    )
        .into_response()
}

pub(super) async fn handle(
    state: Arc<Listener>,
    parts: Parts,
    body: Incoming,
) -> Result<Response, StatusCode> {
    let id = header(&parts, CONNECTION_ID)?
        .map(|s| Uuid::parse_str(&s))
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let session = header(&parts, SESSION_ID)?;
    if session.as_ref().is_some_and(|s| !valid_session_id(s)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let key = session.as_deref().unwrap_or(CONTROL);
    let client = |id| {
        state
            .http
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)
    };
    match parts.method {
        Method::GET => {
            if !parts
                .headers
                .get_all(header::ACCEPT)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|s| s.split(','))
                .any(|s| s.trim().eq_ignore_ascii_case("text/event-stream"))
            {
                return Err(StatusCode::NOT_ACCEPTABLE);
            }
            let id = id.ok_or(StatusCode::BAD_REQUEST)?;
            let client = client(id)?;
            if key != CONTROL {
                let owner = state.scope.attachments.lock().unwrap().get(key).copied();
                // A load needs a stream before the SDK starts replaying.
                if owner.is_some_and(|other| other != id)
                    || (owner.is_none()
                        && !SessionStore::new(&state.home, &state.loaded.config.agent.id)
                            .path(key)
                            .is_ok_and(|p| p.is_file()))
                {
                    return Err(StatusCode::NOT_FOUND);
                }
            }
            subscribe(&client, key, state.loaded.config.limits.max_acp_sessions)
        }
        Method::DELETE if key == CONTROL => {
            let id = id.ok_or(StatusCode::BAD_REQUEST)?;
            let client = state
                .http
                .lock()
                .unwrap()
                .remove(&id)
                .ok_or(StatusCode::NOT_FOUND)?;
            client.wire.cancel.cancel();
            Ok(StatusCode::ACCEPTED.into_response())
        }
        Method::POST => {
            if !header(&parts, header::CONTENT_TYPE.as_str())?.is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap()
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            }) {
                return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            }
            let _permit = state
                .posts
                .try_acquire()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let bytes = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                axum::body::to_bytes(axum::body::Body::new(body), MAX_FRAME_BYTES),
            )
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                return Ok(rejected(-32700, "Parse error"));
            };
            if !value.is_object() {
                return Ok(rejected(-32600, "Invalid Request"));
            }
            if value["method"] == "initialize" && id.is_none() && key == CONTROL {
                initialize(state.clone(), value, bytes.len()).await
            } else {
                post(
                    client(id.ok_or(StatusCode::BAD_REQUEST)?)?.as_ref(),
                    key,
                    value,
                    bytes.len(),
                )
            }
        }
        _ => Err(StatusCode::METHOD_NOT_ALLOWED),
    }
}

async fn initialize(
    state: Arc<Listener>,
    value: Value,
    size: usize,
) -> Result<Response, StatusCode> {
    let mut requests = Requests::default();
    let Admission::Forward(value) = requests.admit_json(value, size) else {
        return Ok(rejected(-32600, "Invalid Request"));
    };
    let permit = state
        .clients
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let id = Uuid::new_v4();
    let wire = new_wire(&state);
    let guard = wire.cancel.clone().drop_guard();
    let (input, recv) = mpsc::channel(CHANNEL_SLOTS);
    let (send, mut output) = mpsc::channel(CHANNEL_SLOTS);
    input.try_send(value.to_string()).unwrap();
    let listener = state.clone();
    let agent_wire = wire.clone();
    tokio::spawn(async move {
        let _permit = permit;
        run_agent(&listener, id, agent_wire, recv, send).await;
    });
    let line = tokio::time::timeout(INITIALIZE_TIMEOUT, output.recv())
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut response: Value =
        serde_json::from_str(&line).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    requests.complete(&response);
    if !requests.initialized {
        return Ok(json_response(response));
    }
    response["result"]["connectionId"] = json!(id);
    let client = Arc::new(Client {
        input,
        wire,
        routes: Mutex::new(Routes {
            requests,
            replies: HashMap::new(),
            streams: HashMap::new(),
            rate_reset: Instant::now() + Duration::from_secs(1),
            count: 0,
        }),
    });
    state.http.lock().unwrap().insert(id, client.clone());
    tokio::spawn(async move {
        let _guard = guard;
        drive(&client, output).await;
        state.http.lock().unwrap().remove(&id);
    });
    Ok(([(CONNECTION_ID, id.to_string())], json_response(response)).into_response())
}

async fn drive(client: &Client, mut output: mpsc::Receiver<String>) {
    let deadline = tokio::time::sleep(INITIALIZE_TIMEOUT);
    tokio::pin!(deadline);
    let mut checked = false;
    loop {
        let line = tokio::select! {
            _ = client.wire.cancel.cancelled() => break,
            _ = &mut deadline, if !checked => {
                if !client.routes.lock().unwrap().listening(CONTROL) { break; }
                checked = true;
                continue;
            }
            line = output.recv() => match line { Some(line) => line, None => break },
        };
        if line.len() > MAX_FRAME_BYTES {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            break;
        };
        let Some(tx) = client.routes.lock().unwrap().destination(&value) else {
            break;
        };
        client.wire.sent(&value);
        tokio::select! {
            _ = client.wire.cancel.cancelled() => break,
            result = tokio::time::timeout(WRITE_TIMEOUT, tx.send(line)) =>
                if !matches!(result, Ok(Ok(()))) { break; }
        }
    }
}

// Losing a stream mid-turn must settle the connection just like socket EOF.
// A successful session/close removes its stream before ending the response.
struct Subscription {
    cancel: CancellationToken,
    stream: mpsc::WeakSender<String>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // No sender survives normal stream completion. Check this particular
        // channel, since a later load can reuse the same session ID.
        if self.stream.upgrade().is_some() {
            self.cancel.cancel();
        }
    }
}

fn subscribe(client: &Arc<Client>, key: &str, limit: usize) -> Result<Response, StatusCode> {
    let mut routes = client.routes.lock().unwrap();
    if key != CONTROL {
        if !routes.listening(CONTROL) {
            return Err(StatusCode::BAD_REQUEST);
        }
        if routes.streams.len() > limit && !routes.streams.contains_key(key) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let stream = routes.streams.entry(key.to_owned()).or_default();
    let receiver = stream.rx.take().ok_or(StatusCode::CONFLICT)?;
    let guard = Subscription {
        cancel: client.wire.cancel.clone(),
        stream: stream.tx.downgrade(),
    };
    let events = futures::stream::unfold((receiver, guard), |(mut rx, guard)| async move {
        let line = rx.recv().await?;
        Some((
            Ok::<_, Infallible>(Event::default().data(line)),
            (rx, guard),
        ))
    });
    Ok(Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response())
}

fn post(client: &Client, key: &str, value: Value, size: usize) -> Result<Response, StatusCode> {
    let mut routes = client.routes.lock().unwrap();
    if !routes.listening(CONTROL) || !routes.listening(key) {
        return Err(StatusCode::NOT_FOUND);
    }
    let expected = if value.get("method").is_none() {
        let id = value
            .get("id")
            .and_then(request_id)
            .ok_or(StatusCode::BAD_REQUEST)?;
        Some(
            client
                .wire
                .turns
                .lock()
                .unwrap()
                .callbacks
                .get(&id)
                .cloned()
                .ok_or(StatusCode::BAD_REQUEST)?,
        )
    } else {
        value
            .pointer("/params/sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if expected.as_deref().unwrap_or(CONTROL) != key {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now = Instant::now();
    if now >= routes.rate_reset {
        routes.rate_reset = now + Duration::from_secs(1);
        routes.count = 0;
    }
    routes.count += 1;
    if routes.count > MAX_MESSAGES_PER_SECOND {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let permit = client
        .input
        .try_reserve()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let value = match routes.requests.admit_json(value, size) {
        Admission::Forward(value) => value,
        Admission::Reject(code, msg) => return Ok(rejected(code, msg)),
        Admission::Close => {
            client.wire.cancel.cancel();
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    };
    if let (Some(method), Some(id)) = (value["method"].as_str(), request_id(&value["id"])) {
        let destination = if method == "session/load" {
            CONTROL
        } else {
            key
        };
        routes.replies.insert(
            id,
            Reply {
                destination: destination.into(),
                close: method == "session/close",
            },
        );
    }
    client.wire.received(&value);
    permit.send(value.to_string());
    Ok(StatusCode::ACCEPTED.into_response())
}
