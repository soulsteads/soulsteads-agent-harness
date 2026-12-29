//! Validate standalone refusal output on the non-streaming Responses path.

use super::{
    credential_echo, invalid, response_usage, safe_served_model, unsupported, HarnessError, Value,
};

pub(super) fn check(
    response: &Value,
    key: &str,
    expected_model: Option<&str>,
    expected_effort: Option<&str>,
) -> Result<(), HarnessError> {
    // The ordinary decoder owns failed/incomplete responses and all output
    // other than exactly one assistant message containing one refusal.
    if response["object"] != "response"
        || response["status"] != "completed"
        || !response["error"].is_null()
        || !response["incomplete_details"].is_null()
    {
        return Ok(());
    }
    let Some([item]) = response["output"].as_array().map(Vec::as_slice) else {
        return Ok(());
    };
    let Some([part]) = item["content"].as_array().map(Vec::as_slice) else {
        return Ok(());
    };
    if item["type"] != "message" || part["type"] != "refusal" {
        return Ok(());
    }
    if item["role"] != "assistant" || item["status"] != "completed" {
        return Err(invalid("expected a completed assistant message"));
    }
    if !item["phase"].is_null() {
        return Err(unsupported(
            "Responses assistant message phases are unsupported",
        ));
    }
    if !nonblank(&response["id"])
        || !nonblank(&item["id"])
        || (expected_effort.is_some()
            && expected_model.is_some_and(|model| response["model"].as_str() != Some(model)))
        || !refusal_response_fields(response, expected_effort)
        || !plain_message_fields(item)
    {
        return Err(invalid("invalid Responses standalone refusal envelope"));
    }
    let refusal = refusal_text(part)?;
    if refusal.trim().is_empty() {
        return Err(invalid("Responses completed refusal is empty"));
    }
    if refusal.contains(key) {
        return Err(credential_echo());
    }
    // The envelope and its reported usage have been validated. Keep numeric
    // accounting on the typed failure, without turning the refusal into an
    // assistant completion or recording its content.
    Err(HarnessError::provider_at(
        "response_validation",
        "response_refusal",
        "Responses returned a standalone refusal",
    )
    .with_served_model(
        response["model"]
            .as_str()
            .and_then(|model| safe_served_model(model, Some(key))),
    )
    .with_usage(response_usage(response)))
}

// A refusal accepts request echoes for the adapter's plain text and direct
// function slice. Other documented capabilities may appear as null defaults.
fn refusal_response_fields(response: &Value, expected_effort: Option<&str>) -> bool {
    valid_fields(response, |name, value| match name {
        "id" | "model" => nonblank(value),
        "object" | "status" => value.is_string(),
        "output" => value.is_array(),
        "tools" => value
            .as_array()
            .is_some_and(|tools| tools.iter().all(function_definition)),
        "parallel_tool_calls" => value.is_boolean(),
        "created_at" => value.is_number(),
        "completed_at" | "temperature" | "top_p" => value.is_null() || value.is_number(),
        "max_output_tokens" | "max_tool_calls" | "top_logprobs" => {
            value.is_null() || value.as_u64().is_some()
        }
        "background" | "store" => value.is_null() || value == false,
        "reasoning" => {
            value.is_null()
                || valid_fields(value, |field, setting| match field {
                    "effort" => {
                        setting.is_null() || expected_effort.is_some_and(|effort| setting == effort)
                    }
                    "summary" | "generate_summary" => setting.is_null(),
                    _ => false,
                })
        }
        "text" => value.is_null() || plain_text_config(value),
        "usage" => value.is_null() || valid_usage(value),
        "metadata" => value.is_null() || valid_fields(value, |_, entry| entry.is_string()),
        "instructions" | "prompt_cache_key" | "safety_identifier" | "user" => {
            value.is_null() || value.is_string()
        }
        "tool_choice" => {
            matches!(value.as_str(), Some("auto" | "none" | "required"))
                || (value["type"] == "function"
                    && nonblank(&value["name"])
                    && valid_fields(value, |field, _| matches!(field, "type" | "name")))
        }
        "service_tier" => {
            value.is_null()
                || matches!(
                    value.as_str(),
                    Some("auto" | "default" | "flex" | "scale" | "priority")
                )
        }
        "truncation" => value.is_null() || matches!(value.as_str(), Some("auto" | "disabled")),
        "prompt_cache_retention" => {
            value.is_null() || matches!(value.as_str(), Some("in_memory" | "24h"))
        }
        "error"
        | "incomplete_details"
        | "conversation"
        | "image"
        | "prompt"
        | "access_programs"
        | "moderation"
        | "tool_usage"
        | "prompt_cache_diagnostics"
        | "prompt_cache_options"
        | "previous_response_id" => value.is_null(),
        "input_transformations" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        _ => false,
    })
}

fn valid_fields(value: &Value, valid: impl Fn(&str, &Value) -> bool) -> bool {
    value
        .as_object()
        .is_some_and(|fields| fields.iter().all(|(name, value)| valid(name, value)))
}

fn nonblank(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn function_definition(tool: &Value) -> bool {
    tool["type"] == "function"
        && nonblank(&tool["name"])
        && valid_fields(tool, |name, value| match name {
            "type" | "name" => true,
            "description" => value.is_null() || value.is_string(),
            "strict" => value.is_null() || value.is_boolean(),
            // A function's JSON Schema is request metadata, never a tool call.
            "parameters" => value.is_null() || value.is_object(),
            _ => false,
        })
}

fn plain_text_config(text: &Value) -> bool {
    valid_fields(text, |field, value| match field {
        "format" => {
            value.is_null()
                || (value["type"] == "text" && valid_fields(value, |name, _| name == "type"))
        }
        "verbosity" => value.is_null() || matches!(value.as_str(), Some("low" | "medium" | "high")),
        _ => false,
    })
}

fn valid_usage(usage: &Value) -> bool {
    valid_fields(usage, |name, value| match name {
        "input_tokens" | "output_tokens" | "total_tokens" => value.as_u64().is_some(),
        "input_tokens_details" => valid_fields(value, |field, count| {
            field == "cached_tokens" && count.as_u64().is_some()
        }),
        "output_tokens_details" => valid_fields(value, |field, count| {
            field == "reasoning_tokens" && count.as_u64().is_some()
        }),
        _ => false,
    })
}

fn plain_message_fields(item: &Value) -> bool {
    item.as_object().is_some_and(|item| {
        item.keys().all(|name| {
            matches!(
                name.as_str(),
                "type" | "id" | "role" | "status" | "content" | "phase"
            )
        })
    })
}

fn refusal_text(part: &Value) -> Result<&str, HarnessError> {
    if !part.as_object().is_some_and(|fields| fields.len() == 2) {
        return Err(invalid("unexpected fields in Responses refusal part"));
    }
    part["refusal"]
        .as_str()
        .ok_or_else(|| invalid("Responses refusal is not a string"))
}
