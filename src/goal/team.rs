//! The opt-in Workboard/one-group intersection. The parent owns the only
//! writer. Child snapshots are evidence, and the independent reviewer owns
//! the Workboard decision.

use super::{artifact, Issue, IssueState, McpHost, Submission, WorkboardGoal, WorkboardGoalConfig};
use crate::config::{ClientMcpMode, Config, McpServerConfig, McpSource, McpTransport};
use crate::error::HarnessError;
use crate::instructions::sha256_hex;
use crate::journal::{is_harness_id, Record};
use crate::policy::ApprovalMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub(crate) const NO_RETRY: &str = "goal_team_reconciliation_required: this one-admission Workboard team cannot resume or /retry. Inspect the original group, charges, and Workboard receipts before authorizing other work.";
pub(crate) const ADVISORY_INCOMPLETE: &str = "goal_team_evidence_missing: the advisory reviewer did not return a complete nonblank response; inspect the original group before authorizing other work";
const FILE_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "list_dir",
    "search_files",
];
const WRITER: &str = "workboard_execute";

fn invalid(reason: impl Into<String>) -> HarnessError {
    HarnessError::Config(reason.into())
}

pub(crate) fn refuse_resume(records: &[Record]) -> Result<(), HarnessError> {
    if records
        .iter()
        .any(|record| matches!(record, Record::GoalTeamBound { .. }))
    {
        return Err(HarnessError::SessionInvalid(NO_RETRY.into()));
    }
    Ok(())
}

pub(crate) fn validate(config: &Config, goal: &WorkboardGoalConfig) -> Result<(), HarnessError> {
    let group = config
        .delegation
        .as_ref()
        .filter(|d| d.enabled && d.group.is_some())
        .ok_or_else(|| {
            invalid("goal.delegate_group requires the operator's enabled native group")
        })?;
    if !goal.wait_for_review
        || goal.artifact_paths.is_empty()
        || goal.independent_reviewer.is_some()
        || config.limits.max_turns == 0
        || config.grants.workspace.is_none()
        || config.trusted_launch.is_some()
        || config.memory.is_some()
        || config.a2a.enabled
        || !config.a2a_peers.is_empty()
        || !config.skills.roots.is_empty()
        || config.acp.client_mcp_servers != ClientMcpMode::Deny
        || config.acp.steering
        || !config.acp.model_choices.is_empty()
        || !config
            .grants
            .tools
            .iter()
            .any(|name| name == "delegate_group")
        || config
            .grants
            .tools
            .iter()
            .any(|name| name != "delegate_group" && !FILE_TOOLS.contains(&name.as_str()))
        || group
            .tools
            .iter()
            .any(|name| !FILE_TOOLS.contains(&name.as_str()))
    {
        return Err(invalid("goal.delegate_group requires foreground review, exact artifacts, scoped file grants, and only the existing one-group grant"));
    }
    writer(config, goal)?;
    Ok(())
}

fn writer<'a>(
    config: &'a Config,
    goal: &WorkboardGoalConfig,
) -> Result<&'a McpServerConfig, HarnessError> {
    let [writer] = config.mcp_servers.as_slice() else {
        return Err(invalid(
            "goal.delegate_group requires exactly one native Workboard server",
        ));
    };
    if goal.writer_mcp_server.as_deref() != Some(writer.name.as_str())
        || goal
            .writer_origin
            .as_deref()
            .and_then(|origin| reqwest::Url::parse(origin).ok())
            != Some(goal.endpoint()?)
        || writer.transport != McpTransport::Stdio
        || writer.source != McpSource::Operator
        || writer.env_pass.as_slice() != ["WORKBOARD_API_KEY"]
        || !writer.env.is_empty()
        || writer.skills
        || writer.cwd.is_some()
        || writer.default_approval != ApprovalMode::Deny
        || writer.tools.len() != 1
        || writer.tools.get(WRITER) != Some(&ApprovalMode::Allow)
    {
        return Err(invalid("goal.delegate_group requires the exact bound stdio Workboard writer with only workboard_execute allowed"));
    }
    Ok(writer)
}

pub(crate) fn validate_paths(
    loaded: &crate::config::Loaded,
    goal: &WorkboardGoalConfig,
    workspace: Option<&Path>,
    home: &Path,
) -> Result<(), HarnessError> {
    let config = &loaded.config;
    let w = writer(config, goal)?;
    let current = workspace.map(Path::canonicalize).transpose()?;
    let configured = config
        .grants
        .workspace
        .as_deref()
        .map(Path::canonicalize)
        .transpose()?;
    let workspace = current
        .as_deref()
        .filter(|_| current == configured)
        .ok_or_else(|| invalid("goal.delegate_group requires exactly its configured workspace"))?;
    let children = config
        .delegation
        .as_ref()
        .expect("validated group")
        .children_root
        .canonicalize()?;
    let binary = native_workboard(w)?;
    let db = match w.args.as_slice() {
        [flag, db, mcp] | [mcp, flag, db] if flag == "--db" && mcp == "mcp" => Path::new(db),
        _ => {
            return Err(invalid(
                "goal.delegate_group requires Workboard arguments --db PATH mcp",
            ))
        }
    };
    if !db.is_absolute() || !db.is_file() {
        return Err(invalid(
            "goal.delegate_group requires an absolute existing Workboard database",
        ));
    }
    let disjoint = |a: &Path, b: &Path| !a.starts_with(b) && !b.starts_with(a);
    let paths = [
        binary,
        db.canonicalize()?,
        crate::resolved(home),
        crate::resolved(&loaded.config_file),
    ];
    let instructions = config
        .agent
        .instructions_files
        .iter()
        .map(|path| crate::resolved(&loaded.config_dir.join(path)));
    for control in paths.into_iter().chain(instructions) {
        if !disjoint(workspace, &control) || !disjoint(&children, &control) {
            return Err(invalid(
                "goal.delegate_group requires control paths outside both work scopes",
            ));
        }
    }
    Ok(())
}

fn native_workboard(writer: &McpServerConfig) -> Result<PathBuf, HarnessError> {
    let missing = || {
        invalid("goal.delegate_group requires an absolute native soulsteads-workboard executable")
    };
    let path = writer
        .command
        .as_deref()
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .ok_or_else(missing)?
        .canonicalize()?;
    let mut executable = std::fs::File::open(&path)?;
    let metadata = executable.metadata()?;
    let mut magic = [0; 4];
    if path.file_name().and_then(|name| name.to_str()) != Some("soulsteads-workboard")
        || !metadata.is_file()
        || metadata.mode() & 0o6000 != 0
        || executable.read_exact(&mut magic).is_err()
        || !matches!(
            magic,
            [127, b'E', b'L', b'F'] | [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe]
        )
    {
        return Err(missing());
    }
    Ok(path)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Evidence {
    reference: String,
    summary: String,
}

pub(crate) struct Run {
    stage: Stage,
    evidence: Option<[Evidence; 2]>,
}

enum Stage {
    Initial(i64),
    Submitted(Submission),
    Rejected(Submission, i64),
    Reopened(i64),
    Replacement(Submission),
}

pub(crate) enum Mutation {
    Submit { next: i64, artifact: Value },
    Reopen { next: i64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Read,
    Submit,
    Reopen,
}

const WRITER_SCOPE: &str = "goal_team_writer_scope: only an exact assigned epic read, initial submit, independent rejection reopen, or replacement submit is permitted";

fn scoped_operation(args: &Value, epic: &str) -> Result<Operation, &'static str> {
    if args["key"] != epic {
        return Err(WRITER_SCOPE);
    }
    let (operation, allowed): (_, &[&str]) = match args["op"].as_str() {
        Some("issue_get") => (Operation::Read, &["op", "key"]),
        Some("issue_submit") => (
            Operation::Submit,
            &[
                "op",
                "key",
                "expected_revision",
                "summary",
                "evidence",
                "artifact",
            ],
        ),
        Some("issue_transition") if args["state"] == "in_progress" => (
            Operation::Reopen,
            &["op", "key", "expected_revision", "state"],
        ),
        _ => return Err(WRITER_SCOPE),
    };
    if args
        .as_object()
        .ok_or(WRITER_SCOPE)?
        .keys()
        .any(|key| !allowed.contains(&key.as_str()))
    {
        return Err(WRITER_SCOPE);
    }
    Ok(operation)
}

impl WorkboardGoal {
    async fn team_issue(
        &self,
        writer: Option<&McpHost>,
        cancel: &CancellationToken,
    ) -> Result<Issue, &'static str> {
        let key = self.viewer_key()?;
        let issue = self.detail(&self.config.epic, &key).await?.issue;
        if !self.is_team_issue(&issue) {
            return Err(
                "goal_review_authority_lost: exact assigned Workboard issue or lease changed",
            );
        }
        self.corroborate_issue(&issue, writer, cancel).await?;
        Ok(issue)
    }

    fn is_team_issue(&self, issue: &Issue) -> bool {
        issue.key == self.config.epic
            && issue.project == self.config.project
            && issue.created_at == self.config.created_at
            && issue.kind == "epic"
            && issue.parent.is_none()
            && issue.assignee.as_deref() == Some(&self.config.worker)
            && issue.lease.is_none()
    }

    pub(crate) async fn admit_team(
        &self,
        writer: Option<&McpHost>,
        cancel: &CancellationToken,
    ) -> Result<Run, &'static str> {
        let issue = self.team_issue(writer, cancel).await?;
        if !open(&issue) {
            return Err("goal_review_authority_lost: a new team requires an exact in-progress assignment before its first submission");
        }
        Ok(Run {
            stage: Stage::Initial(issue.revision),
            evidence: None,
        })
    }
}

fn open(issue: &Issue) -> bool {
    issue.revision > 0
        && issue.state == IssueState::InProgress
        && issue.submission.is_none()
        && issue.review.is_none()
}

impl Run {
    pub(crate) async fn permit_group(
        &self,
        goal: &WorkboardGoal,
        writer: Option<&McpHost>,
        cancel: &CancellationToken,
    ) -> Result<(), &'static str> {
        let Stage::Initial(revision) = self.stage else {
            return Err("goal_team_group_already_reserved: no second native group is permitted");
        };
        if self.evidence.is_some() {
            return Err("goal_team_group_already_reserved: no second native group is permitted");
        }
        let issue = goal.team_issue(writer, cancel).await?;
        if !open(&issue) || issue.revision != revision {
            return Err("goal_review_authority_lost: the original group assignment changed");
        }
        Ok(())
    }

    pub(crate) fn accept_group(
        &mut self,
        session: &str,
        attempt: &str,
        output: &str,
        paths: &[String],
    ) -> Result<(), &'static str> {
        const MISSING: &str = "goal_team_evidence_missing: the one group lacks two confirmed contributions and a completed advisory review";
        let result: Value = serde_json::from_str(output).map_err(|_| MISSING)?;
        let id = result["group_id"]
            .as_str()
            .filter(|id| is_harness_id(id))
            .ok_or(MISSING)?;
        let workers = result["workers"].as_array().ok_or(MISSING)?;
        let [left, right] = workers.as_slice() else {
            return Err(MISSING);
        };
        let advisory = &result["reviewer"];
        if advisory["reason"] == ADVISORY_INCOMPLETE {
            return Err(ADVISORY_INCOMPLETE);
        }
        if result["status"] != "reviewed"
            || result["parent_session"] != session
            || result["parent_attempt"] != attempt
            || advisory["child_status"] != "completed"
            || advisory["effects_unknown"] != false
            || advisory["group_id"] != id
        {
            return Err(MISSING);
        }
        if advisory["summary"]
            .as_str()
            .is_none_or(|text| text.trim().is_empty())
        {
            return Err(ADVISORY_INCOMPLETE);
        }
        let collect = |worker: &Value, role: &str| -> Result<(String, Evidence), &'static str> {
            let owner = worker["child_session"]
                .as_str()
                .filter(|id| is_harness_id(id))
                .ok_or(MISSING)?;
            if owner == session
                || worker["role"] != role
                || worker["group_id"] != id
                || worker["parent_session"] != session
                || worker["parent_attempt"] != attempt
                || worker["child_status"] != "completed"
                || worker["effects_unknown"] != false
            {
                return Err(MISSING);
            }
            let items = worker["artifacts"].as_array().ok_or(MISSING)?;
            if items.len() != paths.len() {
                return Err(MISSING);
            }
            let mut manifest = Vec::with_capacity(paths.len());
            for (path, item) in paths.iter().zip(items) {
                let bytes = item["content"].as_str().ok_or(MISSING)?.as_bytes();
                let digest = sha256_hex(bytes);
                if item["path"] != *path
                    || item["sha256"] != digest
                    || item["bytes"].as_u64() != Some(bytes.len() as u64)
                {
                    return Err(MISSING);
                }
                manifest.push((path, digest));
            }
            let digest = sha256_hex(&serde_json::to_vec(&manifest).map_err(|_| MISSING)?);
            Ok((
                owner.into(),
                Evidence {
                    reference: format!("harness-group:{id}/{role}"),
                    summary: format!("session {owner}; snapshot manifest sha256:{digest}"),
                },
            ))
        };
        let (left_id, left) = collect(left, "worker_1")?;
        let (right_id, right) = collect(right, "worker_2")?;
        let reviewer = result["reviewer"]["child_session"]
            .as_str()
            .filter(|id| is_harness_id(id))
            .ok_or(MISSING)?;
        if left_id == right_id || [session, left_id.as_str(), right_id.as_str()].contains(&reviewer)
        {
            return Err(MISSING);
        }
        self.evidence = Some([left, right]);
        Ok(())
    }

    pub(super) fn submission(&self) -> Option<Submission> {
        match &self.stage {
            Stage::Submitted(submission)
            | Stage::Rejected(submission, _)
            | Stage::Replacement(submission) => Some(submission.clone()),
            _ => None,
        }
    }

    pub(super) fn selected_correction(&mut self, revision: i64) -> Result<(), &'static str> {
        match &self.stage {
            Stage::Submitted(submission) => self.stage = Stage::Rejected(submission.clone(), revision),
            Stage::Replacement(_) => return Err("goal_team_correction_exhausted: review rejected the one replacement; the operator owns reconciliation"),
            _ => return Err("goal_team_evidence_missing: the original submission is not available for correction"),
        }
        Ok(())
    }

    /// Authorize and normalize model-supplied arguments before sending any
    /// writer call. Operator configuration fixes evidence and artifact scope.
    pub(crate) async fn prepare(
        &self,
        goal: &WorkboardGoal,
        writer: Option<&McpHost>,
        args: &mut Value,
        cancel: &CancellationToken,
    ) -> Result<Option<Mutation>, &'static str> {
        let operation = scoped_operation(args, &goal.config.epic)?;
        let issue = goal.team_issue(writer, cancel).await?;
        if operation == Operation::Read {
            return Ok(None);
        }
        if args["expected_revision"].as_i64() != Some(issue.revision) {
            return Err("goal_evidence_stale: the model did not select the exact current Workboard revision");
        }
        let next = issue.revision.checked_add(1).ok_or(WRITER_SCOPE)?;
        match (operation, &self.stage) {
            (Operation::Submit, Stage::Initial(revision) | Stage::Reopened(revision))
                if issue.revision == *revision && open(&issue) =>
            {
                let evidence = self.evidence.as_ref().ok_or("goal_team_evidence_missing: two confirmed contributions are required before submission")?;
                if !args["summary"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
                {
                    return Err(WRITER_SCOPE);
                }
                let workspace = goal.artifact_workspace.clone().ok_or(WRITER_SCOPE)?;
                let artifact =
                    artifact::capture(workspace, goal.config.artifact_paths.clone(), cancel)
                        .await?;
                args["evidence"] = json!(evidence);
                args["artifact"] = artifact.clone();
                Ok(Some(Mutation::Submit { next, artifact }))
            }
            (Operation::Reopen, Stage::Rejected(submission, revision))
                if issue.revision == *revision
                    && issue.state == IssueState::InReview
                    && issue.submission.as_ref() == Some(submission)
                    && issue.review.as_ref().is_some_and(|review| {
                        !review.approved
                            && review.actor != submission.actor
                            && review.submission_id == submission.id
                    }) =>
            {
                Ok(Some(Mutation::Reopen { next }))
            }
            _ => Err(WRITER_SCOPE),
        }
    }

    pub(crate) fn confirm(
        &mut self,
        goal: &WorkboardGoal,
        mutation: Mutation,
        output: &str,
    ) -> Result<(), &'static str> {
        const UNKNOWN: &str = "goal_team_write_unconfirmed: inspect the exact Workboard effect; no automatic redispatch";
        let issue = super::issue_output(output)
            .filter(|issue| goal.is_team_issue(issue))
            .ok_or(UNKNOWN)?;
        self.stage = match mutation {
            Mutation::Reopen { next } if issue.revision == next && open(&issue) => {
                Stage::Reopened(next)
            }
            Mutation::Submit { next, artifact }
                if issue.revision == next
                    && issue.state == IssueState::InReview
                    && issue.review.is_none() =>
            {
                let submission = issue
                    .submission
                    .filter(|submission| {
                        is_harness_id(&submission.id)
                            && submission.actor == goal.config.worker
                            && submission.revision == Some(next)
                            && submission.artifact.as_ref() == Some(&artifact)
                            && self
                                .evidence
                                .as_ref()
                                .is_some_and(|e| submission.evidence.as_slice() == e)
                    })
                    .ok_or(UNKNOWN)?;
                match self.stage {
                    Stage::Initial(_) => Stage::Submitted(submission),
                    Stage::Reopened(_) => Stage::Replacement(submission),
                    _ => return Err(UNKNOWN),
                }
            }
            _ => return Err(UNKNOWN),
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_epic_and_three_operations_are_within_the_writer_grant() {
        let epic = "DEMO-27";
        for args in [
            json!({"op":"issue_get","key":"DEMO-28"}),
            json!({"op":"issue_list","key":epic}),
            json!({"op":"issue_assign","key":epic}),
            json!({"op":"issue_review","key":epic}),
            json!({"op":"issue_transition","key":epic,"state":"done","expected_revision":17}),
            json!({"op":"issue_transition","key":epic,"state":"in_progress","lease_token":"synthetic"}),
            json!({"op":"issue_submit","key":epic,"worker":"another"}),
            json!({"op":"api_key_create","key":epic}),
        ] {
            assert_eq!(scoped_operation(&args, epic), Err(WRITER_SCOPE));
        }
        assert_eq!(
            scoped_operation(&json!({"op":"issue_get","key":epic}), epic),
            Ok(Operation::Read)
        );
        assert_eq!(
            scoped_operation(&json!({"op":"issue_submit","key":epic}), epic),
            Ok(Operation::Submit)
        );
        assert_eq!(
            scoped_operation(
                &json!({"op":"issue_transition","key":epic,"state":"in_progress"}),
                epic
            ),
            Ok(Operation::Reopen)
        );
    }

    #[test]
    fn evidence_requires_two_distinct_exact_snapshots_and_advisory_return() {
        let id = || uuid::Uuid::new_v4().to_string();
        let (parent, attempt, group) = (id(), id(), id());
        let worker = |role, artifact: &str| {
            json!({"role":role,"child_session":id(),"group_id":group,"parent_session":parent,
                "parent_attempt":attempt,"child_status":"completed","effects_unknown":false,
                "artifacts":[{"path":"draft.txt","bytes":artifact.len(),"content":artifact,
                    "sha256":sha256_hex(artifact.as_bytes())}]})
        };
        let result = json!({"status":"reviewed","parent_session":parent,"parent_attempt":attempt,"group_id":group,
            "workers":[worker("worker_1","draft"),worker("worker_2","test")],
            "reviewer":{"child_session":id(),"group_id":group,"child_status":"completed","effects_unknown":false,"summary":"The implementation needs changes."}});
        let mut team = Run {
            stage: Stage::Initial(17),
            evidence: None,
        };
        let paths = ["draft.txt".into()];
        for summary in [Value::Null, json!(""), json!(" \t\n")] {
            let mut incomplete = result.clone();
            incomplete["reviewer"]["summary"] = summary;
            assert_eq!(
                team.accept_group(&parent, &attempt, &incomplete.to_string(), &paths),
                Err(ADVISORY_INCOMPLETE),
            );
        }
        let mut stopped = result.clone();
        stopped["status"] = json!("partial");
        stopped["reviewer"]["child_status"] = json!("blocked");
        stopped["reviewer"]["reason"] = json!(ADVISORY_INCOMPLETE);
        assert_eq!(
            team.accept_group(&parent, &attempt, &stopped.to_string(), &paths),
            Err(ADVISORY_INCOMPLETE),
        );
        let mut changed = result.clone();
        changed["workers"][0]["artifacts"][0]["content"] = json!("forged");
        assert!(team
            .accept_group(&parent, &attempt, &changed.to_string(), &paths)
            .is_err());
        let mut duplicate = result.clone();
        duplicate["workers"][1]["child_session"] = duplicate["workers"][0]["child_session"].clone();
        assert!(team
            .accept_group(&parent, &attempt, &duplicate.to_string(), &paths)
            .is_err());
        let mut unconfirmed = result.clone();
        unconfirmed["reviewer"]["effects_unknown"] = json!(true);
        assert!(team
            .accept_group(&parent, &attempt, &unconfirmed.to_string(), &paths)
            .is_err());
        assert!(team.evidence.is_none());
        team.accept_group(&parent, &attempt, &result.to_string(), &paths)
            .unwrap();
        assert!(team.evidence.unwrap()[1].reference.ends_with("/worker_2"));
    }
}
