use super::*;
use serde_json::json;
use std::time::Duration;

// Exact source-only Platform scanner; Harness selects only mixed line endings.
#[allow(
    dead_code,
    reason = "standalone shared scanner also supports literal-pair consumers"
)]
#[path = "../../vendor/soulsteads-platform/sse_framing.rs"]
mod platform_sse_framing;

// Validate before constructing a request or resolving an API key. Userinfo
// would be an implicit second source of credentials, and appending the route
// after a query or fragment does not select the intended API path.
fn parse_chat_base_url(base: &str) -> Result<reqwest::Url, HarnessError> {
    let bad_base = || {
        HarnessError::Config(
            concat!(
                "Chat Completions requires an HTTP(S) base URL without user info, query or ",
                "fragment. Set api_key_env for credentials."
            )
            .into(),
        )
    };
    let url = reqwest::Url::parse(base).map_err(|_| bad_base())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || base.contains(['\\', '\r', '\n', '\t'])
        || !base.split_once("://").is_some_and(|(scheme, rest)| {
            let authority = rest.split('/').next().unwrap_or_default();
            scheme.eq_ignore_ascii_case(url.scheme())
                && !authority.is_empty()
                && !authority.contains('@')
        })
    {
        return Err(bad_base());
    }
    Ok(url)
}

fn chat_base_url(cfg: &ProviderConfig) -> Result<(String, bool), HarnessError> {
    let base = cfg.resolve_base_url()?;
    let url = parse_chat_base_url(&base)?;
    if cfg.api_key_env.is_none() {
        // Preserve existing unauthenticated local and private-network servers.
        return Ok((base, false));
    }
    let invalid = || {
        HarnessError::Config(
            concat!(
                "credentialed Chat Completions requires HTTPS or HTTP on ",
                "localhost or a literal loopback address"
            )
            .into(),
        )
    };
    match url.scheme() {
        "https" => Ok((base, false)),
        "http" if chat_host_is_loopback(&url) => Ok((base, true)),
        _ => Err(invalid()),
    }
}

pub(crate) fn chat_host_is_loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        let host = host.trim_matches(['[', ']']);
        host.eq_ignore_ascii_case("localhost")
            || host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
                std::net::IpAddr::V4(ip) => ip.is_loopback(),
                std::net::IpAddr::V6(ip) => {
                    ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                }
            })
    })
}

pub struct OpenAiCompat {
    client: reqwest::Client,
    url: String,
    endpoint_sha256: String,
    model: String,
    api_key: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    reasoning: Option<crate::reasoning::ReasoningPolicy>,
    extra: Option<serde_json::Map<String, Value>>,
    stream: bool,
    workflow: bool,
    /// Declared by the operator (`provider.vision`), never probed.
    vision: bool,
}

impl OpenAiCompat {
    /// Fails with a structured error when model/endpoint/credential are missing.
    pub fn from_config(cfg: &ProviderConfig) -> Result<Self, HarnessError> {
        Self::from_config_for_memory(cfg, false)
    }

    pub(super) fn from_config_for_memory(
        cfg: &ProviderConfig,
        memory_enabled: bool,
    ) -> Result<Self, HarnessError> {
        Self::build(cfg, memory_enabled, false, false)
    }

    pub(crate) fn direct(cfg: &ProviderConfig) -> Result<Self, HarnessError> {
        Self::build(cfg, false, true, false)
    }

    pub(super) fn for_workflow(cfg: &ProviderConfig, durable: bool) -> Result<Self, HarnessError> {
        if cfg.stream == Some(true) {
            return Err(HarnessError::Unsupported(
                "workflow steps require non-streaming Chat Completions".into(),
            ));
        }
        if !durable {
            return Self::build(cfg, false, false, true);
        }
        // A durable policy pins the actual request destination. Do not accept
        // data the endpoint identity drops or a destination chosen by ambient proxies.
        let url = parse_chat_base_url(&cfg.resolve_base_url()?)?;
        let mut exact = cfg.clone();
        exact.base_url = Some(url.to_string());
        exact.base_url_env = None;
        Self::build(&exact, false, true, true)
    }

    fn build(
        cfg: &ProviderConfig,
        memory_enabled: bool,
        direct: bool,
        workflow: bool,
    ) -> Result<Self, HarnessError> {
        if cfg.kind()? != ProviderKind::ChatCompletions {
            return Err(HarnessError::Unsupported(
                "Chat Completions requires openai-compat".into(),
            ));
        }
        if let Some(reasoning) = &cfg.reasoning {
            reasoning.validate(cfg)?;
        }
        let model = cfg.resolve_model()?;
        let (base, private_loopback) = chat_base_url(cfg)?;
        if memory_enabled {
            crate::tools::local_memory::validate_recipient(&base)?;
        }
        let api_key = cfg.resolve_api_key()?;
        crate::tls::ensure_provider();
        let builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs.unwrap_or(10)))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        let builder = if direct || memory_enabled || private_loopback {
            builder.no_proxy()
        } else {
            builder
        };
        let client = super::with_read_timeout(builder, cfg.read_timeout_secs)?
            .build()
            .map_err(client_build_error)?;
        let extra = match &cfg.extra_body {
            Some(t) => {
                match serde_json::to_value(t).map_err(|e| HarnessError::Config(e.to_string()))? {
                    Value::Object(m) => Some(m),
                    _ => None,
                }
            }
            None => None,
        };
        Ok(Self {
            client,
            endpoint_sha256: endpoint_hash(&base),
            url: format!("{}/chat/completions", base.trim_end_matches('/')),
            model,
            api_key,
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            reasoning: cfg.reasoning.clone(),
            extra,
            stream: cfg.stream.unwrap_or(false),
            workflow,
            vision: cfg.vision.unwrap_or(false),
        })
    }

    fn build_body(&self, req: &ModelRequest) -> Result<Value, HarnessError> {
        self.build_body_with(req, false)
    }

    fn build_body_with(&self, req: &ModelRequest, stream: bool) -> Result<Value, HarnessError> {
        check_images(self.vision, req)?;
        let messages = req
            .messages
            .iter()
            .map(message_json)
            .collect::<Result<Vec<_>, _>>()?;
        let mut body = json!({"model": self.model, "messages": messages, "stream": stream});
        let obj = body.as_object_mut().expect("object");
        if stream {
            obj.insert("stream_options".into(), json!({"include_usage": true}));
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}}))
                .collect();
            obj.insert("tools".into(), Value::Array(tools));
        }
        if let Some(t) = self.temperature {
            obj.insert("temperature".into(), json!(t));
        }
        if let Some(m) = self.max_tokens {
            obj.insert("max_tokens".into(), json!(m));
        }
        if let Some(extra) = &self.extra {
            for (k, v) in extra {
                // Never let extra_body override the explicitly configured model.
                if k != "model" && k != "messages" && k != "tools" && k != "stream" {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        // Explicit investigation policy wins over extra_body. With the flag
        // off, preserve the existing wire body, including operator extras.
        if req.require_tool_call {
            obj.insert("tool_choice".into(), json!("required"));
        }
        // A request-level reserve only narrows the configured operator caps.
        // Prune legacy tool definitions. For an ordinary working request,
        // preserve only choices that still refer to its actual offered tools.
        // Tool-free summaries must not inherit any tool choice.
        if let Some(cap) = req.max_output_tokens {
            let modern_cap = obj.get("max_completion_tokens").and_then(Value::as_u64);
            let cap = [
                Some(u64::from(cap)),
                self.max_tokens.map(u64::from),
                obj.get("max_tokens").and_then(Value::as_u64),
                modern_cap,
            ]
            .into_iter()
            .flatten()
            .min()
            .expect("request cap is present");
            obj.insert("n".into(), json!(1));
            obj.remove("max_tokens");
            obj.remove("max_completion_tokens");
            if modern_cap.is_some() {
                obj.insert("max_completion_tokens".into(), json!(cap));
            } else {
                obj.insert("max_tokens".into(), json!(cap));
            }
            obj.remove("functions");
            obj.remove("function_call");
            let offered_choice = !req.tools.is_empty()
                && obj.get("tool_choice").is_some_and(|choice| {
                    matches!(choice.as_str(), Some("auto" | "none" | "required"))
                        || (choice["type"] == "function"
                            && choice["function"]["name"]
                                .as_str()
                                .is_some_and(|name| req.tools.iter().any(|tool| tool.name == name)))
                });
            if !offered_choice {
                obj.remove("tool_choice");
            }
            if req.tools.is_empty()
                || obj.get("parallel_tool_calls").and_then(Value::as_bool) != Some(false)
            {
                obj.remove("parallel_tool_calls");
            }
        }
        let reasoning_profile = self.reasoning.as_ref().filter(|p| p.model == self.model);
        // The cap field is a property of the model profile, not whether this
        // particular request opts into effort. Checkers and summaries omit effort.
        if reasoning_profile.is_some() {
            if let Some(cap) = obj.remove("max_tokens") {
                obj.insert("max_completion_tokens".into(), cap);
            }
        }
        if let Some(effort) = req.reasoning_effort {
            if !reasoning_profile.is_some_and(|p| p.supported_levels.contains(&effort)) {
                return Err(HarnessError::Unsupported(
                    "reasoning effort is not declared for the configured Chat Completions model"
                        .into(),
                ));
            }
            obj.insert("reasoning_effort".into(), json!(effort));
            obj.insert("n".into(), json!(1));
        }
        Ok(body)
    }
}

fn client_build_error(error: reqwest::Error) -> HarnessError {
    let mut cause = std::error::Error::source(&error);
    while let Some(current) = cause {
        // The Linux platform verifier reports this specific error when its
        // trust store is empty. Allowlist the cause instead of exposing the
        // chain, which may include paths or operator configuration.
        if matches!(
            current.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::General(message)) if message == "No CA certificates were loaded from the system"
        ) {
            return HarnessError::provider(
                "client_build",
                "no trusted CA certificates were loaded; install the system CA bundle or set SSL_CERT_FILE to a readable CA bundle",
            );
        }
        cause = current.source();
    }
    HarnessError::provider("client_build", error.to_string())
}

pub(super) fn declared(
    kind: ProviderKind,
    model: &str,
    stream: bool,
    vision: bool,
) -> Capabilities {
    Capabilities {
        provider: kind.as_str(),
        model: model.to_string(),
        tool_calls: true,
        parallel_tool_calls_executed: false,
        streaming: stream,
        vision,
        source: "declared by adapter; not probed from the server",
    }
}

/// The configured provider IDENTITY only (kind, model, endpoint hash), for
/// offline inspection. Resolves the model and base URL as the adapter does.
/// It has no HTTP client and needs no credential value.
pub struct OfflineIdentity {
    kind: ProviderKind,
    model: String,
    endpoint_sha256: String,
    stream: bool,
    vision: bool,
}

impl OfflineIdentity {
    pub fn from_config(cfg: &ProviderConfig) -> Result<Self, HarnessError> {
        let kind = cfg.kind()?;
        let model = cfg.resolve_model()?;
        let endpoint = match kind {
            // Offline byte previews historically support an opaque destination
            // with no configured credential, hiding unsafe labels. They build
            // no client. A live run always validates the complete URL above.
            ProviderKind::ChatCompletions if cfg.api_key_env.is_none() => cfg.resolve_base_url()?,
            ProviderKind::ChatCompletions => chat_base_url(cfg)?.0,
            ProviderKind::Responses => super::responses::base_url(cfg)?.to_string(),
            ProviderKind::Anthropic => super::anthropic::base_url(cfg)?.to_string(),
            ProviderKind::Gemini => {
                if !super::gemini::model_id(&model) {
                    return Err(HarnessError::Config(
                        "gemini-generate-content requires a simple model ID".into(),
                    ));
                }
                super::gemini::base_url(cfg)?.to_string()
            }
        };
        Ok(Self {
            kind,
            model,
            endpoint_sha256: endpoint_hash(&endpoint),
            stream: cfg.stream.unwrap_or(false),
            vision: cfg.vision.unwrap_or(false),
        })
    }
}

#[async_trait]
impl Provider for OfflineIdentity {
    fn capabilities(&self) -> Capabilities {
        declared(self.kind, &self.model, self.stream, self.vision)
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn endpoint_id(&self) -> String {
        self.endpoint_sha256.clone()
    }

    async fn complete(&self, _req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        Err(HarnessError::Unsupported(
            "offline provider identity: no model request can be made".into(),
        ))
    }
}

/// Hash the normalized URL without userinfo, query, fragment or trailing slashes.
pub(crate) fn endpoint_hash(base: &str) -> String {
    let norm = match reqwest::Url::parse(base) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.as_str().trim_end_matches('/').to_string()
        }
        Err(_) => base.trim().trim_end_matches('/').to_string(),
    };
    crate::instructions::sha256_hex(norm.as_bytes())
}

fn message_json(m: &Message) -> Result<Value, HarnessError> {
    Ok(match m {
        Message::System { content } => json!({"role":"system","content":content}),
        Message::User { content } => json!({"role":"user","content":content}),
        Message::UserImages { content, images } => {
            let mut parts: Vec<Value> = vec![];
            if !content.is_empty() {
                parts.push(json!({"type":"text","text":content}));
            }
            for i in images {
                parts.push(json!({"type":"image_url","image_url":{"url": i.data_uri()?}}));
            }
            json!({"role":"user","content":parts})
        }
        Message::Assistant {
            content,
            tool_calls,
        } => {
            let mut v = json!({"role":"assistant","content":content});
            if !tool_calls.is_empty() {
                v["tool_calls"] = Value::Array(
                    tool_calls
                        .iter()
                        .map(|c| json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments}}))
                        .collect(),
                );
            }
            v
        }
        Message::Tool {
            tool_call_id,
            content,
        } => {
            json!({"role":"tool","tool_call_id":tool_call_id,"content":content})
        }
    })
}

#[async_trait]
impl Provider for OpenAiCompat {
    fn reasoning_policy(&self) -> Option<&crate::reasoning::ReasoningPolicy> {
        self.reasoning.as_ref()
    }

    fn capabilities(&self) -> Capabilities {
        declared(
            ProviderKind::ChatCompletions,
            &self.model,
            self.stream,
            self.vision,
        )
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn endpoint_id(&self) -> String {
        self.endpoint_sha256.clone()
    }

    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        let body = self.build_body(req)?;
        let resp = self.send(&body).await?;
        read_json_response(
            resp,
            req.max_response_bytes,
            self.api_key.as_deref(),
            |buf| parse_response_mode(buf, self.workflow),
        )
        .await
        .map(|r| self.scrub_ok(r))
        .map_err(|e| self.scrub(e))
    }

    async fn complete_streaming(
        &self,
        req: &ModelRequest,
        on_text: &OnText<'_>,
    ) -> Result<ModelResponse, HarnessError> {
        if !self.stream {
            return self.complete(req).await;
        }
        let body = self.build_body_with(req, true)?;
        let resp = self.send(&body).await?;
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/event-stream"));
        if !resp.status().is_success() || !is_sse {
            // An error, or a server that ignored `stream: true`.
            return read_json_response(
                resp,
                req.max_response_bytes,
                self.api_key.as_deref(),
                parse_response,
            )
            .await
            .map(|r| self.scrub_ok(r))
            .map_err(|e| self.scrub(e));
        }
        let request_id = validated_router_request_id(resp.headers(), self.api_key.as_deref());
        read_sse_response(resp, req.max_response_bytes, on_text)
            .await
            .map(|r| self.scrub_ok(r))
            .map_err(|e| self.scrub(e.with_router_diagnostics(request_id, None)))
    }
}

impl OpenAiCompat {
    pub(crate) async fn complete_with<T>(
        &self,
        req: &ModelRequest,
        parse: impl FnOnce(&[u8]) -> Result<T, HarnessError>,
    ) -> Result<T, HarnessError> {
        let body = self.build_body(req)?;
        let resp = self.send(&body).await?;
        read_json_response(resp, req.max_response_bytes, self.api_key.as_deref(), parse)
            .await
            .map_err(|e| self.scrub(e))
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response, HarnessError> {
        let mut rb = self.client.post(&self.url).json(body);
        if let Some(k) = &self.api_key {
            rb = rb.header(
                reqwest::header::AUTHORIZATION,
                super::credential_header(ProviderKind::ChatCompletions, k)?,
            );
        }
        rb.send()
            .await
            .map_err(|e| self.scrub(transport_failure("send", "sending the request failed", &e)))
    }

    /// The configured credential never appears in error text or in a
    /// recorded served model, even if a server echoes it back. Error text is
    /// adapter-authored; a served model that is not a plain id (see
    /// [`safe_served_model`]) is dropped, never rewritten. That omission
    /// checks EVERY nonempty configured key, of any length: omitting a model
    /// id is always safe, publishing a key is not.
    fn scrub(&self, e: HarnessError) -> HarnessError {
        let model_key = self.api_key.as_deref().filter(|k| !k.is_empty());
        let key = self.api_key.as_deref().filter(|k| k.len() >= 4);
        match e {
            HarnessError::Provider {
                kind,
                message,
                facts,
            } => HarnessError::Provider {
                kind,
                message: match key {
                    Some(k) => message.replace(k, "<redacted-credential>"),
                    None => message,
                },
                facts: facts.map(|mut f| {
                    f.served_model = f
                        .served_model
                        .as_deref()
                        .and_then(|m| safe_served_model(m, model_key));
                    f
                }),
            },
            e => e,
        }
    }

    /// Same served-model rule for a successful response (it is evented).
    fn scrub_ok(&self, mut r: ModelResponse) -> ModelResponse {
        let key = self.api_key.as_deref().filter(|k| !k.is_empty());
        r.served_model = r
            .served_model
            .as_deref()
            .and_then(|m| safe_served_model(m, key));
        r
    }
}

fn validated_router_request_id(
    headers: &reqwest::header::HeaderMap,
    credential: Option<&str>,
) -> Option<String> {
    let mut values = headers.get_all("x-request-id").iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes.len() != 32
        || !bytes
            .iter()
            .all(|byte| matches!(*byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let id = std::str::from_utf8(bytes).ok()?;
    if credential.is_some_and(|key| !key.is_empty() && id.contains(key)) {
        return None;
    }
    Some(id.to_owned())
}

fn router_error_category_from_body(body: &[u8]) -> Option<RouterErrorCategory> {
    #[derive(serde::Deserialize)]
    struct RouterErrorEnvelope {
        error: RouterErrorBody,
    }
    #[derive(serde::Deserialize)]
    struct RouterErrorBody {
        code: RouterErrorCategory,
    }

    serde_json::from_slice::<RouterErrorEnvelope>(body)
        .ok()
        .map(|envelope| envelope.error.code)
}

pub(super) async fn read_json_response<T>(
    mut resp: reqwest::Response,
    max_response_bytes: usize,
    credential: Option<&str>,
    parse: impl FnOnce(&[u8]) -> Result<T, HarnessError>,
) -> Result<T, HarnessError> {
    let status = resp.status();
    let code = status.as_u16();
    let request_id = validated_router_request_id(resp.headers(), credential);
    let retry_after = local_router_retry_after(status, resp.headers());
    let mut router_error_category = None;
    async {
        let cap = if status.is_success() {
            max_response_bytes
        } else {
            2048
        };
        let mut buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => {
                    if buf.len() + c.len() > cap {
                        if status.is_success() {
                            return Err(HarnessError::provider_at(
                                "response_too_large",
                                "response_too_large",
                                format!("model response exceeded {cap} bytes"),
                            ));
                        }
                        buf.extend_from_slice(&c[..cap - buf.len()]);
                        truncated = true;
                        break;
                    }
                    buf.extend_from_slice(&c);
                }
                Ok(None) => break,
                Err(e) => {
                    return Err(transport_failure(
                        "read_body",
                        "reading the response body failed",
                        &e,
                    ));
                }
            }
        }
        if !status.is_success() {
            // Record the byte count and an allowlisted code from a complete
            // JSON envelope, never server prose or a truncated prefix.
            if !truncated {
                router_error_category = router_error_category_from_body(&buf);
            }
            return Err(HarnessError::provider_at(
                "http_status",
                "http_status",
                format!(
                    "HTTP {} {}; provider error body withheld ({} bytes read)",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("(non-standard status)"),
                    buf.len()
                ),
            ));
        }
        parse(&buf).map_err(|e| e.with_stage("parse"))
    }
    .await
    // Once a response line arrived its status is a typed fact.
    .map_err(|e| {
        let mut e = e
            .with_http_status(code)
            .with_router_diagnostics(request_id, router_error_category);
        if let (Some(delay), Some(RouterErrorCategory::RateLimitExceeded)) =
            (retry_after, router_error_category)
        {
            if let HarnessError::Provider { kind, .. } = &mut e {
                *kind = crate::error::ROUTER_ADMISSION_RATE_LIMIT;
                let _ = super::ROUTER_ADMISSION_DELAY.try_with(|slot| slot.set(Some(delay)));
            }
        }
        e
    })
}

fn local_router_retry_after(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Option<std::time::Duration> {
    if status != reqwest::StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let mut marker = headers.get_all("x-soulsteads-admission").iter();
    if marker.next()?.as_bytes() != b"rate-limit" || marker.next().is_some() {
        return None;
    }
    let mut hints = headers.get_all(reqwest::header::RETRY_AFTER).iter();
    let hint = hints.next()?.to_str().ok()?;
    if hints.next().is_some() || !hint.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds: u64 = hint.parse().ok()?;
    (1..=60)
        .contains(&seconds)
        .then(|| std::time::Duration::from_secs(seconds))
}

/// One tool call being assembled from stream fragments (keyed by `index`).
#[derive(Default)]
struct PartialCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

/// Read an SSE chat-completion stream. Text fragments go to `on_text` only
/// after validating the selected choice's finish and reaching `[DONE]` or
/// clean EOF. Partially received tool calls are never executed.
async fn read_sse_response(
    resp: reqwest::Response,
    max_response_bytes: usize,
    on_text: &OnText<'_>,
) -> Result<ModelResponse, HarnessError> {
    let code = resp.status().as_u16();
    // Shared with the chunk handler so a failure can report a served model
    // the server already announced.
    let served_seen: std::sync::Mutex<Option<String>> = Default::default();
    let r = read_sse_inner(resp, max_response_bytes, on_text, &served_seen).await;
    r.map_err(|e| {
        e.with_http_status(code)
            .with_served_model(served_seen.lock().unwrap().clone())
    })
}

async fn read_sse_inner(
    mut resp: reqwest::Response,
    max_response_bytes: usize,
    on_text: &OnText<'_>,
    served_seen: &std::sync::Mutex<Option<String>>,
) -> Result<ModelResponse, HarnessError> {
    let mut pending: Vec<u8> = Vec::new();
    let mut initial_bom = true;
    let mut skip_initial_lf = false;
    let mut total = 0usize;
    let mut content = String::new();
    let mut content_fragments = Vec::new();
    let mut calls: std::collections::BTreeMap<u64, PartialCall> = Default::default();
    let mut finish: Option<String> = None;
    let mut refusal = false;
    let mut served: Option<String> = None;
    let mut usage = Usage::default();
    let mut indexed_choices = None;
    let mut handle = |data: &str| -> Result<bool, HarnessError> {
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(true);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| {
            HarnessError::provider_at(
                "stream_parse",
                "malformed_response",
                format!("stream chunk is not JSON: {}", json_error_position(&e)),
            )
        })?;
        if let Some(m) = v.get("model").and_then(Value::as_str) {
            served = Some(m.to_string());
            *served_seen.lock().unwrap() = served.clone();
        }
        if v.get("error").is_some() {
            // An error object inside a 200 stream: NOT an HTTP status. Its
            // content is server prose and is withheld.
            return Err(HarnessError::provider_at(
                "stream_error_event",
                "stream_error",
                "the provider sent an error event in the stream; its content is withheld",
            ));
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            usage.prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
            usage.completion_tokens = u.get("completion_tokens").and_then(Value::as_u64);
            usage.details = super::UsageDetails::from_wire(
                u,
                "prompt_tokens_details",
                "completion_tokens_details",
            );
        }
        let Some(choices) = v.get("choices").and_then(Value::as_array) else {
            return Ok(false);
        };
        if choices.is_empty() {
            return Ok(false);
        }
        // Some single-choice peers omit index. Keep that compatibility only
        // for streams that consistently send one unindexed choice per chunk.
        let unindexed_singleton =
            choices.len() == 1 && choices[0].is_object() && choices[0].get("index").is_none();
        let indexed = !unindexed_singleton;
        let choice = if indexed {
            let mut seen = std::collections::HashSet::new();
            let mut selected = None;
            for choice in choices {
                let index = choice.get("index").and_then(Value::as_u64).ok_or_else(|| {
                    HarnessError::provider_at(
                        "stream_parse",
                        "malformed_response",
                        "expected an unsigned index for each choice in an indexed stream chunk",
                    )
                })?;
                if !seen.insert(index) {
                    return Err(HarnessError::provider_at(
                        "stream_parse",
                        "malformed_response",
                        "duplicate choice index in stream chunk",
                    ));
                }
                if index == 0 {
                    selected = Some(choice);
                }
            }
            selected
        } else {
            choices.first()
        };
        if indexed_choices.is_some_and(|previous| previous != indexed) {
            return Err(HarnessError::provider_at(
                "stream_parse",
                "malformed_response",
                "stream mixed indexed and unindexed choices",
            ));
        }
        indexed_choices = Some(indexed);
        let Some(choice) = choice else {
            return Ok(false);
        };
        if let Some(previous) = finish.as_deref() {
            if choice.get("finish_reason").is_some_and(|reason| {
                !reason.is_null()
                    && reason
                        .as_str()
                        .is_none_or(|s| !s.is_empty() && s != previous)
            }) {
                return Err(HarnessError::provider_at(
                    "stream_parse",
                    "malformed_response",
                    "selected choice changed its finish reason",
                ));
            }
            // Some peers send an empty delta or repeat the same finish reason.
            // Ignore those no-ops, but never add to a finished choice.
            let has_delta = choice.get("delta").is_some_and(|delta| match delta {
                Value::Null => false,
                Value::Object(fields) => {
                    fields
                        .iter()
                        .any(|(key, value)| match (key.as_str(), value) {
                            (_, Value::Null) => false,
                            ("content", Value::String(text)) => !text.is_empty(),
                            ("tool_calls", Value::Array(calls)) => !calls.is_empty(),
                            _ => true,
                        })
                }
                _ => true,
            });
            if has_delta {
                return Err(HarnessError::provider_at(
                    "stream_parse",
                    "malformed_response",
                    "selected choice sent a delta after its finish reason",
                ));
            }
            return Ok(false);
        }
        if let Some(f) = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty())
        {
            finish = Some(f.to_string());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(false);
        };
        refusal |= has_refusal(delta);
        match delta.get("content") {
            Some(Value::String(t)) if !t.is_empty() => {
                let start = content.len();
                content.push_str(t);
                content_fragments.push((start, content.len()));
            }
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(_) => {
                return Err(HarnessError::provider_at(
                    "stream_parse",
                    "malformed_response",
                    "delta.content is not a string",
                ));
            }
        }
        if let Some(tcs) = delta.get("tool_calls").filter(|t| !t.is_null()) {
            let arr = tcs.as_array().ok_or_else(|| {
                HarnessError::provider_at(
                    "stream_parse",
                    "malformed_response",
                    "delta.tool_calls is not an array",
                )
            })?;
            for (pos, tc) in arr.iter().enumerate() {
                let idx = tc
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(pos as u64);
                let pc = calls.entry(idx).or_default();
                if let Some(id) = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    pc.id = Some(id.to_string());
                }
                if let Some(f) = tc.get("function") {
                    if let Some(n) = f.get("name").and_then(Value::as_str) {
                        pc.name.push_str(n);
                    }
                    match f.get("arguments") {
                        Some(Value::String(a)) => pc.arguments.push_str(a),
                        None | Some(Value::Null) => {}
                        Some(other) => pc.arguments.push_str(&other.to_string()),
                    }
                }
            }
        }
        Ok(false)
    };
    let read_error = loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break None,
            Err(e) => break Some(e),
        };
        total += chunk.len();
        if total > max_response_bytes {
            return Err(HarnessError::provider_at(
                "response_too_large",
                "response_too_large",
                format!("model response exceeded {max_response_bytes} bytes"),
            ));
        }
        pending.extend_from_slice(&chunk);
        if !strip_initial_bom(&mut pending, &mut initial_bom) {
            continue;
        }
        if dispatch_sse_events(&mut pending, &mut skip_initial_lf, &mut handle)? {
            break None;
        }
    };
    // A decoded refusal is terminal even if the stream disconnects before
    // its normal finish. Do not let a transport error make it retryable.
    if let Some(error) =
        withheld_response(finish.as_deref(), refusal, served.clone(), usage.clone())
    {
        return Err(error);
    }
    if let Some(e) = read_error {
        return Err(transport_failure(
            "stream_read",
            "reading the response stream failed",
            &e,
        ));
    }
    if finish.is_none() {
        return Err(HarnessError::provider_at(
            "stream_incomplete",
            "transport",
            "the response stream ended before the selected choice reported a finish_reason; nothing from it was executed",
        ));
    }
    // A token ceiling can leave tool arguments looking valid but incomplete.
    // No part of a tool-bearing truncated choice is safe to publish or execute.
    if finish.as_deref() == Some("length") && !calls.is_empty() {
        return Ok(ModelResponse::output_limit(usage, served));
    }
    let mut tool_calls = vec![];
    for (i, pc) in calls.into_values().enumerate() {
        if pc.name.is_empty() {
            return Err(HarnessError::provider_at(
                "stream_parse",
                "malformed_response",
                format!("streamed tool_calls[{i}] lacks name"),
            ));
        }
        tool_calls.push(ToolCall {
            id: pc
                .id
                .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple())),
            name: pc.name,
            arguments: if pc.arguments.is_empty() {
                "{}".into()
            } else {
                pc.arguments
            },
        });
    }
    // A blank answer must not appear as a successful message in the editor.
    // Decide on the complete reply so whitespace within a real answer survives.
    if !tool_calls.is_empty() || !content.trim().is_empty() {
        for (start, end) in content_fragments {
            on_text(&content[start..end]);
        }
    }
    Ok(ModelResponse {
        content: (!content.is_empty()).then_some(content),
        tool_calls,
        finish_reason: finish,
        usage,
        served_model: served,
    })
}

fn strip_initial_bom(pending: &mut Vec<u8>, initial: &mut bool) -> bool {
    if !*initial {
        return true;
    }
    const BOM: &[u8] = b"\xef\xbb\xbf";
    let prefix_len = pending.len().min(BOM.len());
    if pending[..prefix_len] == BOM[..prefix_len] {
        if pending.len() < BOM.len() {
            return false;
        }
        pending.drain(..BOM.len());
    }
    *initial = false;
    true
}

fn dispatch_sse_events(
    pending: &mut Vec<u8>,
    skip_initial_lf: &mut bool,
    handle: &mut impl FnMut(&str) -> Result<bool, HarnessError>,
) -> Result<bool, HarnessError> {
    if *skip_initial_lf && !pending.is_empty() {
        if pending[0] == b'\n' {
            pending.drain(..1);
        }
        *skip_initial_lf = false;
    }
    while let Some((end, sep)) = find_event_end(pending) {
        let event: Vec<u8> = pending.drain(..end + sep).collect();
        // CR completes a blank line immediately, even at a chunk boundary.
        // Discard the optional LF of a CRLF split across this boundary.
        *skip_initial_lf = pending.is_empty() && event.last() == Some(&b'\r');
        let text = String::from_utf8_lossy(&event[..end]).into_owned();
        let mut data = String::new();
        for line in text.split(|c| c == char::from(13) || c == char::from(10)) {
            if let Some(d) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push(char::from(10));
                }
                data.push_str(d.strip_prefix(' ').unwrap_or(d));
            }
        }
        if !data.is_empty() && handle(&data)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn find_event_end(buf: &[u8]) -> Option<(usize, usize)> {
    use platform_sse_framing::{scan_first_blank_line, BlankLinePolicy, BlankLineScan};
    let bound = std::num::NonZeroUsize::new(buf.len())?;
    match scan_first_blank_line(buf, BlankLinePolicy::AdjacentLineEndTokens, bound) {
        BlankLineScan::Complete {
            separator_start,
            frame_end,
        } => Some((separator_start, frame_end - separator_start)),
        BlankLineScan::Incomplete | BlankLineScan::LimitExceeded => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentialed_chat_transport_matches_offline_identity() {
        fn config(url: &str, key: bool) -> ProviderConfig {
            let mut cfg: ProviderConfig = toml::from_str("model = 'test'").unwrap();
            cfg.base_url = Some(url.into());
            cfg.api_key_env = key.then(|| "NO_SUCH_FIXTURE_KEY".into());
            cfg
        }
        for url in [
            "http://127.0.0.1:4011/v1",
            "http://127.1.2.3/v1",
            "http://[::1]:8000/v1",
            "http://[::ffff:127.0.0.1]:8000/v1",
            "http://localhost:8000/v1",
        ] {
            let cfg = config(url, true);
            assert_eq!(chat_base_url(&cfg).unwrap(), (url.into(), true));
            assert!(OfflineIdentity::from_config(&cfg).is_ok());
        }
        let cloud = config("https://model.example.test/v1", true);
        assert_eq!(chat_base_url(&cloud).unwrap().1, false);
        assert!(OfflineIdentity::from_config(&cloud).is_ok());
        for url in [
            "http://100.64.0.2:8000/v1",
            "http://100.64.0.4:8000/v1",
            "http://100.64.0.6:8000/v1",
            "http://local.example.test/v1",
        ] {
            assert!(chat_base_url(&config(url, false)).is_ok());
            assert!(OfflineIdentity::from_config(&config(url, false)).is_ok());
            let cfg = config(url, true);
            let message = chat_base_url(&cfg).unwrap_err().to_string();
            assert!(message.contains("requires HTTPS"));
            assert!(!message.contains(url));
            assert!(OfflineIdentity::from_config(&cfg).is_err());
            assert!(OpenAiCompat::from_config(&cfg).is_err());
        }
        for url in [
            "http://localhost.example.test/v1",
            "ftp://127.0.0.1/v1",
            "not a URL PRIVATE",
        ] {
            let cfg = config(url, true);
            let message = chat_base_url(&cfg).unwrap_err().to_string();
            assert!(!message.contains("PRIVATE"));
            assert!(OfflineIdentity::from_config(&cfg).is_err());
        }
    }

    #[test]
    fn live_chat_refuses_inline_credentials_and_malformed_bases_before_key_lookup() {
        for url in [
            "https://user:PRIVATE@model.example.test/v1",
            "http://PRIVATE@127.0.0.1/v1",
            "http://:PRIVATE@localhost/v1",
            "http://@localhost/v1",
            "https://example.test/v1?key=PRIVATE",
            "http://127.0.0.1/v1#PRIVATE",
            "https:///PRIVATE",
            "https:PRIVATE",
            "file:///PRIVATE",
            "https://example.test/\\PRIVATE",
            "https://example.test/\nPRIVATE",
        ] {
            for key in [false, true] {
                let mut cfg: ProviderConfig = toml::from_str("model='test'").unwrap();
                cfg.base_url = Some(url.into());
                cfg.api_key_env = key.then(|| "MISSING_FIXTURE_TOKEN".into());
                let Some(HarnessError::Config(message)) = OpenAiCompat::from_config(&cfg).err()
                else {
                    panic!("live provider must reject the URL without looking up the key")
                };
                assert!(!message.contains("PRIVATE"));
                assert!(message.contains("base URL"));
                assert!(matches!(
                    OpenAiCompat::for_workflow(&cfg, true),
                    Err(HarnessError::Config(_))
                ));
                if key {
                    assert!(OfflineIdentity::from_config(&cfg).is_err());
                }
            }
        }
    }

    #[test]
    fn sse_framing_consumes_split_crlf_without_counting_an_extra_line() {
        let mut pending = b"data: one\r".to_vec();
        let mut skip_initial_lf = false;
        let mut seen = Vec::new();
        let mut handle = |data: &str| {
            seen.push(data.to_string());
            Ok(false)
        };
        assert!(!dispatch_sse_events(&mut pending, &mut skip_initial_lf, &mut handle).unwrap());
        pending.extend_from_slice(b"\n\r");
        assert!(!dispatch_sse_events(&mut pending, &mut skip_initial_lf, &mut handle).unwrap());
        assert!(skip_initial_lf);
        pending.extend_from_slice(b"\ndata: two\r\n\r\n");
        assert!(!dispatch_sse_events(&mut pending, &mut skip_initial_lf, &mut handle).unwrap());
        assert!(!skip_initial_lf);
        assert_eq!(seen, ["one", "two"]);
    }

    #[test]
    fn sse_dispatches_cr_only_done_before_reading_another_chunk() {
        let mut pending = b"data: [DONE]\r\r".to_vec();
        let mut skip_initial_lf = false;
        assert!(
            dispatch_sse_events(&mut pending, &mut skip_initial_lf, &mut |data| {
                assert_eq!(data, "[DONE]");
                Ok(true)
            })
            .unwrap()
        );
    }

    #[test]
    fn sse_bom_stripping_waits_for_split_utf8_prefix() {
        let mut pending = vec![0xef, 0xbb];
        let mut initial = true;
        assert!(!strip_initial_bom(&mut pending, &mut initial));
        pending.extend_from_slice(&[0xbf, b'd', b'a', b't', b'a', b':']);
        assert!(strip_initial_bom(&mut pending, &mut initial));
        assert_eq!(pending, b"data:");
        assert!(!initial);
    }

    #[test]
    fn provider_rejects_loaded_image_whose_hash_or_type_is_forged() {
        let cfg: ProviderConfig =
            toml::from_str("base_url = 'http://127.0.0.1:1/v1'\nmodel = 'test'\nvision = true")
                .unwrap();
        let p = OpenAiCompat::from_config(&cfg).unwrap();
        let data = b"\x89PNG\r\n\x1a\nxxxx".to_vec();
        let mut image = crate::image::ImageRef::from_bytes(data, None, 1024).unwrap();
        image.sha256 = "0".repeat(64);
        let req = ModelRequest {
            reasoning_effort: None,
            max_output_tokens: None,
            messages: vec![Message::UserImages {
                content: "inspect".into(),
                images: vec![image],
            }],
            tools: vec![],
            require_tool_call: false,
            max_response_bytes: 32768,
        };
        assert!(p.build_body(&req).is_err());
    }

    #[test]
    fn summary_cap_overrides_extras_and_cannot_add_tools() {
        let config = "base_url = 'http://127.0.0.1:1/v1'\nmodel = 'test'\nmax_tokens = 512\n[extra_body]\nmax_tokens = 9999\nn = 4\nfunctions = []\ntool_choice = 'required'";
        let req = ModelRequest {
            reasoning_effort: None,
            max_output_tokens: Some(1024),
            messages: vec![],
            tools: vec![],
            require_tool_call: false,
            max_response_bytes: 32768,
        };
        for (suffix, expected_key, absent_key) in [
            ("", "max_tokens", "max_completion_tokens"),
            (
                "\nmax_completion_tokens = 9999",
                "max_completion_tokens",
                "max_tokens",
            ),
        ] {
            let cfg: ProviderConfig = toml::from_str(&format!("{config}{suffix}")).unwrap();
            let p = OpenAiCompat::from_config(&cfg).unwrap();
            let body = p.build_body(&req).unwrap();
            assert_eq!(body[expected_key], 512);
            assert_eq!(body["n"], 1);
            for key in ["tools", "tool_choice", "functions", absent_key] {
                assert!(body.get(key).is_none(), "{key}");
            }
        }
    }

    #[test]
    fn required_tool_choice_is_explicit_and_default_body_is_unchanged() {
        let cfg: ProviderConfig =
            toml::from_str("base_url = 'http://127.0.0.1:1/v1'\nmodel = 'test'").unwrap();
        let mut p = OpenAiCompat::from_config(&cfg).unwrap();
        let mut req = ModelRequest {
            reasoning_effort: None,
            max_output_tokens: None,
            messages: vec![Message::User {
                content: "verify".into(),
            }],
            tools: vec![ToolDef {
                name: "read_file".into(),
                description: "read".into(),
                parameters: json!({"type":"object"}),
            }],
            require_tool_call: false,
            max_response_bytes: 1024,
        };
        let baseline = p.build_body(&req).unwrap();
        assert_eq!(
            baseline,
            json!({"model":"test", "stream":false,
            "messages":[{"role":"user","content":"verify"}],
            "tools":[{"type":"function","function":{"name":"read_file","description":"read","parameters":{"type":"object"}}}]})
        );
        req.require_tool_call = true;
        let mut required = baseline.clone();
        required["tool_choice"] = json!("required");
        assert_eq!(p.build_body(&req).unwrap(), required);
        p.extra = Some(serde_json::from_value(json!({"tool_choice":"none"})).unwrap());
        assert_eq!(
            p.build_body(&req).unwrap(),
            required,
            "extras cannot downgrade required"
        );
        req.require_tool_call = false;
        let mut optional = baseline;
        optional["tool_choice"] = json!("none");
        assert_eq!(
            p.build_body(&req).unwrap(),
            optional,
            "default keeps existing extra-body semantics"
        );
    }

    #[test]
    fn served_model_containing_any_nonempty_configured_key_is_omitted() {
        let cfg: ProviderConfig =
            toml::from_str("base_url = 'http://127.0.0.1:1/v1'\nmodel = 'test'").unwrap();
        let mut p = OpenAiCompat::from_config(&cfg).unwrap();
        let ok = |m: &str| ModelResponse {
            content: None,
            tool_calls: vec![],
            finish_reason: None,
            usage: Usage::default(),
            served_model: Some(m.into()),
        };
        let err = |m: &str| {
            HarnessError::provider_at("stream_error_event", "stream_error", "x")
                .with_served_model(Some(m.into()))
        };
        let served = |e: HarnessError| match e {
            HarnessError::Provider { facts, .. } => facts.and_then(|f| f.served_model),
            _ => None,
        };
        for (key, bad) in [
            ("a7Z", "a7Z"),
            ("a7Z", "llama-a7Z-8b"),
            ("Q", "Q"),
            ("Q", "mQ-1"),
            ("k9", "k9"),
            ("k9", "org/k9-chat"),
        ] {
            p.api_key = Some(key.into());
            assert_eq!(p.scrub_ok(ok(bad)).served_model, None, "{key} {bad}");
            assert_eq!(served(p.scrub(err(bad))), None, "{key} {bad}");
        }
        // Plain ids without the key, and no key at all, are kept unchanged.
        p.api_key = Some("a7Z".into());
        assert_eq!(
            p.scrub_ok(ok("fixture-served-model"))
                .served_model
                .as_deref(),
            Some("fixture-served-model")
        );
        assert_eq!(
            served(p.scrub(err("fixture-served-model"))).as_deref(),
            Some("fixture-served-model")
        );
        p.api_key = None;
        assert_eq!(p.scrub_ok(ok("a7Z")).served_model.as_deref(), Some("a7Z"));
        assert_eq!(served(p.scrub(err("a7Z"))).as_deref(), Some("a7Z"));
    }
}

/// Adapter-authored transport detail: what failed, reqwest's error class and
/// the underlying I/O error kind. reqwest's display text (which embeds the
/// request URL) is never used.
pub(super) fn transport_failure(
    stage: &'static str,
    activity: &str,
    error: &reqwest::Error,
) -> HarnessError {
    // A provider may have received the request despite an idle timeout. Keep
    // it separate from transport errors eligible for an opt-in stream retry.
    let kind = if error.is_timeout() && !error.is_connect() {
        "provider_idle_timeout"
    } else {
        "transport"
    };
    HarnessError::provider_at(stage, kind, transport_detail(activity, error))
}

pub(super) fn transport_detail(what: &str, e: &reqwest::Error) -> String {
    let class = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_body() {
        "body"
    } else if e.is_decode() {
        "decode"
    } else if e.is_request() {
        "request"
    } else {
        "other"
    };
    let mut io = None;
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        if let Some(x) = s.downcast_ref::<std::io::Error>() {
            io = Some(x.kind());
            break;
        }
        src = s.source();
    }
    match io {
        Some(k) => format!("{what} ({class} error, io: {k:?})"),
        None => format!("{what} ({class} error)"),
    }
}

/// serde_json's category and position only (no input excerpt).
pub(super) fn json_error_position(e: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        e.classify(),
        e.line(),
        e.column()
    )
}

fn has_refusal(message: &Value) -> bool {
    match message.get("refusal") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(_) => true, // malformed but cannot be accepted as a normal finish
    }
}

fn withheld_response(
    finish: Option<&str>,
    refusal: bool,
    served: Option<String>,
    usage: Usage,
) -> Option<HarnessError> {
    let detail = if finish == Some("content_filter") {
        "finish_reason=content_filter: the provider withheld output"
    } else if refusal || finish == Some("refusal") {
        "the provider returned a refusal; its content is withheld"
    } else {
        return None;
    };
    Some(
        HarnessError::provider_at("response_validation", "response_refusal", detail)
            .with_served_model(served)
            .with_usage(usage),
    )
}

pub(crate) fn parse_response(buf: &[u8]) -> Result<ModelResponse, HarnessError> {
    parse_response_mode(buf, false)
}

fn parse_response_mode(buf: &[u8], workflow: bool) -> Result<ModelResponse, HarnessError> {
    let v: Value = serde_json::from_slice(buf).map_err(|e| {
        HarnessError::provider(
            "malformed_response",
            format!("not JSON: {}", json_error_position(&e)),
        )
    })?;
    let choice = v
        .get("choices")
        .and_then(|c| c.get(0))
        .ok_or_else(|| HarnessError::provider("malformed_response", "missing choices[0]"))?;
    let msg = choice
        .get("message")
        .filter(|m| m.is_object())
        .ok_or_else(|| {
            HarnessError::provider("malformed_response", "missing choices[0].message")
        })?;
    if workflow
        && (msg.get("role").and_then(Value::as_str) != Some("assistant")
            || msg.get("function_call").is_some_and(|call| !call.is_null()))
    {
        return Err(HarnessError::provider(
            "malformed_response",
            "workflow requires an ordinary assistant text reply",
        ));
    }
    let wire_usage = v.get("usage");
    let usage = Usage {
        details: wire_usage.map_or_else(Default::default, |u| {
            super::UsageDetails::from_wire(u, "prompt_tokens_details", "completion_tokens_details")
        }),
        prompt_tokens: wire_usage
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(Value::as_u64),
        completion_tokens: wire_usage
            .and_then(|u| u.get("completion_tokens"))
            .and_then(Value::as_u64),
    };
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    let served_model = v.get("model").and_then(Value::as_str).map(str::to_string);
    if let Some(error) = withheld_response(
        finish_reason.as_deref(),
        has_refusal(msg),
        served_model.clone(),
        usage.clone(),
    ) {
        return Err(error);
    }
    if finish_reason.as_deref() == Some("length")
        && msg
            .get("tool_calls")
            .is_some_and(|calls| !(calls.is_null() || calls.as_array().is_some_and(Vec::is_empty)))
    {
        return Ok(ModelResponse::output_limit(usage, served_model));
    }
    let content = match msg.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(HarnessError::provider(
                "malformed_response",
                "message.content is not a string",
            ));
        }
    };
    let mut calls = vec![];
    match msg.get("tool_calls") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for (i, c) in arr.iter().enumerate() {
                let f = c.get("function").ok_or_else(|| {
                    HarnessError::provider(
                        "malformed_response",
                        format!("tool_calls[{i}] lacks function"),
                    )
                })?;
                let name = f
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| {
                        HarnessError::provider(
                            "malformed_response",
                            format!("tool_calls[{i}] lacks name"),
                        )
                    })?
                    .to_string();
                let arguments = match f.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => "{}".to_string(),
                    Some(other) => other.to_string(),
                };
                let id = c
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
                calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
        }
        Some(_) => {
            return Err(HarnessError::provider(
                "malformed_response",
                "tool_calls is not an array",
            ));
        }
    }
    Ok(ModelResponse {
        content,
        tool_calls: calls,
        finish_reason,
        usage,
        served_model,
    })
}
