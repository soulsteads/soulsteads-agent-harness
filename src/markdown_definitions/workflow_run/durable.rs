//! Explicit start and resume for workflow-owned journals. Never reconcile a
//! reserved step from another invocation, even if its child appears complete.
use super::{evaluate_gates, report_for, Gate, GateResult, StepResult, WorkflowRun};
use crate::markdown_definitions::{valid_id, WorkflowInspection};
use crate::{
    config::Config,
    engine::{workflow_deadline::boot_elapsed_ms, Engine, RunOutcome},
    instructions::sha256_hex,
    journal::{
        is_harness_id,
        workflows::{
            self, StepDecision, StepReservation, WorkflowBinding, WorkflowFailure, WorkflowState,
            WorkflowStep, WorkflowVerification, WorkflowWriter,
        },
        Record, SessionIdentity, SessionStore,
    },
    HarnessError, RunStatus,
};
use serde_json::json;
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub struct DurableWorkflow<'a> {
    /// A caller-chosen canonical UUIDv4, recorded before the first dispatch.
    pub run_id: &'a str,
    pub resume: bool,
    /// A clean return after this many verified steps in this invocation.
    pub stop_after: Option<usize>,
}

impl DurableWorkflow<'_> {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        if !is_harness_id(self.run_id) {
            return Err("invalid_workflow_run_id");
        }
        if self
            .stop_after
            .is_some_and(|n| !(1..=super::MAX_STEPS).contains(&n))
        {
            return Err("invalid_stop_after");
        }
        Ok(())
    }
}

pub fn workflow_status(home: &Path, agent: &str, id: &str) -> Result<WorkflowRun, HarnessError> {
    if !valid_id(agent) {
        return Err(HarnessError::SessionInvalid(
            "invalid workflow agent id".into(),
        ));
    }
    let store = SessionStore::new(home, agent);
    let state = workflows::inspect(&store, id)?;
    let active = state.pending.is_some() && store.writer_live(id)?;
    Ok(project(agent, id, &state, active))
}

fn project(agent: &str, id: &str, state: &WorkflowState, active: bool) -> WorkflowRun {
    let mut report = report_for(state.binding.verification);
    report.run_id = Some(id.into());
    report.route_sha256 = Some(state.binding.route_sha256.clone());
    report.next_actor = Some(None);
    report.next_step = Some(None);
    report.pending = state.pending.clone();
    report.steps = state
        .decisions
        .iter()
        .map(|decision| {
            let step = &state.binding.steps[decision.reservation.index];
            StepResult {
                relative_path: step.relative_path.clone(),
                session_id: decision.reservation.session_id.clone(),
                run_id: decision.reservation.run_id.clone(),
                run_status: decision.run_status,
                gates: step
                    .gates
                    .iter()
                    .zip(&decision.gates)
                    .map(|(name, passed)| GateResult {
                        name: name.clone(),
                        status: if *passed { "passed" } else { "failed" },
                    })
                    .collect(),
            }
        })
        .collect();
    if state.pending.is_some() {
        report.status = if active { "running" } else { "reconciling" };
        report.reason = if active {
            None
        } else {
            Some("step_outcome_unknown")
        };
        report.next_actor = Some(Some(if active {
            agent.into()
        } else {
            "operator".into()
        }));
    } else if let Some(failure) = state.decisions.last().and_then(|d| d.failure) {
        let (status, reason) = failure_report(failure);
        report.status = status;
        report.reason = Some(reason);
    } else if state.decisions.len() == state.binding.steps.len() {
        report.status = "completed";
    } else if let Err(reason) = remaining(&state.binding) {
        report.status = if reason == "deadline_exceeded" {
            "timed_out"
        } else {
            "blocked"
        };
        report.reason = Some(reason);
        if report.status == "blocked" {
            report.next_actor = Some(Some("operator".into()));
        }
    } else {
        report.status = "ready";
        report.next_step = Some(Some(state.decisions.len()));
        report.next_actor = Some(Some(agent.into()));
    }
    report
}

pub(super) struct Execution<'a> {
    pub options: DurableWorkflow<'a>,
    pub config: &'a Config,
    pub engine: &'a Engine,
    pub mode: WorkflowVerification,
    pub bindings: BTreeMap<&'a str, Gate<'a>>,
    pub route: WorkflowInspection,
    pub cancel: CancellationToken,
    pub start_clock: Option<(String, u64)>,
}

impl Execution<'_> {
    pub(super) async fn run(self, report: &mut WorkflowRun) -> Result<(), &'static str> {
        let store = &self.engine.store;
        let agent = store.agent_id();
        let id = self.options.run_id;
        let identity = self.engine.workflow_identity();
        let policy_sha256 = policy_digest(self.config, &identity, agent);
        let bindings_sha256 = binding_digest(id, &self.bindings)?;
        let budget_ms = self
            .config
            .limits
            .deadline_secs
            .checked_mul(1000)
            .ok_or("invalid_deadline")?;
        let steps: Vec<_> = self
            .route
            .steps
            .iter()
            .map(|s| WorkflowStep {
                relative_path: s.relative_path.clone(),
                sha256: s.sha256.clone(),
                gates: s.requires.clone(),
            })
            .collect();
        let mut writer = if self.options.resume {
            let writer = WorkflowWriter::open(store, id).map_err(journal_error)?;
            let binding = &writer.state().binding;
            if binding.route_sha256 != self.route.route_sha256
                || binding.steps != steps
                || binding.policy_sha256 != policy_sha256
                || binding.bindings_sha256 != bindings_sha256
                || binding.verification != self.mode
                || binding.expires_ms.checked_sub(binding.started_ms) != Some(budget_ms)
            {
                return Err("workflow_authority_changed");
            }
            writer
        } else {
            let (boot_id, started_ms) = self.start_clock.ok_or("workflow_clock_unavailable")?;
            let expires_ms = started_ms
                .checked_add(budget_ms)
                .ok_or("invalid_deadline")?;
            let binding = WorkflowBinding {
                version: 1,
                route_sha256: self.route.route_sha256,
                policy_sha256,
                bindings_sha256,
                boot_id,
                started_ms,
                expires_ms,
                verification: self.mode,
                steps,
            };
            remaining(&binding)?;
            if self.cancel.is_cancelled() {
                return Err("cancelled");
            }
            WorkflowWriter::create(store, id, &identity, binding).map_err(journal_error)?
        };
        *report = project(agent, id, writer.state(), false);
        if report.status != "ready" {
            return report.reason.map_or(Ok(()), Err);
        }
        let limit = self.options.stop_after.unwrap_or(super::MAX_STEPS);
        let start = writer.state().decisions.len();
        for (index, step) in self
            .route
            .steps
            .into_iter()
            .enumerate()
            .skip(start)
            .take(limit)
        {
            if self.cancel.is_cancelled() {
                report.status = "cancelled";
                return Err("cancelled");
            }
            let deadline = match deadline(&writer.state().binding) {
                Ok(deadline) => deadline,
                Err(reason) => {
                    *report = project(agent, id, writer.state(), false);
                    return Err(reason);
                }
            };
            let reservation = StepReservation {
                index,
                step_sha256: step.sha256,
                session_id: uuid::Uuid::new_v4().to_string(),
                run_id: uuid::Uuid::new_v4().to_string(),
            };
            if let Err(error) = writer.reserve(reservation.clone()) {
                // A failed sync does not prove absence or a clean checkpoint.
                report.status = "refused";
                report.next_step = Some(None);
                report.next_actor = Some(Some("operator".into()));
                return Err(journal_error(error));
            }
            // Update the local projection before any failure return; a reservation is
            // unresolved unless this owner records a separately verified decision.
            *report = project(agent, id, writer.state(), false);
            if self.cancel.is_cancelled() || remaining(&writer.state().binding).is_err() {
                return Err("step_outcome_unknown");
            }
            let outcome = self
                .engine
                .run_workflow_turn(
                    step.body.clone(),
                    self.cancel.clone(),
                    deadline,
                    Some((reservation.clone(), writer.state().binding.expires_ms)),
                )
                .await
                .map_err(|_| "step_outcome_unknown")?;
            let receipts = store.clone().with_single_link(true);
            let _receipt_lock = receipts
                .lock_existing_for_read(&reservation.session_id)
                .map_err(|_| "step_outcome_unknown")?;
            if !verify_child(&receipts, &reservation, &step.body, &outcome) {
                return Err("step_outcome_unknown");
            }
            let mut decision = evaluate(reservation, outcome, step.requires, &self.bindings);
            if self.cancel.is_cancelled() {
                decision.failure = Some(WorkflowFailure::Cancelled);
                decision.gates.clear();
            } else if Instant::now() >= deadline || remaining(&writer.state().binding).is_err() {
                decision.failure = Some(WorkflowFailure::DeadlineExceeded);
                decision.gates.clear();
            }
            let binding = writer.state().binding.clone();
            let admitted = writer
                .publish_decision(decision, || {
                    !self.cancel.is_cancelled()
                        && Instant::now() < deadline
                        && remaining(&binding).is_ok()
                })
                .map_err(|_| "step_outcome_unknown")?;
            if !admitted {
                return Err("step_outcome_unknown");
            }
            *report = project(agent, id, writer.state(), false);
            if report.status != "ready" {
                break;
            }
        }
        report.reason.map_or(Ok(()), Err)
    }
}

fn journal_error(error: HarnessError) -> &'static str {
    match error {
        HarnessError::SessionLocked(_) => "workflow_run_locked",
        HarnessError::SessionNotFound(_) => "workflow_run_not_found",
        _ => "workflow_journal_refused",
    }
}

fn evaluate(
    reservation: StepReservation,
    outcome: RunOutcome,
    names: Vec<String>,
    bindings: &BTreeMap<&str, Gate<'_>>,
) -> StepDecision {
    use WorkflowFailure::*;
    let mut gates = vec![];
    let failure = match outcome.status {
        RunStatus::Cancelled => Some(Cancelled),
        RunStatus::TimedOut => Some(DeadlineExceeded),
        RunStatus::Completed
            if outcome.reason.is_none() && outcome.turns == 1 && outcome.tool_calls == 0 =>
        {
            match outcome
                .final_text
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                Some(reply) => {
                    let (results, reason) = evaluate_gates(names, bindings, reply);
                    gates = results
                        .into_iter()
                        .map(|result| result.status == "passed")
                        .collect();
                    reason.map(|reason| match reason {
                        "reply_mismatch" => ReplyMismatch,
                        "artifact_sha256_mismatch" => ArtifactSha256Mismatch,
                        "artifact_unavailable" => ArtifactUnavailable,
                        _ => unreachable!("undefined gate failure"),
                    })
                }
                None => Some(IncompleteTurn),
            }
        }
        _ => Some(IncompleteTurn),
    };
    StepDecision {
        reservation,
        run_status: outcome.status,
        gates,
        failure,
    }
}

fn failure_report(failure: WorkflowFailure) -> (&'static str, &'static str) {
    use WorkflowFailure::*;
    match failure {
        IncompleteTurn => ("failed", "incomplete_turn"),
        ReplyMismatch => ("failed", "reply_mismatch"),
        ArtifactUnavailable => ("failed", "artifact_unavailable"),
        ArtifactSha256Mismatch => ("failed", "artifact_sha256_mismatch"),
        Cancelled => ("cancelled", "cancelled"),
        DeadlineExceeded => ("timed_out", "deadline_exceeded"),
    }
}

fn verify_child(
    store: &SessionStore,
    reservation: &StepReservation,
    task: &str,
    outcome: &RunOutcome,
) -> bool {
    if outcome.session_id != reservation.session_id || outcome.run_id != reservation.run_id {
        return false;
    }
    let Ok(records) = store.closed_snapshot(&reservation.session_id, 16 * 1024 * 1024) else {
        return false;
    };
    let id = &reservation.run_id;
    let mut admission = 0;
    let mut begun = 0;
    let mut prompt = 0;
    let mut finished = 0;
    let mut replies = 0;
    for record in &records {
        match record {
            Record::RunAdmitted { run_id } if run_id == id => admission += 1,
            Record::RunStarted { run_id, .. } if run_id == id => begun += 1,
            Record::UserMessage {
                run_id,
                content,
                images,
                a2a: None,
            } if run_id == id && content == task && images.is_empty() => prompt += 1,
            Record::RunFinished {
                run_id,
                status,
                reason,
                ..
            } if run_id == id && status == outcome.status.as_str() && reason == &outcome.reason => {
                finished += 1
            }
            Record::AssistantMessage {
                run_id,
                content,
                tool_calls,
                attempt_ids,
                check_id: None,
            } if run_id == id && tool_calls.is_empty() && attempt_ids.is_empty() => {
                if outcome.status == RunStatus::Completed && content != &outcome.final_text {
                    return false;
                }
                replies += 1;
            }
            Record::SessionStarted { .. } => {}
            Record::ModelUsage { run_id, .. } | Record::RunControlEnabled { run_id }
                if run_id == id => {}
            _ => return false,
        }
    }
    admission == 1
        && begun == 1
        && prompt == 1
        && finished == 1
        && (outcome.status != RunStatus::Completed || replies == 1)
        && matches!(records.last(), Some(Record::RunFinished { .. }))
}

fn policy_digest(cfg: &Config, identity: &SessionIdentity, agent: &str) -> String {
    // Pin inputs to this tool-less turn, not raw config bytes or credentials.
    let p = &cfg.provider;
    let limits = &cfg.limits;
    let reasoning = p.reasoning.as_ref().map(|r| {
        json!({
            "model": r.model, "mode": match r.mode {
                crate::reasoning::ReasoningMode::Fixed => "fixed",
                crate::reasoning::ReasoningMode::Adaptive => "adaptive",
            }, "levels": r.supported_levels, "baseline": r.baseline,
            "elevated": r.elevated, "max_escalations": r.max_escalations,
        })
    });
    let model_context = limits
        .model_context
        .as_ref()
        .map(|c| json!([c.model, c.window_tokens, c.reserve_output_tokens]));
    sha256_hex(json!({"contract": "workflow-worker-v1",
        "agent": agent, "provider": identity.provider, "endpoint": identity.endpoint_sha256,
        "model": identity.model, "instruction_pin": identity.system_sha256, "sources": identity.instructions,
        "credential_selector": p.api_key_env, "temperature_bits": p.temperature.map(f64::to_bits),
        "max_tokens": p.max_tokens, "reasoning": reasoning, "connect_timeout": p.connect_timeout_secs,
        "deadline": limits.deadline_secs, "max_response_bytes": limits.max_model_response_bytes,
        "max_context_bytes": limits.max_context_bytes, "max_session_tokens": limits.max_session_tokens,
        "max_turns": limits.max_turns, "local_run_control": limits.local_run_control,
        "auto_compact_bytes": limits.auto_compact_bytes, "model_context": model_context,
    }).to_string().as_bytes())
}

fn binding_digest(id: &str, bindings: &BTreeMap<&str, Gate<'_>>) -> Result<String, &'static str> {
    // Bind meaning rather than argument ordering. The digest is not a secret
    // store (the public owner ID salts it); operators must not use secret literals.
    let mut encoded = vec![];
    for (name, gate) in bindings {
        encoded.push(match gate {
            Gate::Reply(literal) => json!([name, "reply", literal]),
            Gate::Artifact {
                root,
                relative,
                sha256,
            } => {
                let root = std::path::absolute(root).map_err(|_| "invalid_artifact_root")?;
                json!([
                    name,
                    "artifact",
                    root.as_os_str().as_encoded_bytes(),
                    relative.as_os_str().as_encoded_bytes(),
                    sha256
                ])
            }
        });
    }
    Ok(sha256_hex(
        json!(["workflow-gates-v1", id, encoded])
            .to_string()
            .as_bytes(),
    ))
}

pub(super) fn start_clock() -> Result<(String, u64), &'static str> {
    let id = crate::tools::jobs::boot_id().ok_or("workflow_clock_unavailable")?;
    Ok((id, boot_elapsed_ms().ok_or("workflow_clock_unavailable")?))
}

fn remaining(binding: &WorkflowBinding) -> Result<Duration, &'static str> {
    let (boot, elapsed) = start_clock()?;
    if boot != binding.boot_id || elapsed < binding.started_ms {
        return Err("workflow_clock_changed");
    }
    if elapsed >= binding.expires_ms {
        return Err("deadline_exceeded");
    }
    Ok(Duration::from_millis(binding.expires_ms - elapsed))
}

fn deadline(binding: &WorkflowBinding) -> Result<Instant, &'static str> {
    Instant::now()
        .checked_add(remaining(binding)?)
        .ok_or("invalid_deadline")
}
