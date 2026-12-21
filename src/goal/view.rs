//! Bounded in-memory projection of the foreground Workboard verifier.
use super::{safe_id, Issue, WorkboardGoalConfig};
use crate::engine::RunStatus;
use crate::journal::goals::{Disposition, Progress};
use serde::{Deserialize, Serialize};

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub(crate) fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && uuid::Uuid::parse_str(value).is_ok_and(|id| {
            id.get_variant() == uuid::Variant::RFC4122
                && id.get_version() == Some(uuid::Version::Random)
                && id.to_string() == value
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Observation {
    at_ms: u64,
    issue_revision: u64,
    submission: Option<Submission>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Submission {
    id: String,
    revision: Option<u64>,
    review: Option<Review>,
    reviewer: Option<String>,
}

impl Observation {
    pub(super) fn from_issue(issue: &Issue, config: &WorkboardGoalConfig) -> Option<Self> {
        fn revision(n: i64) -> Option<u64> {
            let n = u64::try_from(n).ok()?;
            (0 < n && n <= MAX_SAFE_INTEGER).then_some(n)
        }

        let issue_revision = revision(issue.revision)?;
        let at_ms = u64::try_from(crate::events::now_ms())
            .ok()
            .filter(|&ms| 0 < ms && ms <= MAX_SAFE_INTEGER)?;
        let submission = issue.submission.as_ref().and_then(|submission| {
            if issue.assignee.as_deref() != Some(config.worker.as_str())
                || submission.actor != config.worker
                || !canonical_uuid(&submission.id)
            {
                return None;
            }
            let (review, reviewer) = match issue.review.as_ref() {
                Some(review)
                    if review.submission_id == submission.id
                        && safe_id(&review.actor)
                        && review.actor != submission.actor =>
                {
                    let verdict = if review.approved {
                        Review::Approved
                    } else {
                        Review::ChangesRequested
                    };
                    (Some(verdict), Some(review.actor.clone()))
                }
                None => (Some(Review::Pending), None),
                _ => (None, None),
            };
            Some(Submission {
                id: submission.id.clone(),
                revision: submission
                    .revision
                    .and_then(revision)
                    .filter(|&n| n <= issue_revision),
                review,
                reviewer,
            })
        });
        Some(Self {
            at_ms,
            issue_revision,
            submission,
        })
    }

    pub(super) fn same_evidence(&self, other: &Self) -> bool {
        self.issue_revision == other.issue_revision && self.submission == other.submission
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Review {
    Pending,
    ChangesRequested,
    Approved,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Freshness {
    Current,
    Historical,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Artifact {
    NotConfigured,
    Pending,
    Verified,
    Changed,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Actor {
    Worker,
    IndependentReviewer,
    Operator,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Work,
    ReviewSubmission,
    CloseIssue,
    CorrectSubmission,
    InspectPermissions,
    ReviewChangedArtifact,
    ReconcileEffects,
    InspectWorkboard,
    InspectVerifier,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    GoalAwaitingReview,
    GoalPermissionRequired,
    GoalReviewAuthorityLost,
    GoalWriterCatalogUnavailable,
    GoalEvidenceStale,
    GoalEvidenceUnavailable,
    GoalWrongIdentity,
    GoalCanceled,
    GoalCancelled,
    GoalUnknownEffect,
    GoalInitialDispatchUnconfirmed,
    GoalCorrectionDispatchUnconfirmed,
    GoalCorrectionProposalUnexecuted,
    GoalCorrectionReopenConfirmed,
    GoalArtifactChanged,
    GoalArtifactEvidenceUnavailable,
    GoalTerminalEvidenceChanged,
    GoalVerified,
    GoalInconclusiveReply,
    GoalBlocked,
    GoalNoActionableWork,
    GoalNoProgress,
    GoalLimits,
    GoalUncertain,
    GoalRunFailed,
}

impl Reason {
    pub(crate) fn finished_for_goal(status: RunStatus, reason: Option<&str>, team: bool) -> Self {
        if team && reason.is_some_and(|reason| reason.starts_with("goal_team_evidence_missing:")) {
            return Self::GoalArtifactEvidenceUnavailable;
        }
        Self::finished(status, reason)
    }

    pub(crate) fn finished(status: RunStatus, reason: Option<&str>) -> Self {
        use Reason::*;
        match reason.and_then(|reason| reason.split(':').next()) {
            Some("goal_awaiting_review") => GoalAwaitingReview,
            Some("goal_permission_required") => GoalPermissionRequired,
            Some("goal_review_authority_lost") => GoalReviewAuthorityLost,
            Some("goal_writer_catalog_unavailable") => GoalWriterCatalogUnavailable,
            Some("goal_evidence_stale") => GoalEvidenceStale,
            Some("goal_evidence_unavailable") => GoalEvidenceUnavailable,
            Some("goal_wrong_identity") => GoalWrongIdentity,
            Some("goal_canceled") => GoalCanceled,
            Some("goal_cancelled") => GoalCancelled,
            Some("goal_unknown_effect") => GoalUnknownEffect,
            Some("goal_initial_dispatch_unconfirmed") => GoalInitialDispatchUnconfirmed,
            Some("goal_correction_dispatch_unconfirmed") => GoalCorrectionDispatchUnconfirmed,
            Some("goal_correction_proposal_unexecuted") => GoalCorrectionProposalUnexecuted,
            Some("goal_correction_reopen_confirmed") => GoalCorrectionReopenConfirmed,
            Some("goal_artifact_changed") => GoalArtifactChanged,
            Some("goal_artifact_evidence_unavailable") => GoalArtifactEvidenceUnavailable,
            Some("goal_terminal_evidence_changed") => GoalTerminalEvidenceChanged,
            Some("goal_verified" | "goal_verified_done") => GoalVerified,
            Some("goal_inconclusive_reply") => GoalInconclusiveReply,
            Some("goal_blocked") => GoalBlocked,
            Some("goal_no_actionable_work") => GoalNoActionableWork,
            Some("goal_no_progress") => GoalNoProgress,
            Some("goal_limits") => GoalLimits,
            Some("goal_uncertain") => GoalUncertain,
            _ => match status {
                RunStatus::Cancelled => GoalCancelled,
                RunStatus::TimedOut | RunStatus::LimitExceeded => GoalLimits,
                RunStatus::Uncertain => GoalUncertain,
                _ => GoalRunFailed,
            },
        }
    }

    pub(crate) fn keeps_observation(self) -> bool {
        use Reason::*;
        matches!(
            self,
            GoalAwaitingReview
                | GoalArtifactChanged
                | GoalArtifactEvidenceUnavailable
                | GoalVerified
                | GoalNoActionableWork
                | GoalNoProgress
                | GoalBlocked
                | GoalCanceled
        )
    }

    fn next(self, review: Option<Review>) -> (Actor, Action) {
        use Reason::*;
        match self {
            GoalAwaitingReview => match review {
                Some(Review::Approved) => (Actor::IndependentReviewer, Action::CloseIssue),
                Some(Review::ChangesRequested) => (Actor::Worker, Action::CorrectSubmission),
                _ => (Actor::IndependentReviewer, Action::ReviewSubmission),
            },
            GoalPermissionRequired | GoalReviewAuthorityLost => {
                (Actor::Operator, Action::InspectPermissions)
            }
            GoalArtifactChanged | GoalArtifactEvidenceUnavailable => {
                (Actor::Operator, Action::ReviewChangedArtifact)
            }
            GoalUnknownEffect
            | GoalInitialDispatchUnconfirmed
            | GoalCorrectionDispatchUnconfirmed
            | GoalCorrectionProposalUnexecuted
            | GoalCorrectionReopenConfirmed
            | GoalUncertain => (Actor::Operator, Action::ReconcileEffects),
            GoalWriterCatalogUnavailable
            | GoalEvidenceStale
            | GoalEvidenceUnavailable
            | GoalWrongIdentity
            | GoalCanceled
            | GoalTerminalEvidenceChanged
            | GoalNoActionableWork
            | GoalNoProgress
            | GoalBlocked => (Actor::Operator, Action::InspectWorkboard),
            GoalVerified => (Actor::None, Action::None),
            _ => (Actor::Operator, Action::InspectVerifier),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Budget {
    deadline_ms: u64,
    requests_reserved: u32,
    max_requests: u32,
    tools_reserved: u32,
    max_tools: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalView {
    version: u8,
    session_id: String,
    run_id: String,
    goal_id: String,
    ordinal: u64,
    goal_revision: u64,
    disposition: Disposition,
    worker: String,
    project: String,
    issue_key: String,
    observation: Freshness,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submission_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submission_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<Review>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer: Option<String>,
    artifact: Artifact,
    #[serde(skip_serializing_if = "Option::is_none")]
    verified_file_count: Option<usize>,
    next_actor: Actor,
    next_action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Reason>,
    budget: Budget,
    pub(crate) terminal: bool,
}

#[derive(Default)]
pub(crate) struct Live {
    accepted: Option<Observation>,
    current: bool,
    ordinal: u64,
}

impl Live {
    pub(crate) fn observe(&mut self, state: &super::GoalState, recorded: bool) -> bool {
        let next = state.view_observation.as_ref().filter(|next| {
            self.accepted.as_ref().map_or(recorded, |old| {
                if old.issue_revision == next.issue_revision {
                    old.same_evidence(next)
                } else {
                    recorded && old.issue_revision < next.issue_revision
                }
            })
        });
        let changed = self.current != next.is_some()
            || matches!((&self.accepted, next), (Some(old), Some(new)) if !old.same_evidence(new));
        self.current = next.is_some();
        if let Some(next) = next {
            self.accepted = Some(next.clone());
        }
        changed
    }

    pub(crate) fn mark_historical(&mut self) {
        self.current = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn snapshot(
        &mut self,
        config: &WorkboardGoalConfig,
        progress: &Progress,
        session_id: &str,
        run_id: &str,
        reason: Option<Reason>,
        terminal: bool,
    ) -> Option<GoalView> {
        if !canonical_uuid(session_id)
            || !canonical_uuid(run_id)
            || !canonical_uuid(&progress.binding.goal_id)
            || progress.revision > MAX_SAFE_INTEGER
            || progress.binding.deadline_ms > MAX_SAFE_INTEGER
            || self.ordinal >= MAX_SAFE_INTEGER
        {
            return None;
        }
        self.ordinal += 1;
        let evidence = self.accepted.as_ref();
        let submission = evidence.and_then(|observation| observation.submission.as_ref());
        let review = submission.and_then(|submission| submission.review);
        let observation = match (evidence.is_some(), self.current) {
            (false, _) => Freshness::Unavailable,
            (true, true) => Freshness::Current,
            (true, false) => Freshness::Historical,
        };
        let (artifact, verified_file_count) = if config.artifact_paths.is_empty() {
            (Artifact::NotConfigured, None)
        } else {
            match reason {
                Some(Reason::GoalVerified) => {
                    (Artifact::Verified, Some(config.artifact_paths.len()))
                }
                Some(Reason::GoalArtifactChanged) => (Artifact::Changed, None),
                Some(Reason::GoalArtifactEvidenceUnavailable) => (Artifact::Unavailable, None),
                _ => (Artifact::Pending, None),
            }
        };
        let (next_actor, next_action) = match reason {
            Some(
                Reason::GoalCancelled
                | Reason::GoalLimits
                | Reason::GoalArtifactEvidenceUnavailable,
            ) if config.delegate_group && terminal => (Actor::Operator, Action::ReconcileEffects),
            Some(reason) => reason.next(review),
            None if matches!(review, Some(Review::ChangesRequested)) => {
                (Actor::Worker, Action::CorrectSubmission)
            }
            None => (Actor::Worker, Action::Work),
        };
        Some(GoalView {
            version: 1,
            session_id: session_id.into(),
            run_id: run_id.into(),
            goal_id: progress.binding.goal_id.clone(),
            ordinal: self.ordinal,
            goal_revision: progress.revision,
            disposition: progress.disposition,
            worker: config.worker.clone(),
            project: config.project.clone(),
            issue_key: config.epic.clone(),
            observation,
            observed_at_ms: evidence.map(|observation| observation.at_ms),
            issue_revision: evidence.map(|observation| observation.issue_revision),
            submission_id: submission.map(|submission| submission.id.clone()),
            submission_revision: submission.and_then(|submission| submission.revision),
            review,
            reviewer: submission.and_then(|submission| submission.reviewer.clone()),
            artifact,
            verified_file_count,
            next_actor,
            next_action,
            reason,
            budget: Budget {
                deadline_ms: progress.binding.deadline_ms,
                requests_reserved: progress.requests_reserved,
                max_requests: progress.binding.max_requests,
                tools_reserved: progress.tools_reserved,
                max_tools: progress.binding.max_tools,
            },
            terminal,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn team_terminal_projection_distinguishes_stops_missing_receipts_and_unknown_effects() {
        let config: WorkboardGoalConfig = serde_json::from_value(json!({
            "url":"http://127.0.0.1:1", "viewer_key_env":"FIXTURE",
            "project":"DEMO", "epic":"DEMO-1", "created_at":42,
            "worker":"worker", "wait_for_review":true, "delegate_group":true,
            "artifact_paths":["report.txt"]
        }))
        .unwrap();
        let id = || uuid::Uuid::new_v4().to_string();
        for (status, cause, disposition, expected) in [
            (
                RunStatus::Cancelled,
                "cancelled",
                Disposition::Cancelled,
                "goal_cancelled",
            ),
            (
                RunStatus::TimedOut,
                "deadline_exceeded",
                Disposition::Blocked,
                "goal_limits",
            ),
            (
                RunStatus::Uncertain,
                "goal_team_evidence_unconfirmed: unresolved",
                Disposition::Blocked,
                "goal_uncertain",
            ),
            (
                RunStatus::Blocked,
                "goal_team_evidence_missing: missing receipt",
                Disposition::Blocked,
                "goal_artifact_evidence_unavailable",
            ),
        ] {
            let mut progress = Progress::new(crate::journal::goals::Binding {
                version: 2,
                goal_id: id(),
                verifier_sha256: "a".repeat(64),
                deadline_ms: 10_000,
                max_requests: 24,
                max_tools: 18,
            });
            progress.disposition = disposition;
            progress.requests_reserved = 3;
            progress.tools_reserved = 2;
            let terminal = Live::default()
                .snapshot(
                    &config,
                    &progress,
                    &id(),
                    &id(),
                    Some(Reason::finished_for_goal(status, Some(cause), true)),
                    true,
                )
                .unwrap();
            let wire = serde_json::to_value(terminal).unwrap();
            assert_eq!(wire["reason"], expected);
            assert_eq!(wire["nextActor"], "operator");
            assert_eq!(wire["nextAction"], "reconcile_effects");
            assert_eq!(wire["budget"]["requestsReserved"], 3);
            assert_eq!(wire["budget"]["toolsReserved"], 2);
        }
    }
}
