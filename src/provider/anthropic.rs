//! Explicit, stateless Anthropic Messages transport. No requests are retried.
use super::{
    openai::{declared, endpoint_hash, json_error_position, transport_failure},
    *,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, net::IpAddr, time::Duration};

mod stream;

const DEFAULT_MAX_TOKENS: u32 = 4096;
const MAX_CALLS: usize = 16;

pub(super) struct Anthropic {
    client: reqwest::Client,
    url: reqwest::Url,
    endpoint_sha256: String,
    model: String,
    key: reqwest::header::HeaderValue,
    secret: String,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    stream: bool,
}

pub(super) fn base_url(cfg: &ProviderConfig) -> Result<reqwest::Url, HarnessError> {
    let invalid = || {
        HarnessError::Config("anthropic-messages requires HTTPS or literal loopback HTTP without userinfo, query or fragment".into())
    };
    let raw = cfg.resolve_base_url()?;
    if raw.contains(['\\', '\r', '\n', '\t']) {
        return Err(invalid());
    }
    let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(&raw).map_err(|_| invalid())?;
    if !scheme.eq_ignore_ascii_case(url.scheme())
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(invalid());
    }
    let literal_host = if let Some(ip) = authority.strip_prefix('[') {
        ip.split_once(']').map(|(host, _)| host)
    } else {
        authority.split(':').next()
    };
    let loopback = literal_host
        .and_then(|host| host.parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(invalid());
    }
    Ok(url)
}

impl Anthropic {
    pub(super) fn from_config(cfg: &ProviderConfig) -> Result<Self, HarnessError> {
        if cfg.kind()? != ProviderKind::Anthropic {
            return Err(HarnessError::Unsupported(
                "anthropic-messages provider required".into(),
            ));
        }
        let model = cfg.resolve_model()?;
        let mut url = base_url(cfg)?;
        let endpoint_sha256 = endpoint_hash(url.as_str());
        let path = format!("{}/messages", url.path().trim_end_matches('/'));
        url.set_path(&path);
        let secret = cfg.resolve_api_key()?.ok_or_else(|| {
            HarnessError::Config("anthropic-messages requires provider.api_key_env".into())
        })?;
        let mut key = reqwest::header::HeaderValue::from_str(&secret).map_err(|_| {
            HarnessError::Config("anthropic-messages credential is not a valid header value".into())
        })?;
        key.set_sensitive(true);
        crate::tls::ensure_provider();
        let builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs.unwrap_or(10)))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy();
        let client = with_read_timeout(builder, cfg.read_timeout_secs)?
            .build()
            .map_err(|_| {
                HarnessError::provider("client_build", "could not build Anthropic client")
            })?;
        Ok(Self {
            client,
            url,
            endpoint_sha256,
            model,
            key,
            secret,
            max_tokens: cfg.max_tokens,
            temperature: cfg.temperature,
            stream: cfg.stream.unwrap_or(false),
        })
    }

    fn request_body(&self, req: &ModelRequest) -> Result<Value, HarnessError> {
        check_images(false, req)?;
        if req.reasoning_effort.is_some() {
            return Err(HarnessError::Unsupported(
                "anthropic-messages reasoning effort is not supported".into(),
            ));
        }
        let mut system = Vec::new();
        let mut messages: Vec<Value> = Vec::new();
        let mut outstanding = BTreeSet::new();
        let mut started = false;
        for message in &req.messages {
            match message {
                Message::System { content } if !started => system.push(content.as_str()),
                Message::System { .. } => {
                    return Err(invalid_request(
                        "system messages must precede the conversation",
                    ));
                }
                Message::UserImages { .. } => {
                    return Err(HarnessError::UnsupportedMedia(
                        "anthropic-messages does not support images".into(),
                    ));
                }
                Message::User { content } => {
                    if !outstanding.is_empty() {
                        return Err(invalid_request("missing tool result"));
                    }
                    started = true;
                    push_message(&mut messages, "user", json!({"type":"text","text":content}));
                }
                Message::Assistant {
                    content,
                    tool_calls,
                } => {
                    if !started || !outstanding.is_empty() || tool_calls.len() > MAX_CALLS {
                        return Err(invalid_request("invalid assistant history"));
                    }
                    let mut parts = Vec::new();
                    if let Some(text) = content {
                        if !text.is_empty() {
                            parts.push(json!({"type":"text","text":text}));
                        }
                    }
                    for call in tool_calls {
                        if !identifier(&call.id, 128)
                            || !identifier(&call.name, 128)
                            || !outstanding.insert(call.id.clone())
                        {
                            return Err(invalid_request("invalid tool call identity"));
                        }
                        let input =
                            super::responses::wire_json::parse(call.arguments.as_bytes())
                                .map_err(|_| invalid_request("tool input must be a JSON object"))?;
                        if !input.is_object() {
                            return Err(invalid_request("tool input must be a JSON object"));
                        }
                        parts.push(
                            json!({"type":"tool_use","id":call.id,"name":call.name,"input":input}),
                        );
                    }
                    if parts.is_empty() {
                        return Err(invalid_request("empty assistant history"));
                    }
                    for part in parts {
                        push_message(&mut messages, "assistant", part);
                    }
                }
                Message::Tool {
                    tool_call_id,
                    content,
                } => {
                    if !outstanding.remove(tool_call_id) {
                        return Err(invalid_request("tool result does not match a pending call"));
                    }
                    push_message(
                        &mut messages,
                        "user",
                        json!({"type":"tool_result","tool_use_id":tool_call_id,"content":content}),
                    );
                }
            }
        }
        if !outstanding.is_empty() || messages.is_empty() || messages[0]["role"] != "user" {
            return Err(invalid_request("incomplete conversation history"));
        }
        let cap = self
            .max_tokens
            .into_iter()
            .chain(req.max_output_tokens)
            .min()
            .unwrap_or(DEFAULT_MAX_TOKENS);
        if cap == 0 {
            return Err(invalid_request("max_tokens must be positive"));
        }
        let mut body =
            json!({"model":self.model,"messages":messages,"max_tokens":cap,"stream":false});
        if !system.is_empty() {
            body["system"] = json!(system.join("\n\n"));
        }
        if let Some(value) = self.temperature {
            body["temperature"] = json!(value);
        }
        if !req.tools.is_empty() {
            if req.tools.len() > 128
                || req
                    .tools
                    .iter()
                    .any(|tool| !identifier(&tool.name, 128) || !tool.parameters.is_object())
            {
                return Err(invalid_request("invalid tool definitions"));
            }
            body["tools"] = Value::Array(req.tools.iter().map(|tool| json!({"name":tool.name,"description":tool.description,"input_schema":tool.parameters})).collect());
            body["tool_choice"] = json!({"type":if req.require_tool_call {"any"} else {"auto"},"disable_parallel_tool_use":true});
        } else if req.require_tool_call {
            return Err(invalid_request("required tool choice has no tools"));
        }
        Ok(body)
    }
}

fn identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn invalid_request(message: &'static str) -> HarnessError {
    HarnessError::provider("invalid_request", message)
}
fn malformed(message: &'static str) -> HarnessError {
    HarnessError::provider("malformed_response", message)
}
fn push_message(messages: &mut Vec<Value>, role: &str, part: Value) {
    if let Some(last) = messages.last_mut().filter(|last| last["role"] == role) {
        last["content"]
            .as_array_mut()
            .expect("locally constructed array")
            .push(part);
    } else {
        messages.push(json!({"role":role,"content":[part]}));
    }
}

fn usage(response: &Value) -> Result<Usage, HarnessError> {
    let value = &response["usage"];
    if !value.is_null() && !value.is_object() {
        return Err(malformed("invalid usage"));
    }
    let get = |key: &str| -> Result<Option<u64>, HarnessError> {
        match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| malformed("invalid usage count")),
        }
    };
    let input = get("input_tokens")?;
    let read = get("cache_read_input_tokens")?;
    let created = get("cache_creation_input_tokens")?;
    let prompt_tokens = input.and_then(|n| {
        n.checked_add(read.unwrap_or(0))?
            .checked_add(created.unwrap_or(0))
    });
    if input.is_some() && prompt_tokens.is_none() {
        return Err(malformed("usage count overflow"));
    }
    Ok(Usage {
        prompt_tokens,
        completion_tokens: get("output_tokens")?,
        details: UsageDetails {
            cached_input_tokens: read,
            reasoning_output_tokens: None,
        },
    })
}

fn contains_secret(value: &Value, secret: &str) -> bool {
    match value {
        Value::String(text) => text.contains(secret),
        Value::Array(items) => items.iter().any(|item| contains_secret(item, secret)),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains(secret) || contains_secret(value, secret)),
        _ => false,
    }
}

fn decode(bytes: &[u8], secret: &str, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
    let response = super::responses::wire_json::parse(bytes).map_err(|e| {
        HarnessError::provider(
            "malformed_response",
            format!("invalid JSON: {}", json_error_position(&e)),
        )
    })?;
    if response["type"] != "message" || response["role"] != "assistant" {
        return Err(malformed("expected an assistant message"));
    }
    let usage = usage(&response)?;
    let served_model = response["model"]
        .as_str()
        .and_then(|value| safe_served_model(value, Some(secret)));
    let stop = response["stop_reason"]
        .as_str()
        .ok_or_else(|| malformed("missing stop reason"))?;
    if stop == "refusal" {
        return Err(HarnessError::provider(
            "response_refusal",
            "the provider withheld its response",
        ));
    }
    if stop == "max_tokens" {
        return Ok(ModelResponse::output_limit(usage, served_model));
    }
    if !matches!(stop, "end_turn" | "tool_use") {
        return Err(malformed("unsupported stop reason"));
    }
    let blocks = response["content"]
        .as_array()
        .filter(|blocks| !blocks.is_empty() && blocks.len() <= 128)
        .ok_or_else(|| malformed("invalid content blocks"))?;
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut ids = BTreeSet::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") if calls.is_empty() => {
                let part = block["text"]
                    .as_str()
                    .ok_or_else(|| malformed("invalid text block"))?;
                if part.contains(secret) {
                    return Err(HarnessError::provider(
                        "credential_echo",
                        "provider echoed a credential",
                    ));
                }
                text.push_str(part);
            }
            Some("tool_use") => {
                let id = block["id"]
                    .as_str()
                    .filter(|id| identifier(id, 128) && !id.contains(secret))
                    .ok_or_else(|| malformed("invalid tool ID"))?;
                let name = block["name"]
                    .as_str()
                    .filter(|name| identifier(name, 128) && !name.contains(secret))
                    .ok_or_else(|| malformed("invalid tool name"))?;
                if !ids.insert(id.to_owned())
                    || calls.len() == MAX_CALLS
                    || !req.tools.iter().any(|tool| tool.name == name)
                {
                    return Err(malformed("unexpected tool call"));
                }
                let input = block
                    .get("input")
                    .filter(|value| value.is_object())
                    .ok_or_else(|| malformed("invalid tool input"))?;
                if contains_secret(input, secret) {
                    return Err(HarnessError::provider(
                        "credential_echo",
                        "provider echoed a credential",
                    ));
                }
                calls.push(ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: input.to_string(),
                });
            }
            _ => return Err(malformed("unsupported content block")),
        }
    }
    if text.contains(secret) {
        return Err(HarnessError::provider(
            "credential_echo",
            "provider echoed a credential",
        ));
    }
    if (stop == "tool_use") != !calls.is_empty()
        || (req.require_tool_call && calls.is_empty())
        || (calls.is_empty() && text.is_empty())
    {
        return Err(malformed("inconsistent completion"));
    }
    Ok(ModelResponse {
        content: (!text.is_empty()).then_some(text),
        tool_calls: calls,
        finish_reason: Some(
            if stop == "tool_use" {
                "tool_calls"
            } else {
                "stop"
            }
            .into(),
        ),
        usage,
        served_model,
    })
}

#[async_trait]
impl Provider for Anthropic {
    fn capabilities(&self) -> Capabilities {
        declared(ProviderKind::Anthropic, &self.model, self.stream, false)
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn endpoint_id(&self) -> String {
        self.endpoint_sha256.clone()
    }
    fn allows_interrupted_stream_retry(&self) -> bool {
        false
    }

    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        self.send_request(req, false).await
    }
    async fn complete_streaming(
        &self,
        req: &ModelRequest,
        _on_text: &OnText<'_>,
    ) -> Result<ModelResponse, HarnessError> {
        self.send_request(req, self.stream).await
    }
}

impl Anthropic {
    async fn send_request(
        &self,
        req: &ModelRequest,
        streaming: bool,
    ) -> Result<ModelResponse, HarnessError> {
        let mut body = self.request_body(req)?;
        body["stream"] = json!(streaming);
        let mut response = self
            .client
            .post(self.url.clone())
            .header("x-api-key", self.key.clone())
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .map_err(|e| transport_failure("send", "sending the Messages request failed", &e))?;
        let status = response.status();
        if !status.is_success() {
            return Err(HarnessError::provider_at(
                "http_status",
                "http_status",
                format!("HTTP {}; provider error body withheld", status.as_u16()),
            )
            .with_http_status(status.as_u16()));
        }
        if streaming
            && !response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(malformed("expected Messages text/event-stream"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            transport_failure("read_body", "reading the Messages response failed", &e)
        })? {
            if bytes.len().saturating_add(chunk.len()) > req.max_response_bytes {
                return Err(HarnessError::provider_at(
                    "response_too_large",
                    "response_too_large",
                    "model response exceeds its byte limit",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        if streaming {
            stream::decode_stream(&bytes, &self.secret, req)
        } else {
            decode(&bytes, &self.secret, req)
        }
        .map_err(|e| e.with_stage("parse"))
    }
}

#[cfg(test)]
mod tests;
