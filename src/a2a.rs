//! A2A (Agent2Agent protocol), declared server and SendMessage client subset. This module is
//! the whole A2A dependency boundary: everything protocol-specific (wire
//! shapes, JSON-RPC, SSE, auth) lives here and nowhere else; it drives the same
//! [`Engine::run`](crate::Engine::run) (same policy, journal, limits) as the CLI
//! and ACP surfaces. Verified spec version, the operation matrix and the trust
//! model are in `docs/PROTOCOLS.md` and the README.
//!
//! Not implemented: push notifications, the HTTP+JSON/REST and
//! gRPC bindings, the authenticated extended card.

// `RpcErr` carries a whole protocol error (code, reason, metadata) and is only
// ever built on a failure path of a request handler; boxing it would add
// noise without a measurable benefit.
#![allow(clippy::result_large_err)]

mod client;

pub(crate) fn peer_token_available(peer: &crate::config::A2aPeerConfig) -> bool {
    client::bearer(peer).is_ok()
}

pub(crate) fn server_token_available(var: &str) -> bool {
    std::env::var(var).is_ok_and(|token| validate_token(var, &token).is_ok())
}

mod receipts;
mod reconcile;
pub(crate) use client::reconcile_configured_task;
pub(crate) use client::valid_task_state;
pub(crate) mod workboard;
pub use client::{get_task as get_peer_task, wait_task as wait_peer_task, TaskReadOutcome};
pub(crate) use client::{
    SendTool, TaskTool, GET_TOOL, MIN_SEND_OUTPUT, MIN_TASK_OUTPUT, SEND_TOOL, WAIT_TOOL,
};
pub use receipts::inspect as inspect_send_receipts;
pub(crate) use receipts::reconciliation as select_reconciliation;
pub(crate) use receipts::ReceiptTrace;
pub(crate) fn valid_review_source(peer: &str, task_id: &str) -> bool {
    crate::config::valid_a2a_alias(peer) && client::valid_task_id(task_id)
}
pub(crate) use reconcile::authorize as authorize_reconciliation;
pub use reconcile::{reconcile_peer_task, reconcile_selected_task, ReceiptPin, ReconciledTask};

use crate::config::Loaded;
use crate::engine::{RunOutcome, RunRequest};
use crate::events::{Envelope, Event, EventSink, NullSink};
use crate::journal::{valid_session_id, Record, SessionStore};
use crate::{build_engine, build_engine_with, connect_mcp, EngineOptions, HarnessError};
use axum::body::Body;
use axum::extract::State as AxState;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// The one protocol version this server speaks (`Major.Minor`, spec section 3.6).
pub const PROTOCOL_VERSION: &str = "1.0";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

/// One run in flight (an A2A task is exactly one native engine run).
struct Entry {
    context_id: String,
    /// The context id was minted for this request (the session does not exist
    /// yet and is created by the engine when the run is admitted).
    fresh: bool,
    /// The marker for a fresh context was written (its reservation is final).
    marked: std::sync::atomic::AtomicBool,
    cancel: CancellationToken,
    /// `StreamResponse` payloads (`statusUpdate` / `artifactUpdate`).
    tx: broadcast::Sender<Value>,
    done: watch::Sender<bool>,
}

#[derive(Default)]
struct Registry {
    active_by_context: HashMap<String, Arc<Entry>>,
    active_by_task: HashMap<String, Arc<Entry>>,
    /// task id -> context id for the newest `max_tasks_retained` tasks.
    index: HashMap<String, String>,
    order: VecDeque<String>,
    /// Number of evicted admissions; keeps sequence keys stable as retention advances.
    evicted: u128,
}

struct State {
    /// The bound listener address (the `Host` header is checked against it).
    addr: SocketAddr,
    card_json: String,
    card_etag: String,
    root: CancellationToken,
    /// SHA-256 of the bearer token (the token itself is not retained).
    token_digest: [u8; 32],
    cfg: crate::config::A2aConfig,
    loaded: Arc<Loaded>,
    home: PathBuf,
    store: SessionStore,
    /// Marks the sessions this server created: only those are A2A contexts.
    markers: PathBuf,
    reg: Mutex<Registry>,
    /// Admission sequence keys are only valid within this listener instance.
    cursor_epoch: uuid::Uuid,
    runs: Mutex<tokio::task::JoinSet<()>>,
    streams: AtomicUsize,
    /// Contexts that exist (markers counted at start) plus fresh ones reserved
    /// by runs in flight; bounded by `max_contexts`.
    contexts: AtomicUsize,
}

// A2A error codes (spec section 5.4, JSON-RPC column) and standard JSON-RPC ones.
const E_PARSE: i64 = -32700;
const E_INVALID_REQUEST: i64 = -32600;
const E_METHOD_NOT_FOUND: i64 = -32601;
const E_INVALID_PARAMS: i64 = -32602;
const E_INTERNAL: i64 = -32603;
const E_TASK_NOT_FOUND: i64 = -32001;
const E_TASK_NOT_CANCELABLE: i64 = -32002;
const E_PUSH_UNSUPPORTED: i64 = -32003;
const E_UNSUPPORTED_OPERATION: i64 = -32004;
const E_CONTENT_TYPE: i64 = -32005;
const E_EXTENDED_CARD: i64 = -32007;
const E_VERSION: i64 = -32009;
/// JSON-RPC implementation-defined server error range (used for auth/limits).
const E_SERVER: i64 = -32000;
const ERROR_INFO_TYPE: &str = "type.googleapis.com/google.rpc.ErrorInfo";
const ERROR_INFO_DOMAIN: &str = "a2a-protocol.org";
const BLOCKING_WAIT_TIMEOUT: &str = "BLOCKING_WAIT_TIMEOUT";

struct RpcErr {
    http: u16,
    code: i64,
    message: String,
    reason: &'static str,
    meta: Value,
}

fn rerr(code: i64, reason: &'static str, message: impl Into<String>) -> RpcErr {
    RpcErr {
        http: 200,
        code,
        message: message.into(),
        reason,
        meta: json!({}),
    }
}

impl RpcErr {
    fn http(mut self, status: u16) -> Self {
        self.http = status;
        self
    }
    fn meta(mut self, k: &str, v: impl Into<Value>) -> Self {
        self.meta[k] = v.into();
        self
    }
    fn body(&self, id: &Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": self.code, "message": self.message,
            "data": [{"@type": ERROR_INFO_TYPE,
                      "reason": self.reason, "domain": ERROR_INFO_DOMAIN, "metadata": self.meta}]}})
    }
    fn response(&self, id: &Value) -> Response {
        json_response(self.http, &self.body(id))
    }
}

fn json_response(status: u16, v: &Value) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(v.to_string()))
        .unwrap()
}

/// Constant-time comparison of two secrets: both are hashed to a fixed width
/// first so neither the content nor the length of the expected token leaks.
fn token_matches(expected_digest: &[u8; 32], presented: &str) -> bool {
    let got = Sha256::digest(presented.as_bytes());
    let mut diff = 0u8;
    for (a, b) in expected_digest.iter().zip(got.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Minimum accepted bearer-token length (characters). 32 visible-ASCII
/// characters; operators should generate at least 24 random bytes encoded
/// (base64url or hex), which exceeds this.
pub const TOKEN_MIN_LEN: usize = 32;

/// Token grammar, enforced at start and applied identically to the configured
/// and the presented token: at least [`TOKEN_MIN_LEN`] characters, each a
/// visible ASCII character (0x21-0x7E). No whitespace (leading, trailing or
/// internal), no control characters, no non-ASCII. Nothing is trimmed: a token
/// is exactly the bytes of the environment value.
fn validate_token(var: &str, token: &str) -> Result<(), HarnessError> {
    let why = if token.is_empty() {
        "it is empty"
    } else if token.chars().any(|c| c.is_whitespace()) {
        "it contains whitespace (a trailing newline is the usual cause)"
    } else if token.chars().any(|c| c.is_control()) {
        "it contains control characters"
    } else if !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        "it contains characters outside visible ASCII"
    } else if token.len() < TOKEN_MIN_LEN {
        "it is shorter than the minimum length"
    } else {
        return Ok(());
    };
    Err(HarnessError::A2aTokenInvalid {
        var: var.to_string(),
        why,
    })
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.split_once(' ')?;
    // exact: the presented token is not trimmed (see `validate_token`)
    scheme.eq_ignore_ascii_case("bearer").then_some(rest)
}

fn unauthenticated() -> Response {
    let e = rerr(
        E_SERVER,
        "UNAUTHENTICATED",
        "authentication required: send `Authorization: Bearer <token>`",
    )
    .http(401);
    let mut r = e.response(&Value::Null);
    r.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        axum::http::HeaderValue::from_static("Bearer realm=\"a2a\""),
    );
    r
}

/// `A2A-Version` header, else the `A2A-Version` query parameter; empty/absent is
/// 0.3 per the spec and therefore unsupported here.
fn requested_version(headers: &HeaderMap, query: Option<&str>) -> String {
    if let Some(v) = headers.get("a2a-version").and_then(|v| v.to_str().ok()) {
        return v.trim().to_string();
    }
    query
        .into_iter()
        .flat_map(|q| q.split('&'))
        .find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            k.eq_ignore_ascii_case("a2a-version").then(|| v.to_string())
        })
        .unwrap_or_default()
}

fn version_ok(headers: &HeaderMap, query: Option<&str>) -> bool {
    requested_version(headers, query) == PROTOCOL_VERSION
}

/// DNS-rebinding defence in depth (the bearer token is the actual control):
/// Require the advertised authority, allowing localhost on loopback.
fn host_allowed(st: &State, headers: &HeaderMap) -> bool {
    let addr = st.addr;
    // Exactly one Host header (a duplicate is refused, whatever the values).
    let mut all = headers.get_all(header::HOST).iter();
    let (Some(h), None) = (all.next(), all.next()) else {
        return false;
    };
    let Ok(h) = h.to_str() else {
        return false;
    };
    // Grammar: `host[:port]`, port = the bound port as plain decimal digits
    // (no sign, no leading zero, not empty, no surrounding whitespace).
    let (name, port) = if let Some(rest) = h.strip_prefix('[') {
        let Some((ip, tail)) = rest.split_once(']') else {
            return false;
        };
        let port = match tail {
            "" => None,
            t => match t.strip_prefix(':') {
                Some(p) => Some(p),
                None => return false,
            },
        };
        (format!("[{ip}]"), port)
    } else {
        match h.rsplit_once(':') {
            Some((n, p)) => (n.to_string(), Some(p)),
            None => (h.to_string(), None),
        }
    };
    let port_ok = match port {
        Some(p) => p == addr.port().to_string(),
        None => addr.port() == if st.cfg.tls_cert.is_some() { 443 } else { 80 },
    };
    if let Some(public) = &st.cfg.public_host {
        return port_ok && public.eq_ignore_ascii_case(&name);
    }
    let bound = match addr.ip() {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    };
    port_ok
        && ((addr.ip().is_loopback() && name.eq_ignore_ascii_case("localhost")) || name == bound)
}

fn host_refused() -> Response {
    rerr(
        E_SERVER,
        "HOST_NOT_ALLOWED",
        "the Host header must match the listener authority",
    )
    .http(400)
    .response(&Value::Null)
}

async fn not_found(AxState(st): AxState<Arc<State>>, headers: HeaderMap) -> Response {
    if !host_allowed(&st, &headers) {
        return host_refused();
    }
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .unwrap()
}

async fn method_not_allowed(AxState(st): AxState<Arc<State>>, headers: HeaderMap) -> Response {
    if !host_allowed(&st, &headers) {
        return host_refused();
    }
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .body(Body::empty())
        .unwrap()
}

async fn rpc(AxState(st): AxState<Arc<State>>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    if !host_allowed(&st, &parts.headers) {
        return host_refused();
    }
    // 1. authentication, before the body is even read: no engine work, and no
    //    unauthenticated byte is buffered.
    match bearer(&parts.headers) {
        Some(t) if token_matches(&st.token_digest, t) => {}
        _ => return unauthenticated(),
    }
    // 2. bounded, time-limited body read
    let limit = st.cfg.max_body_bytes;
    let bytes = match tokio::time::timeout(
        Duration::from_secs(st.cfg.request_timeout_secs),
        http_body_util::Limited::new(body, limit).collect(),
    )
    .await
    {
        Ok(Ok(c)) => c.to_bytes(),
        Ok(Err(_)) => {
            return rerr(
                E_SERVER,
                "PAYLOAD_TOO_LARGE",
                format!("request body exceeds {limit} bytes"),
            )
            .http(413)
            .response(&Value::Null)
        }
        Err(_) => {
            return rerr(
                E_SERVER,
                "REQUEST_TIMEOUT",
                "request body not received in time",
            )
            .http(408)
            .response(&Value::Null)
        }
    };
    // 3. JSON-RPC 2.0 envelope
    let v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            return rerr(E_PARSE, "PARSE_ERROR", "Invalid JSON payload").response(&Value::Null)
        }
    };
    let Some(obj) = v.as_object() else {
        return rerr(
            E_INVALID_REQUEST,
            "INVALID_REQUEST",
            "Request payload validation error: a single JSON-RPC object is required (batches are not supported)",
        )
        .response(&Value::Null);
    };
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    if !matches!(id, Value::Null | Value::String(_) | Value::Number(_)) {
        return rerr(
            E_INVALID_REQUEST,
            "INVALID_REQUEST",
            "id must be a string, number or null",
        )
        .response(&Value::Null);
    }
    let method = obj.get("method").and_then(Value::as_str);
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none() {
        return rerr(
            E_INVALID_REQUEST,
            "INVALID_REQUEST",
            "Request payload validation error: jsonrpc must be \"2.0\" and method a string",
        )
        .response(&id);
    }
    // 3b. the A2A-Extensions service parameter: none is supported
    if parts
        .headers
        .get("a2a-extensions")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.trim().is_empty())
        && version_ok(&parts.headers, parts.uri.query())
    {
        return unsupported_extension().response(&id);
    }
    // 4. version negotiation (spec 3.6): empty means 0.3, which is unsupported
    let ver = requested_version(&parts.headers, parts.uri.query());
    if ver != PROTOCOL_VERSION {
        return rerr(
            E_VERSION,
            "VERSION_NOT_SUPPORTED",
            format!(
                "A2A version `{ver}` is not supported; this server speaks {PROTOCOL_VERSION} (send the A2A-Version header)"
            ),
        )
        .meta("supportedVersions", json!([PROTOCOL_VERSION]))
        .response(&id);
    }
    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(p) if p.is_object() => p.clone(),
        Some(_) => {
            return rerr(
                E_INVALID_PARAMS,
                "INVALID_PARAMS",
                "params must be an object",
            )
            .response(&id)
        }
    };
    match method.unwrap_or_default() {
        "SendMessage" => match send_message(&st, &params).await {
            Ok(result) => json_response(200, &json!({"jsonrpc": "2.0", "id": id, "result": result})),
            Err(e) => e.response(&id),
        },
        "GetTask" => reply(&id, get_task(&st, &params)),
        "CreateTaskPushNotificationConfig"
        | "GetTaskPushNotificationConfig"
        | "ListTaskPushNotificationConfigs"
        | "DeleteTaskPushNotificationConfig" => push_unsupported().response(&id),
        "GetExtendedAgentCard" => rerr(
            E_EXTENDED_CARD,
            "EXTENDED_AGENT_CARD_NOT_CONFIGURED",
            "no authenticated extended agent card is configured (capabilities.extendedAgentCard=false)",
        )
        .response(&id),
        "SendStreamingMessage" => send_streaming(&st, &id, &params).await,
        "SubscribeToTask" => subscribe(&st, &id, &params).await,
        "ListTasks" => reply(&id, list_tasks(&st, &params)),
        "CancelTask" => reply(&id, cancel_task(&st, &params).await),
        _ => rerr(E_METHOD_NOT_FOUND, "METHOD_NOT_FOUND", "Method not found").response(&id),
    }
}

fn reply(id: &Value, r: Result<Value, RpcErr>) -> Response {
    match r {
        Ok(result) => json_response(200, &json!({"jsonrpc": "2.0", "id": id, "result": result})),
        Err(e) => e.response(id),
    }
}

// ---------------------------------------------------------------- time

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC) from epoch milliseconds.
fn iso(ms: u128) -> String {
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

// ---------------------------------------------------------------- tasks

fn agent_message(task: &str, ctx: &str, suffix: &str, text: &str) -> Value {
    json!({"messageId": format!("{task}-{suffix}"), "contextId": ctx, "taskId": task,
           "role": "ROLE_AGENT", "parts": [{"text": text}]})
}

/// Derive the A2A Task for one engine run from the session journal. Engine
/// statuses map truthfully: only `completed` is COMPLETED; `uncertain` and
/// interrupted (never finished, no live run) work is FAILED with an explicit
/// note, never COMPLETED.
/// Reconstruct the exact part shape emitted by `parse_send`.
fn user_history_parts(
    text: &str,
    boundaries: &[crate::journal::A2aTextPartBoundary],
    clean: impl Fn(&str) -> String,
) -> Option<Vec<Value>> {
    let mut end = 0;
    let mut parts = Vec::with_capacity(boundaries.len());
    for span in boundaries {
        // The writer inserts a newline only after accumulated text is nonempty.
        let start = if end == 0 {
            0
        } else if text.as_bytes().get(end) == Some(&b'\n') {
            end + 1
        } else {
            return None;
        };
        if span.start != start {
            return None;
        }
        parts.push(json!({"text": clean(text.get(start..span.end)?)}));
        end = span.end;
    }
    (end == text.len() && !parts.is_empty()).then_some(parts)
}

fn build_task(
    task_id: &str,
    ctx: &str,
    recs: &[(u128, Record)],
    active: bool,
    history: Option<usize>,
    with_artifacts: bool,
) -> Option<Value> {
    let mut started = None;
    let mut user: Option<(String, Option<crate::journal::A2aUserMessage>)> = None;
    let mut final_text: Option<String> = None;
    let mut fin: Option<(u128, String, Option<String>)> = None;
    let mut diag: Option<crate::provider::ProviderDiagnostic> = None;
    let mut ctxlim: Option<crate::journal::ContextLimit> = None;
    let (mut attempts, mut results) = (HashSet::new(), HashSet::new());
    for (ts, r) in recs {
        match r {
            Record::RunStarted { run_id, .. } if run_id == task_id => started = Some(*ts),
            Record::UserMessage {
                run_id,
                content,
                a2a,
                ..
            } if run_id == task_id => user = Some((content.clone(), a2a.clone())),
            Record::AssistantMessage {
                run_id,
                content,
                tool_calls,
                ..
            } if run_id == task_id && tool_calls.is_empty() => final_text = content.clone(),
            Record::ToolAttempt {
                run_id, attempt_id, ..
            } if run_id == task_id => {
                attempts.insert(attempt_id.clone());
            }
            Record::ToolResult {
                run_id, attempt_id, ..
            } if run_id == task_id => {
                results.insert(attempt_id.clone());
            }
            Record::RunFinished {
                run_id,
                status,
                reason,
                provider_failure,
                context_limit,
            } if run_id == task_id => {
                fin = Some((*ts, status.clone(), reason.clone()));
                diag = provider_failure.clone();
                ctxlim = context_limit.clone();
            }
            _ => {}
        }
    }
    let started = started?;
    let in_flight_tool = attempts.iter().any(|a| !results.contains(a));
    // The lifecycle STATE comes from the one shared derivation (`journal::derive_run`,
    // the same code `show` uses); only the wire text (note, timestamp) is built here.
    let view = crate::journal::derive_run(recs, task_id, active)?;
    let state = match view.status {
        "completed" => "TASK_STATE_COMPLETED",
        "running" | "admitted" => "TASK_STATE_WORKING",
        // Pinned wire behaviour: an engine-recorded cancellation is CANCELED even
        // when `show` calls the run `uncertain` (a result-less tool attempt).
        _ if view.engine_status == "cancelled" => "TASK_STATE_CANCELED",
        _ => "TASK_STATE_FAILED",
    };
    let (ts, engine_status, note): (u128, String, Option<String>) = match &fin {
        Some((ts, status, reason)) => {
            let safe = reason.as_deref().filter(|r| {
                r.starts_with("finish_reason=") || r.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            });
            match status.as_str() {
                "completed" if reason.as_deref().is_some_and(|r| r.starts_with("finish_reason=length")) => (
                    *ts,
                    status.clone(),
                    Some("The provider stopped at its output limit; the answer may be truncated.".into()),
                ),
                "completed" => (*ts, status.clone(), None),
                "cancelled" => (*ts, status.clone(), Some("The task was cancelled.".to_string())),
                "timed_out" => (*ts, status.clone(), Some("The run exceeded its deadline.".into())),
                // Typed, harness-authored numbers and remedy (no user content).
                "limit_exceeded" if ctxlim.is_some() => {
                    let c = ctxlim.as_ref().expect("checked");
                    (*ts, status.clone(), Some(format!(
                        "The run stopped before its next model request (not sent): {} bytes of message content exceed max_context_bytes={}. {}",
                        c.request_bytes, c.max_context_bytes, c.remedy
                    )))
                }
                "limit_exceeded" => (
                    *ts,
                    status.clone(),
                    Some(format!("The run stopped at a configured limit{}.", safe.map(|s| format!(" ({s})")).unwrap_or_default())),
                ),
                "blocked" if reason.as_deref() == Some(workboard::NOT_VERIFIED) => (
                    *ts,
                    status.clone(),
                    Some("Workboard did not confirm a new evidence submission and any required independent approval. Delivery was not reported as complete.".into()),
                ),
                "blocked" => (
                    *ts,
                    status.clone(),
                    Some("The run stopped BLOCKED by the before_stop completion check: further progress needs a permission, dependency or decision it does not have. It is NOT reported as completed.".into()),
                ),
                "uncertain" => (
                    *ts,
                    status.clone(),
                    Some("The run was interrupted while a tool call was in flight; its effect is UNKNOWN. It was not replayed and is NOT reported as completed.".into()),
                ),
                _ => {
                    let msg = match reason.as_deref() {
                        Some(r) if r.contains("response_refusal") || r.contains("finish_reason=content_filter") => {
                            "The provider withheld the response; no answer was produced.".to_string()
                        }
                        Some(r) if r.starts_with("run interrupted") => "The run was interrupted before it finished; nothing was replayed.".to_string(),
                        // Typed diagnostic (new journals): kind and the HTTP
                        // status from the response line, nothing from prose.
                        _ if diag.is_some() => {
                            let d = diag.as_ref().expect("checked");
                            match d.http_status.filter(|s| !(200..300).contains(s)) {
                                Some(code) => format!("The model provider failed ({}, HTTP {code}).", d.kind),
                                None => format!("The model provider failed ({}).", d.kind),
                            }
                        }
                        Some(r) if r.starts_with("provider error (") => {
                            let kind: String = r["provider error (".len()..].chars().take_while(|c| *c != ')').filter(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                            format!("The model provider failed ({kind}).")
                        }
                        _ => "The run failed.".to_string(),
                    };
                    (*ts, status.clone(), Some(msg))
                }
            }
        }
        None if active => (started, "running".into(), None),
        None => (
            started,
            "interrupted".into(),
            Some(format!(
                "The run did not finish: the server stopped or the run was abandoned. Nothing was replayed or resumed.{}",
                if in_flight_tool { " A tool call was in flight; its effect is UNKNOWN." } else { "" }
            )),
        ),
    };
    let mut status = json!({"state": state, "timestamp": iso(ts)});
    if let Some(n) = &note {
        status["message"] = agent_message(task_id, ctx, "status", n);
    }
    let mut task = json!({"id": task_id, "contextId": ctx, "status": status,
        "metadata": {"soulsteads": {"engineStatus": engine_status}}});
    if let Some(r) = fin.as_ref().and_then(|f| f.2.as_deref()) {
        if r.starts_with("finish_reason=") {
            task["metadata"]["soulsteads"]["reason"] = json!(r);
        }
        if r == workboard::VERIFIED || r == workboard::NOT_VERIFIED {
            task["metadata"]["soulsteads"]["workboardDeliveryVerified"] =
                json!(r == workboard::VERIFIED && state == "TASK_STATE_COMPLETED");
        }
    }
    if let Some(c) = &ctxlim {
        task["metadata"]["soulsteads"]["contextLimit"] = json!(c);
    }
    let completed = state == "TASK_STATE_COMPLETED";
    let leases = workboard::LeaseOutputFilter::from_records(recs);
    let final_text = final_text
        .filter(|t| completed && !t.is_empty())
        .map(|t| leases.clean(t));
    if with_artifacts {
        if let Some(t) = &final_text {
            task["artifacts"] = json!([{"artifactId": format!("{task_id}-result"), "name": "result",
                "parts": [{"text": t, "mediaType": "text/plain"}]}]);
        }
    }
    let mut hist = vec![];
    if let Some((u, a2a)) = user {
        let parts = a2a
            .as_ref()
            .and_then(|m| {
                user_history_parts(&u, &m.text_part_boundaries, |part| {
                    leases.clean(part.to_owned())
                })
            })
            .map(Value::Array)
            .unwrap_or_else(|| json!([{"text": leases.clean(u)}]));
        let message_id = a2a
            .as_ref()
            .and_then(|m| m.message_id.clone())
            .map(|id| leases.clean(id))
            .unwrap_or_else(|| format!("{task_id}-user"));
        hist.push(
            json!({"messageId": message_id, "contextId": ctx, "taskId": task_id,
            "role": "ROLE_USER", "parts": parts}),
        );
    }
    if let Some(t) = &final_text {
        hist.push(agent_message(task_id, ctx, "agent", t));
    }
    let keep = history.map_or(hist.len(), |n| n.min(hist.len()));
    let skip = hist.len() - keep;
    task["history"] = Value::Array(hist.into_iter().skip(skip).collect());
    Some(task)
}

impl State {
    fn context_ok(&self, ctx: &str) -> bool {
        // Resolved beneath the home: a symlinked marker (or marker directory) is
        // not a context marker.
        valid_session_id(ctx) && crate::private::is_file(&self.home, &self.markers.join(ctx))
    }

    fn index_add(&self, reg: &mut Registry, task: &str, ctx: &str) {
        if reg
            .index
            .insert(task.to_string(), ctx.to_string())
            .is_none()
        {
            reg.order.push_back(task.to_string());
        }
        while reg.order.len() > self.cfg.max_tasks_retained {
            if let Some(old) = reg.order.pop_front() {
                reg.index.remove(&old);
                reg.evicted += 1;
            }
        }
    }

    /// The task as it is right now (live run or journal), or `None` when the
    /// task id is not (or no longer) in this server's index.
    fn task_json(
        &self,
        task_id: &str,
        history: Option<usize>,
        artifacts: bool,
    ) -> Result<Option<Value>, HarnessError> {
        let (ctx, active) = {
            let r = self.reg.lock().unwrap();
            match r.active_by_task.get(task_id) {
                Some(e) => (e.context_id.clone(), true),
                None => match r.index.get(task_id) {
                    Some(c) => (c.clone(), false),
                    None => return Ok(None),
                },
            }
        };
        let recs = self.store.records_with_ts(&ctx)?;
        Ok(build_task(task_id, &ctx, &recs, active, history, artifacts))
    }

    /// At start: index the newest tasks of every A2A context from the journals
    /// (so `GetTask` works after a restart; nothing is replayed or resumed).
    ///
    /// Cost: every marked context's journal is read once. That is bounded by
    /// `max_contexts` as long as the server created them; an operator who
    /// lowers the limit below the existing count pays one read per existing
    /// context at start (and no new context can be created until sessions are
    /// removed).
    fn rebuild_index(&self) {
        let mut found: Vec<(u128, String, String)> = vec![];
        if let Ok(names) = crate::private::list_names(&self.home, &self.markers) {
            for ctx in names {
                self.contexts.fetch_add(1, Ordering::SeqCst);
                if let Ok(recs) = self.store.records_with_ts(&ctx) {
                    for (ts, r) in recs {
                        if let Record::RunStarted { run_id, .. } = r {
                            found.push((ts, run_id, ctx.clone()));
                        }
                    }
                }
            }
        }
        found.sort();
        let mut reg = self.reg.lock().unwrap();
        for (_, task, ctx) in found {
            self.index_add(&mut reg, &task, &ctx);
        }
    }

    /// Record that this server created `ctx` (only such sessions are A2A
    /// contexts). Called only once the engine has admitted the first run of a
    /// new context, never earlier: a refused request leaves no state.
    fn mark_context(&self, ctx: &str) -> std::io::Result<()> {
        crate::private::ensure_dirs(&self.home, &self.markers)?;
        crate::private::create_new(&self.home, &self.markers.join(ctx), false).map(|_| ())
    }
}

fn internal(e: HarnessError) -> RpcErr {
    // Generic text: harness error strings can carry paths or endpoints.
    refused(&e)
}

/// Engine/session refusals as protocol errors. The message is generic (the
/// stable harness code only): detailed text can contain paths or tool grants.
fn refused(e: &HarnessError) -> RpcErr {
    match e {
        HarnessError::InterruptedEffect(_) => rerr(
            E_INVALID_REQUEST,
            "INTERRUPTED_EFFECT",
            "this context has a tool attempt of unknown effect from an interrupted run; automatic replay is refused and A2A cannot acknowledge it (an operator must, with the CLI)",
        ),
        HarnessError::SessionLocked(_) => rerr(E_UNSUPPORTED_OPERATION, "CONTEXT_BUSY", "a run is already in flight for this context"),
        HarnessError::ProviderMismatch { .. }
        | HarnessError::ModelMismatch { .. }
        | HarnessError::InstructionsChanged { .. }
        | HarnessError::GrantsChanged { .. }
        | HarnessError::SessionInvalid(_)
        | HarnessError::SessionNotFound(_)
        | HarnessError::SessionAgentMismatch => rerr(
            E_INVALID_REQUEST,
            "RUN_REFUSED",
            format!("the run was refused: {}", e.code()),
        ),
        _ => rerr(E_INTERNAL, "INTERNAL", format!("internal error: {}", e.code())),
    }
}

// ---------------------------------------------------------------- send

struct SendReq {
    text: String,
    a2a_user_message: crate::journal::A2aUserMessage,
    workboard: Option<workboard::Binding>,
    context_id: Option<String>,
    task_id: Option<String>,
    return_immediately: bool,
    history: Option<usize>,
}

fn invalid(msg: impl Into<String>) -> RpcErr {
    rerr(E_INVALID_PARAMS, "INVALID_PARAMS", msg)
}

fn protojson_field<'a>(
    object: &'a Value,
    json_name: &str,
    proto_name: &str,
) -> Result<Option<&'a Value>, RpcErr> {
    // Once parsed into Value, input field order is not available to break a tie.
    match (object.get(json_name), object.get(proto_name)) {
        (Some(_), Some(_)) => Err(invalid(format!(
            "use only one of {json_name} or {proto_name}"
        ))),
        (json, proto) => Ok(json.or(proto)),
    }
}

fn push_unsupported() -> RpcErr {
    rerr(
        E_PUSH_UNSUPPORTED,
        "PUSH_NOTIFICATION_NOT_SUPPORTED",
        "push notifications are not supported (the card advertises pushNotifications=false); this server makes no outbound requests to peer-supplied URLs",
    )
}

/// DEVIATION (documented): the spec says an agent SHOULD ignore an unsupported
/// extension; this server refuses it explicitly so nothing a peer sends is
/// silently dropped. No extension is declared in the agent card.
fn unsupported_extension() -> RpcErr {
    rerr(
        E_INVALID_PARAMS,
        "UNSUPPORTED_EXTENSION",
        "extensions are not supported by this agent; none is declared in its card",
    )
}

fn parse_send(st: &State, params: &Value) -> Result<SendReq, RpcErr> {
    let message = params
        .get("message")
        .ok_or_else(|| invalid("message is required"))?;
    let m = message
        .as_object()
        .ok_or_else(|| invalid("message is required"))?;
    let parts = m
        .get("parts")
        .and_then(Value::as_array)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid("message.parts must be a non-empty array"))?;
    let unsupported_part = || {
        rerr(
            E_CONTENT_TYPE,
            "CONTENT_TYPE_NOT_SUPPORTED",
            "only text parts are supported (raw, url and data parts are refused, not dropped)",
        )
    };
    let mut text = String::new();
    let mut text_part_boundaries = Vec::with_capacity(parts.len());
    for p in parts {
        let po = p
            .as_object()
            .ok_or_else(|| invalid("each part must be an object"))?;
        if po
            .keys()
            .any(|k| matches!(k.as_str(), "raw" | "url" | "data"))
        {
            return Err(unsupported_part());
        }
        let t = po
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(unsupported_part)?;
        if let Some(mt) = po.get("mediaType").and_then(Value::as_str) {
            if !mt.eq_ignore_ascii_case("text/plain") {
                return Err(unsupported_part());
            }
        }
        if !text.is_empty() {
            text.push('\n');
        }
        let start = text.len();
        text.push_str(t);
        text_part_boundaries.push(crate::journal::A2aTextPartBoundary {
            start,
            end: text.len(),
        });
    }
    let role_is_user = match m.get("role") {
        Some(Value::String(role)) => role == "ROLE_USER",
        Some(Value::Number(role)) => role.as_u64() == Some(1),
        _ => false,
    };
    if !role_is_user {
        return Err(invalid(
            "message.role must be ROLE_USER (string or enum value 1)",
        ));
    }
    if m.get("extensions")
        .and_then(Value::as_array)
        .is_some_and(|e| !e.is_empty())
    {
        return Err(unsupported_extension());
    }
    if m.get("referenceTaskIds")
        .and_then(Value::as_array)
        .is_some_and(|e| !e.is_empty())
    {
        return Err(invalid(
            "referenceTaskIds are not supported (tasks never read other tasks' or contexts' content)",
        ));
    }
    if params
        .get("tenant")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty())
    {
        return Err(invalid(
            "tenant is not supported (the agent card declares none)",
        ));
    }
    if let Some(cfg) = params.get("configuration") {
        if cfg
            .get("taskPushNotificationConfig")
            .is_some_and(|v| !v.is_null())
        {
            return Err(push_unsupported());
        }
        if let Some(modes) = cfg.get("acceptedOutputModes").and_then(Value::as_array) {
            let ok = modes.is_empty()
                || modes.iter().filter_map(Value::as_str).any(|mode| {
                    mode.eq_ignore_ascii_case("text/plain")
                        || mode.eq_ignore_ascii_case("text/*")
                        || mode == "*/*"
                });
            if !ok {
                return Err(rerr(
                    E_CONTENT_TYPE,
                    "CONTENT_TYPE_NOT_SUPPORTED",
                    "this agent only produces text/plain",
                ));
            }
        }
    }
    if text.len() > st.cfg.max_message_bytes {
        return Err(invalid(format!(
            "message text exceeds {} bytes",
            st.cfg.max_message_bytes
        )));
    }
    let opt = |k: &str| {
        m.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let cfg = params.get("configuration").unwrap_or(&Value::Null);
    let workboard = workboard::Binding::parse(
        st.cfg.workboard.as_ref(),
        m.get("metadata")
            .and_then(|v| v["soulsteads"].get("workboard")),
    )
    .map_err(invalid)?;
    Ok(SendReq {
        text,
        a2a_user_message: crate::journal::A2aUserMessage {
            message_id: m
                .get("messageId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            text_part_boundaries,
        },
        workboard,
        context_id: protojson_field(message, "contextId", "context_id")?
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        task_id: opt("taskId"),
        return_immediately: protojson_field(cfg, "returnImmediately", "return_immediately")?
            .and_then(Value::as_bool)
            .unwrap_or(false),
        history: history_length(cfg)?,
    })
}

struct Admitted {
    task_id: String,
    entry: Arc<Entry>,
    /// Subscribed BEFORE the run started, so no event can be missed.
    rx: broadcast::Receiver<Value>,
}

fn is_terminal(state: &str) -> bool {
    matches!(
        state,
        "TASK_STATE_COMPLETED"
            | "TASK_STATE_FAILED"
            | "TASK_STATE_CANCELED"
            | "TASK_STATE_REJECTED"
    )
}

/// Releases one stream slot when the SSE body is dropped (finished or the
/// client went away).
struct StreamSlot(Arc<State>);
impl Drop for StreamSlot {
    fn drop(&mut self) {
        self.0.streams.fetch_sub(1, Ordering::SeqCst);
    }
}

fn take_stream_slot(st: &Arc<State>) -> Result<StreamSlot, RpcErr> {
    if st.streams.fetch_add(1, Ordering::SeqCst) >= st.cfg.max_streams {
        st.streams.fetch_sub(1, Ordering::SeqCst);
        return Err(rerr(
            E_SERVER,
            "RESOURCE_EXHAUSTED",
            format!("at most {} streams may be open at once", st.cfg.max_streams),
        )
        .http(429));
    }
    Ok(StreamSlot(st.clone()))
}

/// SSE response (`text/event-stream`): the Task snapshot first, then the run's
/// `artifactUpdate` / `statusUpdate` events, closing at a terminal state.
fn sse_response(
    st: Arc<State>,
    slot: StreamSlot,
    id: Value,
    task: Value,
    mut rx: broadcast::Receiver<Value>,
    task_id: String,
) -> Response {
    fn frame(id: &Value, payload: Value) -> Vec<u8> {
        format!(
            "data: {}\n\n",
            json!({"jsonrpc": "2.0", "id": id, "result": payload})
        )
        .into_bytes()
    }
    let first_terminal = is_terminal(task["status"]["state"].as_str().unwrap_or(""));
    let (out, out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    // The pump owns the stream slot: it ends (and frees the slot) when the run
    // reaches a terminal state, the server shuts down, or the client goes away.
    tokio::spawn(async move {
        let _slot = slot;
        if out.send(frame(&id, json!({"task": task}))).await.is_err() || first_terminal {
            return;
        }
        loop {
            tokio::select! {
                _ = out.closed() => return,
                ev = rx.recv() => match ev {
                    Ok(ev) => {
                        let terminal = ev["statusUpdate"]["status"]["state"].as_str().is_some_and(is_terminal);
                        if out.send(frame(&id, ev)).await.is_err() || terminal {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        // the run's channel ended without a final event: report the journal's truth
                        if let Ok(Some(t)) = st.task_json(&task_id, None, false) {
                            let ctx = t["contextId"].clone();
                            let ev = json!({"statusUpdate": {"taskId": task_id, "contextId": ctx, "status": t["status"]}});
                            let _ = out.send(frame(&id, ev)).await;
                        }
                        return;
                    }
                },
            }
        }
    });
    let body = Body::from_stream(futures::stream::unfold(out_rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|v| (Ok::<_, std::convert::Infallible>(v), rx))
    }));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap()
}

async fn send_streaming(st: &Arc<State>, id: &Value, params: &Value) -> Response {
    let run = async {
        let req = parse_send(st, params)?;
        let slot = take_stream_slot(st)?;
        let adm = admit(st, &req).await?;
        let task = st
            .task_json(&adm.task_id, req.history, false)
            .map_err(internal)?
            .ok_or_else(|| rerr(E_INTERNAL, "INTERNAL", "task vanished"))?;
        Ok::<_, RpcErr>((slot, task, adm))
    };
    match run.await {
        Ok((slot, task, adm)) => {
            sse_response(st.clone(), slot, id.clone(), task, adm.rx, adm.task_id)
        }
        Err(e) => e.response(id),
    }
}

async fn subscribe(st: &Arc<State>, id: &Value, params: &Value) -> Response {
    let run = || {
        let tid = params
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("id is required"))?;
        let slot = take_stream_slot(st)?;
        let entry = st.reg.lock().unwrap().active_by_task.get(tid).cloned();
        let Some(entry) = entry else {
            return Err(match st.task_json(tid, None, false).map_err(internal)? {
                None => {
                    rerr(E_TASK_NOT_FOUND, "TASK_NOT_FOUND", "Task not found").meta("taskId", tid)
                }
                Some(_) => rerr(
                    E_UNSUPPORTED_OPERATION,
                    "TASK_ALREADY_TERMINAL",
                    "the task is in a terminal state and cannot be subscribed to",
                )
                .meta("taskId", tid),
            });
        };
        let rx = entry.tx.subscribe();
        let task = st
            .task_json(tid, None, false)
            .map_err(internal)?
            .ok_or_else(|| rerr(E_TASK_NOT_FOUND, "TASK_NOT_FOUND", "Task not found"))?;
        Ok::<_, RpcErr>((slot, task, rx, tid.to_string()))
    };
    match run() {
        Ok((slot, task, rx, tid)) => sse_response(st.clone(), slot, id.clone(), task, rx, tid),
        Err(e) => e.response(id),
    }
}

/// Emitted-event hook: registers the task the moment the engine admits the run.
struct EntrySink {
    st: Arc<State>,
    entry: Arc<Entry>,
    started: Mutex<Option<oneshot::Sender<String>>>,
}

impl EventSink for EntrySink {
    fn emit(&self, env: &Envelope) {
        if let (Event::RunStarted { .. }, Some(run_id)) = (&env.event, &env.run_id) {
            if self.entry.fresh {
                // The run is admitted (journaled): only now does the new
                // context become addressable. If the marker cannot be written
                // the task still runs and is readable by id, but follow-up
                // messages to its contextId are refused as unknown.
                if self.st.mark_context(&self.entry.context_id).is_ok() {
                    self.entry.marked.store(true, Ordering::SeqCst);
                }
            }
            {
                let mut r = self.st.reg.lock().unwrap();
                r.active_by_task.insert(run_id.clone(), self.entry.clone());
                self.st.index_add(&mut r, run_id, &self.entry.context_id);
            }
            if let Some(tx) = self.started.lock().unwrap().take() {
                let _ = tx.send(run_id.clone());
            }
        }
    }
}

async fn execute(
    st: Arc<State>,
    entry: Arc<Entry>,
    text: String,
    a2a_user_message: crate::journal::A2aUserMessage,
    workboard: Option<workboard::Binding>,
    started: oneshot::Sender<String>,
) -> Result<RunOutcome, HarnessError> {
    let sink = Arc::new(EntrySink {
        st: st.clone(),
        entry: entry.clone(),
        started: Mutex::new(Some(started)),
    });
    // MCP servers are started for this run and ALWAYS shut down when it ends.
    let host = if st.loaded.config.mcp_servers.is_empty() {
        None
    } else {
        Some(Arc::new(
            connect_mcp(&st.loaded, &[], None, &entry.cancel).await?,
        ))
    };
    let result = async {
        // `ask` tools: no interactive approver exists over A2A, so the default
        // fail-closed DenyAsk applies (no `approver` is supplied).
        let mut engine = build_engine_with(
            &st.loaded,
            &st.home,
            sink,
            EngineOptions {
                workspace: None,
                approver: None,
                client_mcp: vec![],
                mcp: host.clone(),
            },
        )?;
        if let Some(binding) = &workboard {
            let verified = tokio::time::timeout(
                Duration::from_secs(
                    st.cfg
                        .request_timeout_secs
                        .min(engine.policy.limits.deadline_secs),
                ),
                binding.admit(&engine, &entry.cancel),
            )
            .await
            .unwrap_or(false);
            if !verified || entry.cancel.is_cancelled() {
                return Err(HarnessError::SessionInvalid(
                    "Workboard issue and starting revision could not be verified".into(),
                ));
            }
        }
        engine.workboard = workboard;
        let mk = |session_id: Option<String>| RunRequest {
            task: text.clone(),
            session_id,
            ack_interrupted: vec![],
            allow_instruction_change: false,
            allow_grants_change: false,
        };
        let (resume, fresh) = if entry.fresh {
            (None, Some(entry.context_id.clone()))
        } else {
            (Some(entry.context_id.clone()), None)
        };
        engine
            .run_a2a(mk(resume), fresh, a2a_user_message, entry.cancel.clone())
            .await
    }
    .await;
    if let Some(h) = &host {
        h.shutdown().await;
    }
    result
}

fn finish(st: &Arc<State>, entry: &Arc<Entry>, task_id: Option<&str>) {
    if entry.fresh && !entry.marked.load(Ordering::SeqCst) {
        // the run never became admitted: release the context reservation
        st.contexts.fetch_sub(1, Ordering::SeqCst);
    }
    {
        let mut r = st.reg.lock().unwrap();
        r.active_by_context.remove(&entry.context_id);
        if let Some(t) = task_id {
            r.active_by_task.remove(t);
        }
    }
    if let Some(t) = task_id {
        // A stream subscribed while this run was active remains entitled to
        // its terminal projection even if admission-order retention evicted
        // the task from the polling index. Read this run's own journal rather
        // than pinning it in the historical registry.
        let task = st
            .store
            .records_with_ts(&entry.context_id)
            .ok()
            .and_then(|recs| build_task(t, &entry.context_id, &recs, false, None, true));
        if let Some(task) = task {
            let ctx = &entry.context_id;
            if let Some(a) = task["artifacts"].get(0) {
                let _ = entry
                    .tx
                    .send(json!({"artifactUpdate": {"taskId": t, "contextId": ctx,
                    "artifact": a, "append": false, "lastChunk": true}}));
            }
            let _ = entry.tx.send(
                json!({"statusUpdate": {"taskId": t, "contextId": ctx, "status": task["status"]}}),
            );
        }
    }
    // `send_replace` stores the value even before anyone subscribed: a run
    // that ends before the blocking `SendMessage` subscribes (e.g. a request
    // refused at `max_context_bytes`) must not leave it waiting for the
    // request timeout.
    entry.done.send_replace(true);
}

/// Validate, admit (limits, context ownership) and start the run. Returns once
/// the engine has admitted it (task id known) or refused it.
async fn admit(st: &Arc<State>, req: &SendReq) -> Result<Admitted, RpcErr> {
    // context / task resolution
    let ctx = req.context_id.clone();
    if let Some(t) = &req.task_id {
        let known = {
            let r = st.reg.lock().unwrap();
            r.active_by_task
                .get(t)
                .map(|e| e.context_id.clone())
                .or_else(|| r.index.get(t).cloned())
        };
        let Some(tctx) = known else {
            return Err(rerr(E_TASK_NOT_FOUND, "TASK_NOT_FOUND", "Task not found")
                .meta("taskId", t.clone()));
        };
        if ctx.as_deref().is_some_and(|c| c != tctx) {
            return Err(invalid("contextId does not match the context of taskId"));
        }
        return Err(rerr(
            E_UNSUPPORTED_OPERATION,
            "TASK_NOT_ACCEPTING_MESSAGES",
            "messages cannot be sent to an existing task (this server has no input-required state); start a new task by sending the message with the contextId only",
        ));
    }
    if let Some(c) = &ctx {
        if !st.context_ok(c) {
            return Err(invalid("unknown contextId (contexts are created by this server on a message without contextId)"));
        }
    }
    let busy = |r: &Registry| -> Option<RpcErr> {
        if r.active_by_context.len() >= st.cfg.max_concurrent_tasks {
            return Some(
                rerr(
                    E_SERVER,
                    "RESOURCE_EXHAUSTED",
                    format!(
                        "at most {} tasks may run at once",
                        st.cfg.max_concurrent_tasks
                    ),
                )
                .http(429),
            );
        }
        None
    };
    if let Some(e) = busy(&st.reg.lock().unwrap()) {
        return Err(e);
    }
    // A message without contextId starts a new context. Only the id is minted
    // here; nothing is created on disk until the engine admits the run.
    let fresh = ctx.is_none();
    let ctx = ctx.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let (started_tx, started_rx) = oneshot::channel();
    let (res_tx, mut res_rx) = oneshot::channel();
    let (tx, rx) = broadcast::channel(16);
    let (done, _) = watch::channel(false);
    let entry = Arc::new(Entry {
        context_id: ctx.clone(),
        fresh,
        marked: std::sync::atomic::AtomicBool::new(false),
        cancel: st.root.child_token(),
        tx,
        done,
    });
    {
        let mut r = st.reg.lock().unwrap();
        if r.active_by_context.contains_key(&ctx) {
            return Err(rerr(
                E_UNSUPPORTED_OPERATION,
                "CONTEXT_BUSY",
                "a run is already in flight for this context",
            ));
        }
        if let Some(e) = busy(&r) {
            return Err(e);
        }
        if fresh && st.contexts.fetch_add(1, Ordering::SeqCst) >= st.cfg.max_contexts {
            st.contexts.fetch_sub(1, Ordering::SeqCst);
            return Err(rerr(
                E_SERVER,
                "RESOURCE_EXHAUSTED",
                format!(
                    "at most {} contexts may exist; existing contexts keep working, the operator must remove old sessions to start new ones",
                    st.cfg.max_contexts
                ),
            )
            .http(429));
        }
        r.active_by_context.insert(ctx.clone(), entry.clone());
    }
    {
        let (st2, e2, text, a2a_user_message, workboard) = (
            st.clone(),
            entry.clone(),
            req.text.clone(),
            req.a2a_user_message.clone(),
            req.workboard.clone(),
        );
        let mut runs = st.runs.lock().unwrap();
        while runs.try_join_next().is_some() {}
        runs.spawn(async move {
            let r = execute(
                st2.clone(),
                e2.clone(),
                text,
                a2a_user_message,
                workboard,
                started_tx,
            )
            .await;
            let task = {
                // the task id is whatever the sink registered for this entry
                let reg = st2.reg.lock().unwrap();
                reg.active_by_task
                    .iter()
                    .find(|(_, v)| Arc::ptr_eq(v, &e2))
                    .map(|(k, _)| k.clone())
            };
            finish(&st2, &e2, task.as_deref());
            let _ = res_tx.send(r);
        });
    }
    let started = tokio::select! {
        biased;
        t = started_rx => t.ok(),
        _ = tokio::time::sleep(Duration::from_secs(st.cfg.request_timeout_secs)) => {
            if req.workboard.is_some() {
                entry.cancel.cancel();
            }
            None
        },
    };
    match started {
        Some(task_id) => Ok(Admitted { task_id, entry, rx }),
        None => match (&mut res_rx).await {
            Ok(Err(e)) => Err(refused(&e)),
            _ => Err(rerr(E_INTERNAL, "INTERNAL", "the run did not start")),
        },
    }
}

// ------------------------------------------------------- get / list

/// Every state name the A2A 1.0 `TaskState` enum defines. This server only
/// reaches some of them; filtering on the others is valid and returns nothing.
const TASK_STATES: [&str; 9] = [
    "TASK_STATE_AUTH_REQUIRED",
    "TASK_STATE_UNSPECIFIED",
    "TASK_STATE_SUBMITTED",
    "TASK_STATE_WORKING",
    "TASK_STATE_COMPLETED",
    "TASK_STATE_FAILED",
    "TASK_STATE_CANCELED",
    "TASK_STATE_INPUT_REQUIRED",
    "TASK_STATE_REJECTED",
];

fn task_state_filter(value: &Value) -> Result<Option<&str>, RpcErr> {
    if let Some(state) = value.as_str() {
        if state == "TASK_STATE_UNSPECIFIED" {
            return Ok(None);
        }
        return if TASK_STATES.contains(&state) {
            Ok(Some(state))
        } else {
            Err(invalid(format!("invalid status value `{state}`")))
        };
    }

    if let Some(number) = value.as_u64() {
        let state = match number {
            0 => return Ok(None),
            1 => "TASK_STATE_SUBMITTED",
            2 => "TASK_STATE_WORKING",
            3 => "TASK_STATE_COMPLETED",
            4 => "TASK_STATE_FAILED",
            5 => "TASK_STATE_CANCELED",
            6 => "TASK_STATE_INPUT_REQUIRED",
            7 => "TASK_STATE_REJECTED",
            8 => "TASK_STATE_AUTH_REQUIRED",
            _ => return Err(invalid(format!("invalid numeric status value `{number}`"))),
        };
        return Ok(Some(state));
    }

    Err(invalid("status must be a string or integer enum value"))
}

fn history_length(params: &Value) -> Result<Option<usize>, RpcErr> {
    match protojson_count(params, "historyLength", "history_length")? {
        Some(n) if n > i32::MAX as u64 => Err(invalid(
            "historyLength must be between 0 and 2147483647 inclusive",
        )),
        Some(n) => Ok(Some(n as usize)),
        None => Ok(None),
    }
}

/// Read a non-negative count under either the JSON name or the ProtoJSON
/// snake_case name. Supplying both spellings is ambiguous and rejected.
/// A decimal string is equivalent to the number, per the A2A JSON schema.
fn protojson_count(
    params: &Value,
    json_name: &str,
    proto_name: &str,
) -> Result<Option<u64>, RpcErr> {
    let raw = match (params.get(json_name), params.get(proto_name)) {
        (Some(_), Some(_)) => {
            return Err(invalid(format!(
                "use only one of {json_name} or {proto_name}"
            )))
        }
        (a, b) => a.or(b),
    };
    let bad = || invalid(format!("{json_name} must be a non-negative integer"));
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(_)) => raw.and_then(Value::as_u64).map(Some).ok_or_else(bad),
        Some(Value::String(s)) => {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            s.parse::<u64>().map(Some).map_err(|_| bad())
        }
        Some(_) => Err(bad()),
    }
}

/// Decode a ProtoJSON timestamp into epoch nanoseconds without losing fraction precision.
fn parse_iso(s: &str) -> Option<i128> {
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, m, dd): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    if date.len() != 10
        || date.as_bytes()[4] != b'-'
        || date.as_bytes()[7] != b'-'
        || !date
            .bytes()
            .enumerate()
            .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
        || d.next().is_some()
        || y > 9999
        || !(1..=12).contains(&m)
    {
        return None;
    }
    let (clock, offset_seconds) = if let Some(clock) = time.strip_suffix('Z') {
        (clock, 0_i64)
    } else {
        let split = time.char_indices().find(|(_, c)| *c == '+' || *c == '-')?;
        let (clock, offset) = time.split_at(split.0);
        let sign = if split.1 == '+' { 1_i64 } else { -1_i64 };
        let offset = &offset[1..];
        let (oh, om) = offset.split_once(':')?;
        if oh.len() != 2
            || om.len() != 2
            || !oh.bytes().all(|b| b.is_ascii_digit())
            || !om.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let (oh, om): (i64, i64) = (oh.parse().ok()?, om.parse().ok()?);
        if oh > 23 || om > 59 {
            return None;
        }
        (clock, sign * (oh * 3600 + om * 60))
    };
    let (clock, fraction) = match clock.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (clock, None),
    };
    let fraction_nanos: i128 = match fraction {
        None => 0,
        Some("") => return None,
        Some(fraction) => {
            if fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            format!("{fraction:0<9}").parse().ok()?
        }
    };
    let mut t = clock.split(':');
    let (hs, mis, ses) = (t.next()?, t.next()?, t.next()?);
    if hs.len() != 2 || mis.len() != 2 || ses.len() != 2 || t.next().is_some() {
        return None;
    }
    let (h, mi, se): (i64, i64, i64) = (hs.parse().ok()?, mis.parse().ok()?, ses.parse().ok()?);
    if !hs.bytes().all(|b| b.is_ascii_digit())
        || !mis.bytes().all(|b| b.is_ascii_digit())
        || !ses.bytes().all(|b| b.is_ascii_digit())
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&mi)
        || !(0..=59).contains(&se)
    {
        return None;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if dd < 1 || dd > month_days[(m - 1) as usize] {
        return None;
    }
    // Gregorian calendar date to days since 1970-01-01.
    let y2 = y - i64::from(m <= 2);
    let era = y2.div_euclid(400);
    let yoe = y2.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + dd - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + h * 3600 + mi * 60 + se - offset_seconds;
    // google.protobuf.Timestamp spans 0001-01-01T00:00:00Z .. 9999-12-31T23:59:59Z
    // after the offset is applied.
    if !(-62_135_596_800..=253_402_300_799).contains(&seconds) {
        return None;
    }
    Some(i128::from(seconds) * 1_000_000_000 + fraction_nanos)
}

#[cfg(test)]
mod list_task_timestamp_tests {
    use super::parse_iso;

    #[test]
    fn protojson_offsets_preserve_nanoseconds_and_normalized_utc_limits() {
        let utc = parse_iso("2026-12-08T03:07:04.123456789Z").unwrap();
        assert_eq!(parse_iso("2026-12-07T20:07:04.123456789-07:00"), Some(utc));
        assert_eq!(parse_iso("2026-12-08T08:37:04.123456789+05:30"), Some(utc));
        assert_eq!(parse_iso("2026-12-08T03:07:04.123456790Z"), Some(utc + 1));
        assert_eq!(
            parse_iso("2026-12-08T03:07:04.1Z"),
            parse_iso("2026-12-08T03:07:04.100000000Z")
        );

        let first = Some(-62_135_596_800i128 * 1_000_000_000);
        let last = Some(253_402_300_799i128 * 1_000_000_000 + 999_999_999);
        assert_eq!(parse_iso("0001-01-01T00:00:00Z"), first);
        assert_eq!(parse_iso("0000-12-31T23:59:00-00:01"), first);
        assert_eq!(parse_iso("9999-12-31T23:59:59.999999999Z"), last);
        for malformed in [
            "2026-12-08T03:07:04.Z",
            "2026-12-08T03:07:04+01:+1",
            "2026-12-08T03:07:04+01:-1",
            "2026-12-08T03:07:04+1:00",
            "2026-12-08T03:07:04-+1:00",
            "0000-12-31T23:59:00Z",
            "0001-01-01T00:00:00+00:01",
            "9999-12-31T23:59:59-00:01",
        ] {
            assert_eq!(parse_iso(malformed), None, "{malformed}");
        }
    }
}

fn get_task(st: &State, params: &Value) -> Result<Value, RpcErr> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("id is required"))?;
    let history = history_length(params)?;
    st.task_json(id, history, true)
        .map_err(internal)?
        .ok_or_else(|| {
            rerr(E_TASK_NOT_FOUND, "TASK_NOT_FOUND", "Task not found").meta("taskId", id)
        })
}

fn list_tasks(st: &State, params: &Value) -> Result<Value, RpcErr> {
    let page_size = match protojson_count(params, "pageSize", "page_size")? {
        None => 50,
        Some(n) if (1..=100).contains(&n) => n as usize,
        Some(n) => {
            return Err(invalid(format!(
                "pageSize must be between 1 and 100 inclusive, got {n}"
            )))
        }
    };
    let token = match protojson_field(params, "pageToken", "page_token")? {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(invalid("pageToken must be a string")),
    };
    let history = history_length(params)?;
    let want_state = match params.get("status") {
        None | Some(Value::Null) => None,
        Some(value) => task_state_filter(value)?,
    };
    let want_ctx = protojson_field(params, "contextId", "context_id")?
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty());
    let after = match protojson_field(params, "statusTimestampAfter", "status_timestamp_after")? {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(
            parse_iso(s)
                .ok_or_else(|| invalid("statusTimestampAfter must be a ProtoJSON timestamp"))?,
        ),
        Some(_) => return Err(invalid("statusTimestampAfter must be a timestamp string")),
    };
    let artifacts = protojson_field(params, "includeArtifacts", "include_artifacts")?
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let scope = json!([want_ctx, want_state, after.map(|a| a.to_string())]);
    let fingerprint = crate::instructions::sha256_hex(scope.to_string().as_bytes());
    let cursor: Option<(Option<i128>, u128)> = token
        .map(|value| {
            let bad = || invalid("invalid pageToken; restart ListTasks without a token");
            // Only the token protocol's bounded textual fields are accepted.
            if value.len() > 192 {
                return Err(bad());
            }
            let mut fields = value.split(':');
            let epoch = fields.next().ok_or_else(bad)?;
            let scope = fields.next().ok_or_else(bad)?;
            let timestamp = fields.next().ok_or_else(bad)?;
            let sequence = fields.next().ok_or_else(bad)?;
            if fields.next().is_some()
                || uuid::Uuid::parse_str(epoch).ok() != Some(st.cursor_epoch)
                || scope != fingerprint
            {
                return Err(bad());
            }
            let timestamp = if timestamp == "-" {
                None
            } else {
                Some(timestamp.parse::<i128>().map_err(|_| bad())?)
            };
            Ok((timestamp, sequence.parse::<u128>().map_err(|_| bad())?))
        })
        .transpose()?;
    let ids: Vec<_> = {
        let reg = st.reg.lock().unwrap();
        reg.order
            .iter()
            .enumerate()
            .map(|(offset, id)| (reg.evicted + offset as u128, id.clone()))
            .collect()
    };
    let mut matched = vec![];
    for (sequence, id) in ids {
        let Some(task) = st.task_json(&id, history, artifacts).map_err(internal)? else {
            continue;
        };
        if want_ctx.is_some_and(|c| task["contextId"] != c) {
            continue;
        }
        if want_state.is_some_and(|s| task["status"]["state"] != s) {
            continue;
        }
        let timestamp = task["status"]["timestamp"].as_str().and_then(parse_iso);
        if after.is_some_and(|a| timestamp.is_none_or(|ts| ts < a)) {
            continue;
        }
        matched.push(((timestamp, sequence), task));
    }
    let total = matched.len();
    // Live keyset walk: retain only entries strictly after the original
    // boundary. Later arrivals or updates ahead of it appear on a fresh walk.
    if let Some(boundary) = cursor {
        matched.retain(|(key, _)| *key < boundary);
    }
    matched.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(*key));
    let mut page_items: Vec<_> = matched.into_iter().take(page_size + 1).collect();
    let has_more = page_items.len() > page_size;
    page_items.truncate(page_size);
    let next = match (has_more, page_items.last()) {
        (true, Some(((timestamp, sequence), _))) => {
            let timestamp = timestamp.map_or_else(|| "-".into(), |ts| ts.to_string());
            format!(
                "{}:{fingerprint}:{timestamp}:{sequence}",
                st.cursor_epoch.simple()
            )
        }
        _ => String::new(),
    };
    let page: Vec<Value> = page_items.into_iter().map(|(_, task)| task).collect();
    Ok(json!({"tasks": page, "nextPageToken": next, "pageSize": page_size, "totalSize": total}))
}

/// `CancelTask`: fires the same cancellation token the CLI/ACP paths use, then
/// waits (bounded) for the engine to write its own terminal record.
async fn cancel_task(st: &Arc<State>, params: &Value) -> Result<Value, RpcErr> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("id is required"))?;
    let entry = st.reg.lock().unwrap().active_by_task.get(id).cloned();
    match entry {
        Some(e) => {
            e.cancel.cancel();
            let mut done = e.done.subscribe();
            let _ = tokio::time::timeout(Duration::from_secs(20), done.wait_for(|d| *d)).await;
        }
        None => {
            if !st.reg.lock().unwrap().index.contains_key(id) {
                return Err(
                    rerr(E_TASK_NOT_FOUND, "TASK_NOT_FOUND", "Task not found").meta("taskId", id)
                );
            }
        }
    }
    let task = st
        .task_json(id, None, true)
        .map_err(internal)?
        .ok_or_else(|| rerr(E_TASK_NOT_FOUND, "TASK_NOT_FOUND", "Task not found"))?;
    if task["status"]["state"] != "TASK_STATE_CANCELED" {
        // already finished some other way (or the engine did not stop in time)
        return Err(rerr(
            E_TASK_NOT_CANCELABLE,
            "TASK_NOT_CANCELABLE",
            format!(
                "the task is not cancelable (state {})",
                task["status"]["state"].as_str().unwrap_or("unknown")
            ),
        )
        .meta("taskId", id));
    }
    Ok(task)
}

async fn send_message(st: &Arc<State>, params: &Value) -> Result<Value, RpcErr> {
    let req = parse_send(st, params)?;
    let adm = admit(st, &req).await?;
    let wait_expired = if req.return_immediately {
        false
    } else {
        let mut done = adm.entry.done.subscribe();
        let expired = tokio::time::timeout(
            Duration::from_secs(st.cfg.request_timeout_secs),
            done.wait_for(|d| *d),
        )
        .await
        .is_err();
        expired
    };
    let task = st
        .task_json(&adm.task_id, req.history, true)
        .map_err(internal)?
        .ok_or_else(|| rerr(E_INTERNAL, "INTERNAL", "task vanished"))?;
    // A terminal snapshot may already be durable even if the completion
    // notification raced the wait deadline. Return that normal result.
    if wait_expired
        && !task["status"]["state"].as_str().is_some_and(|state| {
            is_terminal(state)
                || matches!(
                    state,
                    "TASK_STATE_INPUT_REQUIRED" | "TASK_STATE_AUTH_REQUIRED"
                )
        })
    {
        return Err(rerr(
            E_SERVER,
            BLOCKING_WAIT_TIMEOUT,
            "The blocking wait expired after task admission. Use GetTask with the returned taskId; do not resubmit.",
        )
        .meta("taskId", adm.task_id)
        .meta("contextId", adm.entry.context_id.clone()));
    }
    Ok(json!({"task": task}))
}

pub struct A2aServer {
    origin: String,
    addr: SocketAddr,
    root: CancellationToken,
    join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl A2aServer {
    pub fn card_url(&self) -> String {
        format!("{}/.well-known/agent-card.json", self.origin)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop accepting, cancel in-flight runs and wait for them (bounded).
    pub async fn shutdown(&self) {
        self.root.cancel();
        let j = self.join.lock().unwrap().take();
        if let Some(j) = j {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, j).await;
        }
    }
}

fn clean_line(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The public agent card, generated from the real configuration. It carries no
/// secrets, no filesystem paths and no hostnames other than the advertised address.
fn build_card(loaded: &Loaded, origin: &str, skills: &[(String, String)]) -> Value {
    let a = &loaded.config.a2a;
    let mut sk = vec![json!({
        "id": "run-task",
        "name": "Run a task",
        "description": "Runs one text task with the agent's configured model and tool grants and returns the final text.",
        "tags": ["general"],
        "inputModes": ["text/plain"],
        "outputModes": ["text/plain"],
    })];
    // Agent Skills packages are exposed as names and short descriptions only;
    // never bodies, resources or tool declarations.
    for (name, desc) in skills {
        sk.push(json!({
            "id": format!("skill-{name}"),
            "name": clean_line(name, 64),
            "description": clean_line(desc, 256),
            "tags": ["agent-skill"],
        }));
    }
    json!({
        "name": loaded.config.agent.id,
        "description": a.description.clone().map(|d| clean_line(&d, 512)).unwrap_or_else(|| "Soulsteads native harness agent: runs text tasks under operator-configured model, tool and approval policy.".into()),
        "supportedInterfaces": [{
            "url": format!("{origin}/a2a"),
            "protocolBinding": "JSONRPC",
            "protocolVersion": PROTOCOL_VERSION,
        }],
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": {"streaming": true, "pushNotifications": false, "extendedAgentCard": false},
        "securitySchemes": {"bearer": {"httpAuthSecurityScheme": {
            "scheme": "Bearer",
            "description": "Static bearer token; every task operation requires it. The agent card itself is public.",
        }}},
        "securityRequirements": [{"schemes": {"bearer": {"list": []}}}],
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": sk,
    })
}

async fn card(AxState(st): AxState<Arc<State>>, headers: HeaderMap) -> Response {
    if !host_allowed(&st, &headers) {
        return host_refused();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=60")
        .header(header::ETAG, format!("\"{}\"", st.card_etag))
        .body(Body::from(st.card_json.clone()))
        .unwrap()
}

/// Keep slow handshakes out of the accept loop and bound open connections.
async fn serve_tls(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    app: Router,
    stop: CancellationToken,
) {
    use hyper_util::{
        rt::{TokioIo, TokioTimer},
        service::TowerToHyperService,
    };
    const DEADLINE: Duration = Duration::from_secs(5);
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = stop.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => continue,
            accepted = listener.accept() => accepted,
        };
        let Ok((socket, _)) = accepted else { break };
        if connections.len() >= 128 {
            continue;
        }
        let (tls, app, stop) = (tls.clone(), app.clone(), stop.clone());
        connections.spawn(async move {
            let Ok(Ok(stream)) = tokio::time::timeout(DEADLINE, tls.accept(socket)).await else {
                return;
            };
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(DEADLINE)
                .max_headers(64)
                .max_buf_size(32 * 1024)
                .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app));
            tokio::pin!(conn);
            tokio::select! {
                _ = stop.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = tokio::time::timeout(DEADLINE, conn).await;
                }
                _ = &mut conn => {}
            }
        });
    }
    drop(listener);
    stop.cancel();
    while connections.join_next().await.is_some() {}
}

pub async fn start(loaded: Loaded, home: PathBuf) -> Result<A2aServer, HarnessError> {
    let cfg = loaded.config.a2a.clone();
    if !cfg.enabled {
        return Err(HarnessError::A2aDisabled);
    }
    let bind = cfg.bind_addr()?;
    let tls = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert), Some(key)) => {
            let workspace = loaded
                .config
                .grants
                .workspace
                .as_ref()
                .map(|p| p.canonicalize())
                .transpose()?;
            Some(crate::tls::acceptor(
                workspace.as_deref(),
                &loaded.config_dir.join(cert),
                &loaded.config_dir.join(key),
                false,
            )?)
        }
        _ => None,
    };
    // Fail closed before binding: engine must build (model, endpoint, grants).
    let mut engine = build_engine(&loaded, &home, Arc::new(NullSink))?;
    let var = cfg.token_env.clone().unwrap_or_default();
    let token = std::env::var(&var).map_err(|_| HarnessError::MissingCredential(var.clone()))?;
    validate_token(&var, &token)?;
    if loaded.config.skills.sync.is_some() {
        crate::skill_sync::on_start(&loaded, &CancellationToken::new()).await?;
        // The published agent card must reflect the new local catalog.
        engine = build_engine(&loaded, &home, Arc::new(NullSink))?;
    }
    let skills: Vec<(String, String)> = engine
        .skills
        .as_ref()
        .map(|s| {
            s.skills
                .iter()
                .filter(|k| k.user_invocable && k.model_invocable)
                .map(|k| (k.name.clone(), k.description.clone()))
                .collect()
        })
        .unwrap_or_default();
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| HarnessError::Io(format!("a2a bind {bind}: {e}")))?;
    let addr = listener.local_addr()?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    let authority = cfg.public_host.as_ref().map_or_else(
        || addr.to_string(),
        |host| format!("{host}:{}", addr.port()),
    );
    let origin = format!("{scheme}://{authority}");
    let card_json = build_card(&loaded, &origin, &skills).to_string();
    let card_etag: String = Sha256::digest(card_json.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let root = CancellationToken::new();
    let store = SessionStore::new(&home, &loaded.config.agent.id);
    let markers = home
        .join("agents")
        .join(&loaded.config.agent.id)
        .join("a2a-contexts");
    // Report (never fix) loose pre-existing state on stderr, one JSON line each.
    let mut loose = store.loose_state(None);
    if let Some(m) = crate::private::loose_mode(&markers, true) {
        loose.push((markers.clone(), m));
    }
    for (p, m) in loose {
        eprintln!(
            "{}",
            json!({"type": "state_permissions_loose", "path": p.to_string_lossy(), "mode": format!("{m:04o}")})
        );
    }
    let st = Arc::new(State {
        addr,
        card_json,
        card_etag,
        root: root.clone(),
        token_digest: Sha256::digest(token.as_bytes()).into(),
        cfg: cfg.clone(),
        loaded: Arc::new(loaded),
        home,
        store,
        markers,
        reg: Mutex::new(Registry::default()),
        cursor_epoch: uuid::Uuid::new_v4(),
        runs: Mutex::new(tokio::task::JoinSet::new()),
        streams: AtomicUsize::new(0),
        contexts: AtomicUsize::new(0),
    });
    drop(token);
    st.rebuild_index();
    let app = Router::new()
        .route("/.well-known/agent-card.json", get(card))
        .route("/a2a", post(rpc))
        // 404 and 405 answers are Host-checked too: a bad Host never learns
        // anything about the routes.
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(st.clone());
    let r2 = root.clone();
    let join = tokio::spawn(async move {
        if let Some(tls) = tls {
            serve_tls(listener, tls, app, r2).await;
        } else {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { r2.cancelled().await })
                .await;
        }
    });
    let _ = (HeaderMap::new(), st.root.is_cancelled());
    Ok(A2aServer {
        origin,
        addr,
        root,
        join: Mutex::new(Some(join)),
    })
}

#[cfg(test)]
mod user_history_tests {
    use super::*;
    use crate::journal::A2aTextPartBoundary;

    fn project(text: &str, spans: &[(usize, usize)]) -> Option<Vec<Value>> {
        let spans: Vec<_> = spans
            .iter()
            .map(|&(start, end)| A2aTextPartBoundary { start, end })
            .collect();
        user_history_parts(text, &spans, str::to_owned)
    }

    #[test]
    fn history_requires_the_exact_separator_order_and_coverage() {
        for spans in [
            vec![(0, 2), (4, 6)],
            vec![(2, 6), (0, 2)],
            vec![(0, 2), (0, 6)],
            vec![(0, 2), (3, 5)],
            vec![(1, 6)],
            vec![(0, 1), (3, 6)],
            vec![(0, 2), (3, 7)],
            vec![],
        ] {
            assert!(project("é\nabc", &spans).is_none(), "{spans:?}");
        }
        assert!(project("éxabc", &[(0, 2), (3, 6)]).is_none());
    }

    #[test]
    fn history_preserves_empty_parts_unicode_and_embedded_newlines() {
        let text = "é\n\n\na\n\n";
        let spans = [(0, 0), (0, 0), (0, 3), (4, 4), (5, 7), (8, 8)];
        assert_eq!(
            project(text, &spans).unwrap(),
            ["", "", "é\n", "", "a\n", ""].map(|part| json!({"text": part}))
        );
        assert_eq!(project("", &[(0, 0)]).unwrap(), [json!({"text": ""})]);
        assert!(project("", &[]).is_none());
    }
}

#[cfg(test)]
mod workboard_output_tests {
    use super::*;

    #[test]
    fn workboard_lease_is_hidden_in_a2a_artifact_and_history() {
        let run = "test-run".to_string();
        let token = uuid::Uuid::new_v4().to_string();
        let unrelated_id = uuid::Uuid::new_v4().to_string();
        let records = vec![
            (
                1,
                Record::RunStarted {
                    run_id: run.clone(),
                    system_sha256: String::new(),
                },
            ),
            (
                2,
                Record::ToolAttempt {
                    run_id: run.clone(),
                    attempt_id: "attempt".into(),
                    call_id: "call".into(),
                    name: "mcp__board__workboard_execute".into(),
                    arguments: json!({"op":"issue_claim","key":"DEMO-1"}).to_string(),
                    effect: "unknown".into(),
                    check_id: None,
                },
            ),
            (
                3,
                Record::ToolResult {
                    run_id: run.clone(),
                    attempt_id: "attempt".into(),
                    call_id: "call".into(),
                    status: "ok".into(),
                    content: format!(
                        "{}\n[structuredContent] {{}}",
                        json!({"claimed":{"key":"DEMO-1","lease":{"token":token,"expires_at":1}}})
                    ),
                    truncated: false,
                    check_id: None,
                },
            ),
            (
                4,
                Record::AssistantMessage {
                    run_id: run.clone(),
                    content: Some(format!("Lease {token}; report {unrelated_id}")),
                    tool_calls: vec![],
                    attempt_ids: vec![],
                    check_id: None,
                },
            ),
            (
                5,
                Record::RunFinished {
                    run_id: run.clone(),
                    status: "completed".into(),
                    reason: None,
                    provider_failure: None,
                    context_limit: None,
                },
            ),
        ];
        let task = build_task(&run, "context", &records, false, None, true).unwrap();
        assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
        for field in ["artifacts", "history"] {
            let public = task[field].to_string();
            assert!(
                !public.contains(&token),
                "workboard lease escaped into {field}"
            );
            assert!(public.contains(&unrelated_id));
            assert!(public.contains("[redacted Workboard lease]"));
        }
    }

    #[test]
    fn workboard_event_arrays_do_not_hide_normal_a2a_text() {
        let run_id = "test-run".to_owned();
        let records = vec![
            (
                1,
                Record::ToolAttempt {
                    run_id: run_id.clone(),
                    attempt_id: "attempt".into(),
                    call_id: "call".into(),
                    name: "mcp__board__workboard_execute".into(),
                    arguments: json!({"op":"events","key":"DEMO-1"}).to_string(),
                    effect: "unknown".into(),
                    check_id: None,
                },
            ),
            (
                2,
                Record::ToolResult {
                    run_id,
                    attempt_id: "attempt".into(),
                    call_id: "call".into(),
                    status: "ok".into(),
                    content: "[]\n[structuredContent] {\"result\":[]}".into(),
                    truncated: false,
                    check_id: None,
                },
            ),
        ];
        let filter = workboard::LeaseOutputFilter::from_records(&records);
        assert_eq!(
            filter.clean("No issue events yet.".into()),
            "No issue events yet."
        );
    }
}
