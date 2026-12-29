//! A granted, bounded operator question on a negotiated ACP stdio connection.
use super::Conn;
use crate::{
    config::Loaded,
    operator_question::{self, Budget, Prompt},
    policy::{ApprovalMode, Policy},
    tools::{Effect, Tool, ToolError, ToolInvocation, ToolOutput},
};
use agent_client_protocol::{self as acp, v1::schema as s};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub(super) const CAPABILITY: &str = "soulsteads/operator-questions";

pub(super) fn enabled(loaded: &Loaded) -> bool {
    let cfg = &loaded.config;
    if !cfg.acp.operator_questions || cfg.grants.workspace.is_none() || cfg.goal.is_some() {
        return false;
    }
    let mut policy = Policy::new(&cfg.grants, &cfg.limits);
    policy.before_tool = cfg.hooks.before_tool;
    policy.authorize_tool(operator_question::TOOL).is_ok()
        && policy.effective_approval(operator_question::TOOL, Effect::ReadOnly)
            != ApprovalMode::Deny
}

pub(super) struct Question {
    cx: Conn,
    budget: Budget,
}

impl Question {
    pub(super) fn new(cx: Conn) -> Self {
        Self {
            cx,
            budget: Budget::default(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for Question {
    fn name(&self) -> &str {
        operator_question::TOOL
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
            "operator questions require a live ACP turn".into(),
        ))
    }

    async fn call_in_run(
        &self,
        args: &Value,
        cancel: &CancellationToken,
        invocation: ToolInvocation<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let prompt = Prompt::parse(args)?;
        self.budget.reserve()?;
        if cancel.is_cancelled() {
            return Err(no_choice());
        }

        let options = prompt
            .choices
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let number = index + 1;
                s::EnumOption::new(number.to_string(), format!("{number}. {label}"))
            })
            .collect::<Vec<_>>();
        let schema = s::ElicitationSchema::new().property(
            "choice",
            s::StringPropertySchema::new().one_of(options),
            true,
        );
        let scope = s::ElicitationSessionScope::new(invocation.session_id.to_owned())
            .tool_call_id(s::ToolCallId::new(invocation.attempt_id.to_owned()));
        let request = s::CreateElicitationRequest::new(
            s::ElicitationFormMode::new(scope, schema),
            prompt.question.clone(),
        );
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(no_choice()),
            response = self.cx.send_request(request).block_task() => response,
        };
        // Dropping the SDK's pending send on deadline or cancellation
        // requests cancellation by JSON-RPC ID. A late reply is discarded.
        match response.map(|response| response.action) {
            Ok(s::ElicitationAction::Accept(answer)) => {
                let choice = answer
                    .content
                    .filter(|content| content.len() == 1)
                    .and_then(|mut content| content.remove("choice"))
                    .and_then(choice_number)
                    .filter(|&choice| prompt.has_choice(choice))
                    .ok_or_else(|| {
                        ToolError::Denied("operator returned an invalid choice".into())
                    })?;
                Ok(ToolOutput {
                    text: json!({"choice":choice}).to_string(),
                })
            }
            Ok(s::ElicitationAction::Cancel) => {
                cancel.cancel();
                Err(no_choice())
            }
            Err(error) if acp::is_incoming_transport_closed(&error) => {
                cancel.cancel();
                Err(no_choice())
            }
            _ => Err(no_choice()),
        }
    }
}

fn choice_number(value: s::ElicitationContentValue) -> Option<u8> {
    let s::ElicitationContentValue::String(value) = value else {
        return None;
    };
    let [byte @ b'1'..=b'4'] = value.as_bytes() else {
        return None;
    };
    Some(byte - b'0')
}

fn no_choice() -> ToolError {
    ToolError::Denied("operator question ended without an answer".into())
}
