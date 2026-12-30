//! Provider seam for Chat Completions and the opt-in OpenAI Responses API.

mod anthropic;
mod gemini;
mod openai;
mod responses;

pub(crate) use openai::{chat_host_is_loopback, endpoint_hash};
pub use openai::{OfflineIdentity, OpenAiCompat};

pub use crate::error::RouterErrorCategory;

use crate::{
    config::{ProviderConfig, ProviderKind},
    error::HarnessError,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

fn with_read_timeout(
    builder: reqwest::ClientBuilder,
    seconds: Option<u64>,
) -> Result<reqwest::ClientBuilder, HarnessError> {
    let Some(seconds) = seconds else {
        return Ok(builder);
    };
    let timeout = std::time::Duration::from_secs(seconds);
    if timeout.is_zero() || std::time::Instant::now().checked_add(timeout).is_none() {
        return Err(HarnessError::Config(
            "provider.read_timeout_secs must be a positive, representable duration".into(),
        ));
    }
    Ok(builder.read_timeout(timeout))
}

// Construct the exact HTTP credential used by the adapter. Offline diagnostics
// use the same check without building a client or starting a request.
pub(crate) fn credential_header(
    kind: ProviderKind,
    secret: &str,
) -> Result<reqwest::header::HeaderValue, HarnessError> {
    use reqwest::header::HeaderValue;
    let mut value = match kind {
        ProviderKind::ChatCompletions | ProviderKind::Responses => {
            HeaderValue::from_str(&format!("Bearer {secret}"))
        }
        ProviderKind::Anthropic | ProviderKind::Gemini => HeaderValue::from_str(secret),
    }
    .map_err(|_| {
        HarnessError::Config(format!(
            "{} credential is not a valid header value",
            kind.as_str()
        ))
    })?;
    value.set_sensitive(true);
    Ok(value)
}

pub(crate) fn from_config(
    cfg: &ProviderConfig,
    memory_enabled: bool,
) -> Result<Arc<dyn Provider>, HarnessError> {
    match cfg.kind()? {
        ProviderKind::ChatCompletions => Ok(Arc::new(OpenAiCompat::from_config_for_memory(
            cfg,
            memory_enabled,
        )?)),
        ProviderKind::Responses => Ok(Arc::new(responses::Responses::from_config(cfg)?)),
        ProviderKind::Anthropic => Ok(Arc::new(anthropic::Anthropic::from_config(cfg)?)),
        ProviderKind::Gemini => Ok(Arc::new(gemini::Gemini::from_config(cfg)?)),
    }
}

pub(crate) fn workflow_provider(
    cfg: &ProviderConfig,
    durable: bool,
) -> Result<Arc<dyn Provider>, HarnessError> {
    Ok(Arc::new(OpenAiCompat::for_workflow(cfg, durable)?))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON text exactly as emitted by the model.
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    /// A user message with attached images (text first, then the images). The
    /// serialized form carries image REFERENCES only; bytes are loaded from the
    /// session's image sidecar just before a request is sent.
    UserImages {
        content: String,
        images: Vec<crate::image::ImageRef>,
    },
    Assistant {
        content: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ModelRequest {
    /// Requested reasoning effort; an adapter must map the level or reject.
    pub reasoning_effort: Option<crate::reasoning::ReasoningEffort>,
    /// Explicit per-request output cap; adapters must enforce it or refuse.
    pub max_output_tokens: Option<u32>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    /// Adapters must require a model-selected call or return an error, never
    /// silently downgrade to auto. The engine also rejects a tool-free reply.
    pub require_tool_call: bool,
    pub max_response_bytes: usize,
}

/// Optional breakdowns of reported prompt/completion tokens, not additional tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct UsageDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
}

impl UsageDetails {
    pub fn is_empty(&self) -> bool {
        self.cached_input_tokens.is_none() && self.reasoning_output_tokens.is_none()
    }

    pub(crate) fn from_wire(value: &Value, input: &str, output: &str) -> Self {
        Self {
            cached_input_tokens: value[input]["cached_tokens"].as_u64(),
            reasoning_output_tokens: value[output]["reasoning_tokens"].as_u64(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Usage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "UsageDetails::is_empty")]
    pub details: UsageDetails,
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
    pub usage: Usage,
    /// Model identifier the server reported serving, if any.
    pub served_model: Option<String>,
}

impl ModelResponse {
    /// A provider-confirmed output ceiling with no usable text or calls.
    fn output_limit(usage: Usage, served_model: Option<String>) -> Self {
        Self {
            content: None,
            tool_calls: Vec::new(),
            finish_reason: Some("length".into()),
            usage,
            served_model,
        }
    }
}

/// What this provider configuration claims. These are DECLARED by the adapter,
/// not probed from the server; `source` says so.
#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub provider: &'static str,
    pub model: String,
    pub tool_calls: bool,
    pub parallel_tool_calls_executed: bool,
    pub streaming: bool,
    /// The configured model is declared (by the operator, not probed) to accept
    /// image content in user messages.
    pub vision: bool,
    pub source: &'static str,
}

/// Callback receiving streamed text fragments (an alias so `async_trait`
/// keeps it higher-ranked over the fragment's lifetime).
pub type OnText<'a> = dyn Fn(&str) + Send + Sync + 'a;

/// Transport-local material for one working run, never serialized or logged.
pub struct WorkingRun {
    responses: responses::replay::State,
}

impl WorkingRun {
    pub(crate) fn new() -> Self {
        Self {
            responses: responses::replay::State::default(),
        }
    }

    pub(crate) fn requires_tool_history(&self) -> bool {
        self.responses.bytes() != 0
    }

    pub(crate) fn message_budget(&self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            max.saturating_sub(self.responses.bytes()).max(1)
        }
    }
}

// The engine scopes this to a single provider future. No retry metadata escapes
// into public diagnostics or another in-flight request.
tokio::task_local! {
    static ROUTER_ADMISSION_DELAY: std::cell::Cell<Option<std::time::Duration>>;
}

pub(crate) async fn capture_router_admission_delay<T>(
    attempt: impl std::future::Future<Output = T>,
) -> (T, Option<std::time::Duration>) {
    ROUTER_ADMISSION_DELAY
        .scope(std::cell::Cell::new(None), async {
            let result = attempt.await;
            (result, ROUTER_ADMISSION_DELAY.with(std::cell::Cell::take))
        })
        .await
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn model(&self) -> &str;
    /// Operator-declared policy for the working model, if supported.
    fn reasoning_policy(&self) -> Option<&crate::reasoning::ReasoningPolicy> {
        None
    }
    /// Stable identity of the endpoint as a hex SHA-256 of a normalised base
    /// URL. Never includes credentials (userinfo, query and fragment are
    /// stripped before hashing). Recorded in the journal and compared on resume.
    fn endpoint_id(&self) -> String;

    /// A stateful wire continuation must not resend an interrupted request.
    fn allows_interrupted_stream_retry(&self) -> bool {
        true
    }

    /// Working-run dispatch; other provider calls never see this state.
    async fn complete_working(
        &self,
        req: &ModelRequest,
        on_text: &OnText<'_>,
        _run: &mut WorkingRun,
    ) -> Result<ModelResponse, HarnessError> {
        self.complete_streaming(req, on_text).await
    }

    /// Cancellation/deadline are applied by the engine by dropping this future.
    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, HarnessError>;

    /// Like [`complete`](Self::complete), calling `on_text` with each text
    /// fragment as it arrives when the provider streams. The returned response
    /// is the COMPLETE message (what the engine journals and acts on).
    /// Default: no streaming.
    async fn complete_streaming(
        &self,
        req: &ModelRequest,
        on_text: &OnText<'_>,
    ) -> Result<ModelResponse, HarnessError> {
        let _ = on_text;
        self.complete(req).await
    }
}

/// Refuse, before any request, a message whose image the adapter is not declared
/// to accept or whose bytes were not loaded: an image is never dropped.
fn check_images(vision: bool, req: &ModelRequest) -> Result<(), HarnessError> {
    let mut bytes = 0;
    for m in &req.messages {
        if let Message::UserImages { images, .. } = m {
            if !vision {
                return Err(HarnessError::UnsupportedMedia(
                    "this request carries images but provider.vision is not enabled; nothing was sent".into(),
                ));
            }
            for i in images {
                i.verify_metadata(crate::image::MAX_MAX_IMAGE_BYTES)
                    .map_err(|why| HarnessError::InvalidImage(why.into()))?;
                i.verify_loaded(crate::image::MAX_MAX_IMAGE_BYTES)?;
                bytes += i.wire_bytes();
                crate::image::check_wire_total(bytes)?;
            }
        }
    }
    Ok(())
}

/// Bound on [`ProviderDiagnostic::detail`] (bytes, after redaction).
pub const DIAGNOSTIC_DETAIL_MAX: usize = 512;

/// Structured, redacted record of ONE failed provider request, persisted in
/// the run's terminal journal record so `show` can explain the failure after
/// the process exited. It is descriptive only: classifying a failure never
/// causes a retry, a fallback model or another request.
///
/// Never contains the endpoint URL, credentials or request content: the
/// endpoint is the same SHA-256 fingerprint the session records
/// (`endpoint_sha256`), and `detail` is ADAPTER-AUTHORED text (status line,
/// error kind, byte counts, parser position). Server-supplied error bodies and
/// stream error objects are never copied into it (or into the run's legacy
/// `reason`/`error` text). As a second layer it is still URL/bearer-redacted
/// and bounded to [`DIAGNOSTIC_DETAIL_MAX`] bytes. `served_model` is kept
/// only when [`safe_served_model`] accepts it, otherwise omitted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderDiagnostic {
    /// 1-based ordinal of this request among ALL provider requests of the run
    /// (agent turns and `before_stop` checker requests alike).
    pub request_ordinal: u32,
    /// Where it failed (see [`crate::error::ProviderFacts::stage`]);
    /// `unclassified` when the adapter recorded no stage.
    pub stage: String,
    /// The provider error kind (`transport`, `http_status`,
    /// `malformed_response`, `stream_error`, `response_too_large`, ...).
    pub kind: String,
    /// Status from the HTTP response line, when a response arrived. Never
    /// inferred from error text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub endpoint_sha256: String,
    pub requested_model: String,
    /// Model the server reported serving before the failure, only if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    /// The request asked for an SSE stream.
    pub stream_requested: bool,
    /// Set when the failed request was a `before_stop` checker request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_id: Option<String>,
    pub detail: String,
    #[serde(default)]
    pub detail_truncated: bool,
    /// Router correlation ID, retained only for its 32-character lowercase-hex shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Exact router code from the bounded allowlist; arbitrary codes are omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_error_category: Option<RouterErrorCategory>,
}

impl ProviderDiagnostic {
    /// Keep the existing diagnostic fields in caller-facing output without
    /// exposing the Router correlation metadata retained in private journals.
    pub fn for_output(&self) -> Self {
        Self {
            request_id: None,
            router_error_category: None,
            ..self.clone()
        }
    }

    /// `None` unless `e` is a provider error.
    #[allow(clippy::too_many_arguments)]
    pub fn from_error(
        e: &HarnessError,
        request_ordinal: u32,
        endpoint_sha256: &str,
        requested_model: &str,
        stream_requested: bool,
        check_id: Option<&str>,
    ) -> Option<Self> {
        let HarnessError::Provider {
            kind,
            message,
            facts,
        } = e
        else {
            return None;
        };
        let (detail, detail_truncated) = redact_detail(message);
        Some(Self {
            request_ordinal,
            stage: facts
                .as_ref()
                .map_or("unclassified", |f| f.stage)
                .to_string(),
            kind: (*kind).to_string(),
            http_status: facts.as_ref().and_then(|f| f.http_status),
            endpoint_sha256: endpoint_sha256.to_string(),
            requested_model: requested_model.to_string(),
            served_model: facts
                .as_ref()
                .and_then(|f| f.served_model.as_deref())
                .and_then(|m| safe_served_model(m, None)),
            stream_requested,
            check_id: check_id.map(str::to_string),
            detail,
            detail_truncated,
            request_id: facts.as_ref().and_then(|f| f.router_request_id.clone()),
            router_error_category: facts.as_ref().and_then(|f| f.router_error_category),
        })
    }
}

/// Bound on a recorded served-model id (bytes).
pub const SERVED_MODEL_MAX: usize = 128;

/// A server-reported model id, kept only if it looks like a plain model id:
/// at most [`SERVED_MODEL_MAX`] bytes of `[A-Za-z0-9._:/+-]`, no `//`, and not
/// containing `credential` (the configured key, when one is given). Anything
/// else is omitted (`None`) rather than rewritten, so a recorded served model
/// is always exactly what the server said.
pub fn safe_served_model(m: &str, credential: Option<&str>) -> Option<String> {
    let ok = !m.is_empty()
        && m.len() <= SERVED_MODEL_MAX
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/+-".contains(&b))
        && !m.contains("//")
        && !credential.is_some_and(|k| !k.is_empty() && m.contains(k));
    ok.then(|| m.to_string())
}

/// Redact and bound free error text: control characters become spaces, any
/// token containing `://` becomes `<url>`, the token after `Bearer` becomes
/// `<redacted>`, then the text is cut to [`DIAGNOSTIC_DETAIL_MAX`] bytes on a
/// character boundary.
pub fn redact_detail(s: &str) -> (String, bool) {
    let clean: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out: Vec<String> = vec![];
    let mut after_bearer = false;
    for w in clean.split_whitespace() {
        if after_bearer {
            out.push("<redacted>".into());
            after_bearer = false;
            continue;
        }
        if w.contains("://") {
            out.push("<url>".into());
        } else {
            after_bearer = w
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .eq_ignore_ascii_case("bearer");
            out.push(w.to_string());
        }
    }
    let mut text = out.join(" ");
    if text.len() <= DIAGNOSTIC_DETAIL_MAX {
        return (text, false);
    }
    let mut end = DIAGNOSTIC_DETAIL_MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

#[cfg(test)]
mod diag_tests {
    use super::*;

    #[test]
    fn detail_redacts_urls_bearer_tokens_and_is_bounded() {
        let (d, t) = redact_detail(
            &[
                "error", " send", "ing r", "eques", "t for", " url ", "(http", "://u:", "p@h:1",
                "/v1/c", "hat?k", "ey=s)", " Auth", "oriza", "tion:", " Bear", "er sk", "-123\n",
                "x",
            ]
            .concat(),
        );
        assert_eq!(
            d,
            "error sending request for url <url> Authorization: Bearer <redacted> x"
        );
        assert!(!t);
        let (d, t) = redact_detail(&"é".repeat(400));
        assert!(t && d.len() <= DIAGNOSTIC_DETAIL_MAX && d.chars().all(|c| c == 'é'));
    }

    #[test]
    fn served_model_keeps_plain_ids_and_omits_anything_else() {
        for ok in [
            "fixture-served-model",
            "meta-llama/Llama-3.1-8B-Instruct",
            "qwen2.5:7b",
            "m+x",
        ] {
            assert_eq!(safe_served_model(ok, Some("sk-key1")).as_deref(), Some(ok));
        }
        for bad in [
            "",
            "sk-key1",
            "prefix-sk-key1",
            "http://h/x",
            "m?api_key=x",
            "Bearer x",
            "a=b",
            "u@h",
            "x\n",
            &"m".repeat(SERVED_MODEL_MAX + 1),
        ] {
            assert_eq!(safe_served_model(bad, Some("sk-key1")), None, "{bad}");
        }
        // The diagnostic applies the shape check even without the key.
        let e = HarnessError::provider_at("stream_error_event", "stream_error", "x")
            .with_served_model(Some("m?token=x".into()));
        let d = ProviderDiagnostic::from_error(&e, 1, "", "m", true, None).unwrap();
        assert_eq!(d.served_model, None);
    }

    #[test]
    fn diagnostic_uses_typed_facts_only() {
        // Prose that LOOKS like a status is never parsed into http_status.
        let e = HarnessError::provider_at("stream_incomplete", "transport", "HTTP 429: busy");
        let d = ProviderDiagnostic::from_error(&e, 2, "ab", "m", true, None).unwrap();
        assert_eq!(
            (d.stage.as_str(), d.http_status),
            ("stream_incomplete", None)
        );
        let e = HarnessError::provider_at("http_status", "http_status", "HTTP 401: no")
            .with_http_status(401)
            .with_served_model(None);
        let d = ProviderDiagnostic::from_error(&e, 1, "ab", "m", false, Some("c")).unwrap();
        assert_eq!(
            (d.http_status, d.served_model, d.check_id.as_deref()),
            (Some(401), None, Some("c"))
        );
        let d = ProviderDiagnostic::from_error(
            &HarnessError::provider("x", "y"),
            1,
            "",
            "m",
            false,
            None,
        )
        .unwrap();
        assert_eq!(d.stage, "unclassified");
        assert!(ProviderDiagnostic::from_error(
            &HarnessError::MissingModel,
            1,
            "",
            "m",
            false,
            None
        )
        .is_none());
    }
}
