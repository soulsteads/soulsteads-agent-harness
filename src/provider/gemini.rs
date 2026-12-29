//! Explicit Gemini generateContent transport. Requests are never retried.
mod stream;

use super::{
    openai::{declared, endpoint_hash, json_error_position, transport_failure},
    *,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

pub(super) struct Gemini {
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
    super::anthropic::base_url(cfg).map_err(|_| HarnessError::Config("gemini-generate-content requires HTTPS or literal loopback HTTP without userinfo, query or fragment".into()))
}
fn identifier(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
pub(super) fn model_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
fn invalid(detail: &'static str) -> HarnessError {
    HarnessError::provider("invalid_request", detail)
}
fn malformed(detail: &'static str) -> HarnessError {
    HarnessError::provider("malformed_response", detail)
}
fn secret_in(value: &Value, secret: &str) -> bool {
    match value {
        Value::String(s) => s.contains(secret),
        Value::Array(a) => a.iter().any(|v| secret_in(v, secret)),
        Value::Object(o) => o
            .iter()
            .any(|(k, v)| k.contains(secret) || secret_in(v, secret)),
        _ => false,
    }
}
fn push(messages: &mut Vec<Value>, role: &str, part: Value) {
    if let Some(m) = messages.last_mut().filter(|m| m["role"] == role) {
        m["parts"]
            .as_array_mut()
            .expect("local parts array")
            .push(part);
    } else {
        messages.push(json!({"role":role,"parts":[part]}));
    }
}
impl Gemini {
    pub(super) fn from_config(cfg: &ProviderConfig) -> Result<Self, HarnessError> {
        if cfg.kind()? != ProviderKind::Gemini {
            return Err(HarnessError::Unsupported(
                "gemini-generate-content provider required".into(),
            ));
        }
        let model = cfg.resolve_model()?;
        if !model_id(&model) {
            return Err(HarnessError::Config(
                "gemini-generate-content requires a simple model ID".into(),
            ));
        }
        let mut url = base_url(cfg)?;
        let endpoint_sha256 = endpoint_hash(url.as_str());
        let path = format!(
            "{}/models/{}:generateContent",
            url.path().trim_end_matches('/'),
            model
        );
        url.set_path(&path);
        let secret = cfg.resolve_api_key()?.ok_or_else(|| {
            HarnessError::Config("gemini-generate-content requires provider.api_key_env".into())
        })?;
        let mut key = reqwest::header::HeaderValue::from_str(&secret).map_err(|_| {
            HarnessError::Config(
                "gemini-generate-content credential is not a valid header value".into(),
            )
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
            .map_err(|_| HarnessError::provider("client_build", "could not build Gemini client"))?;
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
    fn body(&self, req: &ModelRequest) -> Result<Value, HarnessError> {
        check_images(false, req)?;
        if req.reasoning_effort.is_some() {
            return Err(HarnessError::Unsupported(
                "gemini-generate-content reasoning effort is not supported".into(),
            ));
        }
        let mut system = Vec::new();
        let mut contents = Vec::new();
        let mut pending: BTreeMap<String, String> = BTreeMap::new();
        let mut started = false;
        for m in &req.messages {
            match m {
                Message::System { content } if !started => system.push(content.as_str()),
                Message::System { .. } => {
                    return Err(invalid("system messages must precede the conversation"));
                }
                Message::UserImages { .. } => {
                    return Err(HarnessError::UnsupportedMedia(
                        "gemini-generate-content does not support images".into(),
                    ));
                }
                Message::User { content } => {
                    if !pending.is_empty() {
                        return Err(invalid("missing tool result"));
                    }
                    started = true;
                    push(&mut contents, "user", json!({"text":content}));
                }
                Message::Assistant {
                    content,
                    tool_calls,
                } => {
                    if !started || !pending.is_empty() || tool_calls.len() > 16 {
                        return Err(invalid("invalid assistant history"));
                    }
                    let mut any = false;
                    let mut call_names = BTreeSet::new();
                    if let Some(text) = content.as_ref().filter(|s| !s.is_empty()) {
                        push(&mut contents, "model", json!({"text":text}));
                        any = true;
                    }
                    for call in tool_calls {
                        if !identifier(&call.id, 128)
                            || !identifier(&call.name, 128)
                            || !call_names.insert(&call.name)
                            || pending.insert(call.id.clone(), call.name.clone()).is_some()
                        {
                            return Err(invalid("invalid tool call identity"));
                        }
                        let args = super::responses::wire_json::parse(call.arguments.as_bytes())
                            .map_err(|_| invalid("tool input must be a JSON object"))?;
                        if !args.is_object() {
                            return Err(invalid("tool input must be a JSON object"));
                        }
                        push(
                            &mut contents,
                            "model",
                            json!({"functionCall":{"name":call.name,"args":args}}),
                        );
                        any = true;
                    }
                    if !any {
                        return Err(invalid("empty assistant history"));
                    }
                }
                Message::Tool {
                    tool_call_id,
                    content,
                } => {
                    let name = pending
                        .remove(tool_call_id)
                        .ok_or_else(|| invalid("tool result does not match a pending call"))?;
                    push(
                        &mut contents,
                        "user",
                        json!({"functionResponse":{"name":name,"response":{"result":content}}}),
                    );
                }
            }
        }
        if !pending.is_empty() || contents.is_empty() || contents[0]["role"] != "user" {
            return Err(invalid("incomplete conversation history"));
        }
        let cap = self
            .max_tokens
            .into_iter()
            .chain(req.max_output_tokens)
            .min()
            .unwrap_or(4096);
        if cap == 0 {
            return Err(invalid("max_tokens must be positive"));
        }
        let mut body = json!({"contents":contents,"generationConfig":{"maxOutputTokens":cap}});
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts":[{"text":system.join("\n\n")}]});
        }
        if let Some(t) = self.temperature {
            body["generationConfig"]["temperature"] = json!(t);
        }
        if !req.tools.is_empty() {
            let mut names = BTreeSet::new();
            if req.tools.len() > 128
                || req.tools.iter().any(|t| {
                    !identifier(&t.name, 128) || !t.parameters.is_object() || !names.insert(&t.name)
                })
            {
                return Err(invalid("invalid tool definitions"));
            }
            body["tools"] = json!([{"functionDeclarations":req.tools.iter().map(|t| json!({"name":t.name,"description":t.description,"parametersJsonSchema":t.parameters})).collect::<Vec<_>>()}]);
            body["toolConfig"] = json!({"functionCallingConfig":{"mode":if req.require_tool_call {"ANY"} else {"AUTO"}}});
        } else if req.require_tool_call {
            return Err(invalid("required tool choice has no tools"));
        }
        Ok(body)
    }
}
fn usage(v: &Value) -> Result<Usage, HarnessError> {
    let u = &v["usageMetadata"];
    if !u.is_null() && !u.is_object() {
        return Err(malformed("invalid usage"));
    }
    let get = |key| match u.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| malformed("invalid usage count")),
    };
    let candidates = get("candidatesTokenCount")?;
    let thoughts = get("thoughtsTokenCount")?;
    let completion = candidates
        .map(|n| {
            n.checked_add(thoughts.unwrap_or(0))
                .ok_or_else(|| malformed("usage count overflow"))
        })
        .transpose()?;
    Ok(Usage {
        prompt_tokens: get("promptTokenCount")?,
        completion_tokens: completion,
        details: UsageDetails {
            cached_input_tokens: get("cachedContentTokenCount")?,
            reasoning_output_tokens: thoughts,
        },
    })
}
fn decode(bytes: &[u8], secret: &str, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
    let v = super::responses::wire_json::parse(bytes).map_err(|e| {
        HarnessError::provider(
            "malformed_response",
            format!("invalid JSON: {}", json_error_position(&e)),
        )
    })?;
    let usage = usage(&v)?;
    let served_model = v["modelVersion"]
        .as_str()
        .and_then(|v| safe_served_model(v, Some(secret)));
    if !v["promptFeedback"]["blockReason"].is_null() {
        return Err(HarnessError::provider(
            "response_refusal",
            "the provider withheld its response",
        ));
    }
    let candidates = v["candidates"]
        .as_array()
        .filter(|a| a.len() == 1)
        .ok_or_else(|| malformed("expected one candidate"))?;
    let c = &candidates[0];
    match c["finishReason"].as_str() {
        Some("MAX_TOKENS") => return Ok(ModelResponse::output_limit(usage, served_model)),
        Some(
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY",
        ) => {
            return Err(HarnessError::provider(
                "response_refusal",
                "the provider withheld its response",
            ));
        }
        Some("STOP") => {}
        _ => return Err(malformed("unsupported or missing finish reason")),
    }
    if c["content"]["role"] != "model" {
        return Err(malformed("expected model content"));
    }
    let parts = c["content"]["parts"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 128)
        .ok_or_else(|| malformed("invalid content parts"))?;
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut call_names = BTreeSet::new();
    for part in parts {
        let fields = part
            .as_object()
            .ok_or_else(|| malformed("invalid content part"))?;
        // The journal has no opaque signature field. Never silently discard it.
        if fields.contains_key("thoughtSignature") || fields.contains_key("thought") {
            return Err(HarnessError::Unsupported(
                "Gemini thought content or signatures cannot be preserved in this history".into(),
            ));
        }
        if secret_in(part, secret) {
            return Err(HarnessError::provider(
                "credential_echo",
                "provider echoed a credential",
            ));
        }
        if fields.len() != 1 {
            return Err(malformed("unsupported content part"));
        }
        if let Some(t) = part.get("text").and_then(Value::as_str) {
            if !calls.is_empty() {
                return Err(malformed("text after function call"));
            }
            text.push_str(t);
        } else if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| identifier(n, 128) && req.tools.iter().any(|t| t.name == *n))
                .ok_or_else(|| malformed("unexpected function name"))?;
            let args = call
                .get("args")
                .filter(|v| v.is_object())
                .ok_or_else(|| malformed("invalid function arguments"))?;
            if call.len() != 2 || calls.len() == 16 || !call_names.insert(name.to_owned()) {
                return Err(malformed("unsupported function call"));
            }
            calls.push(ToolCall {
                id: format!("gemini_{}", calls.len()),
                name: name.into(),
                arguments: args.to_string(),
            });
        } else {
            return Err(malformed("unsupported content part"));
        }
    }
    if text.contains(secret) {
        return Err(HarnessError::provider(
            "credential_echo",
            "provider echoed a credential",
        ));
    }
    if (calls.is_empty() && text.is_empty()) || (req.require_tool_call && calls.is_empty()) {
        return Err(malformed("inconsistent completion"));
    }
    Ok(ModelResponse {
        content: (!text.is_empty()).then_some(text),
        finish_reason: Some(
            if calls.is_empty() {
                "stop"
            } else {
                "tool_calls"
            }
            .into(),
        ),
        tool_calls: calls,
        usage,
        served_model,
    })
}
#[async_trait]
impl Provider for Gemini {
    fn capabilities(&self) -> Capabilities {
        declared(ProviderKind::Gemini, &self.model, self.stream, false)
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

impl Gemini {
    async fn send_request(
        &self,
        req: &ModelRequest,
        streaming: bool,
    ) -> Result<ModelResponse, HarnessError> {
        let body = self.body(req)?;
        let mut url = self.url.clone();
        if streaming {
            let path = url
                .path()
                .strip_suffix(":generateContent")
                .ok_or_else(|| invalid("invalid endpoint"))?
                .to_owned();
            url.set_path(&format!("{path}:streamGenerateContent"));
            url.set_query(Some("alt=sse"));
        }
        let mut response = self
            .client
            .post(url)
            .header("x-goog-api-key", self.key.clone())
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                transport_failure("send", "sending the generateContent request failed", &e)
            })?;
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
            return Err(malformed("expected generateContent text/event-stream"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            transport_failure(
                "read_body",
                "reading the generateContent response failed",
                &e,
            )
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
