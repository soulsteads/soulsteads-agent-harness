//! Goal mode verifies operator-selected evidence without granting tools.
mod local;

use crate::error::HarnessError;
use local::{LocalArtifact, LocalArtifactConfig};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::{collections::BTreeMap, time::Duration};

const BODY_LIMIT: usize = 512 * 1024;
const MAX_READS: usize = 16;
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The engine can complete, continue with a concrete instruction, or pause.
#[derive(Debug, PartialEq, Eq)]
pub enum GoalDecision {
    Finish,
    Continue { next_step: String },
    Pause { reason: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum GoalConfig {
    Workboard(WorkboardGoalConfig),
    LocalArtifact(LocalArtifactConfig),
}

pub(crate) fn local_goal_file_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "write_file" | "edit_file" | "list_dir" | "search_files"
    )
}

impl GoalConfig {
    pub(crate) fn independent_reviewer(&self) -> Option<&str> {
        match self {
            Self::Workboard(config) => config.independent_reviewer.as_deref(),
            Self::LocalArtifact(_) => None,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), HarnessError> {
        match self {
            Self::Workboard(config) => config.validate(),
            Self::LocalArtifact(config) => config.validate(),
        }
    }

    pub(crate) fn identity(&self) -> String {
        match self {
            Self::Workboard(config) => config.identity(),
            Self::LocalArtifact(config) => config.identity(),
        }
    }
}

#[derive(Clone)]
pub enum GoalVerifier {
    Workboard(WorkboardGoal),
    LocalArtifact(LocalArtifact),
}

impl GoalVerifier {
    pub(crate) fn new(
        config: GoalConfig,
        workspace: Option<Arc<crate::tools::Workspace>>,
    ) -> Result<Self, HarnessError> {
        Ok(match config {
            GoalConfig::Workboard(config) => Self::Workboard(WorkboardGoal::new(config)?),
            GoalConfig::LocalArtifact(config) => Self::LocalArtifact(LocalArtifact::new(
                config,
                workspace.ok_or_else(|| {
                    HarnessError::Config(
                        "a local goal requires a configured file-tool workspace".into(),
                    )
                })?,
            )),
        })
    }

    pub(crate) fn identity(&self) -> String {
        match self {
            Self::Workboard(goal) => goal.identity(),
            Self::LocalArtifact(goal) => goal.identity(),
        }
    }

    pub(crate) fn completion_reason(&self) -> &'static str {
        match self {
            Self::Workboard(_) => {
                "goal_verified_done: Workboard epic has an approved independent review"
            }
            Self::LocalArtifact(_) => {
                "goal_verified_done: local artifact matches the operator-pinned digest"
            }
        }
    }

    pub(crate) async fn check(&self, state: &mut GoalState) -> GoalDecision {
        match self {
            Self::Workboard(goal) => goal.check(state).await,
            Self::LocalArtifact(goal) => {
                let (decision, digest) = goal.check().await;
                state.local_sha256 = digest;
                decision
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkboardGoalConfig {
    pub url: String,
    pub viewer_key_env: String,
    pub project: String,
    pub epic: String,
    pub created_at: i64,
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_reviewer: Option<String>,
}

fn safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

impl WorkboardGoalConfig {
    fn endpoint(&self) -> Result<Url, HarnessError> {
        let invalid = || {
            HarnessError::Config(
                "goal.url must name a Workboard origin (HTTPS, or HTTP on a loopback IP)".into(),
            )
        };
        let url = Url::parse(&self.url).map_err(|_| invalid())?;
        let local = url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|addr| addr.is_loopback())
        });
        if !(url.scheme() == "https" || (url.scheme() == "http" && local))
            || url.host().is_none()
            || url.path() != "/"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        Ok(url)
    }

    pub(crate) fn validate(&self) -> Result<(), HarnessError> {
        self.endpoint()?;
        if !safe_id(&self.project)
            || !self
                .epic
                .strip_prefix(&format!("{}-", self.project))
                .is_some_and(|n| {
                    !n.is_empty() && n.len() <= 18 && n.bytes().all(|c| c.is_ascii_digit())
                })
            || !safe_id(&self.worker)
            || !safe_id(&self.viewer_key_env)
            || self.created_at <= 0
        {
            return Err(HarnessError::Config("goal requires an exact project, epic key, positive epic created_at, worker, and viewer_key_env".into()));
        }
        Ok(())
    }

    pub(crate) fn identity(&self) -> String {
        format!(
            "goal:v1:{}",
            crate::instructions::sha256_hex(
                &serde_json::to_vec(self).expect("goal config serializes")
            )
        )
    }
}

#[derive(Clone)]
pub struct WorkboardGoal {
    config: WorkboardGoalConfig,
    endpoint: Url,
    client: Client,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GoalState {
    revisions: BTreeMap<String, (i64, IssueState)>,
    last_step: Option<(String, i64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum IssueState {
    Backlog,
    Ready,
    InProgress,
    Blocked,
    InReview,
    Done,
    Canceled,
}

#[derive(Deserialize)]
struct Issue {
    key: String,
    project: String,
    kind: String,
    state: IssueState,
    parent: Option<String>,
    assignee: Option<String>,
    revision: i64,
    created_at: i64,
    review: Option<Review>,
    submission: Option<Submission>,
}

#[derive(Deserialize)]
struct Review {
    approved: bool,
    actor: String,
    submission_id: String,
}

#[derive(Deserialize)]
struct Submission {
    id: String,
    actor: String,
}

#[derive(Deserialize)]
struct Detail {
    issue: Issue,
    children: Vec<Issue>,
    blockers: Vec<String>,
}

impl WorkboardGoal {
    pub(crate) fn new(config: WorkboardGoalConfig) -> Result<Self, HarnessError> {
        let endpoint = config.endpoint()?;
        crate::tls::ensure_provider();
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(CHECK_TIMEOUT)
            .build()
            .map_err(|_| HarnessError::Config("could not initialize Workboard verifier".into()))?;
        Ok(Self {
            config,
            endpoint,
            client,
        })
    }

    /// Stable binding identifier. It never includes the viewer credential.
    pub fn identity(&self) -> String {
        self.config.identity()
    }

    pub(crate) async fn check(&self, state: &mut GoalState) -> GoalDecision {
        let Ok(key) = std::env::var(&self.config.viewer_key_env) else {
            return pause("goal_permission_required: Workboard dashboard viewer key is unset");
        };
        if !key.starts_with("wbv_") || key.len() < 5 {
            return pause("goal_permission_required: configure a Workboard dashboard viewer key, not a worker or admin key");
        }
        match tokio::time::timeout(CHECK_TIMEOUT, self.inspect(&key, state)).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(reason)) => pause(reason),
            Err(_) => pause("goal_evidence_unavailable: Workboard read timed out"),
        }
    }

    async fn detail(&self, key: &str, token: &str) -> Result<Detail, &'static str> {
        const UNAVAILABLE: &str =
            "goal_evidence_unavailable: Workboard did not provide a fresh valid read";
        if !safe_id(key) {
            return Err(UNAVAILABLE);
        }
        let url = self
            .endpoint
            .join(&format!("api/issues/{key}"))
            .map_err(|_| UNAVAILABLE)?;
        let mut result = self
            .client
            .get(url)
            .bearer_auth(token)
            .header(reqwest::header::CACHE_CONTROL, "no-cache, no-store")
            .send()
            .await
            .map_err(|_| UNAVAILABLE)?;
        if matches!(result.status().as_u16(), 401 | 403) {
            return Err("goal_permission_required: Workboard refused the viewer key");
        }
        if result.status() != reqwest::StatusCode::OK
            || result.headers().contains_key("idempotent-replayed")
            || result
                .headers()
                .get_all(reqwest::header::AGE)
                .iter()
                .any(|age| age.as_bytes() != b"0")
            || result
                .content_length()
                .is_some_and(|len| len > BODY_LIMIT as u64)
        {
            return Err(UNAVAILABLE);
        }
        let mut buf = Vec::new();
        while let Some(chunk) = result.chunk().await.map_err(|_| UNAVAILABLE)? {
            if chunk.len() > BODY_LIMIT - buf.len() {
                return Err(UNAVAILABLE);
            }
            buf.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&buf).map_err(|_| UNAVAILABLE)
    }

    async fn inspect(
        &self,
        token: &str,
        state: &mut GoalState,
    ) -> Result<GoalDecision, &'static str> {
        const WRONG: &str = "goal_wrong_identity: Workboard did not return the selection";
        let Detail {
            issue, children, ..
        } = self.detail(&self.config.epic, token).await?;
        if issue.key != self.config.epic
            || issue.project != self.config.project
            || issue.kind != "epic"
            || issue.created_at != self.config.created_at
            || issue.parent.is_some()
        {
            return Err(WRONG);
        }
        state.verify(&issue)?;
        match issue.state {
            IssueState::Done => {
                if !matches!((&issue.submission, &issue.review), (Some(submission), Some(review))
                    if review.approved && submission.id == review.submission_id
                        && submission.actor != review.actor
                        && issue.assignee.as_deref() != Some(review.actor.as_str()))
                {
                    return Err(
                        "goal_evidence_unavailable: done epic has no matching independent approval",
                    );
                }
                return Ok(GoalDecision::Finish);
            }
            IssueState::Canceled => {
                return Err("goal_canceled: selected Workboard epic was canceled")
            }
            IssueState::InReview => return Err(
                "goal_awaiting_review: selected Workboard epic needs independent review or closure",
            ),
            IssueState::Blocked => return Err("goal_blocked: selected Workboard epic is blocked"),
            _ => {}
        }
        // Workboard allows story/task/bug/spike under an epic and only subtasks
        // beneath those. Parent and exact issue checks prevent unrelated work.
        let mut pending: std::collections::VecDeque<_> = children
            .into_iter()
            .map(|c| (c, issue.key.clone(), false))
            .collect();
        let mut awaiting_review = false;
        for _ in 0..MAX_READS {
            let Some((child, parent, subtask)) = pending.pop_front() else {
                break;
            };
            if child.project != self.config.project
                || child.parent.as_deref() != Some(parent.as_str())
                || if subtask {
                    child.kind != "subtask"
                } else {
                    !matches!(child.kind.as_str(), "story" | "task" | "bug" | "spike")
                }
            {
                return Err(WRONG);
            }
            if child.state == IssueState::InReview {
                awaiting_review = true;
                continue;
            }
            if matches!(
                child.state,
                IssueState::Done | IssueState::Canceled | IssueState::Blocked
            ) {
                continue;
            }
            let Detail {
                issue: current,
                blockers,
                children,
            } = self.detail(&child.key, token).await?;
            if current.key != child.key
                || current.project != child.project
                || current.parent != child.parent
                || current.kind != child.kind
                || current.created_at != child.created_at
                || current.revision < child.revision
                || (current.revision == child.revision && current.state != child.state)
            {
                return Err(WRONG);
            }
            state.verify(&current)?;
            awaiting_review |= current.state == IssueState::InReview;
            if current.state == IssueState::Ready
                && blockers.is_empty()
                && current
                    .assignee
                    .as_deref()
                    .is_none_or(|a| a == self.config.worker)
            {
                if state.last_step.as_ref() == Some(&(current.key.clone(), current.revision)) {
                    return Err(
                        "goal_no_progress: the same actionable Workboard issue was returned again",
                    );
                }
                state.last_step = Some((current.key.clone(), current.revision));
                return Ok(GoalDecision::Continue {
                    next_step: format!("Workboard issue {} under epic {} is ready at revision {}. Use only your existing authorized tools to recheck it and take the next step as worker {}. Do not approve your own work or bypass review. If permissions are missing, stop and ask the operator.",
                        current.key, self.config.epic, current.revision, self.config.worker),
                });
            }
            if !subtask
                && matches!(
                    current.state,
                    IssueState::Ready | IssueState::InProgress | IssueState::Backlog
                )
            {
                pending.extend(children.into_iter().map(|c| (c, current.key.clone(), true)));
            }
        }
        if awaiting_review {
            return Err("goal_awaiting_review: Workboard reports work awaiting independent review");
        }
        Err("goal_no_actionable_work: no authorized actionable Workboard issue found in the bounded read")
    }
}

impl GoalState {
    fn verify(&mut self, issue: &Issue) -> Result<(), &'static str> {
        if issue.revision <= 0
            || self.revisions.get(&issue.key).is_some_and(|(n, state)| {
                issue.revision < *n || (issue.revision == *n && issue.state != *state)
            })
        {
            return Err(
                "goal_evidence_stale: Workboard returned a regressed or inconsistent revision",
            );
        }
        // In addition to the per-check cap, bound the number of identities
        // retained even if unrelated tools change the workboard over time.
        if self.revisions.len() >= 256 && !self.revisions.contains_key(&issue.key) {
            return Err("goal_evidence_unavailable: Workboard revision tracking limit reached");
        }
        self.revisions
            .insert(issue.key.clone(), (issue.revision, issue.state));
        Ok(())
    }
}

fn pause(reason: &str) -> GoalDecision {
    GoalDecision::Pause {
        reason: reason.to_owned(),
    }
}
