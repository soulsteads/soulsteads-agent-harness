//! The rmcp transport owns framing, but only a live, attested vault lease may
//! authorize an HTTP POST. Unsolicited streams and teardown never use credentials.
use super::session::Lease;
use futures::stream::BoxStream;
use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::streamable_http_client::{
        SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
    },
};
use std::{
    borrow::Cow,
    collections::HashMap,
    marker::PhantomData,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<Mutex<Option<Authorization>>>);

struct Authorization {
    token: HeaderValue,
    phase: Phase,
}

pub(crate) enum Phase {
    Startup,
    Listing,
    Call(String),
    Consumed,
}

pub(crate) struct Permit<'a> {
    gate: &'a Gate,
    _lease: PhantomData<&'a Lease>,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.gate.0.lock() {
            *active = None;
        }
    }
}

impl Gate {
    pub(crate) fn enter<'a>(&'a self, lease: &'a Lease, phase: Phase) -> Result<Permit<'a>, ()> {
        let mut active = self.0.lock().map_err(|_| ())?;
        if active.is_some() {
            return Err(());
        }
        let mut token =
            HeaderValue::from_str(&format!("Bearer {}", lease.access())).map_err(|_| ())?;
        token.set_sensitive(true);
        *active = Some(Authorization { token, phase });
        Ok(Permit {
            gate: self,
            _lease: PhantomData,
        })
    }

    fn header(&self, msg: &ClientJsonRpcMessage) -> Result<HeaderValue, HttpError> {
        let mut active = self.0.lock().map_err(|_| refused())?;
        let grant = active.as_mut().ok_or_else(refused)?;
        let value = serde_json::to_value(msg).map_err(|_| refused())?;
        let method = value
            .get("method")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(refused)?;
        let allowed = match &grant.phase {
            Phase::Startup => matches!(
                method,
                "server/discover" | "initialize" | "notifications/initialized" | "tools/list"
            ),
            Phase::Listing => method == "tools/list",
            Phase::Consumed => false,
            Phase::Call(expected) => {
                method == "tools/call"
                    && value.get("params").is_some_and(|params| {
                        params.get("name").and_then(serde_json::Value::as_str)
                            == Some(expected.as_str())
                            && params
                                .get("arguments")
                                .and_then(serde_json::Value::as_object)
                                .is_some_and(|args| args.is_empty())
                    })
            }
        };
        if !allowed {
            return Err(refused());
        }
        let header = grant.token.clone();
        if matches!(grant.phase, Phase::Call(_)) {
            grant.phase = Phase::Consumed;
        }
        Ok(header)
    }
}

#[derive(Clone)]
pub(crate) struct LeaseClient {
    pub(crate) inner: reqwest::Client,
    pub(crate) gate: Gate,
}

type HttpError = StreamableHttpError<reqwest::Error>;
fn refused() -> HttpError {
    StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed(
        "OAuth transport authorization refused",
    ))
}

impl StreamableHttpClient for LeaseClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth,
            headers,
            16 * 1024 * 1024,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth: Option<String>,
        mut headers: HashMap<HeaderName, HeaderValue>,
        max_sse: usize,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        if auth.is_some() || headers.contains_key(&AUTHORIZATION) {
            return Err(refused());
        }
        headers.insert(AUTHORIZATION, self.gate.header(&message)?);
        self.inner
            .post_message_with_max_sse_event_size(uri, message, session_id, None, headers, max_sse)
            .await
    }

    async fn delete_session(
        &self,
        _: Arc<str>,
        _: Arc<str>,
        _: Option<String>,
        _: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        // Let the scoped session expire remotely. Never emit a teardown request.
        Ok(())
    }

    async fn get_stream(
        &self,
        _: Arc<str>,
        _: Option<Arc<str>>,
        _: Option<String>,
        _: Option<String>,
        _: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<sse_stream::Sse, SseError>>, HttpError> {
        Err(StreamableHttpError::ServerDoesNotSupportSse)
    }
}
