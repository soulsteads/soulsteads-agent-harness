//! Goal admission and accounting under the existing Engine's session writer.
//! No job scheduling or effect recovery is done here.

use super::{pre_check, stop_reason, stop_status, Ctx, Engine, RunOutcome, RunStatus, Stop};
use crate::error::HarnessError;
use crate::goal::{GoalDecision, GoalState};
use crate::instructions::sha256_hex;
use crate::journal::{
    goals::{self, Binding, Disposition, Progress, Resource},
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
        check_binding(engine, &progress, &verifier_sha256)?;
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

fn check_binding(
    engine: &Engine,
    goal: &Progress,
    verifier_sha256: &str,
) -> Result<(), HarnessError> {
    let limits = &engine.policy.limits;
    if goal.binding.verifier_sha256 != verifier_sha256
        || goal.binding.max_requests != limits.max_turns
        || goal.binding.max_tools != limits.max_tool_calls
    {
        return Err(invalid(
            "goal verifier or cumulative budgets changed; use a new session",
        ));
    }
    Ok(())
}

/// Verify a terminal local artifact under the current invocation's read
/// deadline. This path never opens the session writer or raises the deadline
/// or budget that governs any actual work.
pub(super) async fn verified_local_readback(
    engine: &Engine,
    request: &super::RunRequest,
    session_id: &str,
    cancel: &CancellationToken,
    read_deadline: Instant,
) -> Result<Option<RunOutcome>, HarnessError> {
    let Some(verifier @ crate::goal::GoalVerifier::LocalArtifact(_)) = &engine.goal else {
        return Ok(None);
    };
    let Ok(records) = engine.store.records(session_id) else {
        // Not eligible for the read-only path. Preserve ordinary recovery
        // behavior and its existing corruption diagnostics.
        return Ok(None);
    };
    let Some(goal) =
        goals::progress(&records)?.filter(|goal| goal.disposition == Disposition::Verified)
    else {
        return Ok(None);
    };
    let state = engine.store.inspect(session_id)?;
    let (instructions, grants) = engine.check_resume(&state, request)?;
    if instructions.is_some() || grants.is_some() {
        return Err(invalid(
            "verified local goal readback cannot change instructions or grants",
        ));
    }
    check_binding(engine, &goal, &sha256_hex(verifier.identity().as_bytes()))?;
    let done = |status, reason: String| {
        // Preserve the normal no-run status event without synthesizing a
        // SessionStarted or altering the historical verified disposition.
        engine.sink.emit(&crate::events::Envelope {
            seq: 1,
            ts_ms: crate::events::now_ms(),
            session_id: session_id.into(),
            run_id: None,
            check_id: None,
            event: crate::events::Event::GoalStatus {
                goal_id: goal.binding.goal_id.clone(),
                disposition: goal.disposition,
                reason: Some(reason.clone()),
            },
        });
        Ok(Some(not_admitted(session_id, status, reason)))
    };
    if state.unterminated_tail || resuming_has_unknown_effect(&state) {
        return done(
            RunStatus::Uncertain,
            "goal_unknown_effect: inspect and reconcile; no replay".into(),
        );
    }

    let mut observed = GoalState::default();
    let now = super::guarded(verifier.check(&mut observed), cancel, read_deadline).await;
    if let Some(stop) = pre_check(cancel, read_deadline) {
        return done(stop_status(stop), stop_reason(stop));
    }
    match now {
        Ok(GoalDecision::Finish) => done(RunStatus::Completed, "goal_verified".into()),
        Ok(GoalDecision::Continue { .. }) => done(
            RunStatus::Blocked,
            "completed goal no longer verifies; start a new goal".into(),
        ),
        Ok(GoalDecision::Pause { reason }) => done(RunStatus::Blocked, reason),
        Err(stop) => done(stop_status(stop), stop_reason(stop)),
    }
}

pub(super) fn transition(ctx: &mut Ctx<'_>, state: Disposition) -> Result<(), HarnessError> {
    if let Some(goal) = ctx.goal_progress.as_mut() {
        if goal.disposition == state {
            return Ok(());
        }
        let revision = goal
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("goal revision exhausted"))?;
        goal.transition(state, revision)?;
        ctx.journal.append(&Record::GoalDisposition {
            disposition: state,
            revision,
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

pub(super) struct PreflightControl<'a> {
    pub cancel: &'a CancellationToken,
    pub deadline: Instant,
    /// Before admission, a signal ends the foreground wait, not the goal.
    pub foreground_follow: bool,
}

pub(super) fn not_admitted(session_id: &str, status: RunStatus, reason: String) -> RunOutcome {
    RunOutcome {
        session_id: session_id.to_owned(),
        // No run was admitted; don't invent a run identity for the readback.
        run_id: String::new(),
        status,
        reason: Some(reason),
        final_text: None,
        turns: 0,
        tool_calls: 0,
        error: None,
    }
}

/// A resume must pass bounded Workboard readback before admitting any run.
/// A terminal goal answers from its own metadata and is never restarted.
pub(super) async fn preflight(
    engine: &Engine,
    ctx: &mut Ctx<'_>,
    state: &SessionState,
    verifier_state: &mut GoalState,
    task: &mut String,
    PreflightControl {
        cancel,
        deadline,
        foreground_follow,
    }: PreflightControl<'_>,
) -> Result<Option<RunOutcome>, HarnessError> {
    let (Some(current), Some(verifier)) = (ctx.goal_progress.as_ref(), engine.goal.as_ref()) else {
        return Ok(None);
    };
    let session_id = ctx.session_id.clone();
    let paused = |status, reason| not_admitted(&session_id, status, reason);
    let disposition = current.disposition;
    let cancel_goal = !foreground_follow && !disposition.terminal();
    if disposition == Disposition::Cancelled || cancel.is_cancelled() {
        if cancel_goal {
            transition(ctx, Disposition::Cancelled)?;
        }
        let reason = if foreground_follow {
            stop_reason(Stop::Cancelled)
        } else {
            "goal_cancelled".into()
        };
        return Ok(Some(paused(RunStatus::Cancelled, reason)));
    }
    if resuming_has_unknown_effect(state) {
        let result = paused(
            RunStatus::Uncertain,
            "goal_unknown_effect: inspect and reconcile; no replay".into(),
        );
        if !disposition.terminal() {
            transition(ctx, Disposition::Blocked)?;
        }
        return Ok(Some(result));
    }
    if let Some(stop) = pre_check(cancel, deadline) {
        return Ok(Some(paused(stop_status(stop), stop_reason(stop))));
    }

    match super::goal_reviewer::check(engine, ctx, cancel, deadline).await? {
        super::goal_reviewer::Gate::Proceed => {}
        super::goal_reviewer::Gate::Waiting(reason) => {
            let result = paused(RunStatus::Blocked, reason);
            transition(ctx, Disposition::Waiting)?;
            return Ok(Some(result));
        }
        super::goal_reviewer::Gate::Blocked(reason) => {
            let result = paused(RunStatus::Blocked, reason);
            transition(ctx, Disposition::Blocked)?;
            return Ok(Some(result));
        }
        super::goal_reviewer::Gate::Stopped(stop) => {
            let status = stop_status(stop);
            let result = paused(status, stop_reason(stop));
            if status == RunStatus::Cancelled {
                transition(ctx, Disposition::Cancelled)?;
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
    Ok(match decision {
        Ok(GoalDecision::Finish) => {
            if !disposition.terminal() {
                transition(ctx, Disposition::Verified)?;
            }
            Some(paused(RunStatus::Completed, "goal_verified".into()))
        }
        Ok(GoalDecision::Continue { .. }) if disposition == Disposition::Verified => Some(paused(
            RunStatus::Blocked,
            "completed goal no longer verifies; start a new goal".into(),
        )),
        Ok(GoalDecision::Continue { next_step }) => {
            // A foreground readback may confirm work without admitting it.
            // Its goal becomes runnable only with the durable turn admission.
            if !foreground_follow {
                transition(ctx, Disposition::Runnable)?;
            }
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
                )?;
            }
            Some(paused(RunStatus::Blocked, reason))
        }
        Err(stop) => {
            let next_status = stop_status(stop);
            if next_status == RunStatus::Cancelled && cancel_goal {
                transition(ctx, Disposition::Cancelled)?;
            }
            Some(paused(next_status, stop_reason(stop)))
        }
    })
}

fn invalid(why: &str) -> HarnessError {
    HarnessError::SessionInvalid(why.into())
}
