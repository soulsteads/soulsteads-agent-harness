//! Validation and budget shared by interactive operator-question transports.
use crate::{interactive::terminal_safe, tools::ToolError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

pub const TOOL: &str = "ask_operator";
pub(crate) const DESCRIPTION: &str = "Ask the operator one necessary, single-line clarification with two to four distinct choices. It waits for a numbered selection. Never request secrets or treat a choice as authorization for a tool or effect.";
const MAX_QUESTIONS: u8 = 4;
const MAX_PROMPT_BYTES: usize = 280;
const MAX_CHOICE_BYTES: usize = 96;
const MAX_CHOICES: usize = 4;

pub(crate) fn workspace_is_separate(workspace: &Path, home: &Path, profile: &Path) -> bool {
    !crate::workspace_overlaps_home(workspace, home)
        && !crate::workspace_overlaps_root(workspace, profile)
}

pub(crate) fn parameters() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["question","choices"],
    "properties":{
        "question":{"type":"string","maxLength":MAX_PROMPT_BYTES},
        "choices":{"type":"array","minItems":2,"maxItems":MAX_CHOICES,"uniqueItems":true,
            "items":{"type":"string","maxLength":MAX_CHOICE_BYTES}}
    }})
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prompt {
    pub(crate) question: String,
    pub(crate) choices: Vec<String>,
}

impl Prompt {
    pub(crate) fn parse(args: &Value) -> Result<Self, ToolError> {
        let prompt: Self = serde_json::from_value(args.clone()).map_err(|_| {
            ToolError::Denied("provide only a question and an array of choices".into())
        })?;
        if !prompt.valid() {
            return Err(ToolError::Denied(
                "use one short, single-line question and two to four distinct short choices".into(),
            ));
        }
        Ok(prompt)
    }

    pub(crate) fn valid(&self) -> bool {
        let visible = |text: &str, limit| {
            !text.is_empty()
                && text.len() <= limit
                && text.trim() == text
                && !text
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
                && terminal_safe(text, false) == text
        };
        visible(&self.question, MAX_PROMPT_BYTES)
            && (2..=MAX_CHOICES).contains(&self.choices.len())
            && self.choices.iter().enumerate().all(|(index, item)| {
                visible(item, MAX_CHOICE_BYTES) && !self.choices[..index].contains(item)
            })
    }

    pub(crate) fn has_choice(&self, choice: u8) -> bool {
        (1..=self.choices.len()).contains(&usize::from(choice))
    }
}

#[derive(Default)]
pub(crate) struct Budget(AtomicU8);

impl Budget {
    pub(crate) fn check(&self) -> Result<(), ToolError> {
        if self.0.load(Ordering::Relaxed) >= MAX_QUESTIONS {
            return Err(Self::exhausted());
        }
        Ok(())
    }

    pub(crate) fn reserve(&self) -> Result<(), ToolError> {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_QUESTIONS).then(|| count + 1)
            })
            .map(|_| ())
            .map_err(|_| Self::exhausted())
    }

    fn exhausted() -> ToolError {
        ToolError::Denied("operator question limit reached for this task".into())
    }
}
