use super::*;
use crate::goal::{GoalDecision, GoalState, WorkboardGoal};
use crate::provider::ModelResponse;

impl Engine {
    /// Evaluate the operator-selected check only at the ordinary no-tool
    /// boundary. None of the check's reads go through the model or grant tools.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn goal_boundary(
        &self,
        goal: &WorkboardGoal,
        goal_state: &mut GoalState,
        ctx: &mut Ctx<'_>,
        messages: &mut Vec<Message>,
        run_id: &str,
        resp: &ModelResponse,
        turns: u32,
        used: u32,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<StopFlow, HarnessError> {
        macro_rules! finish {
            ($status:expr, $reason:expr, $text:expr) => {
                return Ok(StopFlow::Finish(
                    self.finish(ctx, run_id, $status, $reason, $text, turns, used, None)
                        .await?,
                ))
            };
        }
        if let Some(stop) = pre_check(cancel, deadline) {
            finish!(stop_status(stop), Some(stop_reason(stop)), None);
        }
        if !ctx.uncertain.is_empty() {
            finish!(
                RunStatus::Uncertain,
                Some("goal_uncertain: unresolved tool effects prevent completion".into()),
                None
            );
        }
        let decision = if super::goal_reviewer::awaiting_read(ctx) {
            GoalDecision::Pause {
                reason: "goal_reviewer_pending: resume this goal to check the existing independent reviewer".into(),
            }
        } else if ctx.goal_permission_denied {
            GoalDecision::Pause {
                reason: "goal_permission_required: an operation was denied in this run; inspect the recorded tool result".into(),
            }
        } else if resp.finish_reason.as_deref() != Some("stop")
            || resp
                .content
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
        {
            GoalDecision::Pause {
                reason: "goal_inconclusive_reply: absent, truncated, filtered, or refused model output cannot complete a goal".into(),
            }
        } else {
            match guarded(goal.check(goal_state), cancel, deadline).await {
                Ok(decision) => {
                    ctx.journal.append(&Record::GoalEvidence {
                        observation: goal_state.clone(),
                    })?;
                    decision
                }
                Err(stop) => finish!(stop_status(stop), Some(stop_reason(stop)), None),
            }
        };
        if let Some(stop) = pre_check(cancel, deadline) {
            finish!(stop_status(stop), Some(stop_reason(stop)), None);
        }
        match decision {
            GoalDecision::Finish => {
                ctx.journal.append(&Record::GoalDecision {
                    run_id: run_id.into(),
                    decision: "finish".into(),
                    feedback: None,
                })?;
                finish!(
                    RunStatus::Completed,
                    Some(
                        "goal_verified_done: Workboard epic has an approved independent review"
                            .into()
                    ),
                    resp.content.clone()
                );
            }
            GoalDecision::Pause { reason } => {
                ctx.journal.append(&Record::GoalDecision {
                    run_id: run_id.into(),
                    decision: "pause".into(),
                    feedback: None,
                })?;
                finish!(RunStatus::Blocked, Some(reason), resp.content.clone());
            }
            GoalDecision::Continue { next_step } => {
                if !self.policy.granted_tools.iter().any(|name| {
                    ctx.registry.get(name).is_some_and(|tool| {
                        self.policy.effective_approval(name, tool.effect()) != ApprovalMode::Deny
                    })
                }) {
                    ctx.journal.append(&Record::GoalDecision {
                        run_id: run_id.into(),
                        decision: "pause".into(),
                        feedback: None,
                    })?;
                    finish!(RunStatus::Blocked, Some("goal_permission_required: no available tool is granted for further work".into()), resp.content.clone());
                }
                if self.policy.limits.turn_limit_reached(turns)
                    || used >= self.policy.limits.max_tool_calls
                {
                    finish!(
                        RunStatus::LimitExceeded,
                        Some(
                            "goal_limits: no model turn or tool call remains for the next step"
                                .into()
                        ),
                        None
                    );
                }
                let content = format!("[Harness verified goal: not complete]\n{next_step}");
                ctx.journal.append(&Record::GoalDecision {
                    run_id: run_id.into(),
                    decision: "continue".into(),
                    feedback: Some(content.clone()),
                })?;
                messages.push(Message::User { content });
                Ok(StopFlow::Continue)
            }
        }
    }
}
