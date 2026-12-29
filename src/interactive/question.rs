//! The full-screen view can answer a clarification during an ordinary turn.
//! The response channel carries only a choice, never an approval.
use crate::{
    config::Loaded,
    operator_question::{self, Budget, Prompt, TOOL},
    policy::ApprovalMode,
    tools::{Effect, Tool, ToolError, ToolInvocation, ToolOutput},
    Engine,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Attached UI for a single numbered choice. Return None to decline.
/// Cancellation or expiry may drop the future at any await point.
#[async_trait]
pub trait QuestionInput: Send + Sync {
    async fn choose(
        &self,
        question: &str,
        choices: &[String],
        cancel: &CancellationToken,
    ) -> Option<u8>;
}

/// Install a fresh, bounded question channel before each full-screen chat turn.
/// Piped chat, jobs, noninteractive CLI runs and other transports do not use it.
pub fn install_terminal_questions(
    engine: &mut Engine,
    loaded: &Loaded,
    home: &Path,
    ui: Arc<dyn QuestionInput>,
) {
    if loaded.config.goal.is_some()
        || loaded.config.grants.workspace.is_none()
        || engine.policy.authorize_tool(TOOL).is_err()
        || engine.policy.effective_approval(TOOL, Effect::ReadOnly) == ApprovalMode::Deny
        || !engine.grants.workspace.as_deref().is_some_and(|workspace| {
            operator_question::workspace_is_separate(
                Path::new(workspace),
                home,
                &loaded.config_file,
            )
        })
    {
        return;
    }
    engine.registry.register(Arc::new(Question {
        ui,
        budget: Budget::default(),
    }));
}

struct Question {
    ui: Arc<dyn QuestionInput>,
    budget: Budget,
}

#[async_trait]
impl Tool for Question {
    fn name(&self) -> &str {
        TOOL
    }

    fn description(&self) -> &str {
        operator_question::DESCRIPTION
    }

    fn parameters(&self) -> Value {
        operator_question::parameters()
    }

    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }

    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        Prompt::parse(args)?;
        self.budget.check()
    }

    async fn call(&self, _: &Value, _: &CancellationToken) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Denied(
            "operator questions require a live terminal turn".into(),
        ))
    }

    async fn call_in_run(
        &self,
        args: &Value,
        cancel: &CancellationToken,
        _: ToolInvocation<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let prompt = Prompt::parse(args)?;
        self.budget.reserve()?;
        let choice = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            response = self.ui.choose(&prompt.question, &prompt.choices, cancel) => response,
        };
        let choice = choice
            .filter(|&choice| !cancel.is_cancelled() && prompt.has_choice(choice))
            .ok_or_else(|| ToolError::Denied("operator question ended without an answer".into()))?;
        Ok(ToolOutput {
            text: json!({"choice":choice}).to_string(),
        })
    }
}
