//! Goal admission and accounting under the existing Engine's session writer.
//! No job scheduling or effect recovery is done here.

use super::{pre_check, stop_reason, stop_status, Ctx, Engine, RunOutcome, RunStatus};
use crate::error::HarnessError;
use crate::goal::{GoalDecision, GoalState};
use crate::instructions::sha256_hex;
use crate::journal::{
    goals::{self, Binding, Disposition, Progress, Reason, Resource},
    Journal, Record, SessionState,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) fn bind(
    engine: &Engine,
    journal: &mut Journal,
    records: &[Record],
    resumed: bool,
) -> Result<Option<Progress>, HarnessError> {
    let existing = goals::progress(records)?;
    let Some(goal) = &engine.goal else {
        if existing.is_some() {
            return Err(invalid(
                "goal verifier cannot be removed from a bound session",
            ));
        }
        return Ok(None);
    };
    let limits = &engine.policy.limits;
    if limits.max_turns == 0 || engine.delegation.is_some() || engine.jobs.is_some() {
        return Err(invalid("durable goals require a positive max_turns and do not admit delegation or background command jobs"));
    }
    let verifier_sha256 = sha256_hex(goal.identity().as_bytes());
    if let Some(progress) = existing {
        if progress.binding.verifier_sha256 != verifier_sha256
            || progress.binding.max_requests != limits.max_turns
            || progress.binding.max_tools != limits.max_tool_calls
        {
            return Err(invalid(
                "goal verifier or cumulative budgets changed; use a new session",
            ));
        }
        return Ok(Some(progress));
    }
    if resumed {
        return Err(invalid(
            "can't convert a legacy session to a durable goal; start a new one",
        ));
    }
    let binding = Binding {
        version: 1,
        goal_id: uuid::Uuid::new_v4().to_string(),
        verifier_sha256,
        deadline_ms: (crate::events::now_ms() as u64)
            .saturating_add(limits.deadline_secs.saturating_mul(1000)),
        max_requests: limits.max_turns,
        max_tools: limits.max_tool_calls,
    };
    journal.append(&Record::GoalBound {
        binding: binding.clone(),
    })?;
    Ok(Some(Progress::new(binding)))
}

pub(super) fn transition(
    ctx: &mut Ctx<'_>,
    state: Disposition,
    reason: Option<Reason>,
) -> Result<(), HarnessError> {
    if let Some(goal) = ctx.goal_progress.as_mut() {
        if goal.disposition == state && goal.reason == reason {
            return Ok(());
        }
        let revision = goal
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("goal revision exhausted"))?;
        goal.transition(state, revision, reason)?;
        ctx.journal.append(&Record::GoalDisposition {
            disposition: state,
            revision,
            reason,
        })?;
    }
    Ok(())
}

/// Owns the reservation before the existing dispatcher is invoked. No refund
/// for failed/cancelled requests or worker death.
pub(super) fn reserve(ctx: &mut Ctx<'_>, resource: Resource) -> Result<bool, HarnessError> {
    let Some(goal) = ctx.goal_progress.as_mut() else {
        return Ok(true);
    };
    let Some(ordinal) = goal.next_reservation(resource) else {
        return Ok(false);
    };
    ctx.journal
        .append(&Record::GoalReserved { resource, ordinal })?;
    goal.reserve(resource, ordinal)?;
    Ok(true)
}

pub(super) fn resuming_has_unknown_effect(state: &SessionState) -> bool {
    state.effects_unknown()
        || state.torn_tail.is_some()
        || state.repaired_tail
        || state.pending_check.is_some()
}

/// An explicit resume is a bounded readback, not an inference wakeup. A
/// terminal goal answers from its own metadata and is never restarted.
pub(super) async fn preflight(
    engine: &Engine,
    ctx: &mut Ctx<'_>,
    state: &SessionState,
    verifier_state: &mut GoalState,
    task: &mut String,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Option<RunOutcome>, HarnessError> {
    let (Some(current), Some(verifier)) = (ctx.goal_progress.as_ref(), engine.goal.as_ref()) else {
        return Ok(None);
    };
    let session_id = ctx.session_id.clone();
    let paused = |status, reason: String| RunOutcome {
        session_id: session_id.clone(),
        // No new run was admitted and no run lifecycle event was published.
        run_id: String::new(),
        status,
        reason: Some(reason),
        final_text: None,
        turns: 0,
        tool_calls: 0,
        error: None,
    };
    let disposition = current.disposition;
    if disposition == Disposition::Cancelled || cancel.is_cancelled() {
        let result = paused(RunStatus::Cancelled, "goal_cancelled".into());
        if disposition != Disposition::Verified {
            transition(ctx, Disposition::Cancelled, Some(Reason::Cancelled))?;
        }
        return Ok(Some(result));
    }
    if resuming_has_unknown_effect(state) {
        let result = paused(
            RunStatus::Uncertain,
            "goal_unknown_effect: inspect and reconcile; no replay".into(),
        );
        if !disposition.terminal() {
            transition(ctx, Disposition::Blocked, Some(Reason::UnknownEffect))?;
        }
        return Ok(Some(result));
    }
    if let Some(stop) = pre_check(cancel, deadline) {
        return Ok(Some(paused(stop_status(stop), stop_reason(stop))));
    }

    match super::goal_reviewer::check(engine, ctx, cancel, deadline).await? {
        super::goal_reviewer::Gate::Proceed => {}
        super::goal_reviewer::Gate::Waiting(reason) => {
            let code = Reason::classify(&reason);
            let result = paused(RunStatus::Blocked, reason);
            transition(ctx, Disposition::Waiting, Some(code))?;
            return Ok(Some(result));
        }
        super::goal_reviewer::Gate::Blocked(reason) => {
            let code = Reason::classify(&reason);
            let result = paused(RunStatus::Blocked, reason);
            transition(ctx, Disposition::Blocked, Some(code))?;
            return Ok(Some(result));
        }
        super::goal_reviewer::Gate::Stopped(stop) => {
            let status = stop_status(stop);
            let result = paused(status, stop_reason(stop));
            if status == RunStatus::Cancelled {
                transition(ctx, Disposition::Cancelled, Some(Reason::Cancelled))?;
            }
            return Ok(Some(result));
        }
    }

    let mut decision = super::guarded(verifier.check(verifier_state), cancel, deadline).await;
    if let Some(stop) = pre_check(cancel, deadline) {
        decision = Err(stop);
    }
    if decision.is_ok() {
        ctx.journal.append(&Record::GoalEvidence {
            observation: verifier_state.clone(),
        })?;
    }
    // Use the exact session identity in the returned status, even when no new
    // run is admitted. Do not invent a run ID for the read-only check.
    let status = |status, reason: String| RunOutcome {
        session_id: session_id.clone(),
        run_id: String::new(),
        status,
        reason: Some(reason),
        final_text: None,
        turns: 0,
        tool_calls: 0,
        error: None,
    };
    Ok(match decision {
        Ok(GoalDecision::Finish) => {
            if !disposition.terminal() {
                transition(ctx, Disposition::Verified, Some(Reason::Verified))?;
            }
            Some(status(RunStatus::Completed, "goal_verified".into()))
        }
        Ok(GoalDecision::Continue { .. }) if disposition == Disposition::Verified => Some(status(
            RunStatus::Blocked,
            "completed goal no longer verifies; start a new goal".into(),
        )),
        Ok(GoalDecision::Continue { next_step }) => {
            // Check once here; the run has its own durable reservation before
            // the first model call. A repeated wake while still waiting never
            // reaches request admission.
            transition(ctx, Disposition::Runnable, None)?;
            task.push_str(
                "

[Harness verified goal: not complete]
",
            );
            task.push_str(&next_step);
            None
        }
        Ok(GoalDecision::Pause { reason }) => {
            if !disposition.terminal() {
                transition(
                    ctx,
                    if reason.starts_with("goal_awaiting_review")
                        || reason.starts_with("goal_no_actionable_work")
                    {
                        Disposition::Waiting
                    } else {
                        Disposition::Blocked
                    },
                    Some(Reason::classify(&reason)),
                )?;
            }
            Some(status(RunStatus::Blocked, reason))
        }
        Err(stop) => {
            let next_status = stop_status(stop);
            if next_status == RunStatus::Cancelled && !disposition.terminal() {
                transition(ctx, Disposition::Cancelled, Some(Reason::Cancelled))?;
            }
            Some(status(next_status, stop_reason(stop)))
        }
    })
}

fn invalid(why: &str) -> HarnessError {
    HarnessError::SessionInvalid(why.into())
}
