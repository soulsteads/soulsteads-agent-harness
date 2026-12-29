//! Bounded, terminal-verified Anthropic Messages SSE decoding.
use super::*;

pub(super) fn decode_stream(
    bytes: &[u8],
    secret: &str,
    req: &ModelRequest,
) -> Result<ModelResponse, HarnessError> {
    let text = std::str::from_utf8(bytes).map_err(|_| malformed("stream is not UTF-8"))?;
    // Normalize line endings only after the entire bounded response is read, so
    // a CR/LF pair may be split across arbitrary transport chunks.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if !normalized.ends_with("\n\n") {
        return Err(malformed("incomplete stream frame"));
    }
    let mut message: Option<Value> = None;
    let mut blocks: Vec<Value> = Vec::new();
    let mut active: Option<(usize, Value, String)> = None;
    let mut delta_seen = false;
    let mut terminal = false;
    for frame in normalized.split("\n\n") {
        if frame.is_empty() {
            continue;
        }
        if terminal {
            return Err(malformed("event after message stop"));
        }
        let mut event = None;
        let mut data = String::new();
        for line in frame.lines() {
            if line.starts_with(':') {
                continue;
            }
            let (field, raw) = line.split_once(':').unwrap_or((line, ""));
            let value = raw.strip_prefix(' ').unwrap_or(raw);
            match field {
                "event" if event.is_none() => event = Some(value),
                "data" => {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value);
                }
                _ => return Err(malformed("unsupported stream field")),
            }
        }
        if data.is_empty() {
            return Err(malformed("missing stream data"));
        }
        let value = super::super::responses::wire_json::parse(data.as_bytes())
            .map_err(|_| malformed("invalid stream JSON"))?;
        let kind = value["type"]
            .as_str()
            .ok_or_else(|| malformed("missing stream event type"))?;
        if event != Some(kind) {
            return Err(malformed("stream event type mismatch"));
        }
        match kind {
            "ping" if message.is_some() && !delta_seen => {}
            "message_start" if message.is_none() => {
                let m = &value["message"];
                if m["type"] != "message"
                    || m["role"] != "assistant"
                    || !m["content"].as_array().is_some_and(Vec::is_empty)
                    || !m["usage"].is_object()
                    || !m["stop_reason"].is_null()
                {
                    return Err(malformed("invalid message start"));
                }
                message = Some(m.clone());
            }
            "content_block_start" if message.is_some() && active.is_none() && !delta_seen => {
                let index = value["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| malformed("invalid block index"))?;
                if index != blocks.len() || index >= 128 {
                    return Err(malformed("unexpected block index"));
                }
                let b = value["content_block"].clone();
                match b["type"].as_str() {
                    Some("text") if b["text"] == "" => {}
                    Some("tool_use") if b["input"].as_object().is_some_and(|o| o.is_empty()) => {}
                    _ => return Err(malformed("unsupported block start")),
                }
                active = Some((index, b, String::new()));
            }
            "content_block_delta" if !delta_seen => {
                let (index, block, input) = active
                    .as_mut()
                    .ok_or_else(|| malformed("delta without block"))?;
                if value["index"].as_u64() != Some(*index as u64) {
                    return Err(malformed("unexpected block index"));
                }
                let d = &value["delta"];
                match (block["type"].as_str(), d["type"].as_str()) {
                    (Some("text"), Some("text_delta")) => {
                        let part = d["text"]
                            .as_str()
                            .ok_or_else(|| malformed("invalid text delta"))?;
                        let text = block["text"].as_str().unwrap().to_owned() + part;
                        block["text"] = json!(text);
                    }
                    (Some("tool_use"), Some("input_json_delta")) => input.push_str(
                        d["partial_json"]
                            .as_str()
                            .ok_or_else(|| malformed("invalid input delta"))?,
                    ),
                    _ => return Err(malformed("unsupported block delta")),
                }
            }
            "content_block_stop" if !delta_seen => {
                let (index, mut block, input) = active
                    .take()
                    .ok_or_else(|| malformed("stop without block"))?;
                if value["index"].as_u64() != Some(index as u64) {
                    return Err(malformed("unexpected block index"));
                }
                if block["type"] == "tool_use" && !input.is_empty() {
                    block["input"] = super::super::responses::wire_json::parse(input.as_bytes())
                        .map_err(|_| malformed("invalid tool input JSON"))?;
                }
                blocks.push(block);
            }
            "message_delta" if message.is_some() && active.is_none() && !delta_seen => {
                let stop = value["delta"]["stop_reason"]
                    .as_str()
                    .ok_or_else(|| malformed("missing stream stop reason"))?;
                let output = value["usage"]["output_tokens"]
                    .as_u64()
                    .ok_or_else(|| malformed("missing stream usage"))?;
                let m = message.as_mut().unwrap();
                m["stop_reason"] = json!(stop);
                m["usage"]["output_tokens"] = json!(output);
                delta_seen = true;
            }
            "message_stop" if delta_seen && active.is_none() => terminal = true,
            _ => return Err(malformed("unexpected stream event")),
        }
    }
    if !terminal {
        return Err(malformed("stream ended before message stop"));
    }
    let mut m = message.ok_or_else(|| malformed("missing message start"))?;
    m["content"] = Value::Array(blocks);
    decode(
        &serde_json::to_vec(&m).map_err(|_| malformed("invalid stream message"))?,
        secret,
        req,
    )
}
