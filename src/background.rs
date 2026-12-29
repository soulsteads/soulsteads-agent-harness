//! One explicitly started background run. No scheduler and no automatic
//! restart. The existing engine owns all grants, deadlines and execution.
mod question;
mod store;
pub use crate::operator_question::TOOL as QUESTION_TOOL;
pub use question::{validate_question_workspace, OperatorQuestion};
pub use store::{Store, Task};
pub(crate) use store::{WorkReceipt, WorkWait};

use crate::{
    events::{Envelope, Event, EventSink},
    interactive::{approval_details, terminal_safe},
    policy::{ApprovalDecision, ApprovalRequest, Approver},
    private, HarnessError, RunOutcome,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn invalid(reason: &str) -> HarnessError {
    HarnessError::SessionInvalid(format!("background task: {reason}"))
}

pub fn validate_label(label: Option<&str>) -> Result<(), HarnessError> {
    if label.is_some_and(|value| {
        value.is_empty()
            || value.trim() != value
            || value.chars().count() > 80
            || terminal_safe(value, false) != value
            || value.chars().any(char::is_control)
    }) {
        return Err(invalid(
            "use a single task label of 1 to 80 visible characters",
        ));
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub phase: String,
    pub updated_ms: u64,
    pub model_requests: u32,
    pub model_responses: u32,
    pub usage_reports: u32,
    pub reported_input_tokens: u64,
    pub reported_output_tokens: u64,
    pub tool_attempts: u32,
    pub tool_results: u32,
    #[serde(default)]
    pub tool_denials: u32,
    #[serde(default)]
    pub checkpoints: u32,
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    pub version: u32,
    pub id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: String,
    pub terminal: bool,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
    pub progress: Progress,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<Offer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub result_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal {
    id: Uuid,
    status: String,
    finished_ms: u64,
    progress: Progress,
    result: Option<String>,
    result_truncated: bool,
    error_code: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    task_id: Uuid,
    session_id: String,
    run_id: String,
    request: Uuid,
    attempt_id: String,
    tool: String,
    effect: String,
    details: String,
}

impl Offer {
    // Bind the decision code to the exact review, including the run and
    // attempt identity. A changed on-disk review must never authorize the
    // original, different action held by the worker.
    fn review_id(&self) -> Uuid {
        let mut h = Sha256::new();
        h.update(self.task_id.as_bytes());
        for field in [
            &self.session_id,
            &self.run_id,
            &self.attempt_id,
            &self.tool,
            &self.effect,
            &self.details,
        ] {
            h.update((field.len() as u64).to_be_bytes());
            h.update(field.as_bytes());
        }
        let bytes: [u8; 16] = h.finalize()[..16].try_into().unwrap();
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    fn response_file(&self) -> String {
        format!("decision-{}.json", self.request)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    task_id: Uuid,
    request: Uuid,
    attempt_id: String,
    allow: bool,
}

impl Decision {
    fn new(offer: &Offer, allow: bool) -> Self {
        Self {
            task_id: offer.task_id,
            request: offer.request,
            attempt_id: offer.attempt_id.clone(),
            allow,
        }
    }
}

pub struct Worker {
    task: Task,
    _owner: File,
    progress: Mutex<Progress>,
    cancel: CancellationToken,
}

impl Worker {
    pub fn begin(
        task: Task,
        cancel: CancellationToken,
        label: Option<String>,
    ) -> Result<Self, HarnessError> {
        let owner = task.begin(label)?;
        let progress = Progress {
            phase: "starting".into(),
            updated_ms: now(),
            ..Default::default()
        };
        task.publish("progress.json", &progress)?;
        Ok(Self {
            task,
            _owner: owner,
            progress: Mutex::new(progress),
            cancel,
        })
    }

    pub async fn observe_cancel(&self) {
        loop {
            if self.task.cancelled().unwrap_or(true) {
                self.cancel.cancel();
                return;
            }
            tokio::select! {
                _=self.cancel.cancelled()=>return,
                _=tokio::time::sleep(Duration::from_millis(150))=>{}
            }
        }
    }

    pub fn finish(&self, result: Result<RunOutcome, HarnessError>) -> Result<(), HarnessError> {
        let mut progress = self.progress.lock().unwrap().clone();
        progress.updated_ms = now();
        let mut end = Terminal {
            id: self.task.id,
            status: "failed".into(),
            finished_ms: now(),
            progress,
            result: None,
            result_truncated: false,
            error_code: None,
        };
        match result {
            Ok(out) => {
                end.status = out.status.as_str().into();
                end.progress.session_id = Some(out.session_id);
                end.progress.run_id = Some(out.run_id);
                if let Some(text) = out.final_text {
                    // The journal has the full answer. Bound this separate
                    // operator-facing copy even for unusually large replies.
                    let safe = terminal_safe(&text, true);
                    let n = safe.floor_char_boundary(safe.len().min(32 * 1024));
                    end.result_truncated = n != safe.len();
                    end.result = Some(safe[..n].to_owned());
                }
                end.error_code = out
                    .error
                    .as_ref()
                    .and_then(|e| e["code"].as_str())
                    .filter(|s| {
                        s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                    })
                    .map(str::to_owned);
            }
            Err(e) => {
                end.error_code = Some(e.code().into());
                if self.cancel.is_cancelled() {
                    end.status = "cancelled".into();
                }
            }
        }
        self.task.publish("finished.json", &end)
    }
}

impl EventSink for Worker {
    fn emit(&self, env: &Envelope) {
        let mut p = self.progress.lock().unwrap();
        // Child progress never replaces the operator's parent run identity.
        if let Some(current) = p.session_id.as_deref() {
            if current != env.session_id {
                return;
            }
        }
        let stage = match &env.event {
            Event::SessionStarted { .. } | Event::RunStarted { .. } => "running",
            Event::AutoCompaction { status, .. } | Event::InRunAutoCompaction { status, .. } => {
                if status == "completed" {
                    p.checkpoints = p.checkpoints.saturating_add(1);
                }
                "checkpoint"
            }
            Event::ModelRequest { .. } => {
                p.model_requests = p.model_requests.saturating_add(1);
                "model"
            }
            Event::ModelResponse {
                prompt_tokens,
                completion_tokens,
                ..
            } => {
                p.model_responses = p.model_responses.saturating_add(1);
                if let (Some(input), Some(output)) = (prompt_tokens, completion_tokens) {
                    p.usage_reports = p.usage_reports.saturating_add(1);
                    p.reported_input_tokens = p.reported_input_tokens.saturating_add(*input);
                    p.reported_output_tokens = p.reported_output_tokens.saturating_add(*output);
                }
                "response"
            }
            Event::ToolProposed { .. } => "tool_proposed",
            Event::ToolApproval { .. } => "decision",
            Event::ToolDenied { .. } => {
                p.tool_denials = p.tool_denials.saturating_add(1);
                "tool_denied"
            }
            Event::ToolAttempt { .. } => {
                p.tool_attempts = p.tool_attempts.saturating_add(1);
                "tool"
            }
            Event::ToolResult { .. } => {
                p.tool_results = p.tool_results.saturating_add(1);
                "tool_result"
            }
            Event::ToolInterrupted { .. } => "tool_interrupted",
            Event::BeforeStopCheck { .. } => "checking",
            Event::RunFinished { .. } => "settling",
            _ => return,
        };
        if !env.session_id.is_empty() {
            p.session_id = Some(env.session_id.clone());
        }
        if env.run_id.is_some() {
            p.run_id = env.run_id.clone();
        }
        p.updated_ms = now();
        p.phase = stage.into();
        if self.task.publish("progress.json", &*p).is_err() {
            // Do not perform unobservable work after losing operator state.
            self.cancel.cancel();
        }
    }
}

struct Pending<'a>(&'a Task);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        private::remove_quiet(&self.0.home, &self.0.dir.join("pending.json"));
    }
}

#[async_trait::async_trait]
impl Approver for Worker {
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision {
        let source = String::from("local_background");
        let deny = |reason: String| ApprovalDecision::Deny {
            source: source.clone(),
            reason,
        };
        let details = match approval_details(req) {
            Ok(text) => text,
            Err(reason) => return deny(reason),
        };
        let mut offer = Offer {
            task_id: self.task.id,
            request: Uuid::nil(),
            session_id: req.session_id.clone(),
            run_id: req.run_id.clone(),
            attempt_id: req.attempt_id.clone(),
            tool: terminal_safe(&req.tool, false),
            effect: req.effect.to_owned(),
            details,
        };
        offer.request = offer.review_id();
        if self.task.publish("pending.json", &offer).is_err() {
            return deny("private review could not be published".into());
        }
        let _pending = Pending(&self.task);
        loop {
            if self.task.cancelled().unwrap_or(true)
                || self.cancel.is_cancelled()
                || cancel.is_cancelled()
            {
                return ApprovalDecision::Cancelled { source };
            }
            match self.task.read::<Decision>(&offer.response_file()) {
                Ok(Some(d))
                    if d.task_id == offer.task_id
                        && d.request == offer.request
                        && d.attempt_id == offer.attempt_id =>
                {
                    if d.allow {
                        return ApprovalDecision::Allow { source };
                    }
                    return deny("operator denied the request".into());
                }
                Ok(None) => {}
                _ => return deny("approval response is unavailable or does not match".into()),
            }
            tokio::select! {
                _=cancel.cancelled()=>return ApprovalDecision::Cancelled{source},
                _=tokio::time::sleep(Duration::from_millis(120))=>{}
            }
        }
    }
}
