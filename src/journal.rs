//! Per-agent durable session journal (JSONL, fsync per record).
//!
//! Ordering contract: a `tool_attempt` record is made durable BEFORE the tool
//! runs; the `tool_result` is appended after. An attempt without a result after
//! a crash means the effect is UNKNOWN; the engine refuses to replay it.
//! This gives at-most-once *automatic* execution of a recorded attempt; it is
//! not an exactly-once claim.
//!
//! Identity: every tool call of an assistant message is given a harness-generated
//! `attempt_id` (recorded in that `assistant_message`). Attempts and results are
//! paired on `attempt_id` only. The provider's `call_id` is data for the model
//! conversation; providers may reuse it across turns and it is never trusted
//! for pairing.
//!
//! Read vs recovery: `SessionStore::inspect` never mutates anything. Only
//! `SessionStore::open_for_run`, which requires the session's exclusive lock,
//! repairs a torn tail (preserving the removed bytes in a sidecar file). A
//! newline-terminated line or complete JSON value that cannot be decoded as a
//! record is corruption. The journal is left untouched and the session refused.

pub mod cancel_control;
pub mod catalog;
pub mod children;
pub mod compaction;
pub mod consumer;
pub mod evidence;
pub mod fork;
pub mod goal_inspection;
pub mod goals;
pub mod handoff;
pub mod jobs;
pub mod observation;
pub mod review;
pub mod stats;
pub(crate) mod workflows;

use crate::error::HarnessError;
use crate::events::now_ms;
use crate::provider::{Message, ToolCall};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

const DISPLAY_SNAPSHOT_MAX_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn is_harness_id(value: &str) -> bool {
    uuid::Uuid::try_parse(value).is_ok_and(|id| {
        id.get_variant() == uuid::Variant::RFC4122
            && id.get_version_num() == 4
            && id.hyphenated().to_string() == value
    })
}

/// A working-agent model request that still exceeded `limits.max_context_bytes`
/// after every permitted elision, so it was NOT sent (no provider request was
/// counted or made, no tool ran). Units are bytes of message content as the
/// harness measures it (text, tool-call names/arguments/ids, tool-call ids of
/// results, and serialized image parts); tool definitions, other JSON framing
/// and tokens are not counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextLimit {
    /// Which request was refused: `agent_turn` (the only bounded kind; the
    /// `before_stop` checker's own requests are not measured).
    pub request: String,
    /// The agent turn whose request was refused.
    pub turn: u32,
    /// Always `message_content_bytes`.
    pub unit: String,
    pub max_context_bytes: usize,
    /// Size of the request after elision (what would have been sent).
    pub request_bytes: usize,
    /// Older content elided before the request was still found too large.
    pub elided_messages: usize,
    pub elided_bytes: usize,
    /// Never-elided parts of the request, in bytes.
    pub system_bytes: usize,
    pub latest_user_bytes: usize,
    pub trailing_tool_results: usize,
    pub trailing_tool_bytes: usize,
    /// Everything else that cannot shrink: elision markers and the tool-call
    /// names/arguments/ids that keep calls and results paired.
    pub other_bytes: usize,
    /// What the operator can do (harness-authored text, no user content).
    pub remedy: String,
}

/// A2A-only information needed to reconstruct the submitted user message.
/// Byte ranges refer to the existing journaled `content`; no request JSON or
/// duplicate message text is retained.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A2aUserMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub text_part_boundaries: Vec<A2aTextPartBoundary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A2aTextPartBoundary {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    /// Owner-only workflow event. Older readers reject the unknown kind;
    /// ordinary readers in this build reject it before projecting any session.
    Workflow {
        event: workflows::WorkflowEvent,
    },
    GoalBound {
        binding: goals::Binding,
    },
    /// Unknown to older readers, which reject this complete record before
    /// they can open a legacy runner or report a misleading allowance.
    GoalTeamBound {
        binding: goals::Binding,
        delegation_sha256: String,
    },
    GoalReviewerDispatchReserved {
        dispatch: goals::ReviewerDispatch,
    },
    GoalReviewerReceipt {
        receipt: goals::ReviewerReceipt,
    },
    GoalReviewerReadReserved {
        ordinal: u32,
    },
    GoalReviewerObserved {
        attempt_id: String,
        state: String,
    },
    GoalEvidence {
        observation: crate::goal::GoalState,
    },
    GoalReserved {
        resource: goals::Resource,
        ordinal: u32,
    },
    GoalDisposition {
        disposition: goals::Disposition,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<goals::Reason>,
    },
    /// Immutable aggregate allowance, persisted before any parent/child call.
    DelegationEnvelope {
        policy_sha256: String,
        max_requests: u32,
        max_tools: u32,
        deadline_ms: u64,
    },
    /// Reservation before dispatch; failures/cancellation never refund it.
    DelegationCharge {
        session_id: String,
        run_id: String,
        resource: String,
        ordinal: u32,
    },
    ProviderDispatch {
        session_id: String,
        run_id: String,
        ordinal: u32,
        status: String,
    },
    /// On the shared root journal, account the checkpoint separately from
    /// local summary text (the latter may live in an owned child's journal).
    DelegationCheckpointUsage {
        checkpoint_id: String,
        session_id: String,
        run_id: String,
        ordinal: u32,
        finished: bool,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
    },
    GroupState {
        parent_attempt: String,
        group_id: String,
        status: String,
        details: serde_json::Value,
    },
    ChildStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        parent_session: String,
        parent_attempt: String,
        task_id: String,
        child_session: String,
        child_agent: String,
        home: String,
        workspace: String,
        requests_remaining: u32,
        tools_remaining: u32,
        deadline_ms: u64,
    },
    ChildLifecycle {
        parent_attempt: String,
        task_id: String,
        control_attempt: Option<String>,
        state: String,
        details: serde_json::Value,
    },
    ChildFinished {
        parent_attempt: String,
        task_id: String,
        result: serde_json::Value,
    },
    ChildModelResponse {
        session_id: String,
        response: serde_json::Value,
    },
    /// Background command job lifecycle (`started`, `cancel_requested`,
    /// `exited`, `joined`, `owner_closed`, `reconciled_unknown`). A job with
    /// `started` but neither `exited` nor `reconciled_unknown` has an UNKNOWN
    /// outcome: a later run refuses until its start attempt is acknowledged,
    /// and it is never relaunched.
    CommandJob {
        run_id: String,
        job_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        control_attempt: Option<String>,
        state: String,
        details: serde_json::Value,
    },
    /// Completion notification of a background command job (NH3-B06,
    /// end-of-round injection). `injected`: written durably at the top-of-loop
    /// checkpoint BEFORE the model request that carries `content` (a harness
    /// notification in a user-role message; replay reconstructs it exactly).
    /// `rejected`: the job had exited but the run ended before it could be
    /// injected; nothing was shown to the model. At most one record per job.
    JobNotification {
        run_id: String,
        job_id: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default)]
        details: serde_json::Value,
    },
    /// Operator follow-up delivered through the session inbox (NH3-B07a).
    /// `injected`: written durably at the top-of-loop checkpoint BEFORE the
    /// model request that carries `content` (a user-role message with a
    /// distinct harness prefix; replay reconstructs it exactly).
    /// `rejected`: never shown to the model (malformed, oversize, wrong
    /// session, duplicate id, or `owner_run_ended`). `cancelled`: drained while
    /// the run's cancellation was already requested. `queued` is part of the
    /// vocabulary but is acknowledged to the sender only: enqueue never writes
    /// the journal. Terminal states are final per `followup_id`.
    FollowUp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        followup_id: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default)]
        details: serde_json::Value,
    },
    ChildOf {
        parent_session: String,
        parent_attempt: String,
        task_id: String,
    },
    /// Provider-reported usage of ONE successful model response (the working
    /// agent, or a `before_stop` checker when `check_id` is set). Missing usage
    /// is recorded as `null`, never as zero. Written before the response is
    /// acted on. See `crate::usage`.
    ModelUsage {
        run_id: String,
        /// Request ordinal within the run.
        ordinal: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "crate::provider::UsageDetails::is_empty"
        )]
        details: crate::provider::UsageDetails,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        served_model: Option<String>,
    },
    /// One change to the session task checklist (`task_list` tool), appended by
    /// the harness itself before the tool result. The current list is the replay
    /// of these records (`crate::tasks`); never taken from summary text.
    TaskEvent {
        run_id: String,
        /// `add` or `update`.
        op: String,
        task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// Attempt ids cited for `status = done`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<String>,
    },
    /// Selected working request history, recorded only for compacted sessions.
    /// Run-local memory tool payloads and remote skills are omitted. System
    /// instructions remain current and are recorded by hash.
    CompactionUsed {
        run_id: String,
        turn: u32,
        selection: compaction::Selection,
        system_sha256: String,
        messages: Vec<Message>,
        messages_sha256: String,
    },
    /// Reservation charged durably before the single tool-free summary call.
    CompactionStarted {
        request: compaction::Reservation,
    },
    /// A summary completion is never a task/run completion.
    CompactionFinished {
        result: compaction::Completion,
    },
    SessionStarted {
        agent_id: String,
        session_id: String,
        provider: String,
        #[serde(default)]
        endpoint_sha256: String,
        model: String,
        #[serde(default)]
        system_sha256: String,
        instructions: Vec<(String, String)>,
        /// Canonical workspace the file tools were confined to (None = no
        /// workspace granted). Absent in journals written before M2.
        #[serde(default)]
        workspace: Option<String>,
        /// ACP project association when there is no workspace grant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        acp_cwd: Option<String>,
        /// Local project for a tool-free CLI chat. Never a workspace grant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_project: Option<String>,
        /// Sorted granted tool names. Absent in journals written before M2.
        #[serde(default)]
        tools: Option<Vec<String>>,
    },
    /// Provenance only: no inherited tool authority, job, or active run.
    SessionForked {
        lineage: fork::Lineage,
    },
    /// Inherited, admitted conversation data; never an executable tool attempt.
    ForkContext {
        message: Message,
    },
    /// Operator-reviewed text from a different installation. Never a run,
    /// model result, workspace grant or outstanding tool attempt.
    HandoffImported {
        handoff: handoff::Handoff,
    },
    /// Independent review evidence is never an executable tool or approval.
    ParallelReview {
        event: review::Event,
    },
    /// Operator explicitly allowed a changed instruction set on resume.
    InstructionsChanged {
        old_sha256: String,
        new_sha256: String,
    },
    /// Operator explicitly allowed a changed workspace/tool grant on resume.
    GrantsChanged {
        old_workspace: Option<String>,
        new_workspace: Option<String>,
        old_tools: Vec<String>,
        new_tools: Vec<String>,
    },
    /// Provenance of the skills discovered for this run (names, source roots,
    /// relative paths, SKILL.md hashes and sizes, declared metadata) and the
    /// packages skipped. Informational: replay never re-reads these files.
    SkillsDiscovered {
        skills: Vec<serde_json::Value>,
        diagnostics: serde_json::Value,
    },
    /// Optional, informational record written before the existing approver is
    /// invoked. Not a tool attempt, a decision or replay authority.
    ApprovalRequested {
        run_id: String,
        attempt_id: String,
        effect: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
    },
    /// The approval decision for an `ask` tool (or a policy denial), made
    /// durable BEFORE the effect (before the `tool_attempt`, which only follows
    /// an `allow`).
    ApprovalDecision {
        run_id: String,
        attempt_id: String,
        call_id: String,
        tool: String,
        /// `allow`, `deny` or `cancelled`.
        decision: String,
        source: String,
        reason: Option<String>,
        /// Set when the record belongs to a `before_stop` CHECKER investigation
        /// (the check id), not to the working agent. Such records never enter
        /// the agent's replayed session context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
    },
    /// The run was accepted: session opened, identity and grants verified,
    /// interrupted work reconciled. Written before anything of the run runs.
    /// Absent in journals written before M6a (legacy; see [`derive_runs`]).
    RunAdmitted {
        run_id: String,
    },
    /// The operator opted this exact run into local cooperative cancellation.
    RunControlEnabled {
        run_id: String,
    },
    /// The run is about to make its first model request (written after
    /// `run_admitted` and the user message). Before M6a it was written first.
    RunStarted {
        run_id: String,
        system_sha256: String,
    },
    UserMessage {
        run_id: String,
        content: String,
        /// Minimal A2A history projection; absent for ordinary CLI/ACP runs and
        /// legacy records. Contains no raw request envelope.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        a2a: Option<A2aUserMessage>,
        /// Attached images (references only; the bytes are in the session's image
        /// sidecar). Omitted when empty so records written before images existed
        /// re-serialize byte-identically.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<crate::image::ImageRef>,
    },
    AssistantMessage {
        run_id: String,
        content: Option<String>,
        tool_calls: Vec<ToolCall>,
        /// Harness-generated ids, parallel to `tool_calls`.
        #[serde(default)]
        attempt_ids: Vec<String>,
        /// Set when the record belongs to a `before_stop` CHECKER investigation
        /// (the check id), not to the working agent. Such records never enter
        /// the agent's replayed session context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
    },
    ToolAttempt {
        run_id: String,
        attempt_id: String,
        call_id: String,
        name: String,
        arguments: String,
        effect: String,
        /// Set when the record belongs to a `before_stop` CHECKER investigation
        /// (the check id), not to the working agent. Such records never enter
        /// the agent's replayed session context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
    },
    ToolResult {
        run_id: String,
        attempt_id: String,
        call_id: String,
        status: String,
        content: String,
        truncated: bool,
        /// Set when the record belongs to a `before_stop` CHECKER investigation
        /// (the check id), not to the working agent. Such records never enter
        /// the agent's replayed session context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
    },
    RunFinished {
        run_id: String,
        status: String,
        reason: Option<String>,
        /// Redacted diagnostic of the provider request that failed the run.
        /// Absent in older journals and for runs not failed by a provider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_failure: Option<crate::provider::ProviderDiagnostic>,
        /// Why a run stopped at `limits.max_context_bytes` BEFORE its next
        /// model request was sent. Absent in older journals and for every
        /// other stop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_limit: Option<ContextLimit>,
    },
    /// The opt-in `before_stop` hook configuration in force for this run
    /// (identity hashes and limits; no prompt text). Informational on replay.
    HookConfigured {
        run_id: String,
        hook: String,
        config_sha256: String,
        prompt_sha256: String,
        max_checks: u32,
        max_continuations: u32,
        max_no_progress: u32,
        check_timeout_secs: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        checker_tools: Vec<String>,
    },
    /// A `before_stop` check is about to run (durable BEFORE the checker call).
    /// Without a matching `before_stop_decision` the check was lost (crash):
    /// resume records it as interrupted and never replays it.
    BeforeStopCheck {
        run_id: String,
        check_id: String,
        ordinal: u32,
        config_sha256: String,
        turn: u32,
        /// Attempt ids of the tool evidence shown to the checker.
        evidence_refs: Vec<String>,
        evidence_bytes: usize,
        proposed_message_sha256: String,
    },
    /// The outcome of one check. `decision` is `complete`, `continue`,
    /// `blocked`, or a fail-closed outcome: `invalid`, `error`, `timeout`,
    /// `cancelled`, `interrupted`. For `continue`, `feedback` is the message
    /// delivered to the agent (replayed into the session context on resume).
    GoalDecision {
        run_id: String,
        decision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    BeforeStopDecision {
        run_id: String,
        check_id: String,
        decision: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        evidence: Vec<crate::hooks::EvidenceRef>,
        #[serde(default)]
        unmet_criteria: Vec<String>,
        #[serde(default)]
        next_action: Option<String>,
        #[serde(default)]
        blocker: Option<String>,
        #[serde(default)]
        feedback: Option<String>,
        #[serde(default)]
        prompt_tokens: Option<u64>,
        #[serde(default)]
        completion_tokens: Option<u64>,
        /// Consumed per-run limits after this check.
        checks: u32,
        continuations: u32,
        no_progress: u32,
        turns: u32,
        tool_calls: u32,
        /// Attempt ids of the checker's OWN investigation tool calls in this
        /// check (empty when the checker used no tools).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        checker_attempts: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Line {
    ts_ms: u128,
    #[serde(flatten)]
    record: Record,
}

/// What a session was created with; compared on resume.
#[derive(Debug, Clone)]
pub struct SessionIdentity {
    pub provider: String,
    pub endpoint_sha256: String,
    pub model: String,
    pub system_sha256: String,
    pub instructions: Vec<(String, String)>,
    pub workspace: Option<String>,
    pub tools: Vec<String>,
}

/// An attempt with no recorded result: effect unknown.
#[derive(Debug, Clone)]
pub struct Dangling {
    pub run_id: String,
    pub attempt_id: String,
    pub call_id: String,
    pub name: String,
    /// The attempt record itself was lost in a torn tail; inferred, not seen.
    pub from_torn_tail: bool,
    /// Belongs to a `before_stop` checker investigation (the check id).
    pub check_id: Option<String>,
}

/// An assistant tool call never attempted and never answered.
#[derive(Debug, Clone)]
pub struct Pending {
    pub run_id: String,
    pub attempt_id: String,
    pub call_id: String,
    pub name: String,
    pub check_id: Option<String>,
}

/// Final bytes with no terminating newline that do not parse as a record.
#[derive(Debug, Clone)]
pub struct TornTail {
    pub offset: usize,
    pub bytes: usize,
    /// The torn record could have been a `tool_attempt` of a recorded, still
    /// unanswered call. Then that call is reported as an unknown-effect attempt.
    pub possible_tool_attempt: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SessionState {
    pub agent_id: String,
    pub session_id: String,
    pub provider: String,
    pub endpoint_sha256: String,
    pub model: String,
    /// Latest instruction (system prompt) hash: header, or last explicit change.
    pub system_sha256: String,
    /// Latest recorded workspace grant: header, or last explicit change.
    /// `grants_recorded` is false for journals written before M2.
    pub grants_recorded: bool,
    pub grants_workspace: Option<String>,
    pub grants_tools: Vec<String>,
    /// The ACP cwd is advisory metadata and confers no workspace grant.
    pub(crate) acp_cwd: Option<String>,
    pub(crate) local_project: Option<String>,
    pub messages: Vec<Message>,
    pub open_run: Option<String>,
    /// Attempts with no recorded result: effect unknown.
    pub dangling: Vec<Dangling>,
    /// A recorded uncertain outcome remains unknown even after the attempt is
    /// answered, a later final message, cancellation, or another run.
    pub recorded_uncertainty: bool,
    /// Assistant tool calls never attempted and never answered (safe to mark not executed).
    pub unattempted: Vec<Pending>,
    pub forked_from: Option<fork::Lineage>,
    pub(crate) received_reviews: HashMap<String, review::Review>,
    pub records: usize,
    pub torn_tail: Option<TornTail>,
    /// The last record was complete but lacked its newline terminator.
    pub unterminated_tail: bool,
    /// Set by `open_for_run` when it repaired the tail.
    pub repaired_tail: bool,
    /// A `before_stop` check that started but has no recorded decision
    /// (run id, check id): lost to a crash, never replayed.
    pub pending_check: Option<(String, String)>,
    /// Background command jobs started with no terminal or reconciliation
    /// record: their outcome is unknown (the harness lost them).
    pub open_jobs: Vec<OpenJob>,
}

/// A background command job whose outcome the journal does not record.
#[derive(Debug, Clone)]
pub struct OpenJob {
    pub run_id: String,
    pub job_id: String,
    pub start_attempt: String,
    /// The `started` record's details (pid, process start time, boot id...).
    pub started: serde_json::Value,
}

impl SessionState {
    pub(crate) fn acp_workspace(&self) -> Option<&str> {
        self.grants_workspace.as_deref().or(self.acp_cwd.as_deref())
    }

    pub(crate) fn check_acp_cwd(&self, cwd: &Path) -> Result<(), HarnessError> {
        if self
            .acp_cwd
            .as_deref()
            .or(self.local_project.as_deref())
            .is_some_and(|saved| Path::new(saved) != cwd)
        {
            return Err(HarnessError::SessionInvalid(
                "directory differs from the recorded ACP cwd".into(),
            ));
        }
        Ok(())
    }

    /// Answered attempts and known effects are separate facts. Never replay an
    /// uncertain result as dangling, or treat its receipt as reconciliation.
    pub fn effects_unknown(&self) -> bool {
        self.recorded_uncertainty || !self.dangling.is_empty() || !self.open_jobs.is_empty()
    }
}

#[derive(Clone)]
pub struct SessionStore {
    home: PathBuf,
    dir: PathBuf,
    agent_id: String,
    /// QB1: with `run_command` granted, a journal is only read, repaired or
    /// appended to when the descriptor used has exactly one link.
    single_link: bool,
    local_project: Option<catalog::LocalProject>,
}

/// Small read-only preview for the local session picker.
pub struct RecentSession {
    pub id: String,
    pub model: String,
    pub title: Option<String>,
    pub modified: std::time::SystemTime,
    pub project: Option<String>,
    pub parent: Option<String>,
    pub archived: bool,
}

pub struct RecentSessions {
    pub sessions: Vec<RecentSession>,
    pub limited: bool,
    pub archived: bool,
    pub branches: bool,
    pub all_projects: bool,
}

pub fn valid_session_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl SessionStore {
    /// `home/agents/<agent_id>/sessions`. All access is rooted here, so one
    /// agent's store cannot name another agent's sessions.
    pub fn new(home: &Path, agent_id: &str) -> Self {
        Self {
            home: home.to_path_buf(),
            dir: home.join("agents").join(agent_id).join("sessions"),
            agent_id: agent_id.to_string(),
            single_link: false,
            local_project: None,
        }
    }

    /// Require single-link journals (set when `run_command` is granted).
    pub fn with_single_link(mut self, on: bool) -> Self {
        self.single_link = on;
        self
    }

    fn check_link(&self, f: &std::fs::File, path: &Path) -> Result<(), HarnessError> {
        if self.single_link {
            let md = f.metadata()?;
            crate::config::require_single_link(&md, &format!("session journal {}", path.display()))
                .map_err(HarnessError::Config)?;
        }
        Ok(())
    }

    /// Existing harness state that is group/world accessible: the home, the
    /// `agents` and agent directories, the sessions directory and (given a
    /// session id) that session's journal, lock file, `.attention` marker and
    /// torn-tail sidecars, as `(path, permission bits)`. Read-only: nothing is
    /// ever chmodded; the caller reports it.
    pub fn loose_state(&self, session_id: Option<&str>) -> Vec<(PathBuf, u32)> {
        let agents = self.home.join("agents");
        let agent = agents.join(&self.agent_id);
        let mut out = vec![];
        for d in [&self.home, &agents, &agent, &self.dir] {
            if let Some(m) = crate::private::loose_mode(d, true) {
                out.push((d.clone(), m));
            }
        }
        if let Some(id) = session_id.filter(|i| valid_session_id(i)) {
            if let Ok(names) = crate::private::list_names(&self.home, &self.dir) {
                let mut files: Vec<PathBuf> = names
                    .into_iter()
                    .filter(|n| n.strip_prefix(id).is_some_and(|rest| rest.starts_with('.')))
                    .map(|n| self.dir.join(n))
                    .collect();
                files.sort();
                for f in files {
                    if let Some(m) = crate::private::loose_mode(&f, false) {
                        out.push((f, m));
                    }
                }
            }
        }
        out
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// `<sessions>/<id>.inbox`: the session's private follow-up inbox, beside
    /// its journal and lock. Derived from the validated session id only.
    pub fn inbox_dir(&self, session_id: &str) -> Result<PathBuf, HarnessError> {
        let jp = self.path(session_id)?;
        Ok(jp.with_extension("inbox"))
    }

    /// `<sessions>/<id>.images`: the session's private, content-addressed image
    /// sidecar (one file per sha256), beside its journal. Derived from the
    /// validated session id only.
    pub fn images_dir(&self, session_id: &str) -> Result<PathBuf, HarnessError> {
        let jp = self.path(session_id)?;
        Ok(jp.with_extension("images"))
    }

    /// Durably store one image's bytes BEFORE the journal record that references
    /// it (so a record never points at missing bytes; a crash can only leave an
    /// unreferenced file). Idempotent: an existing file of the same hash must
    /// already have exactly these bytes.
    pub(crate) fn put_image(
        &self,
        session_id: &str,
        image: &crate::image::ImageRef,
    ) -> Result<(), HarnessError> {
        image
            .verify_metadata(crate::image::MAX_MAX_IMAGE_BYTES)
            .map_err(|why| HarnessError::InvalidImage(why.into()))?;
        let data = image
            .data
            .as_ref()
            .ok_or_else(|| HarnessError::SessionInvalid("image has no bytes to store".into()))?;
        let dir = self.images_dir(session_id)?;
        crate::private::ensure_dirs(&self.home, &dir)?;
        let fin = dir.join(&image.sha256);
        if crate::private::is_file(&self.home, &fin) {
            self.read_stored_image(session_id, image)?.0.sync_all()?;
        } else {
            let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
            let mut f = crate::private::create_new(&self.home, &tmp, false)?;
            let written = f
                .write_all(data)
                .and_then(|_| f.sync_all())
                .and_then(|_| crate::private::rename_new(&self.home, &tmp, &fin));
            if let Err(e) = written {
                crate::private::remove_quiet(&self.home, &tmp);
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(e.into());
                }
                self.read_stored_image(session_id, image)?.0.sync_all()?;
            }
        }
        // Persist the file entry and the sidecar directory's own entry before
        // a journal fsync can make any reference to it durable.
        crate::private::sync_dir(&self.home, &dir)?;
        crate::private::sync_dir(&self.home, &self.dir)?;
        Ok(())
    }

    fn read_stored_image(
        &self,
        session_id: &str,
        image: &crate::image::ImageRef,
    ) -> Result<(File, Vec<u8>), HarnessError> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let bad = |why| invalid_stored_image(image, why);
        image
            .verify_metadata(crate::image::MAX_MAX_IMAGE_BYTES)
            .map_err(bad)?;
        let path = self.images_dir(session_id)?.join(&image.sha256);
        let mut f = crate::private::open_read(&self.home, &path)
            .map_err(|_| bad("is missing or inaccessible in the session's image store"))?;
        let metadata = f.metadata().map_err(|_| bad("could not be inspected"))?;
        if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
            return Err(bad("is not a private single-link file"));
        }
        if metadata.len() != image.bytes as u64 {
            return Err(bad("does not match its recorded size"));
        }
        let mut bytes = vec![0; image.bytes];
        f.read_exact(&mut bytes)
            .map_err(|_| bad("could not be read"))?;
        let mut extra = [0];
        if f.read(&mut extra).map_err(|_| bad("could not be read"))? != 0
            || crate::instructions::sha256_hex(&bytes) != image.sha256
            || crate::image::sniff(&bytes) != Some(image.mime.as_str())
        {
            return Err(bad("does not match its recorded size, hash or media type"));
        }
        Ok((f, bytes))
    }

    /// Verify the original history, reading each distinct file once and keeping
    /// only its metadata. Every repeated reference must agree with the first.
    pub(crate) fn verify_images(
        &self,
        session_id: &str,
        messages: &[Message],
        limits: &crate::config::Limits,
    ) -> Result<(), HarnessError> {
        let mut verified = HashMap::<&str, (usize, &str)>::new();
        for m in messages {
            let Message::UserImages { images, .. } = m else {
                continue;
            };
            if images.len() > limits.max_images_per_message {
                return Err(HarnessError::SessionInvalid(
                    "a recorded user message exceeds limits.max_images_per_message".into(),
                ));
            }
            for i in images {
                i.verify_metadata(limits.max_image_bytes)
                    .map_err(|why| invalid_stored_image(i, why))?;
                let expected = (i.bytes, i.mime.as_str());
                match verified.get(i.sha256.as_str()) {
                    Some(previous) if *previous == expected => {}
                    Some(_) => {
                        return Err(invalid_stored_image(
                            i,
                            "has conflicting recorded sizes or media types",
                        ))
                    }
                    None => {
                        self.read_stored_image(session_id, i)?;
                        verified.insert(&i.sha256, expected);
                    }
                }
            }
        }
        Ok(())
    }

    /// Load only the images in an already byte-bounded working request.
    pub(crate) fn load_images(
        &self,
        session_id: &str,
        messages: &mut [Message],
    ) -> Result<(), HarnessError> {
        let mut loaded = HashMap::new();
        for m in messages {
            if let Message::UserImages { images, .. } = m {
                for i in images.iter_mut().filter(|i| i.data.is_none()) {
                    let key = (i.sha256.clone(), i.bytes, i.mime.clone());
                    if let Some(data) = loaded.get(&key) {
                        i.data = Some(std::sync::Arc::clone(data));
                    } else {
                        let (_, bytes) = self.read_stored_image(session_id, i)?;
                        let data = std::sync::Arc::new(bytes);
                        loaded.insert(key, std::sync::Arc::clone(&data));
                        i.data = Some(data);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn path(&self, session_id: &str) -> Result<PathBuf, HarnessError> {
        if !valid_session_id(session_id) {
            return Err(HarnessError::SessionInvalid(
                "session id must be 8-64 chars of [A-Za-z0-9-]".into(),
            ));
        }
        Ok(self.dir.join(format!("{session_id}.jsonl")))
    }

    pub fn list(&self) -> Result<Vec<String>, HarnessError> {
        let mut out = vec![];
        match crate::private::list_names(&self.home, &self.dir) {
            Ok(names) => {
                for n in names {
                    if let Some(id) = n.strip_suffix(".jsonl") {
                        out.push(id.to_string());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        out.sort();
        Ok(out)
    }

    pub(crate) fn title(&self, session_id: &str) -> Result<Option<String>, HarnessError> {
        let path = self.path(session_id)?.with_extension("title");
        let file = match crate::private::open_read(&self.home, &path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        crate::config::require_single_link(&file.metadata()?, "session title")
            .map_err(HarnessError::SessionInvalid)?;
        let mut title = String::new();
        file.take(241).read_to_string(&mut title)?;
        validate_title(&title)?;
        Ok(Some(title))
    }

    pub(crate) fn set_title(
        &self,
        session_id: &str,
        workspace: &Path,
        title: &str,
    ) -> Result<(), HarnessError> {
        validate_title(title)?;
        let path = self.path(session_id)?.with_extension("title");
        let _lock = self.lock(session_id)?;
        let snapshot = self.display_snapshot(session_id)?;
        if !snapshot.state.grants_recorded
            || snapshot.state.acp_workspace().map(Path::new) != Some(workspace)
            || snapshot.state.open_run.is_some()
            || snapshot.state.torn_tail.is_some()
            || snapshot.state.unterminated_tail
        {
            return Err(HarnessError::SessionInvalid(
                "session workspace or journal is unavailable for title changes".into(),
            ));
        }
        if self.title(session_id)?.as_deref() == Some(title) {
            return Ok(());
        }
        self.write_metadata(&path, title)
    }

    fn write_metadata(&self, path: &Path, value: &str) -> Result<(), HarnessError> {
        let temporary = self
            .dir
            .join(format!(".metadata-{}.tmp", uuid::Uuid::new_v4()));
        let mut file = crate::private::create_new(&self.home, &temporary, false)?;
        let result = (|| {
            file.write_all(value.as_bytes())?;
            file.sync_all()?;
            crate::private::rename_replace(&self.home, &temporary, path)?;
            crate::private::sync_dir(&self.home, &self.dir)?;
            Ok(())
        })();
        if result.is_err() {
            crate::private::remove_quiet(&self.home, &temporary);
        }
        result
    }

    /// The rename step of `create` (test builds can run a hook just before it).
    fn rename_into_place(&self, tmp: &Path, path: &Path) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(f) = tests_hook::take() {
            f(path);
        }
        crate::private::rename_new(&self.home, tmp, path)
    }

    pub fn create(&self, session_id: &str, id: &SessionIdentity) -> Result<Journal, HarnessError> {
        self.create_local(session_id, id, &[])
    }

    pub(crate) fn create_local(
        &self,
        session_id: &str,
        id: &SessionIdentity,
        initial: &[Record],
    ) -> Result<Journal, HarnessError> {
        let project = if id.workspace.is_none() {
            self.local_project
                .as_ref()
                .and_then(|project| project.path.to_str())
        } else {
            None
        };
        self.create_with_records(session_id, id, initial, None, project)
    }

    pub(crate) fn create_acp(
        &self,
        session_id: &str,
        id: &SessionIdentity,
        cwd: &Path,
    ) -> Result<Journal, HarnessError> {
        let cwd = if id.workspace.is_none() {
            Some(cwd.to_str().ok_or_else(|| {
                HarnessError::SessionInvalid("the canonical ACP cwd is not UTF-8".into())
            })?)
        } else {
            None
        };
        self.create_with_records(session_id, id, &[], cwd, None)
    }

    fn create_with_records(
        &self,
        session_id: &str,
        id: &SessionIdentity,
        initial: &[Record],
        acp_cwd: Option<&str>,
        local_project: Option<&str>,
    ) -> Result<Journal, HarnessError> {
        let header = Record::SessionStarted {
            agent_id: self.agent_id.clone(),
            session_id: session_id.to_string(),
            provider: id.provider.clone(),
            endpoint_sha256: id.endpoint_sha256.clone(),
            model: id.model.clone(),
            system_sha256: id.system_sha256.clone(),
            instructions: id.instructions.clone(),
            workspace: id.workspace.clone(),
            acp_cwd: acp_cwd.map(str::to_owned),
            local_project: local_project.map(str::to_owned),
            tools: Some(id.tools.clone()),
        };
        self.publish_session_records(session_id, &header, initial)
    }

    fn publish_session_records(
        &self,
        session_id: &str,
        header: &Record,
        initial: &[Record],
    ) -> Result<Journal, HarnessError> {
        let path = self.path(session_id)?;
        crate::private::ensure_dirs(&self.home, &self.dir)?;
        // Atomic creation: the header is written and fsynced into a hidden
        // sibling (no `.jsonl` suffix, so listing never sees it), which is then
        // renamed into place without replacing anything. A crash can therefore
        // never leave a header-less journal under its session name; at worst an
        // ignorable `.<id>.creating` file remains.
        let tmp = self.dir.join(format!(".{session_id}.creating"));
        if crate::private::is_file(&self.home, &path) {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        let file = crate::private::create_new(&self.home, &tmp, true)?;
        let mut j = Journal {
            file: std::sync::Arc::new(std::sync::Mutex::new(file)),
            path: tmp.clone(),
        };
        // Any failure after the temp file exists removes it (best effort, so a
        // retry with the same id is not stuck on `AlreadyExists`).
        let made = j
            .append(header)
            .and_then(|_| initial.iter().try_for_each(|r| j.append(r)))
            .and_then(|_| {
                self.rename_into_place(&tmp, &path)
                    .map_err(HarnessError::from)
            });
        if let Err(e) = made {
            crate::private::remove_quiet(&self.home, &tmp);
            return Err(e);
        }
        j.path = path;
        // The new directory entry must be durable too, not only the file data.
        sync_dir(&self.home, &self.dir)?;
        Ok(j)
    }

    /// Every complete record of a session in order (read-only; a torn tail is
    /// ignored). Used to replay history for ACP `session/load`.
    pub fn records(&self, session_id: &str) -> Result<Vec<Record>, HarnessError> {
        Ok(self
            .records_with_ts(session_id)?
            .into_iter()
            .map(|(_, r)| r)
            .collect())
    }

    /// Like [`records`](Self::records), each with its `ts_ms` (used by the A2A
    /// surface to timestamp task states from the journal).
    pub fn records_with_ts(&self, session_id: &str) -> Result<Vec<(u128, Record)>, HarnessError> {
        self.inspect(session_id)?;
        let bytes = crate::private::read(&self.home, &self.path(session_id)?)?;
        let mut out = vec![];
        let mut offset = 0usize;
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            if let Some(line) = decode_line(raw, offset)? {
                out.push((line.ts_ms, line.record));
            }
            offset += raw.len();
        }
        Ok(out)
    }

    /// Read a bounded, identity-checked view from one byte snapshot. This
    /// never creates locks, repairs a journal, or starts a session.
    pub fn display_snapshot(
        &self,
        session_id: &str,
    ) -> Result<SessionDisplaySnapshot, HarnessError> {
        let mut budget = DISPLAY_SNAPSHOT_MAX_BYTES;
        self.display_snapshot_with_budget(session_id, &mut budget)
    }

    fn display_snapshot_with_budget(
        &self,
        session_id: &str,
        bytes_left: &mut u64,
    ) -> Result<SessionDisplaySnapshot, HarnessError> {
        let writer_before = self.writer_live(session_id)?;
        let file = crate::private::open_read(&self.home, &self.path(session_id)?)?;
        crate::config::require_single_link(&file.metadata()?, "session journal")
            .map_err(HarnessError::SessionInvalid)?;
        let limit = DISPLAY_SNAPSHOT_MAX_BYTES.min(*bytes_left);
        let mut bytes = Vec::new();
        let read = file.take(limit + 1).read_to_end(&mut bytes);
        *bytes_left = bytes_left.saturating_sub(bytes.len() as u64);
        read?;
        if bytes.len() as u64 > limit {
            return Err(HarnessError::SessionInvalid(
                "journal exceeds display snapshot limit".into(),
            ));
        }
        let state = parse_state(&bytes)?;
        self.check_identity(&state, session_id)?;
        let mut records = Vec::new();
        let mut offset = 0;
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            if let Some(line) = decode_line(raw, offset)? {
                records.push((line.ts_ms, line.record));
            }
            offset += raw.len();
        }
        let writer_after = self.writer_live(session_id)?;
        Ok(SessionDisplaySnapshot {
            state,
            records,
            writer_live: writer_before || writer_after,
        })
    }

    /// A bounded snapshot from one descriptor, without repairs or lock creation.
    pub(crate) fn closed_snapshot(
        &self,
        session_id: &str,
        max_bytes: u64,
    ) -> Result<Vec<Record>, HarnessError> {
        self.closed_source(session_id, max_bytes)
            .map(|(_, records, _)| records)
    }

    /// Keep the validated state and exact bytes together for reviewed exports.
    pub(crate) fn closed_source(
        &self,
        session_id: &str,
        max_bytes: u64,
    ) -> Result<(SessionState, Vec<Record>, Vec<u8>), HarnessError> {
        use std::io::Read;

        let file = crate::private::open_read(&self.home, &self.path(session_id)?)?;
        crate::config::require_single_link(&file.metadata()?, "session journal")
            .map_err(HarnessError::SessionInvalid)?;
        let mut bytes = Vec::new();
        file.take(max_bytes + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(HarnessError::SessionInvalid(
                "journal exceeds snapshot byte limit".into(),
            ));
        }
        let state = parse_state(&bytes)?;
        self.check_identity(&state, session_id)?;
        if state.open_run.is_some() || state.torn_tail.is_some() || state.unterminated_tail {
            return Err(HarnessError::SessionInvalid(
                "journal is open or incomplete".into(),
            ));
        }
        let mut out = Vec::new();
        let mut offset = 0;
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            if let Some(line) = decode_line(raw, offset)? {
                out.push(line.record);
            }
            offset += raw.len();
        }
        Ok((state, out, bytes))
    }

    /// Parse and validate a session WITHOUT changing anything on disk and
    /// without taking the lock. Safe to call while another process is running
    /// the session (it may then observe an in-flight partial last line, which
    /// is reported as a torn tail, never repaired here).
    pub fn inspect(&self, session_id: &str) -> Result<SessionState, HarnessError> {
        let path = self.path(session_id)?;
        if !crate::private::is_file(&self.home, &path) {
            return Err(HarnessError::SessionNotFound(session_id.to_string()));
        }
        let state = read_state(&self.home, &path)?;
        self.check_identity(&state, session_id)?;
        Ok(state)
    }

    fn check_identity(&self, state: &SessionState, session_id: &str) -> Result<(), HarnessError> {
        if state.agent_id != self.agent_id {
            return Err(HarnessError::SessionAgentMismatch);
        }
        if state.session_id != session_id {
            return Err(HarnessError::SessionInvalid(
                "journal session id does not match file name".into(),
            ));
        }
        Ok(())
    }

    /// Take ownership of an existing session for a run. Requires the exclusive
    /// lock (type-level proof) because this is the only place a journal is
    /// repaired: a torn tail is moved to a sidecar file and truncated; an
    /// unterminated-but-valid last record gets its newline. A corrupt record
    /// leaves the journal untouched and writes an operator-attention marker.
    pub fn open_for_run(
        &self,
        session_id: &str,
        _lock: &SessionLock,
    ) -> Result<(Journal, SessionState), HarnessError> {
        let path = self.path(session_id)?;
        let home = &self.home;
        if !crate::private::is_file(home, &path) {
            return Err(HarnessError::SessionNotFound(session_id.to_string()));
        }
        // Before anything is read, repaired or appended.
        self.check_link(&crate::private::open_read(home, &path)?, &path)?;
        let mut state = match read_state(home, &path) {
            Ok(s) => s,
            Err(e @ HarnessError::JournalCorrupt { .. }) => {
                let marker = path.with_extension("attention");
                let _ = crate::private::write_marker(home, &marker, &format!("{e}\n"));
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        self.check_identity(&state, session_id)?;
        if let Some(t) = state.torn_tail.clone() {
            let bytes = crate::private::read(home, &path)?;
            let tail = bytes
                .get(t.offset..)
                .ok_or_else(|| HarnessError::Journal("journal changed while repairing".into()))?;
            let side = path.with_extension(format!("torn-{}-{}.bin", t.offset, now_ms()));
            let mut sf = crate::private::create_new(home, &side, false)?;
            sf.write_all(tail)?;
            sf.sync_all()?;
            // Make the sidecar's directory entry durable BEFORE truncating, so a
            // crash cannot leave the torn bytes both removed and unrecorded.
            sync_dir(home, &self.dir)?;
            let f = crate::private::open_write(home, &path)?;
            f.set_len(t.offset as u64)?;
            f.sync_all()?;
            state.repaired_tail = true;
        } else if state.unterminated_tail {
            let mut f = crate::private::open_append(home, &path)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            state.repaired_tail = true;
        }
        let file = crate::private::open_append(home, &path)?;
        // The descriptor every later record is appended through.
        self.check_link(&file, &path)?;
        let mut j = Journal {
            file: std::sync::Arc::new(std::sync::Mutex::new(file)),
            path,
        };
        // The lost attempt record is replaced by an explicit one, so the
        // unknown-effect attempt stays visible (and refused) on every later
        // resume instead of decaying into "never attempted".
        for d in state.dangling.iter_mut().filter(|d| d.from_torn_tail) {
            j.append(&Record::ToolAttempt {
                run_id: d.run_id.clone(),
                attempt_id: d.attempt_id.clone(),
                call_id: d.call_id.clone(),
                name: d.name.clone(),
                arguments: String::new(),
                effect: "unknown_torn_tail".into(),
                check_id: d.check_id.clone(),
            })?;
            d.from_torn_tail = false;
        }
        Ok((j, state))
    }

    /// Pin one exact byte snapshot under the session writer lock. The boundary
    /// check and digest are derived from the same read, not separate lookups.
    pub(crate) fn recovery_snapshot(
        &self,
        session_id: &str,
        _lock: &SessionLock,
    ) -> Result<(SessionState, Vec<Record>, String), HarnessError> {
        let path = self.path(session_id)?;
        let mut file = crate::private::open_read(&self.home, &path)?;
        self.check_link(&file, &path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let state = parse_state(&bytes)?;
        self.check_identity(&state, session_id)?;
        let records = records_from_bytes(&bytes)?;
        Ok((state, records, crate::instructions::sha256_hex(&bytes)))
    }

    /// Recovery never repairs a journal. Check the fingerprint on the exact
    /// descriptor that will receive records while the writer lock is held.
    pub(crate) fn open_for_recovery(
        &self,
        session_id: &str,
        _lock: &SessionLock,
        expected_sha256: &str,
    ) -> Result<(Journal, SessionState), HarnessError> {
        let path = self.path(session_id)?;
        let mut file = crate::private::open_read_append(&self.home, &path)?;
        self.check_link(&file, &path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if crate::instructions::sha256_hex(&bytes) != expected_sha256 {
            return Err(HarnessError::SessionInvalid(
                "the recovery journal changed before opening its writer".into(),
            ));
        }
        let state = parse_state(&bytes)?;
        self.check_identity(&state, session_id)?;
        if state.torn_tail.is_some() || state.unterminated_tail {
            return Err(HarnessError::SessionInvalid(
                "supervised recovery cannot repair an incomplete journal".into(),
            ));
        }
        let journal = Journal {
            file: std::sync::Arc::new(std::sync::Mutex::new(file)),
            path,
        };
        Ok((journal, state))
    }

    /// Is another live process holding this session's lock right now?
    /// Read-only: it never creates the lock file (no file = no writer) and
    /// takes nothing it does not release immediately. Advisory and racy by
    /// nature (a writer may start or finish right after).
    pub fn writer_live(&self, session_id: &str) -> Result<bool, HarnessError> {
        let lp = self.path(session_id)?.with_extension("lock");
        let f = match crate::private::open_read(&self.home, &lp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(HarnessError::LockUnreadable(e.to_string())),
        };
        match f.try_lock_shared() {
            Ok(()) => {
                f.unlock()?;
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Pid recorded in the session's lock file by its live writer (0 if
    /// unreadable). Read-only.
    pub fn writer_pid(&self, session_id: &str) -> u32 {
        use std::io::Read;
        let Ok(lp) = self.path(session_id).map(|p| p.with_extension("lock")) else {
            return 0;
        };
        let mut s = String::new();
        crate::private::open_read(&self.home, &lp)
            .and_then(|mut f| f.read_to_string(&mut s))
            .ok()
            .and_then(|_| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Hold a stopped session's existing lock against concurrent runs. This
    /// opens read-only and does not create, truncate or change its PID marker.
    pub fn lock_existing_for_read(&self, session_id: &str) -> Result<SessionLock, HarnessError> {
        let path = self.path(session_id)?.with_extension("lock");
        self.shared_lock(&path, crate::private::open_read(&self.home, &path)?)
    }

    /// Fresh ACP sessions and forks have no lock file until the first run.
    /// A closed snapshot of those is useful for reporting only. Do not create
    /// a marker, repair a journal or use this as authority to resume a run.
    pub(crate) fn usage_snapshot(
        &self,
        session_id: &str,
    ) -> Result<(SessionState, Vec<Record>), HarnessError> {
        let path = self.path(session_id)?.with_extension("lock");
        let read = || self.closed_source(session_id, 16 * 1024 * 1024);
        let file = match crate::private::open_read(&self.home, &path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let (state, records, _) = read()?;
                // If a first writer arrived during the read, acquire its
                // shared lock and validate a fresh snapshot below.
                match crate::private::open_read(&self.home, &path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok((state, records))
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        let _guard = self.shared_lock(&path, file)?;
        let (state, records, _) = read()?;
        Ok((state, records))
    }

    fn shared_lock(&self, path: &Path, mut file: File) -> Result<SessionLock, HarnessError> {
        self.check_link(&file, path)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(SessionLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(HarnessError::SessionLocked(holder_pid(&mut file)))
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Exclusive advisory lock (`flock`, via `File::try_lock`) held for the
    /// lifetime of the returned guard, so two live runs cannot interleave one
    /// journal. The kernel releases it when the process exits, so there is no
    /// stale-lock removal race and no PID-reuse problem. The PID written to
    /// the lock file is informational only. Advisory: it binds only processes
    /// that use this lock; it is not meaningful on filesystems with unreliable
    /// flock (some network mounts).
    pub fn lock(&self, session_id: &str) -> Result<SessionLock, HarnessError> {
        self.lock_session(session_id, false)
    }

    fn lock_session(
        &self,
        session_id: &str,
        check_link: bool,
    ) -> Result<SessionLock, HarnessError> {
        let jp = self.path(session_id)?;
        let lp = jp.with_extension("lock");
        crate::private::ensure_dirs(&self.home, &self.dir)?;
        let mut f = crate::private::open_lock(&self.home, &lp)?;
        if check_link {
            self.check_link(&f, &lp)?;
        }
        match f.try_lock() {
            Ok(()) => {
                let mut guard = SessionLock { _file: f };
                guard._file.set_len(0)?;
                let _ = write!(guard._file, "{}", std::process::id());
                Ok(guard)
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(HarnessError::SessionLocked(holder_pid(&mut f)))
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

pub(crate) fn validate_title(title: &str) -> Result<(), HarnessError> {
    if title.is_empty()
        || title.len() > 240
        || title.trim() != title
        || title.chars().any(|character| {
            character.is_control()
                || matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(HarnessError::SessionInvalid(
            "session title must be 1–240 bytes of plain single-line text".into(),
        ));
    }
    Ok(())
}

fn invalid_stored_image(image: &crate::image::ImageRef, why: &str) -> HarnessError {
    HarnessError::SessionInvalid(format!(
        "image {} of this session {why}; restore the private sidecar or start a new session",
        image.display_hash()
    ))
}

/// The informational PID in an already-opened lock file; 0 if unreadable.
/// Reads through the handle `private::open_lock` returned, never by path, so
/// a symlink swapped in after the safe open cannot redirect the read.
fn holder_pid(f: &mut File) -> u32 {
    use std::io::{Read, Seek, SeekFrom};
    let mut s = String::new();
    f.seek(SeekFrom::Start(0))
        .ok()
        .and_then(|_| f.read_to_string(&mut s).ok())
        .and_then(|_| s.trim().parse().ok())
        .unwrap_or(0)
}

/// fsync a directory so a created/renamed entry survives a crash.
fn sync_dir(home: &Path, dir: &Path) -> Result<(), HarnessError> {
    crate::private::sync_dir(home, dir)?;
    Ok(())
}

/// Holds the session's flock until dropped. The lock file itself is left in
/// place on purpose (unlinking it would reintroduce a race).
pub struct SessionLock {
    _file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // flock follows the open file description. A concurrent child spawn
        // can briefly share it before close-on-exec, so closing just our File
        // is not enough to release the lock promptly on normal completion.
        // Never remove the lock file or unlock before the owning guard drops.
        let _ = self._file.unlock();
    }
}

pub struct Journal {
    file: std::sync::Arc<std::sync::Mutex<File>>,
    path: PathBuf,
}

impl Journal {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Same append-only descriptor and write mutex under the parent session
    /// lock. Whole records stay serialized across parent and owned child tasks;
    /// cloning this journal never creates a second run owner.
    pub(crate) fn duplicate(&self) -> Result<Self, HarnessError> {
        Ok(Self {
            file: self.file.clone(),
            path: self.path.clone(),
        })
    }

    /// Use the already-verified read/append descriptor, rather than resolving
    /// the journal path again to build supervised recovery history.
    pub(crate) fn recovery_records(&self) -> Result<Vec<Record>, HarnessError> {
        let mut bytes = Vec::new();
        {
            let mut file = self
                .file
                .lock()
                .map_err(|_| HarnessError::Journal("journal writer poisoned".into()))?;
            file.rewind()?;
            file.read_to_end(&mut bytes)?;
        }
        records_from_bytes(&bytes)
    }

    pub fn append(&mut self, r: &Record) -> Result<(), HarnessError> {
        self.append_encoded(&encode_line(r, now_ms())?)
    }

    fn append_encoded(&mut self, bytes: &[u8]) -> Result<(), HarnessError> {
        let mut file = self
            .file
            .lock()
            .map_err(|_| HarnessError::Journal("journal writer poisoned".into()))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        Ok(())
    }
}

fn encode_line(record: &Record, ts_ms: u128) -> Result<Vec<u8>, HarnessError> {
    let mut bytes = serde_json::to_vec(&Line {
        ts_ms,
        record: record.clone(),
    })
    .map_err(|e| HarnessError::Journal(e.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Bounded read-only session data for an operator display.
pub struct SessionDisplaySnapshot {
    pub state: SessionState,
    pub records: Vec<(u128, Record)>,
    /// A writer was seen around the read; not a guarantee it is still live.
    pub writer_live: bool,
}

/// One run's lifecycle as derived from the journal (see [`derive_runs`]).
#[derive(Debug, Clone)]
pub struct RunView {
    pub run_id: String,
    /// `admitted`, `running`, `completed`, `failed`, `cancelled` or `uncertain`.
    pub status: &'static str,
    /// The recorded terminal status (`completed`, `failed`, `cancelled`,
    /// `timed_out`, `limit_exceeded`, `uncertain`), or `none`.
    pub engine_status: String,
    pub reason: Option<String>,
    /// No `run_admitted` record: written by a build before M6a.
    pub legacy_no_admission_record: bool,
    /// Attempts of this run with no recorded result (effect unknown).
    pub unknown_effect_attempts: Vec<String>,
    /// Count of recorded tool results by status (`ok`, `error`, `denied`,
    /// `cancelled`, `not_executed`, `uncertain`).
    pub tool_results: std::collections::BTreeMap<String, u32>,
    /// Every recorded tool result of the run in journal order, with the same
    /// identity the ACP projector sends (attempt id, provider call id, tool,
    /// status, truncated).
    pub tool_outcomes: Vec<ToolOutcome>,
    /// Caller-facing diagnostic of the failed provider request, without Router
    /// correlation metadata from the underlying journal record.
    pub provider_failure: Option<crate::provider::ProviderDiagnostic>,
    /// Set when the run stopped at `max_context_bytes` before a request.
    pub context_limit: Option<ContextLimit>,
}

/// One recorded tool result (see [`RunView::tool_outcomes`]).
#[derive(Debug, Clone, Serialize)]
pub struct ToolOutcome {
    pub attempt_id: String,
    pub call_id: String,
    pub tool: String,
    pub status: String,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_id: Option<String>,
}

/// Derive ONE status per run from complete journal records.
///
/// Vocabulary: `admitted` (accepted, not yet started) and `running` exist only
/// while a live writer holds the session; `completed`, `failed`, `cancelled`
/// and `uncertain` are final. A terminal `timed_out` or `limit_exceeded` is
/// `failed` (the recorded value stays in `engine_status`). A run with no
/// terminal record and no live writer is `uncertain` (interrupted): it is never
/// reported `running` or `completed`. A run that has a result-less tool attempt
/// (`unknown` effect) is `uncertain` unless it completed, whatever its terminal
/// record says. A reconciliation record ("run interrupted ...") written by a
/// resume is `uncertain` too. Runs written before M6a have no `run_admitted`
/// record and are derived from what exists (`legacy_no_admission_record`).
/// `writer_live` applies only to the last run (older ones were reconciled).
pub fn derive_runs(
    recs: &[(u128, Record)],
    dangling: &[Dangling],
    writer_live: bool,
) -> Vec<RunView> {
    struct Acc {
        admitted: bool,
        started: bool,
        fin: Option<(String, Option<String>)>,
        results: std::collections::BTreeMap<String, u32>,
        outcomes: Vec<ToolOutcome>,
        diag: Option<crate::provider::ProviderDiagnostic>,
        ctxlim: Option<ContextLimit>,
    }
    let mut order: Vec<String> = vec![];
    let mut accs: std::collections::HashMap<String, Acc> = Default::default();
    let mut names: std::collections::HashMap<&str, &str> = Default::default();
    for (_, r) in recs {
        if let Record::AssistantMessage {
            tool_calls,
            attempt_ids,
            ..
        } = r
        {
            for (c, a) in tool_calls.iter().zip(attempt_ids) {
                names.insert(a, &c.name);
            }
        }
        let run_id = match r {
            Record::RunAdmitted { run_id }
            | Record::RunStarted { run_id, .. }
            | Record::RunFinished { run_id, .. }
            | Record::ToolResult { run_id, .. } => run_id,
            _ => continue,
        };
        if !accs.contains_key(run_id) {
            order.push(run_id.clone());
        }
        let a = accs.entry(run_id.clone()).or_insert(Acc {
            admitted: false,
            started: false,
            fin: None,
            results: Default::default(),
            outcomes: vec![],
            diag: None,
            ctxlim: None,
        });
        match r {
            Record::RunAdmitted { .. } => a.admitted = true,
            Record::RunStarted { .. } => a.started = true,
            Record::RunFinished {
                status,
                reason,
                provider_failure,
                context_limit,
                ..
            } => {
                a.fin = Some((status.clone(), reason.clone()));
                a.diag = provider_failure.as_ref().map(|d| d.for_output());
                a.ctxlim = context_limit.clone();
            }
            Record::ToolResult {
                status,
                attempt_id,
                call_id,
                truncated,
                check_id,
                ..
            } => {
                *a.results.entry(status.clone()).or_default() += 1;
                a.outcomes.push(ToolOutcome {
                    attempt_id: attempt_id.clone(),
                    call_id: call_id.clone(),
                    tool: names.get(attempt_id.as_str()).unwrap_or(&"").to_string(),
                    status: status.clone(),
                    truncated: *truncated,
                    check_id: check_id.clone(),
                });
            }
            _ => {}
        }
    }
    let last = order.len().saturating_sub(1);
    order
        .iter()
        .enumerate()
        .map(|(i, run)| {
            let a = &accs[run];
            let unknown: Vec<String> = dangling
                .iter()
                .filter(|d| &d.run_id == run)
                .map(|d| d.attempt_id.clone())
                .collect();
            let (engine_status, reason) = match &a.fin {
                Some((s, r)) => (s.clone(), r.clone()),
                None => ("none".to_string(), None),
            };
            let interrupted_marker = engine_status == "failed"
                && reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("run interrupted"));
            let status = match a.fin {
                Some(_) if engine_status == "completed" => "completed",
                Some(_) if engine_status == "blocked" => "blocked",
                Some(_) if !unknown.is_empty() || interrupted_marker => "uncertain",
                Some(_) => match engine_status.as_str() {
                    "cancelled" => "cancelled",
                    "uncertain" => "uncertain",
                    _ => "failed",
                },
                None if writer_live && i == last => {
                    if a.started {
                        "running"
                    } else {
                        "admitted"
                    }
                }
                None => "uncertain",
            };
            RunView {
                run_id: run.clone(),
                status,
                engine_status,
                reason,
                legacy_no_admission_record: !a.admitted,
                unknown_effect_attempts: unknown,
                tool_results: a.results.clone(),
                tool_outcomes: a.outcomes.clone(),
                provider_failure: a.diag.clone(),
                context_limit: a.ctxlim.clone(),
            }
        })
        .collect()
}

/// The [`RunView`] of ONE run, for surfaces that report a single task (A2A):
/// the same derivation as [`derive_runs`] (so `show` and A2A cannot disagree on
/// completed/failed/uncertain/running), with the result-less tool attempts of
/// that run taken from `recs`. `active` is "a live writer holds this run now".
/// `None` if the run has no record at all.
pub fn derive_run(recs: &[(u128, Record)], run_id: &str, active: bool) -> Option<RunView> {
    let mut attempts: Vec<String> = vec![];
    let mut resolved: BTreeSet<&str> = BTreeSet::new();
    let mut only_this_run: Vec<(u128, Record)> = vec![];
    for (ts, r) in recs {
        match r {
            Record::ToolAttempt {
                run_id: r,
                attempt_id,
                ..
            } if r == run_id => attempts.push(attempt_id.clone()),
            Record::ToolResult {
                run_id: r,
                attempt_id,
                ..
            } if r == run_id => {
                resolved.insert(attempt_id.as_str());
            }
            _ => {}
        }
        if matches!(r,
            Record::RunAdmitted { run_id: r } | Record::RunStarted { run_id: r, .. }
            | Record::RunFinished { run_id: r, .. } | Record::ToolResult { run_id: r, .. } if r == run_id)
        {
            only_this_run.push((*ts, r.clone()));
        }
    }
    let dangling: Vec<Dangling> = attempts
        .into_iter()
        .filter(|a| !resolved.contains(a.as_str()))
        .map(|attempt_id| Dangling {
            run_id: run_id.to_string(),
            attempt_id,
            call_id: String::new(),
            name: String::new(),
            from_torn_tail: false,
            check_id: None,
        })
        .collect();
    derive_runs(&only_this_run, &dangling, active).pop()
}

#[derive(Default)]
struct Scan {
    started: bool,
    reviews: review::History,
    known: BTreeSet<String>,
    attempted: BTreeSet<String>,
    resolved: BTreeSet<String>,
    pending: Vec<Pending>,
    attempts: Vec<Dangling>,
}

/// Could these unterminated bytes be the start of a `tool_attempt` record?
/// The serialized form is `{"ts_ms":N,"kind":"<kind>",...}`.
fn may_be_tool_attempt(tail: &[u8]) -> bool {
    let s = String::from_utf8_lossy(tail);
    const KEY: &str = "\"kind\":\"";
    match s.find(KEY) {
        Some(i) => {
            let rest = &s[i + KEY.len()..];
            match rest.find('"') {
                Some(j) => &rest[..j] == "tool_attempt",
                None => "tool_attempt".starts_with(rest),
            }
        }
        None => true, // the kind was not written yet: unknown
    }
}

/// Parse a journal without modifying it.
///
/// * newline-terminated line or complete JSON value that cannot be decoded as
///   a record: `JournalCorrupt`
/// * final bytes without a newline that parse as a record: accepted, flagged
///   `unterminated_tail`
/// * final bytes without a newline or a complete JSON value: `torn_tail`
pub fn read_state(home: &Path, path: &Path) -> Result<SessionState, HarnessError> {
    let bytes = crate::private::read(home, path)?;
    parse_state(&bytes)
}

/// Ordinary record consumers, including secondary reads after inspection,
/// never admit workflow owner records.
fn decode_line(raw: &[u8], offset: usize) -> Result<Option<Line>, HarnessError> {
    match decode_record_line(raw, offset) {
        Ok(Some(line)) if matches!(line.record, Record::Workflow { .. }) => {
            Err(workflows::ordinary_refusal())
        }
        // A future or malformed owner event is still not an ordinary journal.
        // Recognize the envelope on the error path as well, so ordinary open
        // does not write its corruption marker in the workflow namespace.
        Err(_) if workflows::has_owner_kind(raw) => Err(workflows::ordinary_refusal()),
        result => result,
    }
}

/// Shared framing. Decode one line, including its newline if present. `None`
/// is a torn tail, which the workflow projector never accepts.
fn decode_record_line(raw: &[u8], offset: usize) -> Result<Option<Line>, HarnessError> {
    let terminated = raw.strip_suffix(b"\n");
    let value = terminated.unwrap_or(raw);
    let error = match serde_json::from_slice(value) {
        Ok(line) => return Ok(Some(line)),
        Err(error) => error,
    };
    if terminated.is_none() {
        // Typed decoding can fail before reaching EOF. Check the whole value's
        // syntax separately. IgnoredAny skips string decoding, so check UTF-8 too.
        let complete = std::str::from_utf8(value)
            .is_ok_and(|text| serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok());
        if !complete {
            return Ok(None);
        }
    }
    Err(HarnessError::JournalCorrupt {
        offset,
        detail: format!("complete record does not parse: {error}"),
    })
}

fn records_from_bytes(bytes: &[u8]) -> Result<Vec<Record>, HarnessError> {
    let mut out = Vec::new();
    let mut offset = 0;
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        if let Some(line) = decode_line(raw, offset)? {
            out.push(line.record);
        }
        offset += raw.len();
    }
    Ok(out)
}

fn parse_state(bytes: &[u8]) -> Result<SessionState, HarnessError> {
    let mut st = SessionState::default();
    let mut scan = Scan::default();
    let mut offset = 0usize;
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        match decode_line(raw, offset)? {
            Some(line) => {
                st.records += 1;
                st.unterminated_tail = !raw.ends_with(b"\n");
                apply(&mut st, line.record, &mut scan, &bytes[..offset])?;
            }
            None => {
                st.torn_tail = Some(TornTail {
                    offset,
                    bytes: raw.len(),
                    possible_tool_attempt: false,
                });
            }
        }
        offset += raw.len();
    }
    if !scan.started {
        return Err(HarnessError::SessionInvalid(
            "journal has no session_started header".into(),
        ));
    }
    if st
        .forked_from
        .as_ref()
        .is_some_and(|lineage| st.records < lineage.context_messages.saturating_add(2))
    {
        return Err(corrupt(0, "incomplete inherited fork context"));
    }
    let Scan {
        resolved,
        attempted,
        pending,
        attempts,
        ..
    } = scan;
    st.dangling = attempts
        .into_iter()
        .filter(|a| !resolved.contains(&a.attempt_id))
        .collect();
    st.unattempted = pending
        .into_iter()
        .filter(|p| !attempted.contains(&p.attempt_id) && !resolved.contains(&p.attempt_id))
        .collect();
    if let Some(t) = st.torn_tail.as_mut() {
        // Calls run sequentially, so a lost attempt record can only belong to
        // the first recorded call that is neither attempted nor answered. If no
        // such call exists the torn record could not have been a tool attempt.
        if may_be_tool_attempt(&bytes[t.offset..]) && !st.unattempted.is_empty() {
            t.possible_tool_attempt = true;
            let p = st.unattempted.remove(0);
            st.dangling.push(Dangling {
                run_id: p.run_id,
                attempt_id: p.attempt_id,
                call_id: p.call_id,
                name: p.name,
                from_torn_tail: true,
                check_id: p.check_id,
            });
        }
    }
    Ok(st)
}

fn corrupt(offset: usize, detail: &str) -> HarnessError {
    HarnessError::JournalCorrupt {
        offset,
        detail: detail.to_string(),
    }
}

fn apply(
    st: &mut SessionState,
    r: Record,
    scan: &mut Scan,
    prefix: &[u8],
) -> Result<(), HarnessError> {
    let offset = prefix.len();
    if st.forked_from.as_ref().is_some_and(|lineage| {
        st.records <= lineage.context_messages.saturating_add(2)
            && !matches!(r, Record::ForkContext { .. })
    }) {
        return Err(corrupt(
            offset,
            "inherited fork context must precede live records",
        ));
    }
    match r {
        Record::Workflow { .. } => return Err(workflows::ordinary_refusal()),
        Record::GoalBound { .. }
        | Record::GoalTeamBound { .. }
        | Record::GoalReviewerDispatchReserved { .. }
        | Record::GoalReviewerReceipt { .. }
        | Record::GoalReviewerReadReserved { .. }
        | Record::GoalReviewerObserved { .. }
        | Record::GoalEvidence { .. }
        | Record::GoalReserved { .. }
        | Record::GoalDisposition { .. }
        | Record::ProviderDispatch { .. }
        | Record::RunControlEnabled { .. }
        | Record::DelegationCheckpointUsage { .. }
        | Record::GroupState { .. }
        | Record::DelegationEnvelope { .. }
        | Record::DelegationCharge { .. }
        | Record::ChildStarted { .. }
        | Record::ChildFinished { .. }
        | Record::ChildLifecycle { .. }
        | Record::ChildOf { .. }
        | Record::ChildModelResponse { .. }
        | Record::ModelUsage { .. }
        | Record::TaskEvent { .. }
        | Record::CompactionUsed { .. }
        | Record::CompactionStarted { .. }
        | Record::CompactionFinished { .. } => {}
        Record::CommandJob {
            run_id,
            job_id,
            state,
            details,
            ..
        } => match state.as_str() {
            "started" => {
                if st.open_jobs.iter().any(|j| j.job_id == job_id) {
                    return Err(corrupt(offset, "duplicate command job start"));
                }
                st.open_jobs.push(OpenJob {
                    run_id,
                    start_attempt: details["start_attempt"].as_str().unwrap_or("").to_string(),
                    job_id,
                    started: details,
                });
            }
            "exited" | "reconciled_unknown" => st.open_jobs.retain(|j| j.job_id != job_id),
            _ => {}
        },
        Record::SessionStarted {
            agent_id,
            session_id,
            provider,
            endpoint_sha256,
            model,
            system_sha256,
            workspace,
            acp_cwd,
            local_project,
            tools,
            ..
        } => {
            if scan.started {
                return Err(corrupt(offset, "duplicate session_started"));
            }
            if acp_cwd.as_deref().is_some_and(|cwd| {
                workspace.is_some() || tools.is_none() || !Path::new(cwd).is_absolute()
            }) {
                return Err(corrupt(offset, "invalid ACP cwd metadata"));
            }
            if local_project.as_deref().is_some_and(|path| {
                workspace.is_some()
                    || acp_cwd.is_some()
                    || tools.is_none()
                    || !Path::new(path).is_absolute()
            }) {
                return Err(corrupt(offset, "invalid local project metadata"));
            }
            st.local_project = local_project;
            scan.started = true;
            st.grants_recorded = tools.is_some();
            st.grants_workspace = workspace;
            st.grants_tools = tools.unwrap_or_default();
            st.acp_cwd = acp_cwd;
            st.agent_id = agent_id;
            st.session_id = session_id;
            st.provider = provider;
            st.endpoint_sha256 = endpoint_sha256;
            st.model = model;
            st.system_sha256 = system_sha256;
        }
        _ if !scan.started => {
            return Err(HarnessError::SessionInvalid(
                "record before session_started".into(),
            ))
        }
        Record::ParallelReview { event } => {
            scan.reviews.accept(st, &event, prefix)?;
            st.messages.extend(event.message());
        }
        Record::HandoffImported { handoff } => {
            if st.records != 2 || !st.grants_recorded || st.acp_cwd.is_some() {
                return Err(corrupt(offset, "invalid handoff position"));
            }
            handoff.validate()?;
            st.messages.push(Message::User {
                content: handoff.context(),
            });
        }
        Record::SessionForked { lineage } => {
            if st.records != 2
                || !valid_session_id(&lineage.parent_session_id)
                || lineage.parent_session_id == st.session_id
                || lineage.parent_record == 0
                || lineage.context_messages == 0
            {
                return Err(corrupt(offset, "invalid fork lineage"));
            }
            st.forked_from = Some(lineage);
        }
        Record::ForkContext { message } => {
            let Some(lineage) = &st.forked_from else {
                return Err(corrupt(offset, "inherited context without fork lineage"));
            };
            if st.records > lineage.context_messages.saturating_add(2)
                || st.messages.len() >= lineage.context_messages
                || matches!(message, Message::System { .. })
            {
                return Err(corrupt(offset, "unexpected inherited fork context"));
            }
            st.messages.push(message);
        }
        Record::InstructionsChanged { new_sha256, .. } => st.system_sha256 = new_sha256,
        Record::SkillsDiscovered { .. } => {}
        Record::GrantsChanged {
            new_workspace,
            new_tools,
            ..
        } => {
            st.grants_recorded = true;
            // The latest granted workspace supersedes older advisory labels.
            // When losing the last file grant, keep that workspace only as
            // a local project. Replay also repairs existing journals.
            if new_workspace.is_some() {
                st.acp_cwd = None;
                st.local_project = None;
            } else if st.grants_workspace.is_some() {
                st.local_project = st.grants_workspace.take();
            }
            st.grants_workspace = new_workspace;
            st.grants_tools = new_tools;
        }
        Record::ApprovalRequested {
            run_id,
            attempt_id,
            check_id,
            ..
        } => {
            if st.open_run.as_deref() != Some(run_id.as_str())
                || !scan.pending.iter().rev().any(|entry| {
                    entry.run_id == run_id
                        && entry.attempt_id == attempt_id
                        && entry.check_id == check_id
                })
                || scan.attempted.contains(&attempt_id)
                || scan.resolved.contains(&attempt_id)
            {
                return Err(corrupt(
                    offset,
                    "approval_requested does not identify an open pending attempt",
                ));
            }
        }
        Record::ApprovalDecision { attempt_id, .. } => {
            if !scan.known.contains(&attempt_id) {
                return Err(corrupt(offset, "approval_decision for unknown attempt id"));
            }
        }
        Record::RunAdmitted { run_id } | Record::RunStarted { run_id, .. } => {
            st.open_run = Some(run_id)
        }
        Record::UserMessage {
            content, images, ..
        } => st.messages.push(if images.is_empty() {
            Message::User { content }
        } else {
            Message::UserImages { content, images }
        }),
        Record::JobNotification {
            state,
            content: Some(content),
            ..
        } if state == "injected" => st.messages.push(Message::User { content }),
        Record::JobNotification { .. } => {}
        Record::FollowUp {
            state,
            content: Some(content),
            ..
        } if state == "injected" => st.messages.push(Message::User { content }),
        Record::FollowUp { .. } => {}
        Record::AssistantMessage {
            run_id,
            content,
            tool_calls,
            attempt_ids,
            check_id,
        } => {
            if attempt_ids.is_empty() && !tool_calls.is_empty() {
                return Err(corrupt(
                    offset,
                    "legacy journal format: this assistant_message has tool calls but no attempt_ids (written by a pre-release build before attempt ids existed). The file is not damaged, but this version cannot safely resume it; start a new session",
                ));
            }
            if attempt_ids.len() != tool_calls.len() {
                return Err(corrupt(
                    offset,
                    "assistant_message attempt_ids do not match tool_calls",
                ));
            }
            for (c, aid) in tool_calls.iter().zip(&attempt_ids) {
                if !scan.known.insert(aid.clone()) {
                    return Err(corrupt(offset, "duplicate attempt id"));
                }
                scan.pending.push(Pending {
                    run_id: run_id.clone(),
                    attempt_id: aid.clone(),
                    call_id: c.id.clone(),
                    name: c.name.clone(),
                    check_id: check_id.clone(),
                });
            }
            // A checker's own investigation turn is never agent context.
            if check_id.is_none() {
                st.messages.push(Message::Assistant {
                    content,
                    tool_calls,
                });
            }
        }
        Record::ToolAttempt {
            run_id,
            attempt_id,
            call_id,
            name,
            check_id,
            ..
        } => {
            if !scan.known.contains(&attempt_id) || !scan.attempted.insert(attempt_id.clone()) {
                return Err(corrupt(
                    offset,
                    "tool_attempt for unknown or repeated attempt id",
                ));
            }
            scan.attempts.push(Dangling {
                run_id,
                attempt_id,
                call_id,
                name,
                from_torn_tail: false,
                check_id,
            });
        }
        Record::ToolResult {
            attempt_id,
            call_id,
            status,
            content,
            check_id,
            ..
        } => {
            if !scan.known.contains(&attempt_id) || !scan.resolved.insert(attempt_id) {
                return Err(corrupt(
                    offset,
                    "tool_result for unknown or repeated attempt id",
                ));
            }
            st.recorded_uncertainty |= status == "uncertain";
            if check_id.is_none() {
                st.messages.push(Message::Tool {
                    tool_call_id: call_id,
                    content,
                });
            }
        }
        Record::RunFinished { .. } => st.open_run = None,
        Record::HookConfigured { .. } => {}
        Record::BeforeStopCheck {
            run_id, check_id, ..
        } => st.pending_check = Some((run_id, check_id)),
        Record::GoalDecision {
            decision, feedback, ..
        } => {
            if decision == "continue" {
                if let Some(content) = feedback {
                    st.messages.push(Message::User { content });
                }
            }
        }
        Record::BeforeStopDecision {
            check_id,
            decision,
            feedback,
            ..
        } => {
            if st.pending_check.as_ref().map(|(_, c)| c) == Some(&check_id) {
                st.pending_check = None;
            }
            // A delivered continuation is part of the session context.
            if decision == "continue" {
                if let Some(f) = feedback {
                    st.messages.push(Message::User { content: f });
                }
            }
        }
    }
    Ok(())
}

/// QB1 startup admission: every non-directory entry directly in any
/// `home/agents/<agent>/sessions/` (journals, locks, markers, sidecars) with
/// more than one hard link. FAIL CLOSED: a home, `agents/` or `sessions/`
/// directory that does not exist is legitimately empty; one that exists but
/// cannot be opened or listed, or an entry whose type/link count cannot be
/// read, is an `Err` (never treated as "no links"). Entries are inspected with
/// `fstatat(AT_SYMLINK_NOFOLLOW)` beneath directory descriptors, so a
/// write-only journal is still checked. Symlinks are never followed (the
/// state code never follows them either).
pub fn linked_session_files(home: &Path) -> Result<Vec<PathBuf>, String> {
    use crate::beneath::{Dir, Kind};
    let absent = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let unverifiable = |p: &Path, e: std::io::Error| {
        format!("harness state {} cannot be verified ({e})", p.display())
    };
    let mut out = vec![];
    let base = match Dir::open_base(home) {
        Ok(b) => b,
        Err(e) if absent(&e) => return Ok(out),
        Err(e) => return Err(unverifiable(home, e)),
    };
    let agents_rel = Path::new("agents");
    let agents = match base.list(agents_rel) {
        Ok(a) => a,
        Err(e) if absent(&e) => return Ok(out),
        Err(e) => return Err(unverifiable(&home.join(agents_rel), e)),
    };
    for (agent, kind) in agents {
        let agent_rel = agents_rel.join(&agent);
        let is_dir = match kind {
            Kind::Dir => true,
            Kind::Other => {
                base.stat_nofollow(&agent_rel)
                    .map_err(|e| unverifiable(&home.join(&agent_rel), e))?
                    .0
                    == libc::S_IFDIR as u32
            }
            _ => false,
        };
        if !is_dir {
            continue;
        }
        let sessions = agent_rel.join("sessions");
        let entries = match base.list(&sessions) {
            Ok(x) => x,
            Err(e) if absent(&e) => continue,
            Err(e) => return Err(unverifiable(&home.join(&sessions), e)),
        };
        for (name, kind) in entries {
            if kind == Kind::Dir {
                continue;
            }
            let rel = sessions.join(&name);
            let (ty, nlink) = base
                .stat_nofollow(&rel)
                .map_err(|e| unverifiable(&home.join(&rel), e))?;
            if ty != libc::S_IFDIR as u32 && nlink > 1 {
                out.push(home.join(rel));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod lock_pid_tests {
    use super::{holder_pid, HarnessError, SessionIdentity, SessionStore};
    use std::io::Write;
    use std::path::Path;

    #[test]
    fn a_second_lock_reports_the_holders_pid() {
        let d = tempfile::tempdir().unwrap();
        let st = SessionStore::new(d.path(), "tester");
        let held = st.lock("session-0001").unwrap();
        match st.lock("session-0001") {
            Err(HarnessError::SessionLocked(pid)) => assert_eq!(pid, std::process::id()),
            other => panic!("expected SessionLocked, got {:?}", other.err()),
        }
        drop(held);
    }

    #[test]
    fn dropping_the_guard_releases_the_lock_with_a_descriptor_alias_open() {
        let d = tempfile::tempdir().unwrap();
        let st = SessionStore::new(d.path(), "tester");
        let session = "session-0001";
        for shared in [false, true] {
            let writer = st.lock(session).unwrap();
            let held = if shared {
                drop(writer);
                st.lock_existing_for_read(session).unwrap()
            } else {
                writer
            };
            // dup shares the flock's open file description, just like the
            // short interval before a concurrent spawn execs its child.
            let alias = held._file.try_clone().unwrap();
            assert!(matches!(
                st.lock(session),
                Err(HarnessError::SessionLocked(_))
            ));
            drop(held);
            let next = st.lock(session).expect("the old guard has finished");
            drop(alias);
            assert!(st.writer_live(session).unwrap());
            drop(next);
        }
    }

    #[test]
    fn holder_pid_reads_the_open_handle_not_the_path() {
        let d = tempfile::tempdir().unwrap();
        let lp = d.path().join("s.lock");
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&lp)
            .unwrap();
        write!(f, "4242").unwrap();
        // Swap the path for a symlink to a different PID after the open.
        let other = d.path().join("other");
        std::fs::write(&other, "777").unwrap();
        std::fs::remove_file(&lp).unwrap();
        std::os::unix::fs::symlink(&other, &lp).unwrap();
        assert_eq!(holder_pid(&mut f), 4242);
        // Garbage or empty content still fails closed to 0.
        f.set_len(0).unwrap();
        assert_eq!(holder_pid(&mut f), 0);
        write!(f, "not-a-pid").unwrap();
        assert_eq!(holder_pid(&mut f), 0);
    }

    fn test_identity() -> SessionIdentity {
        SessionIdentity {
            provider: "p".into(),
            endpoint_sha256: "e".into(),
            model: "m".into(),
            system_sha256: "s".into(),
            instructions: vec![],
            workspace: None,
            tools: vec![],
        }
    }

    /// Helper process for the test below: cannot write more than a few bytes,
    /// so the header append fails inside `create`.
    #[test]
    fn torn_create_helper() {
        let Ok(home) = std::env::var("NH3_B05D_HOME") else {
            return;
        };
        // SAFETY: plain libc calls in a throwaway helper process.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let lim = libc::rlimit {
                rlim_cur: 10,
                rlim_max: 10,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
        }
        let st = SessionStore::new(Path::new(&home), "tester");
        assert!(st.create("session-0001", &test_identity()).is_err());
    }

    #[test]
    fn a_failed_creation_never_leaves_a_headerless_session_journal() {
        let d = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "journal::lock_pid_tests::torn_create_helper",
                "--nocapture",
            ])
            .env("NH3_B05D_HOME", d.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let st = SessionStore::new(d.path(), "tester");
        assert!(st.list().unwrap().is_empty(), "no session may be listed");
        assert!(st.inspect("session-0001").is_err());
        assert!(!st.path("session-0001").unwrap().exists());
    }

    #[test]
    fn a_failed_creation_removes_its_temp_file_and_a_retry_succeeds() {
        let d = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "journal::lock_pid_tests::torn_create_helper",
                "--nocapture",
            ])
            .env("NH3_B05D_HOME", d.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let st = SessionStore::new(d.path(), "tester");
        let dir = st
            .path("session-0001")
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let names = crate::private::list_names(d.path(), &dir).unwrap();
        assert!(names.iter().all(|n| !n.ends_with(".creating")), "{names:?}");
        assert!(st.create("session-0001", &test_identity()).is_ok());
    }

    #[test]
    fn rename_noreplace_holds_when_the_target_appears_after_the_precheck() {
        let d = tempfile::tempdir().unwrap();
        let st = SessionStore::new(d.path(), "tester");
        let p = st.path("session-0001").unwrap();
        let (home, p2) = (d.path().to_path_buf(), p.clone());
        super::tests_hook::set(Box::new(move |path| {
            assert_eq!(path, p2);
            let mut f = crate::private::create_new(&home, path, false).unwrap();
            std::io::Write::write_all(&mut f, b"existing\n").unwrap();
        }));
        let Err(e) = st.create("session-0001", &test_identity()) else {
            panic!("create must refuse");
        };
        // "File exists (os error 17)" comes from the kernel NOREPLACE check, not the pre-check.
        assert!(e.to_string().contains("File exists"), "{e}");
        assert_eq!(std::fs::read(&p).unwrap(), b"existing\n");
        let names = crate::private::list_names(d.path(), p.parent().unwrap()).unwrap();
        assert!(names.iter().all(|n| !n.ends_with(".creating")), "{names:?}");
    }

    #[test]
    fn complete_malformed_record_is_not_a_torn_tail() {
        let d = tempfile::tempdir().unwrap();
        let st = SessionStore::new(d.path(), "tester");
        let journal = st.create("session-0001", &test_identity()).unwrap();
        let mut bytes = std::fs::read(journal.path()).unwrap();
        let offset = bytes.len();
        bytes.extend_from_slice(b"not-json\n");
        assert!(
            matches!(super::parse_state(&bytes), Err(HarnessError::JournalCorrupt { offset: n, .. }) if n == offset)
        );
        bytes.pop();
        assert!(super::parse_state(&bytes).unwrap().torn_tail.is_some());
    }

    #[test]
    fn incomplete_json_with_an_early_typed_error_remains_a_torn_tail() {
        let tail = br#"{"ts_ms":1,"ts_ms":2,"kind":"tool_attempt""#;
        let Err(error) = serde_json::from_slice::<super::Line>(tail) else {
            panic!("typed decoding should fail");
        };
        assert!(error.is_data(), "{error}");
        assert!(super::decode_line(tail, 0).unwrap().is_none());
    }

    #[test]
    fn byte_invalid_unterminated_garbage_remains_a_torn_tail() {
        let tail = b"{\"ts_ms\":1,\"kind\":\"\xff\"}";
        assert!(super::decode_line(tail, 0).unwrap().is_none());
    }

    #[test]
    fn creation_is_complete_private_and_refuses_to_replace() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let st = SessionStore::new(d.path(), "tester");
        let j = st.create("session-0001", &test_identity()).unwrap();
        let p = st.path("session-0001").unwrap();
        assert_eq!(j.path(), p);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let before = std::fs::read(&p).unwrap();
        assert!(before.ends_with(b"\n") && st.inspect("session-0001").is_ok());
        assert!(st.create("session-0001", &test_identity()).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), before);
        let names = crate::private::list_names(d.path(), p.parent().unwrap()).unwrap();
        assert!(names.iter().all(|n| !n.ends_with(".creating")), "{names:?}");
    }
}

#[cfg(test)]
mod tests_hook {
    type Hook = Box<dyn FnOnce(&std::path::Path)>;
    thread_local!(static H: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) });
    pub fn set(f: Hook) {
        H.with(|h| *h.borrow_mut() = Some(f));
    }
    pub fn take() -> Option<Hook> {
        H.with(|h| h.borrow_mut().take())
    }
}
