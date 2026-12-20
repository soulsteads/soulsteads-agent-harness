//! Goal admission and accounting under the existing Engine's session writer.
//! No job scheduling or effect recovery is done here.

use super::{
    pre_check, stop_reason, stop_status, Ctx, Engine, GoalRecoveryPoint, RunOutcome, RunStatus,
};
use crate::error::HarnessError;
use crate::events::Event;
use crate::goal::{GoalDecision, GoalState, REVIEW_READ_INTERVAL};
use crate::instructions::sha256_hex;
use crate::journal::{
    goals::{self, Binding, Disposition, Progress, Reason, Resource},
    Journal, Record, SessionState,
};
use crate::policy::ApprovalMode;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) fn bind(
    engine: &Engine,
    journal: &mut Journal,
    records: &[Record],
    resumed: bool,
    deadline: Instant,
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
    if goal.delegates_group() {
        if existing.is_some() || resumed {
            return Err(invalid(crate::goal::team::NO_RETRY));
        }
        let group = engine
            .delegation
            .as_ref()
            .ok_or_else(|| invalid("goal team requires the configured native group"))?;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(std::time::Duration::from_secs(group.deadline_secs));
        let binding = Binding {
            version: 2,
            goal_id: uuid::Uuid::new_v4().to_string(),
            verifier_sha256: sha256_hex(goal.identity().as_bytes()),
            deadline_ms: (crate::events::now_ms() as u64)
                .saturating_add(remaining.as_millis() as u64),
            max_requests: group.max_requests,
            max_tools: group.max_tool_calls,
        };
        journal.append(&Record::GoalTeamBound {
            binding: binding.clone(),
            delegation_sha256: group.identity(),
        })?;
        return Ok(Some(Progress::new(binding)));
    }
    if limits.max_turns == 0 || engine.delegation.is_some() || engine.jobs.is_some() {
        return Err(invalid(
            "durable goals require a positive max_turns and do not admit delegation or background command jobs",
        ));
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

    let read_deadline = read_deadline.min(Instant::now() + super::Duration::from_secs(5));
    let mut observed = GoalState::default();
    let now = super::guarded(
        verifier.check(&mut observed, Ok(None), cancel, false),
        cancel,
        read_deadline,
    )
    .await;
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
    if goal.binding.version == 2 {
        // The existing shared ledger charges both parent and child resources.
        return Ok(goal.disposition == Disposition::Runnable && ctx.budget.is_some());
    }
    let Some(ordinal) = goal.next_reservation(resource) else {
        return Ok(false);
    };
    ctx.journal
        .append(&Record::GoalReserved { resource, ordinal })?;
    goal.reserve(resource, ordinal)?;
    Ok(true)
}

const UNKNOWN_EFFECT: &str = "goal_unknown_effect: inspect and reconcile; no replay";
pub(super) const INTERRUPTED_RUN_WITHOUT_UNKNOWN_EFFECT: &str =
    "run interrupted before completion; no tool attempt with unknown effect recorded";
const INITIAL_DISPATCH_UNCONFIRMED: &str = "goal_initial_dispatch_unconfirmed: the initial model request remains charged and its delivery is unconfirmed. Operator reconciliation is required before further work.";

fn initial_dispatch_unconfirmed(records: &[Record]) -> bool {
    let Some((start, initial_run)) =
        records
            .iter()
            .enumerate()
            .find_map(|(index, record)| match record {
                Record::RunAdmitted { run_id } => Some((index, run_id)),
                _ => None,
            })
    else {
        return false;
    };
    let after_start = &records[start + 1..];
    let Some(reservation) = after_start
        .iter()
        .take_while(|record| {
            !matches!(
                record,
                Record::RunFinished { .. } | Record::RunAdmitted { .. }
            )
        })
        .position(|record| {
            matches!(
                record,
                Record::GoalReserved {
                    resource: Resource::ModelRequest,
                    ordinal: 1
                }
            )
        })
    else {
        return false;
    };
    !after_start[reservation + 1..]
        .iter()
        .any(|record| match record {
            Record::ModelUsage {
                run_id,
                check_id: None,
                ..
            }
            | Record::AssistantMessage {
                run_id,
                check_id: None,
                ..
            } => run_id == initial_run,
            // Restart closes the interrupted run but adds no provider evidence.
            Record::RunFinished { run_id, reason, .. } => {
                run_id == initial_run
                    && reason.as_deref() != Some(INTERRUPTED_RUN_WITHOUT_UNKNOWN_EFFECT)
            }
            _ => false,
        })
}

fn waits_for_work(reason: &str) -> bool {
    reason.starts_with("goal_awaiting_review")
        || reason.starts_with("goal_no_actionable_work")
        || reason.starts_with("goal_reviewer_pending")
}

pub(super) fn block_unknown_effect(engine: &Engine, ctx: &mut Ctx<'_>) -> Result<(), HarnessError> {
    if engine
        .goal
        .as_ref()
        .is_some_and(|goal| goal.waits_for_review())
        && ctx
            .goal_progress
            .as_ref()
            .is_some_and(|progress| !progress.disposition.terminal())
    {
        ctx.journal.append(&Record::GoalDecision {
            run_id: String::new(),
            decision: "readback".into(),
            feedback: Some(UNKNOWN_EFFECT.into()),
        })?;
        transition(ctx, Disposition::Blocked, Some(Reason::UnknownEffect))?;
    }
    Ok(())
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
    pub wait_for_review: bool,
    pub supervised_recovery: bool,
    /// Before admission, a signal ends the foreground wait, not the goal.
    pub foreground_follow: bool,
    /// For a worker, hold the dispatch snapshot until its final arming check.
    pub worker_dispatch: Option<&'a mut Option<GoalState>>,
}

pub(super) const ACP_DISCONNECTED: &str = "acp_transport_disconnected";
pub(crate) const ACP_RETRY_REQUIRED: &str =
    "ACP connection ended during this Workboard goal. Inspect its journal and use /retry to recover an exact recorded submission.";

pub(super) fn note_transport_interruption(ctx: &mut Ctx<'_>) -> Result<(), HarnessError> {
    if let Some(goal) = &ctx.goal_progress {
        if !goal.disposition.terminal() {
            let disposition = match goal.disposition {
                Disposition::Waiting => Disposition::Waiting,
                _ => Disposition::Blocked,
            };
            ctx.journal.append(&Record::GoalDecision {
                run_id: ctx.run_id.clone().unwrap_or_default(),
                decision: "readback".into(),
                feedback: Some(ACP_DISCONNECTED.into()),
            })?;
            transition(ctx, disposition, Some(Reason::ExecutionStopped))?;
        }
    }
    Ok(())
}

pub(super) fn require_retry_after_disconnect(records: &[Record]) -> Result<(), HarnessError> {
    let interrupted = records.iter().rev().take_while(|record| {
        !matches!(record, Record::GoalDisposition { disposition, .. } if disposition.terminal())
    }).any(|record| {
        matches!(record,
            Record::RunFinished { reason: Some(reason), .. }
            | Record::GoalDecision { feedback: Some(reason), .. } if reason == ACP_DISCONNECTED
        )
    });
    if interrupted {
        return Err(invalid(ACP_RETRY_REQUIRED));
    }
    Ok(())
}

/// Check slash-command eligibility before resume can write to the journal.
/// The caller holds the session writer lock through normal goal admission.
pub(super) fn check_retry(
    engine: &Engine,
    state: &SessionState,
    records: &[Record],
) -> Result<(), HarnessError> {
    crate::goal::team::refuse_resume(records)?;
    let Some(progress) = goals::progress(records)? else {
        return Err(invalid(
            "/retry found no durable goal in this session. Inspect the interrupted turn and its effects before giving a new instruction.",
        ));
    };
    match progress.disposition {
        Disposition::Cancelled => {
            return Err(invalid(
                "/retry cannot resume a cancelled goal. Inspect Workboard before starting a new goal.",
            ));
        }
        Disposition::Verified => {
            return Err(invalid(
                "/retry found an already verified goal. Use goal-status or verify-artifacts to inspect it.",
            ));
        }
        _ => {}
    }
    if state.unterminated_tail || resuming_has_unknown_effect(state) {
        return Err(invalid(
            "/retry found an incomplete journal or an unresolved effect. Inspect the session and reconcile the owning service before continuing.",
        ));
    }
    let mut observation = records
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::GoalEvidence { observation } => Some(observation.clone()),
            _ => None,
        })
        .unwrap_or_default();
    if let Some(verifier) = engine
        .goal
        .as_ref()
        .and_then(crate::goal::GoalVerifier::workboard)
    {
        verifier.restore_review(&mut observation, records);
    }
    if !observation.has_review_receipt() {
        return Err(invalid(
            "/retry found no exact Workboard submission receipt. Inspect goal-status, the session journal and Workboard before continuing.",
        ));
    }
    Ok(())
}

/// A supervisor can replace its first owner only at a clean, recorded review
/// wait. Merely finding a dead process or a previously recorded receipt does
/// not authorize work at a different boundary.
pub(super) fn check_supervised_wait(
    engine: &Engine,
    state: &SessionState,
    records: &[Record],
    journal_sha256: String,
) -> Result<(GoalRecoveryPoint, u64), HarnessError> {
    if !engine
        .goal
        .as_ref()
        .is_some_and(|goal| goal.waits_for_review())
    {
        return Err(invalid(
            "supervised recovery requires foreground Workboard review",
        ));
    }
    check_retry(engine, state, records)?;
    let Some(progress) = goals::progress(records)? else {
        return Err(invalid("supervised recovery found no bound goal"));
    };
    let Some(run_id) = &state.open_run else {
        return Err(invalid("the original goal run already ended"));
    };
    let latest_decision = records.iter().rev().find(|record| {
        matches!(
            record,
            Record::GoalDecision { .. } | Record::GoalReserved { .. }
        )
    });
    let one_run = records
        .iter()
        .filter(|record| matches!(record, Record::RunStarted { .. }))
        .count()
        == 1;
    if progress.disposition != Disposition::Waiting
        || !one_run
        || !state.unattempted.is_empty()
        || !matches!(latest_decision, Some(Record::GoalDecision { run_id: waiting_run, decision, .. }) if waiting_run == run_id && decision == "wait")
    {
        return Err(invalid("the original run is outside its recorded review wait. Inspect the journal and reconcile before continuing"));
    }
    let deadline_ms = progress.binding.deadline_ms;
    if deadline_ms <= crate::events::now_ms() as u64 {
        return Err(invalid("the original goal deadline has expired"));
    }
    Ok((
        GoalRecoveryPoint {
            goal_id: progress.binding.goal_id,
            run_id: run_id.clone(),
            records: state.records,
            journal_sha256,
        },
        deadline_ms,
    ))
}

pub(super) fn not_admitted(session_id: &str, status: RunStatus, reason: String) -> RunOutcome {
    RunOutcome {
        session_id: session_id.to_owned(),
        run_id: String::new(),
        status,
        reason: Some(reason),
        final_text: None,
        turns: 0,
        tool_calls: 0,
        error: None,
    }
}

/// An explicit resume checks authority before admitting any further inference.
/// The opt-in owner can also wait for the exact receipt-backed review.
#[allow(clippy::too_many_arguments)]
pub(super) async fn preflight(
    engine: &Engine,
    ctx: &mut Ctx<'_>,
    state: &SessionState,
    records: &[Record],
    verifier_state: &mut GoalState,
    task: &mut String,
    PreflightControl {
        cancel,
        deadline,
        wait_for_review,
        supervised_recovery,
        foreground_follow,
        worker_dispatch,
    }: PreflightControl<'_>,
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
    let goal_id = current.binding.goal_id.clone();
    let disposition = current.disposition;
    let no_recovery_budget = supervised_recovery
        && (current.requests_reserved >= current.binding.max_requests
            || current.tools_reserved >= current.binding.max_tools);
    if disposition == Disposition::Cancelled {
        return Ok(Some(paused(RunStatus::Cancelled, "goal_cancelled".into())));
    }
    if cancel.is_cancelled() {
        let reason = if verifier.waits_for_review()
            && !disposition.terminal()
            && ctx
                .acp_cancellation
                .as_ref()
                .is_some_and(super::AcpCancellation::transport_lost)
        {
            note_transport_interruption(ctx)?;
            ACP_DISCONNECTED
        } else {
            if !foreground_follow && !disposition.terminal() {
                transition(ctx, Disposition::Cancelled, Some(Reason::Cancelled))?;
            }
            "goal_cancelled"
        };
        let reason = if foreground_follow {
            stop_reason(super::Stop::Cancelled)
        } else {
            reason.into()
        };
        return Ok(Some(paused(RunStatus::Cancelled, reason)));
    }
    if resuming_has_unknown_effect(state) {
        let result = paused(RunStatus::Uncertain, UNKNOWN_EFFECT.into());
        if !disposition.terminal() {
            block_unknown_effect(engine, ctx)?;
            transition(ctx, Disposition::Blocked, Some(Reason::UnknownEffect))?;
        }
        return Ok(Some(result));
    }
    if let Some(stop) = pre_check(cancel, deadline).filter(|_| !wait_for_review) {
        return Ok(Some(paused(stop_status(stop), stop_reason(stop))));
    }
    if disposition == Disposition::Verified
        && verifier
            .workboard()
            .is_some_and(|goal| !goal.pin_verified_revision(verifier_state))
    {
        return Ok(Some(paused(
            RunStatus::Blocked,
            "goal_evidence_unavailable: the original verified Workboard revision is unavailable"
                .into(),
        )));
    }

    let reviewer_stop = match super::goal_reviewer::check(engine, ctx, cancel, deadline).await? {
        super::goal_reviewer::Gate::Proceed => None,
        super::goal_reviewer::Gate::Waiting(reason)
        | super::goal_reviewer::Gate::Blocked(reason) => {
            let next = if waits_for_work(&reason) {
                Disposition::Waiting
            } else {
                Disposition::Blocked
            };
            ctx.journal.append(&Record::GoalDecision {
                run_id: String::new(),
                decision: "readback".into(),
                feedback: Some(reason.clone()),
            })?;
            transition(ctx, next, Some(Reason::classify(&reason)))?;
            return Ok(Some(paused(RunStatus::Blocked, reason)));
        }
        super::goal_reviewer::Gate::Stopped(stop) => Some(stop),
    };

    let writer = verifier.writer_host(&ctx.registry, &engine.policy, engine.mcp.as_deref());
    let writer_host = writer.as_ref().ok().and_then(|host| *host);
    // Workboard submissions require reconciliation if their initial delivery
    // cannot be confirmed. A local file tool cannot run until its separately
    // journaled attempt; the existing effect and budget fences still apply.
    let unconfirmed_initial = verifier.workboard().is_some()
        && !disposition.terminal()
        && initial_dispatch_unconfirmed(records);
    let reattach = wait_for_review && !disposition.terminal() && !unconfirmed_initial;
    let missing_receipt = reattach && !verifier_state.has_review_receipt();
    let prior = worker_dispatch.as_ref().map(|_| verifier_state.clone());
    let mut waiting = false;
    let mut decision = loop {
        if let Some(stop) = reviewer_stop.or_else(|| pre_check(cancel, deadline)) {
            break Err(stop);
        }
        if missing_receipt {
            break Ok(GoalDecision::Pause {
                reason: "goal_evidence_unavailable: reattaching requires an exact recorded Workboard submission receipt".into(),
            });
        }
        let previous = waiting.then(|| verifier_state.clone());
        let result = super::guarded(
            verifier.check(verifier_state, writer.clone(), cancel, reattach),
            cancel,
            deadline,
        )
        .await;
        if !reattach
            || !result
                .as_ref()
                .is_ok_and(GoalDecision::is_epic_review_pending)
        {
            break result;
        }
        if !previous.is_some_and(|prior| verifier_state.same_readback(&prior)) {
            ctx.journal.append(&Record::GoalEvidence {
                observation: verifier_state.clone(),
            })?;
            ctx.observe_goal(verifier_state, true);
        }
        if !waiting {
            if let Ok(GoalDecision::Pause { reason }) = result {
                ctx.journal.append(&Record::GoalDecision {
                    run_id: String::new(),
                    decision: "readback".into(),
                    feedback: Some(reason.clone()),
                })?;
                transition(ctx, Disposition::Waiting, Some(Reason::classify(&reason)))?;
                ctx.emit(Event::GoalStatus {
                    goal_id: goal_id.clone(),
                    disposition: Disposition::Waiting,
                    reason: Some(reason),
                });
            }
            waiting = true;
        }
        if let Err(stop) =
            super::guarded(tokio::time::sleep(REVIEW_READ_INTERVAL), cancel, deadline).await
        {
            break Err(stop);
        }
    };
    if let Some(stop) = pre_check(cancel, deadline) {
        decision = Err(stop);
    }
    // Preserve more specific verifier stops, including cancellation and lost
    // authority. Otherwise this charged request must be reconciled first.
    let reconcile_initial = unconfirmed_initial
        && match &decision {
            Ok(GoalDecision::Pause { reason }) => waits_for_work(reason),
            Ok(_) => true,
            Err(_) => false,
        };
    // A suppressed continuation did not actually consume the selected step.
    if decision.is_ok()
        && !disposition.terminal()
        && !missing_receipt
        && !(reconcile_initial && matches!(decision, Ok(GoalDecision::Continue { .. })))
    {
        if matches!(&decision, Ok(GoalDecision::Continue { .. })) {
            if let (Some(pending), Some(prior)) = (worker_dispatch, prior.as_ref()) {
                *pending = Some(verifier_state.defer_dispatch(prior));
            }
        }
        ctx.journal.append(&Record::GoalEvidence {
            observation: verifier_state.clone(),
        })?;
        ctx.observe_goal(verifier_state, true);
    }
    if reconcile_initial {
        decision = Ok(GoalDecision::Pause {
            reason: INITIAL_DISPATCH_UNCONFIRMED.into(),
        });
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
        Ok(GoalDecision::Continue { .. }) if no_recovery_budget => {
            let reason = "goal_limits: no model request or tool call remains for the next step";
            ctx.journal.append(&Record::GoalDecision {
                run_id: String::new(),
                decision: "readback".into(),
                feedback: Some(reason.into()),
            })?;
            transition(ctx, Disposition::Blocked, Some(Reason::CumulativeLimit))?;
            Some(status(RunStatus::LimitExceeded, reason.into()))
        }
        Ok(GoalDecision::Continue { next_step }) => {
            // Check once here; the run has its own durable reservation before
            // the first model call. A repeated wake while still waiting never
            // reaches request admission.
            if !foreground_follow {
                transition(ctx, Disposition::Runnable, None)?;
            }
            task.push_str(
                "

[Harness verified goal: not complete]
",
            );
            // Preflight runs before the first model request with an empty
            // per-run MCP selection, even when history includes a selection.
            if let Some((tool, selector, approval)) = verifier
                .workboard()
                .and_then(crate::goal::WorkboardGoal::writer_tool)
                .and_then(|tool| {
                    let selector = writer_host?.selector_for(tool)?;
                    let registered = ctx.registry.get(selector)?;
                    (ctx.registry.is_deferred(tool)
                        && engine.policy.authorize_tool(selector).is_ok())
                    .then(|| {
                        let approval = engine
                            .policy
                            .effective_approval(selector, registered.effect());
                        (tool, selector, approval)
                    })
                })
            {
                match approval {
                    ApprovalMode::Allow => task.push_str(&format!(
                        "MCP selections reset on resume. To load the authorized Workboard tool, call {selector} with {} and use it when offered.\n",
                        serde_json::json!({"tool": tool}),
                    )),
                    ApprovalMode::Ask => task.push_str(&format!(
                        "MCP selections reset on resume. Loading the Workboard tool requires approval. To request selection, call {selector} with {}. Use the tool only after approval and when offered.\n",
                        serde_json::json!({"tool": tool}),
                    )),
                    ApprovalMode::Deny => task.push_str(
                        "MCP selections reset on resume. Current policy denies MCP discovery for this Workboard correction. Report this blocker for operator review before attempting Workboard actions.\n",
                    ),
                }
            }
            task.push_str(&next_step);
            None
        }
        Ok(GoalDecision::Pause { reason }) => {
            if !disposition.terminal() {
                if verifier.waits_for_review() || unconfirmed_initial {
                    ctx.journal.append(&Record::GoalDecision {
                        run_id: String::new(),
                        decision: "readback".into(),
                        feedback: Some(reason.clone()),
                    })?;
                }
                transition(
                    ctx,
                    if waits_for_work(&reason) {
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
            let mut reason = stop_reason(stop);
            if next_status == RunStatus::Cancelled && !disposition.terminal() && !foreground_follow
            {
                if verifier.waits_for_review()
                    && ctx
                        .acp_cancellation
                        .as_ref()
                        .is_some_and(super::AcpCancellation::transport_lost)
                {
                    note_transport_interruption(ctx)?;
                    reason = ACP_DISCONNECTED.into();
                } else {
                    transition(ctx, Disposition::Cancelled, Some(Reason::Cancelled))?;
                }
            } else if next_status == RunStatus::TimedOut
                && wait_for_review
                && !disposition.terminal()
            {
                ctx.journal.append(&Record::GoalDecision {
                    run_id: String::new(),
                    decision: "readback".into(),
                    feedback: Some(reason.clone()),
                })?;
                transition(ctx, Disposition::Blocked, Some(Reason::ExecutionStopped))?;
            }
            Some(status(next_status, reason))
        }
    })
}

fn invalid(why: &str) -> HarnessError {
    HarnessError::SessionInvalid(why.into())
}
