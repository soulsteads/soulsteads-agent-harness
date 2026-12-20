//! The owner run may record one independent review assignment. Resume only
//! observes that assignment: this module has no send capability.
use super::{guarded, pre_check, Ctx, Engine, Stop};
use crate::a2a;
use crate::config::{A2aPeerConfig, Config};
use crate::error::HarnessError;
use crate::journal::{
    goals::{ReviewerDispatch, ReviewerReceipt},
    Record,
};
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct Reviewer {
    alias: String,
    peers: BTreeMap<String, A2aPeerConfig>,
    output_limit: usize,
}

pub(super) enum Gate {
    Proceed,
    Waiting(String),
    Blocked(String),
    Stopped(Stop),
}

impl Reviewer {
    pub(crate) fn from_config(config: &Config) -> Option<Self> {
        let alias = config.goal.as_ref()?.independent_reviewer.as_ref()?;
        let peer = config.a2a_peers.get(alias)?.clone();
        Some(Self {
            alias: alias.clone(),
            peers: [(alias.clone(), peer)].into(),
            output_limit: config.limits.tool_output_max_bytes,
        })
    }
}

pub(super) fn send_denial(
    engine: &Engine,
    ctx: &Ctx<'_>,
    name: &str,
    args: &Value,
) -> Option<String> {
    let (Some(config), Some(progress)) = (&engine.goal_reviewer, &ctx.goal_progress) else {
        return None;
    };
    if name != a2a::SEND_TOOL {
        return None;
    }
    if progress.reviewer.is_some() {
        return Some("durable reviewer already selected; refusing a duplicate send".into());
    }
    if args["peer"] != config.alias || args["return_immediately"] != true {
        return Some("durable goal allows one reviewer send to the configured alias with return_immediately = true".into());
    }
    a2a::authorize_reconciliation(&engine.policy)
        .err()
        .map(|error| safe_reason(error))
}

pub(super) fn dispatch(
    engine: &Engine,
    ctx: &mut Ctx<'_>,
    name: &str,
    run_id: &str,
    attempt_id: &str,
) -> Result<(), HarnessError> {
    let (Some(config), Some(progress)) = (&engine.goal_reviewer, &mut ctx.goal_progress) else {
        return Ok(());
    };
    if name == a2a::SEND_TOOL {
        let dispatch = ReviewerDispatch {
            run_id: run_id.into(),
            attempt_id: attempt_id.into(),
            peer: config.alias.clone(),
        };
        progress.reserve_reviewer_dispatch(dispatch.clone())?;
        ctx.journal
            .append(&Record::GoalReviewerDispatchReserved { dispatch })?;
    }
    Ok(())
}

pub(super) fn awaiting_read(ctx: &Ctx<'_>) -> bool {
    ctx.goal_progress
        .as_ref()
        .and_then(|goal| goal.reviewer.as_ref())
        .is_some_and(|reviewer| reviewer.last_state.as_deref() != Some("TASK_STATE_COMPLETED"))
}

/// Called only by explicit resume, while Engine holds the exclusive session
/// lock. Verify the exact original receipt even when a terminal observation
/// already exists, so a changed route or revoked grant cannot advance the goal.
pub(super) async fn check(
    engine: &Engine,
    ctx: &mut Ctx<'_>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Gate, HarnessError> {
    if let Some(stop) = pre_check(cancel, deadline) {
        return Ok(Gate::Stopped(stop));
    }
    let Some(progress) = ctx.goal_progress.as_mut() else {
        return Ok(Gate::Proceed);
    };
    if progress.disposition.terminal() {
        return Ok(Gate::Proceed);
    }
    let Some(saved) = progress.reviewer.as_ref() else {
        return Ok(Gate::Proceed);
    };
    let Some(config) = &engine.goal_reviewer else {
        return Ok(Gate::Blocked(
            "goal_reviewer_changed: verifier or selected reviewer was removed".into(),
        ));
    };
    if let Err(error) = a2a::authorize_reconciliation(&engine.policy) {
        return Ok(Gate::Blocked(safe_reason(error)));
    }
    let original = a2a::select_reconciliation(
        &engine.store,
        &ctx.session_id,
        &saved.dispatch.attempt_id,
        &config.peers,
    );
    let receipt =
        match original {
            Ok(binding)
                if binding.run_id == saved.dispatch.run_id
                    && binding.peer == saved.dispatch.peer
                    && binding.peer == config.alias =>
            {
                ReviewerReceipt {
                    attempt_id: saved.dispatch.attempt_id.clone(),
                    task_id: binding.task_id,
                    receipt_offset: binding.receipt_offset,
                    receipt_sha256: binding.receipt_sha256,
                    context_sha256: binding.context_sha256,
                }
            }
            Ok(_) => return Ok(Gate::Blocked(
                "goal_reviewer_changed: journal receipt did not match the original owner dispatch"
                    .into(),
            )),
            Err(error) => return Ok(Gate::Blocked(safe_reason(error))),
        };
    if let Some(recorded) = &saved.receipt {
        if recorded != &receipt {
            return Ok(Gate::Blocked("goal_reviewer_changed: the recorded receipt did not match current journal evidence".into()));
        }
    } else {
        // A crash after ToolResult but before this binding never needs another
        // send. Only the correlated durable original may repair the marker.
        progress.reviewer_receipt(receipt.clone())?;
        ctx.journal.append(&Record::GoalReviewerReceipt {
            receipt: receipt.clone(),
        })?;
    }
    let saved = progress.reviewer.as_ref().expect("reviewer still bound");
    if saved.terminal() {
        return Ok(gate_for(
            saved.last_state.as_deref().expect("terminal state"),
        ));
    }
    let Some(ordinal) = progress.next_reviewer_read() else {
        return Ok(Gate::Blocked(
            "goal_reviewer_limit: durable tool-call budget leaves no reviewer read".into(),
        ));
    };
    if let Some(stop) = pre_check(cancel, deadline) {
        return Ok(Gate::Stopped(stop));
    }
    // Same cumulative tool budget, no refunds, even if the read times out.
    ctx.journal
        .append(&Record::GoalReviewerReadReserved { ordinal })?;
    progress.reserve_reviewer_read(ordinal)?;
    let peer = config
        .peers
        .get(&config.alias)
        .expect("operator configured reviewer");
    let response = guarded(
        a2a::reconcile_configured_task(
            peer,
            &receipt.task_id,
            &receipt.context_sha256,
            config.output_limit,
        ),
        cancel,
        deadline,
    )
    .await;
    if let Some(stop) = pre_check(cancel, deadline) {
        return Ok(Gate::Stopped(stop));
    }
    let response = match response {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Ok(Gate::Blocked(safe_reason(error))),
        Err(stop) => return Ok(Gate::Stopped(stop)),
    };
    // Persist state only. The peer's text is neither a prompt nor goal evidence.
    let projection: Value = serde_json::from_str(&response)
        .map_err(|_| HarnessError::A2aReadback("invalid reviewer snapshot projection"))?;
    let state = projection["state"]
        .as_str()
        .ok_or(HarnessError::A2aReadback(
            "reviewer state missing from snapshot",
        ))?;
    progress.reviewer_observed(&receipt.attempt_id, state)?;
    ctx.journal.append(&Record::GoalReviewerObserved {
        attempt_id: receipt.attempt_id,
        state: state.into(),
    })?;
    Ok(gate_for(state))
}

fn safe_reason(error: HarnessError) -> String {
    match error {
        HarnessError::A2aReadback(why) => format!("goal_reviewer: {why}"),
        _ => "goal_reviewer_evidence_invalid: reviewer evidence could not be verified".into(),
    }
}

fn gate_for(state: &str) -> Gate {
    match state {
        "TASK_STATE_COMPLETED" => Gate::Proceed,
        "TASK_STATE_SUBMITTED" | "TASK_STATE_WORKING" => {
            Gate::Waiting("goal_reviewer_pending: independent reviewer has not finished".into())
        }
        _ => Gate::Blocked(format!(
            "goal_reviewer_blocked: independent reviewer reported {state}"
        )),
    }
}
