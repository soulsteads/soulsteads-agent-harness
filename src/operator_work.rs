//! Local project inventory. Only journal metadata and live worker receipts feed
//! this view. It does not open an engine or obtain a session writer.
use crate::{
    background::{Store, WorkReceipt, WorkWait, QUESTION_TOOL},
    config::Loaded,
    journal::{goals, Record, SessionDisplaySnapshot, SessionStore},
    HarnessError,
};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use uuid::Uuid;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    ActiveRun,
    Running,
    NeedsInput,
    NeedsApproval,
    AnswerSubmitted,
    DecisionSubmitted,
    CancelRequested,
    Interrupted,
    UnknownEffects,
    JournalNeedsInspection,
    WaitingGoal,
    BlockedGoal,
    ReceiptUnconfirmed,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Evidence {
    Journal,
    LiveWriterAndJournal,
    LiveWorkerAndJournal,
    StoppedWorkerAndJournal,
    StaleWorkerReceipt,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    RunAdmitted,
    RunStarted,
    ModelReplied,
    ApprovalRequested,
    ApprovalRecorded,
    ToolAttemptRecorded,
    ToolResultRecorded,
    CheckpointRecorded,
    GoalDispositionRecorded,
    RunFinished,
}

#[derive(Serialize)]
struct Item {
    session_id: Uuid,
    run_id: Option<Uuid>,
    task_id: Option<Uuid>,
    goal_id: Option<Uuid>,
    status: Status,
    evidence: Evidence,
    last_recorded_action: Option<Action>,
    active_tools: Vec<String>,
    last_prompt_tokens: Option<u64>,
    #[serde(skip)]
    observed_ms: u128,
    next_action: Vec<String>,
}

#[derive(Serialize)]
pub struct Report {
    version: u8,
    limited: bool,
    work: Vec<Item>,
}

impl Report {
    pub fn print(self, json: bool) -> Result<(), HarnessError> {
        if json {
            println!(
                "{}",
                serde_json::to_string(&self).map_err(std::io::Error::other)?
            );
            return Ok(());
        }
        if self.work.is_empty() {
            if self.limited {
                println!("No current work found in the available records.");
            } else {
                println!("No current work found for this project.");
            }
        }
        for item in self.work {
            let action = item
                .last_recorded_action
                .map(|value| serde_json::json!(value).as_str().unwrap().replace('_', " "))
                .unwrap_or_else(|| "none recorded".into());
            let status = serde_json::json!(item.status);
            let evidence = serde_json::json!(item.evidence);
            if let Some(task) = item.task_id {
                println!(
                    "{} · task {task} · session {}",
                    status.as_str().unwrap(),
                    item.session_id
                );
            } else {
                println!("{} · session {}", status.as_str().unwrap(), item.session_id);
            }
            println!(
                "  Evidence: {}. Last recorded action: {action}.",
                evidence.as_str().unwrap()
            );
            println!(
                "  Inspect: soulsteads-harness {}",
                item.next_action.join(" ")
            );
        }
        if self.limited {
            println!("Some work may be missing because the scan was bounded or a record was unavailable.");
        }
        Ok(())
    }
}

struct Session {
    id: Uuid,
    latest_run: Option<Uuid>,
    goal_id: Option<Uuid>,
    status: Option<Status>,
    active: bool,
    approval_decisions: BTreeSet<String>,
    question_attempts: BTreeSet<String>,
    action: Option<Action>,
    active_tools: Vec<String>,
    last_prompt_tokens: Option<u64>,
    observed_ms: u128,
}

impl Session {
    fn from_snapshot(
        snapshot: SessionDisplaySnapshot,
        loaded_tools: &[String],
    ) -> Result<Self, HarnessError> {
        let state = snapshot.state;
        let id = Uuid::parse_str(&state.session_id).map_err(|_| {
            HarnessError::SessionInvalid("work journal lacks an exact session ID".into())
        })?;
        let latest_run = snapshot
            .records
            .iter()
            .rev()
            .find_map(|(_, record)| match record {
                Record::RunAdmitted { run_id }
                | Record::RunStarted { run_id, .. }
                | Record::RunFinished { run_id, .. } => Some(run_id.as_str()),
                _ => None,
            });
        let incomplete = state.torn_tail.is_some() || state.unterminated_tail;
        let active = snapshot.writer_live
            && !incomplete
            && latest_run.is_some()
            && state.open_run.as_deref() == latest_run;
        let goal = goals::progress_iter(snapshot.records.iter().map(|(_, record)| record))?;
        let goal_id = goal
            .as_ref()
            .and_then(|goal| Uuid::parse_str(&goal.binding.goal_id).ok());
        let status = if incomplete {
            Some(Status::JournalNeedsInspection)
        } else if snapshot.writer_live {
            active.then_some(Status::ActiveRun)
        } else if state.effects_unknown() {
            Some(Status::UnknownEffects)
        } else if state.open_run.is_some()
            || state.pending_check.is_some()
            || !state.unattempted.is_empty()
        {
            Some(Status::Interrupted)
        } else {
            match goal.map(|goal| goal.disposition) {
                Some(goals::Disposition::Waiting) => Some(Status::WaitingGoal),
                Some(goals::Disposition::Blocked) => Some(Status::BlockedGoal),
                _ => None,
            }
        };
        let action = snapshot
            .records
            .iter()
            .rev()
            .find_map(|(_, record)| match record {
                Record::RunAdmitted { .. } => Some(Action::RunAdmitted),
                Record::RunStarted { .. } => Some(Action::RunStarted),
                Record::AssistantMessage { .. } => Some(Action::ModelReplied),
                Record::ApprovalRequested { .. } => Some(Action::ApprovalRequested),
                Record::ApprovalDecision { .. } => Some(Action::ApprovalRecorded),
                Record::ToolAttempt { .. } => Some(Action::ToolAttemptRecorded),
                Record::ToolResult { .. } => Some(Action::ToolResultRecorded),
                Record::CompactionFinished { .. } => Some(Action::CheckpointRecorded),
                Record::GoalDisposition { .. } => Some(Action::GoalDispositionRecorded),
                Record::RunFinished { .. } => Some(Action::RunFinished),
                _ => None,
            });
        let mut approval_decisions = BTreeSet::new();
        let mut question_attempts = BTreeSet::new();
        if let Some(run) = latest_run.filter(|_| active) {
            for (_, record) in &snapshot.records {
                if let Record::ApprovalDecision {
                    run_id, attempt_id, ..
                } = record
                {
                    if run_id == run {
                        approval_decisions.insert(attempt_id.clone());
                    }
                }
            }
            question_attempts.extend(
                state
                    .dangling
                    .iter()
                    .filter(|attempt| attempt.run_id == run && attempt.name == QUESTION_TOOL)
                    .map(|attempt| attempt.attempt_id.clone()),
            );
        }
        // Show outstanding attempts only when a writer was observed around the
        // snapshot. Do not copy arbitrary tool names out of the journal.
        let active_tools = state
            .dangling
            .iter()
            .filter(|attempt| active && Some(attempt.run_id.as_str()) == latest_run)
            .map(|attempt| {
                let name = &attempt.name;
                if matches!(
                    name.as_str(),
                    QUESTION_TOOL
                        | crate::skills::SKILL_ACTIVATE_TOOL
                        | crate::skills::SKILL_READ_TOOL
                ) || loaded_tools.iter().any(|allowed| allowed == name)
                {
                    name.clone()
                } else {
                    "other".into()
                }
            })
            .collect();
        let last_prompt_tokens = snapshot
            .records
            .iter()
            .rev()
            .find_map(|(_, record)| match record {
                Record::ModelUsage {
                    run_id,
                    check_id: None,
                    prompt_tokens,
                    ..
                } if Some(run_id.as_str()) == latest_run => Some(*prompt_tokens),
                _ => None,
            })
            .flatten();
        let latest_run = latest_run.map(Uuid::parse_str).transpose().map_err(|_| {
            HarnessError::SessionInvalid("work journal lacks an exact run ID".into())
        })?;
        Ok(Self {
            id,
            latest_run,
            goal_id,
            status,
            active,
            approval_decisions,
            question_attempts,
            action,
            active_tools,
            last_prompt_tokens,
            observed_ms: snapshot.records.last().map_or(0, |(ts, _)| *ts),
        })
    }

    fn item(
        &self,
        status: Status,
        evidence: Evidence,
        task: Option<Uuid>,
        next_action: Vec<String>,
    ) -> Item {
        Item {
            session_id: self.id,
            run_id: self.latest_run,
            task_id: task,
            goal_id: self.goal_id,
            status,
            evidence,
            last_recorded_action: self.action,
            active_tools: self.active_tools.clone(),
            last_prompt_tokens: self.last_prompt_tokens,
            observed_ms: self.observed_ms,
            next_action,
        }
    }

    fn show_session(&self) -> Vec<String> {
        vec!["show".into(), self.id.to_string()]
    }

    fn journal_item(&self, goal_status_available: bool) -> Option<Item> {
        self.status.map(|status| {
            let next_action = if goal_status_available
                && matches!(status, Status::WaitingGoal | Status::BlockedGoal)
            {
                vec!["goal-status".into(), self.id.to_string()]
            } else {
                self.show_session()
            };
            let evidence = if self.active {
                Evidence::LiveWriterAndJournal
            } else {
                Evidence::Journal
            };
            self.item(status, evidence, None, next_action)
        })
    }

    fn worker_item(
        &self,
        WorkReceipt { receipt, wait }: WorkReceipt,
        background_available: bool,
    ) -> Option<Item> {
        let run = Uuid::parse_str(receipt.progress.run_id.as_deref()?).ok()?;
        if self.latest_run != Some(run) {
            // A newer run owns the session now. Keep the old task available
            // through its own status command without showing old controls here.
            return None;
        }
        let wait_confirmed = match wait {
            // A run-bound review receipt works with optional approval
            // observation disabled. A journal decision supersedes it.
            Some(WorkWait::Approval(attempt)) => !self.approval_decisions.contains(&attempt),
            Some(WorkWait::Question(attempt)) => self.question_attempts.contains(&attempt),
            None => true,
        };
        let unconfirmed = || {
            let status = self
                .status
                .filter(|status| !matches!(status, Status::ActiveRun));
            (
                status.unwrap_or(Status::ReceiptUnconfirmed),
                Evidence::StaleWorkerReceipt,
                self.show_session(),
            )
        };
        let (status, evidence, next_action) = match receipt.status.as_str() {
            "interrupted" | "uncertain" if !self.active => (
                self.status?,
                Evidence::StoppedWorkerAndJournal,
                self.show_session(),
            ),
            "interrupted" | "uncertain" => unconfirmed(),
            name if !receipt.terminal => {
                if self.active && wait_confirmed {
                    let (status, operation) = match name {
                        "running" => (Status::Running, "status"),
                        "needs_input" => (Status::NeedsInput, "question"),
                        "needs_approval" => (Status::NeedsApproval, "status"),
                        "answer_submitted" => (Status::AnswerSubmitted, "status"),
                        "decision_submitted" => (Status::DecisionSubmitted, "status"),
                        "cancel_requested" => (Status::CancelRequested, "status"),
                        _ => return None,
                    };
                    let mut next = vec![
                        "background".into(),
                        operation.into(),
                        receipt.id.to_string(),
                    ];
                    if matches!(status, Status::NeedsApproval) {
                        next.push("--review".into());
                    }
                    if !background_available {
                        next = self.show_session();
                    }
                    (status, Evidence::LiveWorkerAndJournal, next)
                } else {
                    unconfirmed()
                }
            }
            _ => return None,
        };
        Some(self.item(status, evidence, Some(receipt.id), next_action))
    }
}

pub fn inspect(
    loaded: &Loaded,
    home: &Path,
    project: &Path,
    limit: usize,
) -> Result<Report, HarnessError> {
    let journals = SessionStore::new(home, &loaded.config.agent.id);
    let mut sessions = BTreeMap::new();
    let mut unavailable = false;
    let bounded =
        journals.visit_project_work(project, |snapshot| {
            match Session::from_snapshot(snapshot, &loaded.config.grants.tools) {
                Ok(session) => {
                    sessions.insert(session.id, session);
                }
                Err(_) => unavailable = true,
            }
        })?;
    let local_controls_available = loaded.config.trusted_launch.is_none()
        && !loaded
            .config
            .mcp_servers
            .iter()
            .any(|server| server.oauth_slot.is_some());
    let ids = sessions.keys().copied().collect();
    let (receipts, receipt_limited) = Store::new(home, loaded)?.work_receipts(&ids)?;
    let mut work = Vec::new();
    let mut covered = BTreeSet::new();
    for receipt in receipts {
        let Some(sid) = receipt
            .receipt
            .progress
            .session_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        if let Some(item) = sessions
            .get(&sid)
            .and_then(|session| session.worker_item(receipt, local_controls_available))
        {
            covered.insert(sid);
            work.push(item);
        }
    }
    work.extend(
        sessions
            .values()
            .filter(|session| !covered.contains(&session.id))
            .filter_map(|session| session.journal_item(local_controls_available)),
    );
    work.sort_unstable_by_key(|item| Reverse((item.observed_ms, item.session_id, item.task_id)));
    let limited = bounded || unavailable || receipt_limited || work.len() > limit;
    work.truncate(limit);
    Ok(Report {
        version: 1,
        limited,
        work,
    })
}
