//! Read-only projection of one durable goal from a bounded journal read.

use super::{goals, goals::Disposition, is_harness_id, Record, SessionStore};
use crate::error::HarnessError;
use crate::events::now_ms;
use crate::goal::WorkboardGoalConfig;
use crate::instructions::sha256_hex;
use std::collections::{BTreeMap, VecDeque};

const TIMELINE_LIMIT: usize = 24;
type Reason = (&'static str, &'static str);

pub struct Entry {
    pub at_ms: u128,
    pub title: &'static str,
    pub detail: String,
}

pub struct IssueReadback {
    pub revision: i64,
    pub stage: &'static str,
    pub correction_selected: bool,
}

pub struct Inspection {
    pub captured_at_ms: u128,
    pub progress: goals::Progress,
    pub run_id: Option<String>,
    pub worker: Option<String>,
    pub issue: Option<String>,
    pub local_artifact_recorded: bool,
    pub issue_readback: Option<IssueReadback>,
    pub writer: &'static str,
    pub activity: &'static str,
    pub reason: &'static str,
    pub next_actor: &'static str,
    pub next_action: &'static str,
    pub eligibility: &'static str,
    pub deadline_expired: bool,
    pub verification: &'static str,
    pub configured_files: Option<usize>,
    pub last_readback_at_ms: Option<u128>,
    pub missing_records: bool,
    pub older_entries: usize,
    pub children: usize,
    pub entries: VecDeque<Entry>,
}

impl SessionStore {
    /// One bounded read. The lock sample is advisory and immediately released.
    /// No provider, MCP server, verifier, or child session is opened.
    pub fn inspect_goal(
        &self,
        session: &str,
        config: Option<&WorkboardGoalConfig>,
    ) -> Result<Inspection, HarnessError> {
        let mut matched = None;
        let mut team = false;
        let mut local_artifact_recorded = false;
        let mut envelope = Vec::new();
        let mut all_entries = 0;
        let mut entries = VecDeque::new();
        let mut run = None;
        let mut finished = false;
        let mut reason = None;
        let mut readback = None;
        let mut epic = None;
        let mut issue_readback = None;
        let mut children = BTreeMap::new();
        let coverage = self.visit_evidence_prefix(session, |record, at_ms, _, _| {
            let entry = match &record {
                Record::GoalBound { binding } | Record::GoalTeamBound { binding, .. } => {
                    team = matches!(record, Record::GoalTeamBound { .. });
                    matched = config.filter(|config| {
                        sha256_hex(config.identity().as_bytes()) == binding.verifier_sha256
                    });
                    Some((
                        "Goal recorded",
                        "Budget and verification scope bound.".into(),
                    ))
                }
                Record::RunAdmitted { run_id } if is_harness_id(run_id) => {
                    run = Some(run_id.clone());
                    finished = false;
                    reason = None;
                    Some(("Run admitted", run_id.clone()))
                }
                Record::RunStarted { run_id, .. } if is_harness_id(run_id) => {
                    run = Some(run_id.clone());
                    finished = false;
                    reason = None;
                    Some(("Run started", run_id.clone()))
                }
                Record::GoalDisposition {
                    disposition,
                    revision,
                    ..
                } => {
                    reason = compatible_reason(*disposition, reason);
                    Some((
                        disposition_label(*disposition),
                        format!("Goal revision {revision}."),
                    ))
                }
                Record::GoalEvidence { observation } => {
                    readback = Some(at_ms);
                    if matched.is_none() && observation.recorded_local_artifact() {
                        local_artifact_recorded = true;
                        reason = None;
                        Some((
                            "Local artifact readback recorded",
                            "A historical digest observation was recorded; its value is not shown."
                                .into(),
                        ))
                    } else {
                        let issue = matched.and_then(|config| observation.recorded_epic(config));
                        issue_readback =
                            issue.map(|(revision, stage, correction_selected)| IssueReadback {
                                revision,
                                stage,
                                correction_selected,
                            });
                        // A later verifier read supersedes older stop details. Review
                        // can still be pending when the same read confirms that stage.
                        reason = match issue {
                            Some((_, "cancelled", _)) => recorded_reason("goal_canceled"),
                            Some((_, "in review", false)) => {
                                reason.filter(|(code, _)| *code == "goal_awaiting_review")
                            }
                            _ => None,
                        };
                        issue.and_then(|current| {
                            if epic == Some(current) {
                                return None;
                            }
                            let (revision, stage, correction) = current;
                            epic = Some(current);
                            Some((
                                if correction {
                                    "Correction requested"
                                } else {
                                    "Issue revision recorded"
                                },
                                format!("Workboard revision {revision} · {stage}."),
                            ))
                        })
                    }
                }
                Record::GoalDecision {
                    run_id,
                    decision,
                    feedback,
                } => match decision.as_str() {
                    "wait" | "pause" | "readback" => {
                        let detail = feedback.as_deref().and_then(recorded_reason);
                        if (decision == "readback" && run_id.is_empty())
                            || run.as_deref() == Some(run_id)
                        {
                            reason = detail;
                        }
                        let title = match decision.as_str() {
                            "wait" => "Review wait recorded",
                            "pause" => "Verifier paused the goal",
                            _ => "Recovery readback recorded",
                        };
                        Some((
                            title,
                            detail
                                .map_or("Reason unavailable.", |(_, label)| label)
                                .into(),
                        ))
                    }
                    "continue" => {
                        if run.as_deref() == Some(run_id) {
                            reason = None;
                        }
                        Some((
                            "Continuation recorded",
                            "Verifier selected further work.".into(),
                        ))
                    }
                    "finish" => Some((
                        "Verifier accepted completion",
                        if local_artifact_recorded {
                            "Local artifact verification recorded."
                        } else if matched.is_some() {
                            "Workboard verification recorded."
                        } else {
                            "Bound verifier accepted completion."
                        }
                        .into(),
                    )),
                    _ => None,
                },
                Record::RunFinished {
                    run_id,
                    status,
                    reason: recorded,
                    ..
                } => {
                    let detail = recorded.as_deref().and_then(recorded_reason);
                    if run.as_deref() == Some(run_id.as_str()) {
                        finished = true;
                        reason = detail;
                    }
                    let interrupted = recorded
                        .as_deref()
                        .is_some_and(|value| value.starts_with("run interrupted "));
                    Some(if interrupted {
                        (
                            "Interruption recorded",
                            "The owning process recorded an interrupted run during recovery."
                                .into(),
                        )
                    } else {
                        let mut outcome = format!("Run result · {}.", run_status(status));
                        if let Some((_, label)) = detail {
                            outcome.push(' ');
                            outcome.push_str(label);
                        }
                        ("Run ended", outcome)
                    })
                }
                Record::ChildStarted {
                    parent_session,
                    parent_attempt,
                    task_id,
                    role,
                    ..
                } if parent_session == session
                    && is_harness_id(task_id)
                    && is_harness_id(parent_attempt) =>
                {
                    let role = match role.as_deref() {
                        Some("worker_1") => "Worker 1",
                        Some("worker_2") => "Worker 2",
                        Some("reviewer") => "Local reviewer",
                        _ => "Child worker",
                    };
                    children.insert((parent_attempt.clone(), task_id.clone()), role);
                    Some(("Child start recorded", format!("{role} · {task_id}.")))
                }
                Record::ChildFinished {
                    parent_attempt,
                    task_id,
                    result,
                } => children
                    .get(&(parent_attempt.clone(), task_id.clone()))
                    .map(|role| {
                        let status = result["child_status"]
                            .as_str()
                            .map(run_status)
                            .unwrap_or("unavailable");
                        let effects = if result["effects_unknown"].as_bool() == Some(false) {
                            ""
                        } else {
                            " Effect certainty unavailable."
                        };
                        (
                            "Child outcome recorded",
                            format!("{role} · {task_id} · {status}.{effects}"),
                        )
                    }),
                _ => None,
            };
            let kept = entry.is_some();
            if let Some((title, detail)) = entry {
                if entries.len() == TIMELINE_LIMIT {
                    entries.pop_front();
                }
                entries.push_back(Entry {
                    at_ms,
                    title,
                    detail,
                });
                all_entries += 1;
            }
            if matches!(
                record,
                Record::GoalBound { .. }
                    | Record::GoalTeamBound { .. }
                    | Record::GoalReserved { .. }
                    | Record::GoalDisposition { .. }
            ) || (team
                && matches!(
                    record,
                    Record::DelegationCharge { .. } | Record::DelegationEnvelope { .. }
                ))
            {
                envelope.push(record);
            }
            Ok(kept)
        })?;
        let progress = goals::progress(&envelope)?
            .ok_or_else(|| HarnessError::SessionInvalid("session has no durable goal".into()))?;
        let live = self.writer_live(session).ok();
        let captured_at_ms = now_ms();
        let deadline_expired = captured_at_ms >= u128::from(progress.binding.deadline_ms);
        let missing_records = coverage.omitted_tail_bytes != 0 || coverage.oversized_records != 0;
        let reason = compatible_reason(progress.disposition, reason).filter(|_| !missing_records);
        let configured_files = matched.map(|config| config.artifact_paths.len());
        let activity = match (missing_records, run.is_some(), finished, live) {
            (true, _, _, _) => "Unavailable with incomplete coverage",
            (_, false, _, _) => "No recorded run",
            (_, _, true, _) => "Run end recorded",
            (_, _, _, Some(false)) => "Run unfinished · writer absent",
            (_, _, _, Some(true)) => "Run unfinished · writer sampled",
            _ => "Run unfinished · writer state unavailable",
        };
        let writer = match live {
            Some(true) => "Held when sampled",
            Some(false) => "Absent when sampled",
            None => "Unavailable",
        };
        let verification = match (progress.disposition, reason.map(|(code, _)| code), configured_files) {
            _ if missing_records && local_artifact_recorded => "Unavailable with incomplete coverage.",
            (Disposition::Verified, _, _) if local_artifact_recorded =>
                "The operator-pinned local artifact digest matched at verification. Current file bytes have not been rechecked.",
            _ if local_artifact_recorded => "Local artifact verification remains pending or unresolved.",
            (Disposition::Verified, _, Some(1..)) =>
                "Independent approval and configured files matched at verification. Current files have not been rechecked.",
            (Disposition::Verified, _, Some(0)) =>
                "Independent approval recorded. File verification was outside this goal’s scope.",
            (Disposition::Verified, _, None) =>
                "Verification recorded. The original verification scope is unavailable.",
            _ if missing_records => "Unavailable with incomplete coverage.",
            (_, Some("goal_artifact_changed"), _) =>
                "Configured files differed from the approved manifest when checked.",
            (Disposition::Runnable | Disposition::Waiting, _, Some(_)) =>
                "Independent goal verification pending.",
            _ => "Independent goal verification unavailable.",
        };
        let (eligibility, next_actor, next_action) = if missing_records {
            (
                "Unavailable with incomplete coverage.",
                "Operator",
                "Generate a fresh snapshot. If coverage stays incomplete, inspect the owning session.",
            )
        } else {
            match progress.disposition {
                Disposition::Verified => (
                    "Terminal · this goal cannot start further work.",
                    "None for the recorded goal",
                    match configured_files {
                        _ if local_artifact_recorded => "Use the original configuration and explicit goal readback to verify current file bytes.",
                        Some(1..) => "Use explicit verification with the approved manifest to check current file bytes.",
                        Some(0) => "Read the independently approved Workboard report.",
                        None => "Use the original goal configuration to identify the verification scope.",
                    },
                ),
                Disposition::Cancelled => (
                    "Terminal · this goal cannot start further work.",
                    "Operator",
                    "Review the recorded cancellation and current state before starting new work.",
                ),
                _ if deadline_expired => (
                    "Deadline passed · this goal cannot start further work.",
                    "Operator",
                    if local_artifact_recorded {
                        "Check the recorded stop and local artifact before deciding whether to start a new goal."
                    } else if matched.is_some() {
                        "Check the recorded stop and current Workboard state before deciding whether to start a new goal."
                    } else {
                        "Check the recorded stop and original verifier state before deciding whether to start a new goal."
                    },
                ),
                _ if local_artifact_recorded => (
                    "The historical local-artifact scope is not a fresh admission check.",
                    "Operator",
                    "Use the original goal configuration to inspect or recover the bound local artifact.",
                ),
                _ if matched.is_none() => (
                    "Owning configuration required to interpret the recorded state.",
                    "Operator",
                    "Use the original goal configuration to identify the bound verifier scope.",
                ),
                _ if team && (finished || live != Some(true)) => (
                    "This one-admission team has no automatic retry.",
                    "Operator",
                    "Inspect the original group, reservations and Workboard receipts before authorizing other work.",
                ),
                _ if run.is_some() && !finished && live != Some(true) => (
                    "Owner recovery required before retrying.",
                    "Operator",
                    "Check current effects and recover through the owning client before retrying.",
                ),
                Disposition::Waiting | Disposition::Blocked
                    if reason.is_some_and(|(code, _)| code == "acp_transport_disconnected") =>
                {
                    (
                        "Same-session recovery is required before further work.",
                        "Operator",
                        crate::goal::ACP_RECOVERY_ACTION,
                    )
                }
                Disposition::Waiting
                    if reason.is_some_and(|(code, _)| code == "goal_awaiting_review") =>
                {
                    (
                        "Waiting · the owner must confirm progress before further work.",
                        "Independent Workboard reviewer",
                        "Check the matching Workboard issue for a pending review or closure.",
                    )
                }
                Disposition::Waiting => (
                    "Waiting · the owner must confirm progress before further work.",
                    "Operator",
                    "Check the current Workboard evidence through the owning client.",
                ),
                Disposition::Runnable
                    if epic.is_some_and(|(_, _, correction)| correction) =>
                {
                    (
                        "The owning Harness session controls admission.",
                        "Configured worker",
                        "Check the recorded correction in Workboard.",
                    )
                }
                Disposition::Runnable => (
                    "The owning Harness session controls admission.",
                    "Owning Harness session",
                    "Follow recorded progress from the current owner.",
                ),
                _ => (
                    "Blocked · resolve the stop before further work.",
                    "Operator",
                    matched.map_or("Check the recorded stop before resuming.", |config| {
                        config.operator_context(reason.map_or("", |(code, _)| code)).1
                    }),
                ),
            }
        };
        Ok(Inspection {
            captured_at_ms,
            progress,
            run_id: run,
            worker: matched.map(|config| config.worker.clone()),
            issue: matched.map(|config| config.epic.clone()),
            local_artifact_recorded,
            issue_readback,
            writer,
            activity,
            reason: reason.map_or(
                if missing_records {
                    "Current reason unavailable with incomplete coverage."
                } else {
                    "No specific reason recorded for this disposition."
                },
                |(_, label)| label,
            ),
            next_actor,
            next_action,
            eligibility,
            deadline_expired,
            verification,
            configured_files,
            last_readback_at_ms: readback,
            missing_records,
            older_entries: all_entries - entries.len(),
            children: children.len(),
            entries,
        })
    }
}

fn compatible_reason(disposition: Disposition, reason: Option<Reason>) -> Option<Reason> {
    match disposition {
        Disposition::Verified => recorded_reason("goal_verified"),
        Disposition::Cancelled => recorded_reason("goal_cancelled"),
        Disposition::Runnable => None,
        Disposition::Waiting | Disposition::Blocked => reason.filter(|(code, _)| {
            if *code == "acp_transport_disconnected" {
                return true;
            }
            let waiting = matches!(*code, "goal_awaiting_review" | "goal_no_actionable_work");
            !matches!(*code, "goal_verified" | "goal_cancelled")
                && waiting == (disposition == Disposition::Waiting)
        }),
    }
}

pub fn disposition_label(disposition: Disposition) -> &'static str {
    match disposition {
        Disposition::Runnable => "Runnable",
        Disposition::Waiting => "Waiting",
        Disposition::Blocked => "Blocked",
        Disposition::Cancelled => "Cancelled",
        Disposition::Verified => "Verified",
    }
}

fn run_status(raw: &str) -> &'static str {
    match raw {
        "completed" => "completed",
        "failed" => "failed",
        "blocked" => "blocked",
        "cancelled" => "cancelled",
        "timed_out" => "timed out",
        "limit_exceeded" => "limit exceeded",
        "uncertain" => "uncertain",
        _ => "unavailable",
    }
}

// Only protocol-owned codes enter the view. Decision feedback and run reasons
// can also carry model output, workspace paths, or reviewer notes.
fn recorded_reason(raw: &str) -> Option<Reason> {
    if raw == "acp_transport_disconnected" {
        return Some((
            "acp_transport_disconnected",
            "The ACP connection ended before the Workboard goal finished.",
        ));
    }
    Some(match raw.split(':').next()? {
        "goal_awaiting_review" => (
            "goal_awaiting_review",
            "Awaiting independent review or closure.",
        ),
        "goal_permission_required" => (
            "goal_permission_required",
            "Required operation or authority was denied.",
        ),
        "goal_review_authority_lost" => (
            "goal_review_authority_lost",
            "Independent review authority could not be confirmed.",
        ),
        "goal_writer_catalog_unavailable" => (
            "goal_writer_catalog_unavailable",
            "Workboard writer tools were unavailable.",
        ),
        "goal_evidence_stale" => ("goal_evidence_stale", "Workboard returned stale evidence."),
        "goal_evidence_unavailable" => (
            "goal_evidence_unavailable",
            "Required verifier evidence was unavailable.",
        ),
        "goal_wrong_identity" => (
            "goal_wrong_identity",
            "Workboard evidence did not match the bound identity.",
        ),
        "goal_unknown_effect" => (
            "goal_unknown_effect",
            "An earlier effect needs reconciliation.",
        ),
        "goal_initial_dispatch_unconfirmed" => (
            "goal_initial_dispatch_unconfirmed",
            "Initial model dispatch was charged and delivery is unconfirmed.",
        ),
        "goal_correction_dispatch_unconfirmed" => (
            "goal_correction_dispatch_unconfirmed",
            "Correction dispatch was charged and delivery is unconfirmed.",
        ),
        "goal_correction_proposal_unexecuted" => (
            "goal_correction_proposal_unexecuted",
            "The correction proposal was recorded before execution.",
        ),
        "goal_correction_reopen_confirmed" => (
            "goal_correction_reopen_confirmed",
            "The correction’s reopen was confirmed during recovery.",
        ),
        "goal_artifact_changed" => ("goal_artifact_changed", "An approved artifact changed."),
        "goal_artifact_evidence_unavailable" => (
            "goal_artifact_evidence_unavailable",
            "Artifact evidence was unavailable.",
        ),
        "goal_team_evidence_missing" => (
            "goal_team_evidence_missing",
            "Required native team receipts were missing or incomplete.",
        ),
        "goal_team_evidence_unconfirmed" => (
            "goal_team_evidence_unconfirmed",
            "A native team effect could not be confirmed.",
        ),
        "goal_terminal_evidence_changed" => (
            "goal_terminal_evidence_changed",
            "Previously verified evidence changed.",
        ),
        "goal_verified" | "goal_verified_done" => {
            ("goal_verified", "The bound verifier recorded completion.")
        }
        "goal_inconclusive_reply" => (
            "goal_inconclusive_reply",
            "The model reply could not support verification.",
        ),
        "goal_blocked" => ("goal_blocked", "The bound Workboard issue was blocked."),
        "goal_no_actionable_work" => (
            "goal_no_actionable_work",
            "No authorized actionable work was observed.",
        ),
        "goal_no_progress" => (
            "goal_no_progress",
            "The verifier observed the same step again.",
        ),
        "goal_limits" => ("goal_limits", "The run reached its configured limit."),
        "deadline_exceeded" => ("goal_limits", "The run reached its deadline."),
        "goal_uncertain" => (
            "goal_uncertain",
            "Unresolved tool effects prevent completion.",
        ),
        "goal_canceled" => ("goal_canceled", "Workboard cancellation was recorded."),
        "goal_cancelled" | "cancelled" => ("goal_cancelled", "Harness cancellation was recorded."),
        _ => return None,
    })
}
