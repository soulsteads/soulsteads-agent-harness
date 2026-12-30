//! Stateless OpenAI Responses requests for text and local functions.

mod json_refusal;
pub(super) mod replay;
mod sse;
pub(super) mod wire_json;

use super::{
    openai::{declared, endpoint_hash, json_error_position, read_json_response, transport_failure},
    *,
};
use crate::reasoning::ReasoningPolicy;
use serde_json::json;
use std::{net::IpAddr, time::Duration};

pub(super) struct Responses {
    client: reqwest::Client,
    url: reqwest::Url,
    endpoint_sha256: String,
    model: String,
    key: String,
    max_tokens: Option<u32>,
    vision: bool,
    stream: bool,
    encrypted_replay: bool,
    reasoning: Option<ReasoningPolicy>,
    identity: uuid::Uuid,
}

pub(super) fn base_url(cfg: &ProviderConfig) -> Result<reqwest::Url, HarnessError> {
    let invalid = || {
        HarnessError::Config(
            "openai-responses needs an HTTPS base URL or literal HTTP loopback, without userinfo, query or fragment"
                .into(),
        )
    };
    let url = reqwest::Url::parse(&cfg.resolve_base_url()?).map_err(|_| invalid())?;
    let loopback = url
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(url)
}

impl Responses {
    pub(super) fn from_config(cfg: &ProviderConfig) -> Result<Self, HarnessError> {
        if let Some(reasoning) = &cfg.reasoning {
            reasoning.validate(cfg)?;
        }
        let model = cfg.resolve_model()?;
        let mut url = base_url(cfg)?;
        let key = cfg.resolve_api_key()?.ok_or_else(|| {
            HarnessError::Config("openai-responses requires provider.api_key_env".into())
        })?;
        let endpoint_sha256 = endpoint_hash(url.as_str());
        let path = format!("{}/responses", url.path().trim_end_matches('/'));
        url.set_path(&path);
        crate::tls::ensure_provider();
        let builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs.unwrap_or(10)))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy();
        let client = with_read_timeout(builder, cfg.read_timeout_secs)?
            .build()
            .map_err(|_| {
                HarnessError::provider("client_build", "could not build Responses client")
            })?;
        Ok(Self {
            client,
            url,
            endpoint_sha256,
            model,
            key,
            max_tokens: cfg.max_tokens,
            vision: cfg.vision.unwrap_or(false),
            stream: cfg.stream.unwrap_or(false),
            encrypted_replay: cfg.responses_encrypted_replay.unwrap_or(false),
            reasoning: cfg.reasoning.clone(),
            identity: uuid::Uuid::new_v4(),
        })
    }
}

fn request_body(
    model: &str,
    configured_cap: Option<u32>,
    vision: bool,
    req: &ModelRequest,
) -> Result<Value, HarnessError> {
    request_body_inner(model, configured_cap, vision, req, None, None)
}

fn request_body_inner(
    model: &str,
    configured_cap: Option<u32>,
    vision: bool,
    req: &ModelRequest,
    replay: Option<&replay::State>,
    reasoning: Option<&ReasoningPolicy>,
) -> Result<Value, HarnessError> {
    check_images(vision, req)?;
    if let Some(state) = replay {
        state.validate_length(req.messages.len())?;
    }
    let mut input = Vec::new();
    for (index, message) in req.messages.iter().enumerate() {
        let mut replay_function_id = None;
        if let Some(state) = replay {
            if let Some((item, function_id)) = state.before(&req.messages, index)? {
                input.push(item);
                replay_function_id = Some(function_id);
            }
        }
        match message {
            Message::System { content } => input.push(json!({"role":"system","content":content})),
            Message::User { content } => input.push(json!({"role":"user","content":content})),
            Message::UserImages { content, images } => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(json!({"type":"input_text","text":content}));
                }
                for image in images {
                    // The API's default detail needs no additional field.
                    // This part fits the shared image wire-byte accounting.
                    parts.push(json!({"type":"input_image","image_url":image.data_uri()?}));
                }
                input.push(json!({"role":"user","content":parts}));
            }
            Message::Assistant {
                content,
                tool_calls,
            } => {
                if let Some(text) = content {
                    input.push(json!({"role":"assistant","content":text}));
                }
                for call in tool_calls {
                    let mut item = json!({"type":"function_call","call_id":call.id,"name":call.name,
                        "arguments":call.arguments});
                    if let Some(id) = replay_function_id {
                        item["id"] = json!(id);
                        item["status"] = json!("completed");
                    }
                    input.push(item);
                }
            }
            Message::Tool {
                tool_call_id,
                content,
            } => {
                input.push(
                    json!({"type":"function_call_output","call_id":tool_call_id,"output":content}),
                );
            }
        }
    }
    let mut body = json!({"model":model,"input":input,"store":false,"stream":false,
                           "parallel_tool_calls":false});
    if replay.is_some() {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if let Some(effort) = req.reasoning_effort {
        if replay.is_none()
            || !reasoning.is_some_and(|policy| {
                policy.model == model && policy.supported_levels.contains(&effort)
            })
        {
            return Err(HarnessError::Unsupported(
                "reasoning effort is not declared for the configured Responses model".into(),
            ));
        }
        body["reasoning"] = json!({"effort": effort});
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|tool| {
                    json!({"type":"function","name":tool.name,"description":tool.description,
                   "parameters":tool.parameters,"strict":false})
                })
                .collect(),
        );
    }
    if req.require_tool_call {
        if req.tools.is_empty() {
            return Err(HarnessError::Unsupported(
                "required function choice needs eligible tools".into(),
            ));
        }
        body["tool_choice"] = json!("required");
    }
    if let Some(cap) = configured_cap
        .into_iter()
        .chain(req.max_output_tokens)
        .min()
    {
        body["max_output_tokens"] = json!(cap);
    }
    Ok(body)
}

impl Responses {
    async fn request(
        &self,
        req: &ModelRequest,
        stream: bool,
        mut replay_state: Option<&mut replay::State>,
    ) -> Result<ModelResponse, HarnessError> {
        let mut body = if let Some(state) = replay_state.as_deref() {
            request_body_inner(
                &self.model,
                self.max_tokens,
                self.vision,
                req,
                Some(state),
                self.reasoning.as_ref(),
            )?
        } else {
            request_body(&self.model, self.max_tokens, self.vision, req)?
        };
        body["stream"] = Value::Bool(stream);
        let response = self
            .client
            .post(self.url.clone())
            .header(
                reqwest::header::AUTHORIZATION,
                super::credential_header(crate::config::ProviderKind::Responses, &self.key)?,
            )
            .json(&body)
            .send()
            .await
            .map_err(|e| transport_failure("send", "sending the Responses request failed", &e))?;
        let expected = replay_state.as_ref().map(|_| self.model.as_str());
        let mut item = None;
        let parsed = if stream && response.status().is_success() {
            sse::read(
                response,
                req.max_response_bytes,
                &self.key,
                expected,
                &mut item,
            )
            .await
        } else {
            read_json_response(response, req.max_response_bytes, Some(&self.key), |bytes| {
                parse_response_with_replay(
                    bytes,
                    &self.key,
                    expected,
                    body["reasoning"]["effort"].as_str(),
                    &mut item,
                )
            })
            .await
        };
        if let Some(state) = replay_state.as_deref_mut() {
            let parsed = parsed.map_err(HarnessError::without_router_request_id)?;
            state.screen(&parsed, item.as_ref())?;
            if parsed.tool_calls.is_empty() {
                state.clear();
            } else {
                let item = item.ok_or_else(|| unsupported(
                    "Responses encrypted continuation requires an opaque item before a local function",
                ))?;
                state.append(&req.messages, &parsed, item)?;
            }
            Ok(parsed)
        } else {
            parsed
        }
    }
}

#[async_trait]
impl Provider for Responses {
    fn capabilities(&self) -> Capabilities {
        declared(
            ProviderKind::Responses,
            &self.model,
            self.stream,
            self.vision,
        )
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn reasoning_policy(&self) -> Option<&ReasoningPolicy> {
        self.reasoning.as_ref()
    }

    fn endpoint_id(&self) -> String {
        self.endpoint_sha256.clone()
    }

    fn allows_interrupted_stream_retry(&self) -> bool {
        !self.encrypted_replay
    }

    async fn complete_working(
        &self,
        req: &ModelRequest,
        _on_text: &OnText<'_>,
        run: &mut WorkingRun,
    ) -> Result<ModelResponse, HarnessError> {
        if self.encrypted_replay {
            run.responses.bind(self.identity)?;
        }
        self.request(
            req,
            self.stream,
            self.encrypted_replay.then_some(&mut run.responses),
        )
        .await
    }

    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        // Checker and compaction requests use their existing JSON path.
        self.request(req, false, None).await
    }

    async fn complete_streaming(
        &self,
        req: &ModelRequest,
        _on_text: &OnText<'_>,
    ) -> Result<ModelResponse, HarnessError> {
        self.request(req, self.stream, None).await
    }
}

fn invalid(detail: impl Into<String>) -> HarnessError {
    HarnessError::provider("malformed_response", detail)
}

fn unsupported(detail: &'static str) -> HarnessError {
    HarnessError::provider("unsupported_response", detail)
}

#[cfg(test)]
fn parse_response(buf: &[u8], key: &str) -> Result<ModelResponse, HarnessError> {
    parse_response_with_replay(buf, key, None, None, &mut None)
}

fn parse_response_with_replay(
    buf: &[u8],
    key: &str,
    expected_model: Option<&str>,
    expected_effort: Option<&str>,
    item: &mut Option<replay::Item>,
) -> Result<ModelResponse, HarnessError> {
    let response = wire_json::parse(buf)
        .map_err(|e| invalid(format!("not JSON: {}", json_error_position(&e))))?;
    json_refusal::check(&response, key, expected_model, expected_effort)?;
    decode_with_replay(&response, key, false, expected_model, item)
}

#[cfg(test)]
fn decode_response(
    response: &Value,
    key: &str,
    streamed: bool,
) -> Result<ModelResponse, HarnessError> {
    decode_with_replay(response, key, streamed, None, &mut None)
}

// A documented generation ceiling is a terminal limit, but none of its
// unfinished output items are usable. Preserve only bounded typed metadata.
fn decode_output_limit(
    response: &Value,
    key: &str,
    expected_model: Option<&str>,
) -> Option<ModelResponse> {
    if response["object"] != "response"
        || response["status"] != "incomplete"
        || !response["error"].is_null()
        || response["incomplete_details"]["reason"] != "max_output_tokens"
        || !response["output"].is_array()
        || expected_model.is_some_and(|model| response["model"].as_str() != Some(model))
    {
        return None;
    }
    let served_model = response["model"]
        .as_str()
        .and_then(|model| safe_served_model(model, Some(key)));
    Some(ModelResponse::output_limit(
        response_usage(response),
        served_model,
    ))
}

fn decode_with_replay(
    response: &Value,
    key: &str,
    streamed: bool,
    expected_model: Option<&str>,
    item: &mut Option<replay::Item>,
) -> Result<ModelResponse, HarnessError> {
    if response["object"] != "response" || !response["status"].is_string() {
        return Err(invalid("expected a Responses object with status"));
    }
    if !streamed {
        if let Some(limited) = decode_output_limit(response, key, expected_model) {
            return Ok(limited);
        }
    }
    if response["status"] != "completed"
        || !response["error"].is_null()
        || !response["incomplete_details"].is_null()
    {
        return Err(HarnessError::provider(
            "response_not_completed",
            "Responses did not return a completed result",
        ));
    }
    let output = response["output"]
        .as_array()
        .ok_or_else(|| invalid("Responses output is not an array"))?;
    if expected_model.is_some_and(|model| response["model"].as_str() != Some(model)) {
        return Err(invalid(
            "Responses continuation requires the exact configured served model",
        ));
    }
    let mut output = output.as_slice();
    let mut reasoning = if let [head, tail @ ..] = output {
        if head["type"] == "reasoning" && expected_model.is_some() {
            output = tail;
            Some(replay::parse(head, key)?)
        } else {
            None
        }
    } else {
        None
    };
    let (content, tool_calls) = match output {
        [item] if item["type"] == "message" => (Some(text_message(item)?), vec![]),
        [item] if item["type"] == "function_call" => (None, vec![function_call(item, key)?]),
        [text, call] if text["type"] == "message" && call["type"] == "function_call" => {
            (Some(text_message(text)?), vec![function_call(call, key)?])
        }
        [_] => return Err(unsupported("unsupported Responses output item")),
        _ => {
            return Err(unsupported(
                "Responses supports a text message, one ordinary function call, or text followed by one ordinary function call",
            ));
        }
    };
    if let Some(item) = &mut reasoning {
        if let [function] = output {
            if function["type"] == "function_call" {
                item.function_id = Some(function["id"].as_str().filter(|id| {
                    function["status"] == "completed"
                        && id.starts_with("fc_") && id.len() <= 128
                        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        && !id.contains(key)
                }).ok_or_else(|| invalid("encrypted Responses continuation requires a completed ordinary function item ID"))?.to_owned());
            }
        } else {
            return Err(unsupported(
                "encrypted Responses continuation supports one message or one ordinary function",
            ));
        }
    }
    if content.as_ref().is_some_and(|text| text.contains(key)) {
        return Err(credential_echo());
    }
    // Validate the whole mixed result before releasing its text or call.
    // Standalone JSON calls retain the engine's existing argument handling.
    if (streamed || content.is_some() || reasoning.is_some())
        && tool_calls.iter().any(|call| {
            !matches!(
                serde_json::from_str::<Value>(&call.arguments),
                Ok(Value::Object(_))
            )
        })
    {
        let error = invalid("Responses function arguments must be a JSON object");
        return Err(if streamed {
            error.with_stage("stream_parse")
        } else {
            error
        });
    }
    let finish = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    *item = reasoning;
    Ok(ModelResponse {
        content,
        tool_calls,
        finish_reason: Some(finish.into()),
        usage: response_usage(response),
        served_model: response["model"]
            .as_str()
            .and_then(|m| safe_served_model(m, Some(key))),
    })
}

fn response_usage(response: &Value) -> Usage {
    let usage = &response["usage"];
    Usage {
        details: super::UsageDetails::from_wire(
            usage,
            "input_tokens_details",
            "output_tokens_details",
        ),
        prompt_tokens: usage["input_tokens"].as_u64(),
        completion_tokens: usage["output_tokens"].as_u64(),
    }
}

fn text_message(item: &Value) -> Result<String, HarnessError> {
    if item["role"] != "assistant" || item["status"] != "completed" {
        return Err(invalid("expected a completed assistant message"));
    }
    if !item["phase"].is_null() {
        return Err(unsupported(
            "Responses assistant message phases are unsupported",
        ));
    }
    let parts = item["content"]
        .as_array()
        .filter(|parts| !parts.is_empty())
        .ok_or_else(|| invalid("Responses message has no content parts"))?;
    let mut text = String::new();
    for part in parts {
        if part["type"] != "output_text" {
            return Err(unsupported("unsupported Responses message content"));
        }
        for field in ["annotations", "logprobs"] {
            if !part[field].is_null() && !part[field].as_array().is_some_and(Vec::is_empty) {
                return Err(unsupported(
                    "Responses text annotations and log probabilities are unsupported",
                ));
            }
        }
        text.push_str(
            part["text"]
                .as_str()
                .ok_or_else(|| invalid("Responses text is not a string"))?,
        );
    }
    Ok(text)
}

fn credential_echo() -> HarnessError {
    HarnessError::provider(
        "credential_echo",
        "Responses output contained the configured credential",
    )
}

fn screen_argument_strings(arguments: &str, key: &str) -> Result<(), HarnessError> {
    // Decode each string token in order. An object parse can discard duplicate
    // members even though the journal retains the entire argument string.
    let mut remaining = arguments;
    while let Some(start) = remaining.find('"') {
        let string_and_tail = &remaining[start..];
        let mut token = serde_json::Deserializer::from_str(string_and_tail).into_iter::<String>();
        let Some(Ok(value)) = token.next() else {
            return Err(invalid(
                "Responses function arguments contain an invalid JSON string",
            ));
        };
        if value.contains(key) {
            return Err(credential_echo());
        }
        remaining = &string_and_tail[token.byte_offset()..];
    }
    Ok(())
}

fn require_ordinary_function(item: &Value) -> Result<(), HarnessError> {
    if (!item["caller"].is_null() && item["caller"]["type"] != "direct")
        || (!item["namespace"].is_null() && item["namespace"] != "")
        || (!item["async"].is_null() && item["async"] != false)
    {
        return Err(unsupported(
            "Responses supports direct synchronous functions only",
        ));
    }
    Ok(())
}

fn function_call(item: &Value, key: &str) -> Result<ToolCall, HarnessError> {
    if !item["status"].is_null() && item["status"] != "completed" {
        return Err(invalid("Responses function call is not complete"));
    }
    require_ordinary_function(item)?;
    let required = |field| {
        item[field]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("Responses function call lacks {field}")))
    };
    let call = ToolCall {
        id: required("call_id")?,
        name: required("name")?,
        arguments: required("arguments")?,
    };
    if [&call.id, &call.name, &call.arguments]
        .iter()
        .any(|field| field.contains(key))
    {
        return Err(credential_echo());
    }
    if call.arguments.contains('\\') {
        screen_argument_strings(&call.arguments, key)?;
    }
    Ok(call)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_refusal_is_classified_only_on_the_json_path() {
        let response = json!({"object":"response","id":"resp_test","status":"completed",
            "output":[{"type":"message","id":"msg_test","role":"assistant","status":"completed",
                "content":[{"type":"refusal","refusal":"private refusal bytes"}]}]});
        let error = parse_response(&serde_json::to_vec(&response).unwrap(), "fixture-key")
            .err()
            .expect("a refusal cannot produce an engine response");
        assert!(
            matches!(
                &error,
                HarnessError::Provider {
                    kind: "response_refusal",
                    ..
                }
            ),
            "{error}"
        );
        assert!(!error.to_string().contains("private refusal bytes"));
        assert!(matches!(
            decode_response(&response, "fixture-key", true),
            Err(HarnessError::Provider {
                kind: "unsupported_response",
                ..
            })
        ));
    }

    #[test]
    fn standalone_refusal_retains_reported_usage_without_inventing_counts() {
        let mut response = json!({"object":"response","id":"resp_test","status":"completed",
            "model":"reported-model", "output":[{"type":"message","id":"msg_test","role":"assistant","status":"completed",
                "content":[{"type":"refusal","refusal":"private refusal bytes"}]}]});
        for (wire, expected) in [
            (
                json!({"input_tokens":0,"output_tokens":0,
                    "input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}),
                Usage {
                    prompt_tokens: Some(0),
                    completion_tokens: Some(0),
                    details: UsageDetails {
                        cached_input_tokens: Some(0),
                        reasoning_output_tokens: Some(0),
                    },
                },
            ),
            (
                json!({"input_tokens":17}),
                Usage {
                    prompt_tokens: Some(17),
                    ..Default::default()
                },
            ),
            (Value::Null, Usage::default()),
        ] {
            response["usage"] = wire;
            let error = parse_response(&serde_json::to_vec(&response).unwrap(), "fixture-key")
                .expect_err("refusal is not a completion");
            assert!(!error.to_string().contains("private refusal bytes"));
            let HarnessError::Provider {
                kind,
                facts: Some(facts),
                ..
            } = error
            else {
                panic!("expected typed provider failure");
            };
            assert_eq!(kind, "response_refusal");
            assert_eq!(facts.stage, "response_validation");
            assert_eq!(facts.usage, Some(expected));
            assert_eq!(facts.served_model.as_deref(), Some("reported-model"));
        }
    }

    #[test]
    fn json_refusal_accepts_only_a_declared_effort_echo() {
        let response = json!({"object":"response","id":"resp_test","status":"completed",
            "model":"pinned-model", "reasoning":{"effort":"low","summary":null},
            "usage":{"output_tokens":11,"output_tokens_details":{"reasoning_tokens":7}},
            "output":[{"type":"message","id":"msg_test","role":"assistant","status":"completed",
                "content":[{"type":"refusal","refusal":"private refusal bytes"}]}]});
        let body = serde_json::to_vec(&response).unwrap();
        for (model, effort, expected) in [
            (Some("pinned-model"), Some("low"), "response_refusal"),
            (Some("pinned-model"), Some("high"), "malformed_response"),
            (Some("different-model"), Some("low"), "malformed_response"),
            (None, None, "malformed_response"),
        ] {
            let error = parse_response_with_replay(&body, "fixture-key", model, effort, &mut None)
                .expect_err("a refusal must not produce an engine response");
            assert!(!error.to_string().contains("private refusal bytes"));
            let HarnessError::Provider { kind, facts, .. } = error else {
                panic!("expected a provider error");
            };
            assert_eq!(kind, expected);
            if kind == "response_refusal" {
                let usage = facts.and_then(|facts| facts.usage).unwrap();
                assert_eq!(usage.completion_tokens, Some(11));
                assert_eq!(usage.details.reasoning_output_tokens, Some(7));
            }
        }
    }

    #[test]
    fn mixed_response_preserves_text_and_original_call_arguments() {
        let text = json!({"type":"message","role":"assistant","status":"completed",
                          "content":[{"type":"output_text","text":"I will read."}]});
        let arguments = r#"{"path":"n\u006fte.txt"}"#;
        let call = json!({"type":"function_call","call_id":"call_test","name":"read_file",
                          "status":"completed","arguments":arguments});
        let make = |items| json!({"object":"response","status":"completed","output":items});
        for streamed in [false, true] {
            let output = decode_response(
                &make(vec![text.clone(), call.clone()]),
                "fixture-key",
                streamed,
            )
            .unwrap();
            assert_eq!(output.content.as_deref(), Some("I will read."));
            assert_eq!(output.finish_reason.as_deref(), Some("tool_calls"));
            assert_eq!(output.tool_calls[0].arguments, arguments);
            let mut malformed_call = call.clone();
            malformed_call["arguments"] = json!("[]");
            assert!(decode_response(
                &make(vec![text.clone(), malformed_call]),
                "fixture-key",
                streamed,
            )
            .is_err());
            assert!(decode_response(
                &make(vec![call.clone(), text.clone()]),
                "fixture-key",
                streamed,
            )
            .is_err());
        }
    }

    #[test]
    fn inline_image_uses_shared_validation_and_fits_existing_wire_budget() {
        let image = crate::image::ImageRef::from_bytes(
            b"\x89PNG\r\n\x1a\nxxxx".to_vec(),
            Some("image/png"),
            1024,
        )
        .unwrap();
        let request = |image| ModelRequest {
            reasoning_effort: None,
            max_output_tokens: None,
            messages: vec![Message::UserImages {
                content: String::new(),
                images: vec![image],
            }],
            tools: vec![],
            require_tool_call: false,
            max_response_bytes: 1024,
        };
        let req = request(image.clone());
        assert!(matches!(
            request_body("test", None, false, &req),
            Err(HarnessError::UnsupportedMedia(_))
        ));
        let body = request_body("test", None, true, &req).unwrap();
        let part = json!({"type":"input_image","image_url":image.data_uri().unwrap()});
        assert_eq!(body["input"], json!([{"role":"user","content":[part]}]));
        assert!(part.to_string().len() < image.wire_bytes());

        let mut forged = image.clone();
        forged.sha256 = "0".repeat(64);
        let mut unloaded = image;
        unloaded.data = None;
        for invalid in [forged, unloaded] {
            assert!(matches!(
                request_body("test", None, true, &request(invalid)),
                Err(HarnessError::InvalidImage(_))
            ));
        }
    }

    #[test]
    fn request_honors_the_narrower_output_cap_and_required_tool_choice() {
        let mut req = ModelRequest {
            reasoning_effort: None,
            max_output_tokens: Some(64),
            messages: vec![Message::User {
                content: "Inspect".into(),
            }],
            tools: vec![],
            require_tool_call: true,
            max_response_bytes: 4096,
        };
        assert!(request_body("test", Some(128), false, &req).is_err());
        req.tools.push(ToolDef {
            name: "read_file".into(),
            description: "Read".into(),
            parameters: json!({"type":"object"}),
        });
        let body = request_body("test", Some(128), false, &req).unwrap();
        assert_eq!(body["max_output_tokens"], 64);
        assert_eq!(body["tool_choice"], "required");

        req.require_tool_call = false;
        req.tools.clear();
        let body = request_body("test", Some(32), false, &req).unwrap();
        assert_eq!(body["max_output_tokens"], 32);
        assert!(body.get("tool_choice").is_none() && body.get("tools").is_none());
    }
}
