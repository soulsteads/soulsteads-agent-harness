//! Durable goal envelope. The existing session writer owns these records; this
//! module has no scheduler, provider, tools, or independent writer.

use super::Record;
use crate::error::HarnessError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Binding {
    pub version: u8,
    pub goal_id: String,
    /// Hash of the configured verifier identity and ownership, never a token.
    pub verifier_sha256: String,
    pub deadline_ms: u64,
    pub max_requests: u32,
    pub max_tools: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    ModelRequest,
    ToolCall,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Runnable,
    Waiting,
    Blocked,
    Cancelled,
    Verified,
}

impl Disposition {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::Verified)
    }
}

/// A bounded operator-facing reason; never carries model text or tool data.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    IndependentReview,
    ReviewerPending,
    ReviewerChanged,
    ReviewerStopped,
    ReviewerReadbackUnavailable,
    NoActionableWork,
    PermissionRequired,
    ReadbackUnavailable,
    UnknownEffect,
    CumulativeLimit,
    InconclusiveReply,
    Cancelled,
    Verified,
    ExecutionStopped,
}

impl Reason {
    pub(crate) fn classify(reason: &str) -> Self {
        if let Some(source) = reason.strip_prefix("goal_reviewer: ") {
            // Reconciliation reports protected static codes. Never retain
            // peer output or the reason tail as operator status provenance.
            return match source.split_once(':').map_or(source, |(prefix, _)| prefix) {
                "grant_revoked"
                | "read_permission_required"
                | "A2A peer bearer environment value is missing or invalid" => {
                    Self::PermissionRequired
                }
                "peer_changed" | "peer_context_changed" => Self::ReviewerChanged,
                "parent_cancelled" => Self::ReviewerStopped,
                "dispatch_unknown" => Self::UnknownEffect,
                _ => Self::ReviewerReadbackUnavailable,
            };
        }
        match reason.split_once(':').map_or(reason, |(prefix, _)| prefix) {
            "goal_awaiting_review" => Self::IndependentReview,
            "goal_reviewer_pending" => Self::ReviewerPending,
            "goal_reviewer_changed" => Self::ReviewerChanged,
            "goal_reviewer_blocked" => Self::ReviewerStopped,
            "goal_reviewer_evidence_invalid" => Self::ReviewerReadbackUnavailable,
            "goal_no_actionable_work" | "goal_no_progress" => Self::NoActionableWork,
            "goal_permission_required" => Self::PermissionRequired,
            "goal_evidence_unavailable" | "goal_evidence_stale" | "goal_wrong_identity" => {
                Self::ReadbackUnavailable
            }
            "goal_unknown_effect" | "goal_uncertain" => Self::UnknownEffect,
            "goal_limits" | "goal_request_budget" | "goal_tool_budget" | "goal_reviewer_limit" => {
                Self::CumulativeLimit
            }
            "goal_inconclusive_reply" => Self::InconclusiveReply,
            "goal_cancelled" => Self::Cancelled,
            "goal_verified" | "goal_verified_done" => Self::Verified,
            _ => Self::ExecutionStopped,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewerDispatch {
    pub run_id: String,
    pub attempt_id: String,
    pub peer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewerReceipt {
    pub attempt_id: String,
    pub task_id: String,
    pub receipt_offset: usize,
    pub receipt_sha256: String,
    pub context_sha256: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReviewerProgress {
    pub dispatch: ReviewerDispatch,
    pub receipt: Option<ReviewerReceipt>,
    pub last_state: Option<String>,
    read_pending: bool,
}

impl ReviewerProgress {
    pub(crate) fn terminal(&self) -> bool {
        self.last_state.as_deref().is_some_and(|state| {
            matches!(
                state,
                "TASK_STATE_COMPLETED"
                    | "TASK_STATE_FAILED"
                    | "TASK_STATE_CANCELED"
                    | "TASK_STATE_REJECTED"
            )
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Progress {
    pub binding: Binding,
    pub requests_reserved: u32,
    pub tools_reserved: u32,
    pub disposition: Disposition,
    pub revision: u64,
    pub reason: Option<Reason>,
    pub reviewer: Option<ReviewerProgress>,
}

impl Progress {
    pub(crate) fn new(binding: Binding) -> Self {
        Self {
            binding,
            requests_reserved: 0,
            tools_reserved: 0,
            disposition: Disposition::Runnable,
            revision: 0,
            reason: None,
            reviewer: None,
        }
    }

    pub(crate) fn next_reservation(&self, resource: Resource) -> Option<u32> {
        if self.disposition != Disposition::Runnable {
            return None;
        }
        let (count, cap) = match resource {
            Resource::ModelRequest => (self.requests_reserved, self.binding.max_requests),
            Resource::ToolCall => (self.tools_reserved, self.binding.max_tools),
        };
        (count < cap).then(|| count + 1)
    }

    pub(crate) fn reserve(&mut self, resource: Resource, ordinal: u32) -> Result<(), HarnessError> {
        if self.next_reservation(resource) != Some(ordinal) {
            return Err(invalid(
                "unexpected, exhausted or out-of-order goal budget reservation",
            ));
        }
        match resource {
            Resource::ModelRequest => self.requests_reserved = ordinal,
            Resource::ToolCall => self.tools_reserved = ordinal,
        }
        Ok(())
    }

    pub(crate) fn reserve_reviewer_dispatch(
        &mut self,
        dispatch: ReviewerDispatch,
    ) -> Result<(), HarnessError> {
        if self.disposition != Disposition::Runnable
            || self.reviewer.is_some()
            || uuid::Uuid::parse_str(&dispatch.attempt_id).is_err()
            || uuid::Uuid::parse_str(&dispatch.run_id).is_err()
            || !crate::config::valid_a2a_alias(&dispatch.peer)
        {
            return Err(invalid("invalid or duplicate durable reviewer dispatch"));
        }
        self.reviewer = Some(ReviewerProgress {
            dispatch,
            receipt: None,
            last_state: None,
            read_pending: false,
        });
        Ok(())
    }

    pub(crate) fn reviewer_receipt(
        &mut self,
        receipt: ReviewerReceipt,
    ) -> Result<(), HarnessError> {
        let reviewer = self
            .reviewer
            .as_mut()
            .ok_or_else(|| invalid("reviewer receipt precedes dispatch"))?;
        if self.disposition.terminal()
            || reviewer.receipt.is_some()
            || reviewer.dispatch.attempt_id != receipt.attempt_id
            || receipt.receipt_sha256.len() != 64
            || receipt.context_sha256.len() != 64
        {
            return Err(invalid("invalid or duplicated durable reviewer receipt"));
        }
        reviewer.receipt = Some(receipt);
        Ok(())
    }

    pub(crate) fn next_reviewer_read(&self) -> Option<u32> {
        (!self.disposition.terminal()
            && self.tools_reserved < self.binding.max_tools
            && self
                .reviewer
                .as_ref()
                .is_some_and(|r| r.receipt.is_some() && !r.terminal()))
        .then(|| self.tools_reserved + 1)
    }

    pub(crate) fn reserve_reviewer_read(&mut self, ordinal: u32) -> Result<(), HarnessError> {
        if self.next_reviewer_read() != Some(ordinal) {
            return Err(invalid(
                "unexpected, exhausted or out-of-order reviewer read",
            ));
        }
        self.tools_reserved = ordinal;
        self.reviewer
            .as_mut()
            .expect("admitted reviewer")
            .read_pending = true;
        Ok(())
    }

    pub(crate) fn reviewer_observed(
        &mut self,
        attempt_id: &str,
        state: &str,
    ) -> Result<(), HarnessError> {
        let reviewer = self
            .reviewer
            .as_mut()
            .ok_or_else(|| invalid("reviewer observation precedes dispatch"))?;
        if self.disposition.terminal()
            || !reviewer.read_pending
            || reviewer.terminal()
            || reviewer.dispatch.attempt_id != attempt_id
            || !crate::a2a::valid_task_state(state)
        {
            return Err(invalid(
                "reviewer observation has no matching read reservation",
            ));
        }
        reviewer.read_pending = false;
        reviewer.last_state = Some(state.into());
        Ok(())
    }

    pub(crate) fn transition(
        &mut self,
        disposition: Disposition,
        revision: u64,
        reason: Option<Reason>,
    ) -> Result<(), HarnessError> {
        if self.disposition.terminal() || self.revision.checked_add(1) != Some(revision) {
            return Err(invalid(
                "unexpected goal disposition after terminal or out of order",
            ));
        }
        self.disposition = disposition;
        self.revision = revision;
        self.reason = reason;
        Ok(())
    }
}

/// Replay metadata only. Reserving before dispatch preserves budgets even when
/// a process dies with no response. This does not settle a tool attempt.
pub fn progress(records: &[Record]) -> Result<Option<Progress>, HarnessError> {
    progress_iter(records.iter())
}

pub fn progress_iter<'a>(
    records: impl IntoIterator<Item = &'a Record>,
) -> Result<Option<Progress>, HarnessError> {
    let mut goal: Option<Progress> = None;
    for record in records {
        match record {
            Record::GoalBound { binding } | Record::GoalTeamBound { binding, .. } => {
                let valid_mode = match record {
                    Record::GoalTeamBound {
                        delegation_sha256, ..
                    } => binding.version == 2 && valid_digest(delegation_sha256),
                    _ => binding.version == 1,
                };
                if goal.is_some()
                    || !valid_mode
                    || uuid::Uuid::parse_str(&binding.goal_id).is_err()
                    || binding.verifier_sha256.len() != 64
                    || !binding
                        .verifier_sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit())
                    || binding.deadline_ms == 0
                    || binding.max_requests == 0
                    || binding.max_tools == 0
                {
                    return Err(invalid("invalid or repeated goal binding"));
                }
                goal = Some(Progress::new(binding.clone()));
            }
            Record::GoalReviewerDispatchReserved { dispatch } => goal
                .as_mut()
                .ok_or_else(|| invalid("reviewer dispatch precedes goal binding"))?
                .reserve_reviewer_dispatch(dispatch.clone())?,
            Record::GoalReviewerReceipt { receipt } => goal
                .as_mut()
                .ok_or_else(|| invalid("reviewer receipt precedes goal binding"))?
                .reviewer_receipt(receipt.clone())?,
            Record::GoalReviewerReadReserved { ordinal } => goal
                .as_mut()
                .ok_or_else(|| invalid("reviewer read precedes goal binding"))?
                .reserve_reviewer_read(*ordinal)?,
            Record::GoalReviewerObserved { attempt_id, state } => goal
                .as_mut()
                .ok_or_else(|| invalid("reviewer observation precedes goal binding"))?
                .reviewer_observed(attempt_id, state)?,
            Record::GoalReserved { resource, ordinal } => goal
                .as_mut()
                .filter(|progress| progress.binding.version == 1)
                .ok_or_else(|| invalid("goal reservation precedes the binding"))?
                .reserve(*resource, *ordinal)?,
            Record::DelegationCharge {
                session_id,
                run_id,
                resource,
                ordinal,
            } if goal
                .as_ref()
                .is_some_and(|progress| progress.binding.version == 2) =>
            {
                if !super::is_harness_id(session_id) || !super::is_harness_id(run_id) {
                    return Err(invalid("goal team charge lacks session or run identity"));
                }
                let kind = match resource.as_str() {
                    "request" => Resource::ModelRequest,
                    "tool" => Resource::ToolCall,
                    _ => return Err(invalid("unknown goal team resource")),
                };
                goal.as_mut()
                    .expect("team binding")
                    .reserve(kind, *ordinal)?;
            }
            Record::DelegationEnvelope { .. }
                if goal
                    .as_ref()
                    .is_some_and(|progress| progress.binding.version == 2) =>
            {
                return Err(invalid("goal team has a second resource envelope"));
            }
            Record::GoalDisposition {
                disposition,
                revision,
                reason,
            } => goal
                .as_mut()
                .ok_or_else(|| invalid("goal disposition precedes the binding"))?
                .transition(*disposition, *revision, *reason)?,
            _ => {}
        }
    }
    Ok(goal)
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn invalid(message: &str) -> HarnessError {
    HarnessError::SessionInvalid(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound() -> Record {
        Record::GoalBound {
            binding: Binding {
                version: 1,
                goal_id: "c8166365-ae05-4d40-8eef-a13c54e98c80".into(),
                verifier_sha256: "a".repeat(64),
                deadline_ms: 12345,
                max_requests: 1,
                max_tools: 2,
            },
        }
    }

    #[test]
    fn reviewer_provenance_is_typed_and_distinct_from_workboard_review() {
        for (reason, expected) in [
            ("goal_reviewer_pending: waiting", Reason::ReviewerPending),
            ("goal_awaiting_review: waiting", Reason::IndependentReview),
            ("goal_reviewer_blocked: stopped", Reason::ReviewerStopped),
            (
                "goal_reviewer_evidence_invalid: excluded detail",
                Reason::ReviewerReadbackUnavailable,
            ),
            (
                "goal_evidence_unavailable: excluded detail",
                Reason::ReadbackUnavailable,
            ),
            (
                "goal_reviewer: peer_context_changed: excluded detail",
                Reason::ReviewerChanged,
            ),
            (
                "goal_reviewer: grant_revoked: excluded detail",
                Reason::PermissionRequired,
            ),
            (
                "goal_reviewer: dispatch_unknown: excluded detail",
                Reason::UnknownEffect,
            ),
        ] {
            let result = Reason::classify(reason);
            assert_eq!(result, expected);
            assert!(!serde_json::to_string(&result)
                .unwrap()
                .contains("excluded detail"));
        }
    }

    #[test]
    fn reservations_are_not_refunded_and_terminal_goals_never_reopen() {
        let reserved = Record::GoalReserved {
            resource: Resource::ModelRequest,
            ordinal: 1,
        };
        let cancelled = Record::GoalDisposition {
            disposition: Disposition::Cancelled,
            revision: 1,
            reason: None,
        };
        let runnable = Record::GoalDisposition {
            disposition: Disposition::Runnable,
            revision: 2,
            reason: None,
        };
        let state = progress(&[bound(), reserved.clone()]).unwrap().unwrap();
        assert_eq!(state.requests_reserved, 1);
        assert_eq!(state.next_reservation(Resource::ModelRequest), None);
        assert!(progress(&[bound(), reserved.clone(), reserved.clone()]).is_err());
        assert!(progress(&[bound(), reserved, cancelled.clone(), runnable]).is_err());
        assert!(progress(&[cancelled]).is_err());
    }

    #[test]
    fn waits_never_spend_a_request_and_reopening_retains_budget() {
        let waiting = Record::GoalDisposition {
            disposition: Disposition::Waiting,
            revision: 1,
            reason: None,
        };
        let readied = Record::GoalDisposition {
            disposition: Disposition::Runnable,
            revision: 2,
            reason: None,
        };
        let tool = Record::GoalReserved {
            resource: Resource::ToolCall,
            ordinal: 1,
        };
        let paused = [bound(), tool, waiting];
        let state = progress(&paused).unwrap().unwrap();
        assert_eq!(state.next_reservation(Resource::ModelRequest), None);
        let reopened = progress(&[paused.to_vec(), vec![readied]].concat())
            .unwrap()
            .unwrap();
        assert_eq!(reopened.requests_reserved, 0);
        assert_eq!(reopened.next_reservation(Resource::ToolCall), Some(2));
    }

    #[test]
    fn a_goal_team_has_one_ledger_across_owners_and_keeps_charges_after_waiting() {
        let Record::GoalBound { mut binding } = bound() else {
            unreachable!()
        };
        binding.version = 2;
        binding.max_requests = 3;
        let team = Record::GoalTeamBound {
            binding,
            delegation_sha256: "b".repeat(64),
        };
        let charge = |session_id: &str, resource: &str, ordinal| Record::DelegationCharge {
            session_id: session_id.into(),
            run_id: uuid::Uuid::new_v4().to_string(),
            resource: resource.into(),
            ordinal,
        };
        let parent = uuid::Uuid::new_v4().to_string();
        let child = uuid::Uuid::new_v4().to_string();
        let waiting = Record::GoalDisposition {
            disposition: Disposition::Waiting,
            revision: 1,
            reason: None,
        };
        let running = Record::GoalDisposition {
            disposition: Disposition::Runnable,
            revision: 2,
            reason: None,
        };
        let rows = [
            team,
            charge(&parent, "request", 1),
            charge(&child, "request", 2),
            charge(&child, "tool", 1),
            waiting,
        ];
        let continuation = charge(&parent, "request", 3);
        assert!(progress(&[rows.to_vec(), vec![continuation.clone()]].concat()).is_err());
        let resumed = [rows.to_vec(), vec![running, continuation]].concat();
        let state = progress(&resumed).unwrap().unwrap();
        assert_eq!((state.requests_reserved, state.tools_reserved), (3, 1));
        assert!(progress(&[resumed.clone(), vec![charge(&child, "request", 4)]].concat()).is_err());
        let duplicate = Record::GoalReserved {
            resource: Resource::ToolCall,
            ordinal: 2,
        };
        assert!(progress(&[resumed, vec![duplicate]].concat()).is_err());
        assert!(
            progress(&[bound(), charge(&parent, "request", 1)])
                .unwrap()
                .unwrap()
                .requests_reserved
                == 0
        );
    }
}

/// An explicit local operator cancellation for an inactive goal. Never
/// repairs a torn journal or interrupts a live owner; use exact-run control
/// for a live process. Unknown effects remain unknown after cancellation.
pub fn cancel_inactive(
    store: &super::SessionStore,
    session: &str,
    goal_id: &str,
) -> Result<Progress, HarnessError> {
    fn select(
        store: &super::SessionStore,
        session: &str,
        goal_id: &str,
    ) -> Result<Progress, HarnessError> {
        let goal = progress(&store.records(session)?)?
            .ok_or_else(|| invalid("session has no durable goal"))?;
        if goal.binding.goal_id != goal_id {
            return Err(invalid("goal does not belong to the selected session"));
        }
        Ok(goal)
    }
    // The qualified existing goal must be readable before creating/taking
    // a lock. Recheck exact identity and disposition under that same lock.
    if !crate::journal::is_harness_id(goal_id) {
        return Err(invalid("goal ID must be a canonical UUIDv4"));
    }
    select(store, session, goal_id)?;
    let lock = store.lock(session)?;
    let state = store.inspect(session)?;
    if state.torn_tail.is_some() || state.unterminated_tail {
        return Err(invalid(
            "goal journal has an incomplete tail; no cancellation recorded",
        ));
    }
    let mut goal = select(store, session, goal_id)?;
    if goal.disposition == Disposition::Cancelled {
        return Ok(goal);
    }
    if goal.disposition == Disposition::Verified {
        return Err(invalid("goal is already verified"));
    }
    let (mut journal, _) = store.open_for_run(session, &lock)?;
    let revision = goal
        .revision
        .checked_add(1)
        .ok_or_else(|| invalid("goal revision exhausted"))?;
    let reason = Some(Reason::Cancelled);
    goal.transition(Disposition::Cancelled, revision, reason)?;
    journal.append(&Record::GoalDisposition {
        disposition: Disposition::Cancelled,
        revision,
        reason,
    })?;
    Ok(goal)
}
