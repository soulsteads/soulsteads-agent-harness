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
        let code = reason.split_once(':').map_or(reason, |(code, _)| code);
        match code {
            "goal_awaiting_review" => Self::IndependentReview,
            "goal_no_actionable_work" | "goal_no_progress" => Self::NoActionableWork,
            "goal_permission_required" => Self::PermissionRequired,
            "goal_evidence_unavailable" | "goal_evidence_stale" | "goal_wrong_identity" => {
                Self::ReadbackUnavailable
            }
            "goal_unknown_effect" | "goal_uncertain" => Self::UnknownEffect,
            "goal_limits" | "goal_request_budget" | "goal_tool_budget" => Self::CumulativeLimit,
            "goal_inconclusive_reply" => Self::InconclusiveReply,
            "goal_cancelled" => Self::Cancelled,
            "goal_verified" | "goal_verified_done" => Self::Verified,
            _ => Self::ExecutionStopped,
        }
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
            Record::GoalBound { binding } => {
                if goal.is_some()
                    || binding.version != 1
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
            Record::GoalReserved { resource, ordinal } => goal
                .as_mut()
                .ok_or_else(|| invalid("goal reservation precedes the binding"))?
                .reserve(*resource, *ordinal)?,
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
