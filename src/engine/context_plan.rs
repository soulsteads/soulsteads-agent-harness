//! Model-window estimates shared by checkpoint admission and offline preview.
//! This estimate is not a tokenizer or a provider admission guarantee.

use crate::{config::ModelContext, error::HarnessError, provider::ToolDef};
use serde::Serialize;

#[derive(Debug, Clone, Copy)]
pub(super) struct ContextPlan {
    input_budget: usize,
    schema_overhead: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelWindowEstimate {
    pub input_budget_tokens: usize,
    pub estimated_input_tokens: usize,
    pub estimated_schema_tokens: usize,
    pub estimated_framing_tokens: usize,
    pub exceeds_estimated_budget: bool,
}

impl ContextPlan {
    pub(super) fn new(
        config: Option<&ModelContext>,
        model: &str,
        tools: &[ToolDef],
    ) -> Result<Option<Self>, HarnessError> {
        let Some(input_budget) = config.and_then(|c| c.input_budget(model)) else {
            return Ok(None);
        };
        let schema_bytes = serde_json::to_vec(tools)
            .map_err(|e| HarnessError::Config(format!("cannot estimate tool schemas: {e}")))?
            .len();
        let schema_overhead = schema_bytes.saturating_add(tools.len().saturating_mul(32));
        Ok(Some(Self {
            input_budget,
            schema_overhead,
        }))
    }

    pub(super) fn input_budget(self) -> usize {
        self.input_budget
    }

    fn framing(messages: usize) -> usize {
        64usize.saturating_add(messages.saturating_mul(16))
    }

    pub(super) fn overhead(self, messages: usize) -> usize {
        self.schema_overhead.saturating_add(Self::framing(messages))
    }

    pub(super) fn estimate(self, bytes: usize, messages: usize) -> ModelWindowEstimate {
        let total = bytes.saturating_add(self.overhead(messages));
        ModelWindowEstimate {
            input_budget_tokens: self.input_budget(),
            estimated_input_tokens: total,
            estimated_schema_tokens: self.schema_overhead,
            estimated_framing_tokens: Self::framing(messages),
            exceeds_estimated_budget: total > self.input_budget,
        }
    }
}
