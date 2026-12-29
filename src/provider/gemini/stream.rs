//! Assemble bounded SSE only after a terminal candidate and a clean EOF.
use super::*;

pub(super) fn decode_stream(
    bytes: &[u8],
    secret: &str,
    req: &ModelRequest,
) -> Result<ModelResponse, HarnessError> {
    let text = std::str::from_utf8(bytes).map_err(|_| malformed("stream is not UTF-8"))?;
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if !text.ends_with("\n\n") {
        return Err(malformed("incomplete stream frame"));
    }
    let mut parts = Vec::new();
    let mut model: Option<Value> = None;
    let mut usage: Option<Value> = None;
    let mut finish: Option<Value> = None;
    for frame in text.split("\n\n") {
        if frame.is_empty() {
            continue;
        }
        if finish.is_some() {
            return Err(malformed("event after terminal candidate"));
        }
        let mut data = String::new();
        for line in frame.lines() {
            if line.starts_with(':') {
                continue;
            }
            let (field, raw) = line.split_once(':').unwrap_or((line, ""));
            if field != "data" {
                return Err(malformed("unsupported stream field"));
            }
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(raw.strip_prefix(' ').unwrap_or(raw));
        }
        if data.is_empty() {
            return Err(malformed("missing stream data"));
        }
        let event = super::super::responses::wire_json::parse(data.as_bytes())
            .map_err(|_| malformed("invalid stream JSON"))?;
        if !event["promptFeedback"]["blockReason"].is_null() {
            return Err(HarnessError::provider(
                "response_refusal",
                "the provider withheld its response",
            ));
        }
        if let Some(version) = event.get("modelVersion") {
            if !version.is_string() || model.as_ref().is_some_and(|old| old != version) {
                return Err(malformed("inconsistent model version"));
            }
            model = Some(version.clone());
        }
        if let Some(u) = event.get("usageMetadata") {
            if !u.is_object() {
                return Err(malformed("invalid usage"));
            }
            usage = Some(u.clone());
        }
        let candidates = event["candidates"]
            .as_array()
            .filter(|a| a.len() == 1)
            .ok_or_else(|| malformed("expected one stream candidate"))?;
        let c = &candidates[0];
        if let Some(i) = c.get("index") {
            if i.as_u64() != Some(0) {
                return Err(malformed("unexpected candidate index"));
            }
        }
        if let Some(content) = c.get("content") {
            if content["role"] != "model" {
                return Err(malformed("expected model content"));
            }
            let chunk = content["parts"]
                .as_array()
                .ok_or_else(|| malformed("invalid stream parts"))?;
            if parts.len().saturating_add(chunk.len()) > 128 {
                return Err(malformed("too many stream parts"));
            }
            parts.extend(chunk.iter().cloned());
        }
        if let Some(reason) = c.get("finishReason") {
            if !reason.is_string() {
                return Err(malformed("invalid finish reason"));
            }
            finish = Some(reason.clone());
        }
    }
    let finish = finish.ok_or_else(|| malformed("stream ended before terminal candidate"))?;
    let mut result =
        json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":finish}]});
    if let Some(v) = model {
        result["modelVersion"] = v;
    }
    if let Some(v) = usage {
        result["usageMetadata"] = v;
    }
    decode(
        &serde_json::to_vec(&result).map_err(|_| malformed("invalid stream result"))?,
        secret,
        req,
    )
}
