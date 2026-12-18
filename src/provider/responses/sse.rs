//! Read a bounded Responses SSE body with one validated terminal snapshot.

use super::{
    decode_with_replay, json_error_position, replay, require_ordinary_function, transport_detail,
    HarnessError, ModelResponse, Value,
};

pub(super) async fn read(
    mut response: reqwest::Response,
    max_bytes: usize,
    key: &str,
    expected_model: Option<&str>,
    item: &mut Option<replay::Item>,
) -> Result<ModelResponse, HarnessError> {
    let status = response.status().as_u16();
    async {
        let media_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next());
        if !media_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream")) {
            return Err(HarnessError::provider_at(
                "stream_headers",
                "unexpected_content_type",
                "expected Responses text/event-stream",
            ));
        }
        let mut stream = Stream {
            expected_model,
            ..Stream::default()
        };
        let mut remaining = max_bytes;
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            HarnessError::provider_at(
                "stream_read",
                "transport",
                transport_detail("reading the Responses stream failed", &error),
            )
        })? {
            stream.push(&chunk, &mut remaining, key)?;
        }
        let reasoning = stream.reasoning.take();
        let result = stream.finish()?;
        *item = reasoning;
        Ok(result)
    }
    .await
    .map_err(|error| error.with_http_status(status))
}

#[derive(Default)]
struct Stream<'a> {
    expected_model: Option<&'a str>,
    reasoning: Option<replay::Item>,
    reasoning_done: Option<[u8; 32]>,
    line: Vec<u8>,
    after_cr: bool,
    seen_line: bool,
    data: String,
    event: Option<String>,
    response_id: Option<String>,
    completed: Option<ModelResponse>,
    done: bool,
}

impl Stream<'_> {
    fn push(&mut self, bytes: &[u8], remaining: &mut usize, key: &str) -> Result<(), HarnessError> {
        *remaining = remaining.checked_sub(bytes.len()).ok_or_else(|| {
            HarnessError::provider_at(
                "response_too_large",
                "response_too_large",
                "Responses stream exceeded the response byte limit",
            )
        })?;
        for segment in bytes.split_inclusive(|&byte| matches!(byte, b'\r' | b'\n')) {
            // CR terminates the line immediately. A following LF belongs to
            // the same terminator even if the HTTP layer splits the pair.
            if self.after_cr && segment == b"\n" {
                self.after_cr = false;
                continue;
            }
            self.after_cr = segment.ends_with(b"\r");
            if self.after_cr || segment.ends_with(b"\n") {
                self.line.extend_from_slice(&segment[..segment.len() - 1]);
                let mut raw = std::mem::take(&mut self.line);
                self.accept_line(&raw, key)?;
                raw.clear();
                self.line = raw;
            } else {
                self.line.extend_from_slice(segment);
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<ModelResponse, HarnessError> {
        let incomplete = || {
            HarnessError::provider_at(
                "stream_incomplete",
                "stream_incomplete",
                "Responses stream ended without a fully framed completed response and clean tail",
            )
        };
        if !self.line.is_empty() || !self.data.is_empty() || self.event.is_some() {
            return Err(incomplete());
        }
        self.completed.ok_or_else(incomplete)
    }

    fn accept_line(&mut self, raw: &[u8], key: &str) -> Result<(), HarnessError> {
        let mut line =
            std::str::from_utf8(raw).map_err(|_| malformed("Responses SSE is not UTF-8"))?;
        if !self.seen_line {
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
            self.seen_line = true;
        }
        if line.is_empty() {
            let event = self.event.take();
            // Each data field contributes one LF, removed before dispatch.
            if let Some(data) = self.data.strip_suffix('\n') {
                if self.completed.is_some() {
                    // An optional end marker can follow a completed snapshot.
                    // It never substitutes for one or excuses a conflicting event.
                    if !self.done && event.is_none() && data == "[DONE]" {
                        self.done = true;
                    } else {
                        return Err(malformed("unexpected event after response.completed"));
                    }
                } else {
                    self.completed = handle_event(
                        data,
                        event.as_deref(),
                        &mut self.response_id,
                        key,
                        self.expected_model,
                        &mut self.reasoning,
                        &mut self.reasoning_done,
                    )?;
                }
            }
            self.data.clear();
            return Ok(());
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            _ => {}
        }
        Ok(())
    }
}

fn malformed(detail: impl Into<String>) -> HarnessError {
    HarnessError::provider_at("stream_parse", "malformed_response", detail)
}

fn handle_event(
    data: &str,
    event_name: Option<&str>,
    response_id: &mut Option<String>,
    key: &str,
    expected_model: Option<&str>,
    reasoning: &mut Option<replay::Item>,
    reasoning_done: &mut Option<[u8; 32]>,
) -> Result<Option<ModelResponse>, HarnessError> {
    let event: Value = if expected_model.is_some() {
        super::wire_json::parse(data.as_bytes())
    } else {
        serde_json::from_str(data)
    }
    .map_err(|error| {
        malformed(format!(
            "invalid Responses event JSON: {}",
            json_error_position(&error)
        ))
    })?;
    let kind = event["type"]
        .as_str()
        .ok_or_else(|| malformed("Responses event lacks a type"))?;
    if event["sequence_number"].as_u64().is_none() {
        return Err(malformed(
            "Responses event lacks a nonnegative integer sequence number",
        ));
    }
    if event_name.is_some_and(|name| name != kind) {
        return Err(malformed("Responses event name and JSON type disagree"));
    }
    let encrypted = expected_model.is_some();
    match kind {
        "response.completed" | "response.created" | "response.in_progress" | "response.queued" => {
            let response = &event["response"];
            let id = response["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| malformed("Responses event lacks a response ID"))?;
            if response_id.as_deref().is_some_and(|seen| seen != id) {
                return Err(malformed("Responses event changed response ID"));
            }
            if kind == "response.completed" {
                let result = decode_with_replay(response, key, true, expected_model, reasoning)
                    .map_err(|error| error.with_stage("stream_completed"))?;
                if let Some(announced) = reasoning_done {
                    if reasoning
                        .as_ref()
                        .map(replay::Item::fingerprint)
                        .transpose()?
                        .as_ref()
                        != Some(&*announced)
                    {
                        return Err(malformed(
                            "Responses reasoning item changed before the terminal snapshot",
                        ));
                    }
                }
                return Ok(Some(result));
            }
            let Some(output) = response["output"].as_array() else {
                return Err(malformed("invalid Responses lifecycle snapshot"));
            };
            let lifecycle_status = matches!(
                (kind, response["status"].as_str()),
                ("response.created", Some("queued" | "in_progress"))
                    | ("response.queued", Some("queued"))
                    | ("response.in_progress", Some("in_progress"))
            );
            if response["object"] != "response" || !lifecycle_status {
                return Err(malformed("invalid Responses lifecycle snapshot"));
            }
            for item in output {
                if !valid_item(item, key, encrypted, false)? {
                    return Err(malformed("invalid Responses lifecycle output item"));
                }
            }
            response_id.get_or_insert_with(|| id.to_owned());
        }
        "response.failed" | "response.incomplete" | "response.cancelled" => {
            return Err(HarnessError::provider_at(
                "stream_terminal",
                "response_not_completed",
                "Responses stream returned a non-completed terminal",
            ));
        }
        "error" => {
            return Err(HarnessError::provider_at(
                "stream_error_event",
                "stream_error",
                "Responses stream sent an error event",
            ));
        }
        _ => {
            validate_progress(kind, &event, key, encrypted)?;
            if encrypted
                && kind == "response.output_item.done"
                && event["item"]["type"] == "reasoning"
            {
                if reasoning_done.is_some() || event["output_index"].as_u64() != Some(0) {
                    return Err(malformed("unexpected Responses reasoning item position"));
                }
                *reasoning_done = Some(replay::parse(&event["item"], key)?.fingerprint()?);
            }
        }
    }
    Ok(None)
}

fn validate_progress(
    kind: &str,
    event: &Value,
    key: &str,
    encrypted: bool,
) -> Result<(), HarnessError> {
    let located = nonempty_string(&event["item_id"]);
    let content_index = event["content_index"].as_u64().is_some();
    let valid = match kind {
        "response.output_text.delta" | "response.output_text.done" => {
            let field = if kind.ends_with(".delta") {
                "delta"
            } else {
                "text"
            };
            require_empty_list(&event["logprobs"])?;
            located && content_index && event[field].is_string()
        }
        "response.function_call_arguments.delta" => located && event["delta"].is_string(),
        "response.function_call_arguments.done" => located && event["arguments"].is_string(),
        "response.output_item.added" => valid_item(&event["item"], key, encrypted, false)?,
        "response.output_item.done" => {
            valid_item(&event["item"], key, encrypted, true)?
                && event["item"]["status"] != "in_progress"
        }
        "response.content_part.added" | "response.content_part.done" => {
            located && content_index && valid_text_part(&event["part"])?
        }
        _ => return Err(unsupported_progress()),
    };
    if !valid || event["output_index"].as_u64().is_none() {
        return Err(malformed("invalid Responses progress payload"));
    }
    Ok(())
}

fn valid_item(item: &Value, key: &str, encrypted: bool, done: bool) -> Result<bool, HarnessError> {
    let valid = match item["type"].as_str() {
        Some("reasoning") if encrypted => replay::progress(item, key, done),
        Some("message") => {
            let Some(parts) = item["content"].as_array() else {
                return Ok(false);
            };
            for part in parts {
                if !valid_text_part(part)? {
                    return Ok(false);
                }
            }
            item["role"] == "assistant"
                && matches!(item["status"].as_str(), Some("in_progress" | "completed"))
                && item["phase"].is_null()
        }
        Some("function_call") => {
            require_ordinary_function(item).map_err(|error| error.with_stage("stream_parse"))?;
            nonempty_string(&item["call_id"])
                && nonempty_string(&item["name"])
                && item["arguments"].is_string()
                && (item["status"].is_null()
                    || matches!(item["status"].as_str(), Some("in_progress" | "completed")))
        }
        _ => return Err(unsupported_progress()),
    };
    Ok(valid && nonempty_string(&item["id"]))
}

fn valid_text_part(part: &Value) -> Result<bool, HarnessError> {
    if part["type"] != "output_text" {
        return Err(unsupported_progress());
    }
    require_empty_list(&part["annotations"])?;
    if !part["logprobs"].is_null() {
        require_empty_list(&part["logprobs"])?;
    }
    Ok(part["text"].is_string())
}

fn nonempty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|value| !value.is_empty())
}

fn require_empty_list(value: &Value) -> Result<(), HarnessError> {
    let entries = value
        .as_array()
        .ok_or_else(|| malformed("Responses text progress metadata must be a list"))?;
    if !entries.is_empty() {
        return Err(unsupported_progress());
    }
    Ok(())
}

fn unsupported_progress() -> HarnessError {
    HarnessError::provider_at(
        "stream_parse",
        "unsupported_response",
        "Responses stream sent an unsupported event or progress payload",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn split_utf8_and_terminal_boundary_respect_the_wire_byte_limit() {
        let event = json!({"type":"response.completed","sequence_number":0,"response":{
            "object":"response","id":"resp_test","status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"✓"}]}]
        }});
        let wire = format!("\u{feff}: keepalive\r\nevent: response.completed\rdata: {event}\n\r");
        let mut stream = Stream::default();
        let mut budget = wire.len();
        let (last, prefix) = wire.as_bytes().split_last().unwrap();
        for byte in prefix {
            stream.push(&[*byte], &mut budget, "fixture-key").unwrap();
            assert!(stream.completed.is_none());
        }
        assert_eq!(budget, 1);
        stream.push(&[*last], &mut budget, "fixture-key").unwrap();
        let result = stream.finish().unwrap();
        assert_eq!(result.content.as_deref(), Some("✓"));
        assert_eq!(budget, 0);
        let mut short = wire.len() - 1;
        let error = Stream::default()
            .push(wire.as_bytes(), &mut short, "fixture-key")
            .unwrap_err();
        assert!(matches!(
            error,
            HarnessError::Provider {
                kind: "response_too_large",
                ..
            }
        ));
    }
}
