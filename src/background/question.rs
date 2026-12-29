//! Run-scoped, private multiple-choice questions. A selection is model input
//! and has no connection to the tool approval channel.
use super::{invalid, Progress, Task, QUESTION_TOOL};
use crate::{
    config::Loaded,
    journal::{Record, SessionStore},
    operator_question::{self, Budget, Prompt},
    tools::{Effect, Tool, ToolError, ToolInvocation, ToolOutput},
    HarnessError,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) const PENDING_QUESTION: &str = "question.json";

pub fn validate_question_workspace(
    loaded: &Loaded,
    home: &Path,
    effective_workspace: Option<&Path>,
) -> Result<(), HarnessError> {
    if loaded
        .config
        .grants
        .tools
        .iter()
        .any(|tool| tool == QUESTION_TOOL)
    {
        let workspace = if let Some(path) = effective_workspace {
            path.to_owned()
        } else {
            loaded
                .config
                .grants
                .workspace
                .as_ref()
                .ok_or_else(|| invalid("operator questions require an explicit workspace"))?
                .canonicalize()?
        };
        if !operator_question::workspace_is_separate(&workspace, home, &loaded.config_file) {
            return Err(invalid(
                "operator questions require a workspace separate from the Harness home and profile",
            ));
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Question {
    task_id: Uuid,
    session_id: String,
    run_id: String,
    pub(super) attempt_id: String,
    request: Uuid,
    source_sha256: String,
    prompt: Prompt,
}

impl Question {
    fn request_id(&self) -> Uuid {
        let mut hash = Sha256::new();
        hash.update(b"background operator question v1");
        hash.update(self.task_id.as_bytes());
        for field in [
            &self.session_id,
            &self.run_id,
            &self.attempt_id,
            &self.source_sha256,
            &self.prompt.question,
        ]
        .into_iter()
        .chain(&self.prompt.choices)
        {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field.as_bytes());
        }
        let bytes: [u8; 16] = hash.finalize()[..16].try_into().unwrap();
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    fn answer_file(&self) -> String {
        format!("answer-{}.json", self.request)
    }

    fn answer(&self, task: &Task) -> Result<Option<Answer>, HarnessError> {
        let answer: Option<Answer> = task.read(&self.answer_file())?;
        if answer.as_ref().is_some_and(|answer| {
            answer.request != self.request
                || answer.attempt_id != self.attempt_id
                || !self.prompt.has_choice(answer.choice)
        }) {
            return Err(invalid("answer does not match this question"));
        }
        Ok(answer)
    }

    pub(super) fn pending_status(&self, task: &Task) -> Result<&'static str, HarnessError> {
        Ok(if self.answer(task)?.is_some() {
            "answer_submitted"
        } else {
            "needs_input"
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    request: Uuid,
    attempt_id: String,
    choice: u8,
}

impl Task {
    pub(super) fn pending_question(
        &self,
        progress: &Progress,
    ) -> Result<Option<Question>, HarnessError> {
        let question: Option<Question> = self.read(PENDING_QUESTION)?;
        if question.as_ref().is_some_and(|question| {
            question.task_id != self.id
                || !question.prompt.valid()
                || question.request != question.request_id()
                || progress.session_id.as_deref() != Some(&question.session_id)
                || progress.run_id.as_deref() != Some(&question.run_id)
        }) {
            return Err(invalid("question does not belong to this run"));
        }
        Ok(question)
    }

    fn live_question(&self) -> Result<Question, HarnessError> {
        let status = self.status(false, false)?;
        let question = self
            .pending_question(&status.progress)?
            .filter(|question| {
                status.status == "needs_input" && question.source_sha256 == self.source_sha256
            })
            .ok_or_else(|| invalid("no matching live operator question"))?;
        let store = SessionStore::new(&self.home, &self.agent);
        // The journal records the exact attempted question before a sidecar
        // is published. A stale or changed sidecar cannot replace that record.
        let live = store
            .records(&question.session_id)?
            .into_iter()
            .rev()
            .find_map(|record| match record {
                Record::ToolAttempt {
                    run_id,
                    attempt_id,
                    name,
                    arguments,
                    ..
                } if run_id == question.run_id && attempt_id == question.attempt_id => Some(
                    name == QUESTION_TOOL
                        && serde_json::from_str::<Prompt>(&arguments).ok().as_ref()
                            == Some(&question.prompt),
                ),
                Record::ToolResult {
                    run_id, attempt_id, ..
                } if run_id == question.run_id && attempt_id == question.attempt_id => Some(false),
                Record::RunStarted { .. } | Record::RunFinished { .. } => Some(false),
                _ => None,
            });
        if live != Some(true) {
            return Err(invalid("no matching live question attempt"));
        }
        Ok(question)
    }

    pub fn question(&self) -> Result<Value, HarnessError> {
        let question = self.live_question()?;
        let choices: Vec<_> = question
            .prompt
            .choices
            .iter()
            .enumerate()
            .map(|(index, label)| json!({"choice": index + 1, "label": label}))
            .collect();
        Ok(json!({"version":1,"id":self.id,"request":question.request,
            "session_id":question.session_id,"run_id":question.run_id,"attempt_id":question.attempt_id,
            "question":question.prompt.question,"choices":choices}))
    }

    pub fn answer(&self, request: Uuid, choice: u8) -> Result<(), HarnessError> {
        let question = self.live_question()?;
        if request != question.request || !question.prompt.has_choice(choice) {
            return Err(invalid(
                "select a numbered choice from the exact live question",
            ));
        }
        self.publish(
            &question.answer_file(),
            &Answer {
                request,
                attempt_id: question.attempt_id,
                choice,
            },
        )
    }
}

pub struct OperatorQuestion {
    task: Task,
    budget: Budget,
}

impl OperatorQuestion {
    pub fn new(task: Task) -> Self {
        Self {
            task,
            budget: Budget::default(),
        }
    }

    fn cancelled(&self, cancel: &CancellationToken) -> bool {
        if self.task.cancelled().unwrap_or(true) {
            cancel.cancel();
        }
        cancel.is_cancelled()
    }
}

struct Pending<'a>(&'a Task);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        crate::private::remove_quiet(&self.0.home, &self.0.dir.join(PENDING_QUESTION));
    }
}

#[async_trait::async_trait]
impl Tool for OperatorQuestion {
    fn name(&self) -> &str {
        QUESTION_TOOL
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
            "operator questions require a live detached run".into(),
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
        let mut question = Question {
            task_id: self.task.id,
            session_id: invocation.session_id.to_owned(),
            run_id: invocation.run_id.to_owned(),
            attempt_id: invocation.attempt_id.to_owned(),
            request: Uuid::nil(),
            source_sha256: self.task.source_sha256.clone(),
            prompt,
        };
        question.request = question.request_id();
        self.task
            .publish(PENDING_QUESTION, &question)
            .map_err(|_| ToolError::Failed("private question could not be published".into()))?;
        let _pending = Pending(&self.task);
        let cancelled =
            || ToolError::Denied("operator question cancelled; no answer delivered".into());
        loop {
            if self.cancelled(cancel) {
                return Err(cancelled());
            }
            match question.answer(&self.task) {
                Ok(Some(answer)) if !self.cancelled(cancel) => {
                    return Ok(ToolOutput {
                        text: json!({"choice": answer.choice}).to_string(),
                    });
                }
                Ok(Some(_)) => return Err(cancelled()),
                Ok(None) => {}
                Err(_) => {
                    return Err(ToolError::Denied(
                        "operator answer is unavailable or does not match".into(),
                    ))
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(cancelled()),
                _ = tokio::time::sleep(Duration::from_millis(120)) => {},
            }
        }
    }
}
