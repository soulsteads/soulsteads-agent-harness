//! In-memory-only continuation data. Never derives Debug or serde.
use super::{invalid, unsupported, Message, ModelResponse, Value};
use crate::error::HarnessError;
use serde_json::json;
use sha2::{Digest, Sha256};

const MAX_OPAQUE_BYTES: usize = 64 * 1024;
const MAX_ROUNDS: usize = 8;

#[derive(Default)]
pub(in crate::provider) struct State {
    adapter: Option<uuid::Uuid>,
    rounds: Vec<Round>,
    bytes: usize,
}

struct Round {
    prefix: [u8; 32],
    index: usize,
    assistant: [u8; 32],
    call_id: String,
    item: Item,
}

pub(super) struct Item {
    id: String,
    encrypted: String,
    pub(super) function_id: Option<String>,
}

fn shape_error() -> HarnessError {
    invalid("invalid or unsupported encrypted Responses continuation item")
}

pub(super) fn parse(item: &Value, key: &str) -> Result<Item, HarnessError> {
    if item["type"] != "reasoning"
        || !(item["status"].is_null() || item["status"] == "completed")
        || !empty_or_absent(&item["summary"])
        || !empty_or_absent(&item["content"])
    {
        return Err(shape_error());
    }
    let id = reasoning_id(item, key).ok_or_else(shape_error)?;
    let encrypted = item["encrypted_content"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= MAX_OPAQUE_BYTES
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
        })
        .ok_or_else(shape_error)?;
    if encrypted.contains(key) {
        return Err(shape_error());
    }
    Ok(Item {
        id: id.into(),
        encrypted: encrypted.into(),
        function_id: None,
    })
}

fn reasoning_id<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item["id"]
        .as_str()
        .filter(|s| {
            s.starts_with("rs_")
                && s.len() <= 128
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .filter(|id| !id.contains(key))
}

fn empty_or_absent(value: &Value) -> bool {
    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
}

/// Bind leading reasoning progress to the terminal item using only opaque equality.
#[derive(Default)]
pub(super) struct Progress {
    id: Option<String>,
    opaque: Option<Item>,
    added: bool,
    done: bool,
    other_at_start: bool,
}

impl Progress {
    pub(super) fn observe(
        &mut self,
        index: u64,
        item: &Value,
        key: &str,
        event: &str,
    ) -> Result<(), HarnessError> {
        let added = event == "response.output_item.added";
        let done = event == "response.output_item.done";
        if index != 0
            || self.other_at_start
            || (added && (self.added || self.done))
            || (done && self.done)
        {
            return Err(shape_error());
        }
        let id = reasoning_id(item, key).ok_or_else(shape_error)?;
        if self.id.as_deref().is_some_and(|previous| previous != id) {
            return Err(shape_error());
        }
        if done || !item["encrypted_content"].is_null() {
            let observed = parse(item, key)?;
            if self
                .opaque
                .as_ref()
                .is_some_and(|item| item.encrypted != observed.encrypted)
            {
                return Err(shape_error());
            }
            if self.opaque.is_none() {
                self.opaque = Some(observed);
            }
        } else if !(item["status"].is_null() || item["status"] == "in_progress")
            || !empty_or_absent(&item["summary"])
            || !empty_or_absent(&item["content"])
        {
            return Err(shape_error());
        }
        self.id.get_or_insert_with(|| id.to_owned());
        self.added |= added;
        self.done |= done;
        Ok(())
    }

    pub(super) fn other(&mut self, index: u64, id: &Value) -> Result<(), HarnessError> {
        if self
            .id
            .as_deref()
            .is_some_and(|known| index == 0 || id.as_str() == Some(known))
        {
            return Err(shape_error());
        }
        self.other_at_start |= index == 0;
        Ok(())
    }

    pub(super) fn validate_terminal(&self, terminal: Option<&Item>) -> Result<(), HarnessError> {
        if let Some(terminal) = terminal {
            if self.other_at_start
                || self.id.as_ref().is_some_and(|id| *id != terminal.id)
                || self
                    .opaque
                    .as_ref()
                    .is_some_and(|item| item.encrypted != terminal.encrypted)
            {
                return Err(shape_error());
            }
        } else if self.id.is_some() {
            return Err(shape_error());
        }
        Ok(())
    }
}

struct DigestWriter(Sha256);

impl std::io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn digest(value: &impl serde::Serialize) -> Result<[u8; 32], HarnessError> {
    let mut writer = DigestWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value)
        .map_err(|_| invalid("could not bind the Responses continuation"))?;
    Ok(writer.0.finalize().into())
}

impl State {
    pub(super) fn bind(&mut self, current: uuid::Uuid) -> Result<(), HarnessError> {
        if self.adapter.is_some_and(|previous| previous != current) {
            return Err(unsupported(
                "Responses continuation belongs to a different adapter instance; request not sent",
            ));
        }
        self.adapter = Some(current);
        Ok(())
    }

    pub(in crate::provider) fn bytes(&self) -> usize {
        self.bytes
    }
    pub(super) fn clear(&mut self) {
        self.rounds.clear();
        self.bytes = 0;
    }

    pub(super) fn append(
        &mut self,
        messages: &[Message],
        response: &ModelResponse,
        item: Item,
    ) -> Result<(), HarnessError> {
        let Some(call) = response.tool_calls.first() else {
            return Ok(());
        };
        let bytes = self.bytes
            + item.encrypted.len()
            + item.id.len()
            + item.function_id.as_ref().map_or(0, String::len)
            + 96;
        if bytes > MAX_OPAQUE_BYTES
            || self.rounds.len() >= MAX_ROUNDS
            || call.id.len() > 128
            || !call.id.starts_with("call_")
            || !call
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || self.rounds.iter().any(|r| {
                r.call_id == call.id
                    || r.item.id == item.id
                    || r.item.function_id == item.function_id
            })
        {
            return Err(unsupported(
                "Responses continuation budget or item identity rejected",
            ));
        }
        self.rounds.push(Round {
            prefix: digest(&messages)?,
            index: messages.len(),
            assistant: digest(&(&response.content, &response.tool_calls))?,
            call_id: call.id.clone(),
            item,
        });
        self.bytes = bytes;
        Ok(())
    }

    pub(super) fn before(
        &self,
        messages: &[Message],
        index: usize,
    ) -> Result<Option<(Value, &str)>, HarnessError> {
        let Some(r) = self.rounds.iter().find(|r| r.index == index) else {
            return Ok(None);
        };
        let assistant_ok = match messages.get(index) {
            Some(Message::Assistant {
                content,
                tool_calls,
            }) => digest(&(content, tool_calls))? == r.assistant,
            _ => false,
        };
        if !assistant_ok
            || digest(&&messages[..index])? != r.prefix
            || !matches!(messages.get(index + 1), Some(Message::Tool {tool_call_id, ..}) if tool_call_id == &r.call_id)
        {
            return Err(unsupported(
                "Responses continuation no longer matches the exact tool history; request not sent",
            ));
        }
        let function_id = r.item.function_id.as_deref().ok_or_else(shape_error)?;
        Ok(Some((
            json!({"type":"reasoning", "id": r.item.id, "summary":[],
            "encrypted_content":r.item.encrypted}),
            function_id,
        )))
    }

    pub(super) fn validate_length(&self, len: usize) -> Result<(), HarnessError> {
        if self.rounds.iter().any(|r| r.index + 1 >= len) {
            return Err(unsupported(
                "Responses continuation history is incomplete; request not sent",
            ));
        }
        Ok(())
    }

    pub(super) fn screen(
        &self,
        response: &ModelResponse,
        next: Option<&Item>,
    ) -> Result<(), HarnessError> {
        for item in self.rounds.iter().map(|r| &r.item).chain(next) {
            if response
                .content
                .as_ref()
                .is_some_and(|t| t.contains(&item.encrypted) || t.contains(&item.id))
                || response.tool_calls.iter().any(|call| {
                    [&call.id, &call.name, &call.arguments]
                        .iter()
                        .any(|s| s.contains(&item.encrypted) || s.contains(&item.id))
                        || super::screen_argument_strings(&call.arguments, &item.encrypted).is_err()
                        || super::screen_argument_strings(&call.arguments, &item.id).is_err()
                })
            {
                return Err(invalid(
                    "Responses attempted to expose opaque continuation data",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ToolCall, Usage};

    #[test]
    fn cannot_reuse_opaque_state_with_another_adapter_or_altered_history() {
        let mut state = State::default();
        let adapter = uuid::Uuid::new_v4();
        state.bind(adapter).unwrap();
        assert!(state.bind(uuid::Uuid::new_v4()).is_err());
        state.bind(adapter).unwrap();
        let initial = vec![Message::User {
            content: "task".into(),
        }];
        let call = ToolCall {
            id: "call_scoped".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };
        let response = ModelResponse {
            content: None,
            tool_calls: vec![call.clone()],
            finish_reason: None,
            usage: Usage::default(),
            served_model: None,
        };
        state
            .append(
                &initial,
                &response,
                Item {
                    id: "rs_scope".into(),
                    function_id: Some("fc_scope".into()),
                    encrypted: "private-not-for-diagnostics".into(),
                },
            )
            .unwrap();
        let mut valid = initial;
        valid.push(Message::Assistant {
            content: None,
            tool_calls: vec![call],
        });
        valid.push(Message::Tool {
            tool_call_id: "call_scoped".into(),
            content: "result".into(),
        });
        assert!(state.before(&valid, 1).unwrap().is_some());
        assert!(state.validate_length(2).is_err());
        let mut wrong = valid.clone();
        wrong[0] = Message::User {
            content: "other task".into(),
        };
        assert!(state.before(&wrong, 1).is_err());
        valid[2] = Message::Tool {
            tool_call_id: "call_other".into(),
            content: "result".into(),
        };
        assert!(state.before(&valid, 1).is_err());
    }
}
