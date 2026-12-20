//! Structured events. The CLI prints these as JSONL. Individual non-CLI surfaces
//! deliberately project only their supported event variants.

use serde::Serialize;
use serde_json::Value;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Opt-in (`limits.auto_compact_bytes`) semantic compaction attempted or
    /// skipped just before a resumed run. Carries no run id (`seq` 0): it
    /// precedes the run. `completed` = a validated summary now exists; `failed`
    /// = a request was charged but produced no usable summary (the original
    /// history is untouched); `skipped` = no request was made.
    AutoCompaction {
        status: String,
        reason: Option<String>,
        before_bytes: usize,
        threshold_bytes: usize,
        selection: Option<crate::journal::compaction::Selection>,
    },
    /// An opt-in checkpoint inserted by an active run after a complete tool
    /// round and before its next model request. Unlike `auto_compaction`, this
    /// carries the active run's normal sequence and identity. It is JSONL-only:
    /// ACP and interactive text deliberately render no compatibility surface.
    InRunAutoCompaction {
        status: String,
        reason: Option<String>,
        before_bytes: usize,
        threshold_bytes: usize,
        selection: Option<crate::journal::compaction::Selection>,
    },
    GroupProgress {
        parent_attempt: String,
        group_id: String,
        status: String,
    },
    ChildProgress {
        #[serde(skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        parent_attempt: String,
        task_id: String,
        child_session: String,
        status: String,
    },
    SessionStarted {
        agent_id: String,
        model: String,
        resumed: bool,
        /// A torn or unterminated journal tail was repaired when taking ownership.
        repaired_tail: bool,
    },
    InstructionsChanged {
        old_sha256: String,
        new_sha256: String,
    },
    /// WARNING: harness state that already existed is accessible to group or
    /// others (`mode` is the octal permission bits, e.g. `0755`). The harness
    /// never chmods state it did not create: the operator tightens it (see the
    /// README, "State permissions"). Emitted once per run per path.
    StatePermissionsLoose {
        path: String,
        mode: String,
    },
    /// An MCP server connected for this run: negotiated version, exposed and
    /// rejected tools. Everything in it came from an untrusted server except
    /// the harness's own verdicts.
    McpServer {
        report: crate::mcp::McpReport,
    },
    /// Skills found for this agent at session start (provenance: source root,
    /// relative path, SKILL.md sha256 and bytes, declared metadata) and the
    /// packages that were skipped, with the reason. Untrusted author data.
    SkillsDiscovered {
        skills: Vec<Value>,
        diagnostics: Vec<crate::skills::Diagnostic>,
    },
    /// Metadata for an explicit goal readback that did not admit a model run.
    GoalStatus {
        goal_id: String,
        disposition: crate::journal::goals::Disposition,
        reason: Option<String>,
    },
    RunStarted {
        system_sha256: String,
    },
    ProviderStreamRetry {
        failed_request_ordinal: u32,
        stage: String,
    },
    ModelRequest {
        turn: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        requested_reasoning_effort: Option<crate::reasoning::ReasoningEffort>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_effort_reason: Option<crate::reasoning::ReasoningReason>,
        messages: usize,
        tools: usize,
    },
    ModelResponse {
        turn: u32,
        content_bytes: usize,
        tool_calls: usize,
        finish_reason: Option<String>,
        served_model: Option<String>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
    },
    AssistantMessage {
        content: Option<String>,
    },
    /// A fragment of assistant text as it streams from the provider. Only
    /// emitted when `provider.stream = true`; the complete message still
    /// follows as `assistant_message` (and is what the journal records).
    AssistantDelta {
        text: String,
    },
    /// The model request for this turn exceeded `limits.max_context_bytes`, so
    /// the CONTENT of the oldest tool results was replaced by a short marker in
    /// the request only, and the request then fit. The journal keeps every
    /// result unchanged. (A request that still does not fit is not sent: the
    /// run finishes `limit_exceeded` with a `context_limit`.)
    ContextCompacted {
        turn: u32,
        elided_messages: usize,
        elided_bytes: usize,
        request_bytes: usize,
    },
    /// The grant set recorded for the session differs from the current one and
    /// the operator explicitly allowed continuing; the change is journaled.
    GrantsChanged {
        old_workspace: Option<String>,
        new_workspace: Option<String>,
        old_tools: Vec<String>,
        new_tools: Vec<String>,
    },
    /// A tool call was proposed by the model; emitted before any approval
    /// decision or attempt. `approval` is the policy mode (`allow`/`ask`/`deny`)
    /// or `not_granted` for an ungranted/unknown tool.
    ToolProposed {
        attempt_id: String,
        call_id: String,
        name: String,
        arguments: Value,
        effect: String,
        approval: String,
    },
    /// The approval decision for an `ask` tool, journaled before the effect.
    ToolApproval {
        attempt_id: String,
        call_id: String,
        name: String,
        /// `allow`, `deny` or `cancelled`.
        decision: String,
        /// Who decided (`approver`, `policy`, ...).
        source: String,
        reason: Option<String>,
    },
    /// The run was cancelled or timed out while the tool was in flight. The
    /// attempt stays unresolved in the journal: its effect is UNKNOWN.
    ToolInterrupted {
        attempt_id: String,
        call_id: String,
        name: String,
        reason: String,
    },
    ToolDenied {
        call_id: String,
        name: String,
        reason: String,
    },
    ToolAttempt {
        attempt_id: String,
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        attempt_id: String,
        call_id: String,
        name: String,
        status: String,
        output: String,
        truncated: bool,
    },
    /// The opt-in `before_stop` hook in force for this run (identity only).
    HookConfigured {
        hook: String,
        config_sha256: String,
        prompt_sha256: String,
        max_checks: u32,
        max_continuations: u32,
        max_no_progress: u32,
        check_timeout_secs: u64,
        /// Read-only tools the checker may investigate with (empty = none).
        #[serde(skip_serializing_if = "Vec::is_empty")]
        checker_tools: Vec<String>,
    },
    /// A `before_stop` check began (same data as the durable journal record).
    BeforeStopCheck {
        check_id: String,
        ordinal: u32,
        config_sha256: String,
        turn: u32,
        evidence_refs: Vec<String>,
        evidence_bytes: usize,
    },
    /// The check's decision: `complete`, `continue`, `blocked` or a fail-closed
    /// outcome (`invalid`, `error`, `timeout`, `cancelled`, `interrupted`).
    BeforeStopDecision {
        check_id: String,
        decision: String,
        reason: Option<String>,
        evidence: Vec<crate::hooks::EvidenceRef>,
        unmet_criteria: Vec<String>,
        next_action: Option<String>,
        blocker: Option<String>,
        /// The checker's OWN investigation tool attempts in this check.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        checker_attempts: Vec<String>,
        checks: u32,
        continuations: u32,
        no_progress: u32,
    },
    RunFinished {
        status: String,
        reason: Option<String>,
        final_text: Option<String>,
        turns: u32,
        tool_calls: u32,
        /// Redacted diagnostic when a provider request failed the run.
        /// Router correlation metadata is kept in the journal, not the event.
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_failure: Option<crate::provider::ProviderDiagnostic>,
        /// Set when the run stopped at `limits.max_context_bytes` before its
        /// next model request was sent (same value as the journal record).
        #[serde(skip_serializing_if = "Option::is_none")]
        context_limit: Option<crate::journal::ContextLimit>,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct Envelope {
    pub seq: u64,
    pub ts_ms: u128,
    pub session_id: String,
    pub run_id: Option<String>,
    /// Set on every event emitted while a `before_stop` CHECKER is running
    /// (its tool calls, approvals and results): attributes them to the check,
    /// not to the working agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_id: Option<String>,
    #[serde(flatten)]
    pub event: Event,
}

pub trait EventSink: Send + Sync {
    fn emit(&self, env: &Envelope);

    #[doc(hidden)]
    fn wants_goal_view(&self) -> bool {
        false
    }

    #[doc(hidden)]
    fn goal_view(&self, _view: crate::goal::view::GoalView) {}
}

pub struct NullSink;
impl EventSink for NullSink {
    fn emit(&self, _: &Envelope) {}
}

#[derive(Default)]
pub struct VecSink(pub Mutex<Vec<Envelope>>);
impl EventSink for VecSink {
    fn emit(&self, env: &Envelope) {
        self.0.lock().unwrap().push(env.clone());
    }
}
impl VecSink {
    pub fn events(&self) -> Vec<Envelope> {
        self.0.lock().unwrap().clone()
    }
}

pub struct JsonlSink;
impl EventSink for JsonlSink {
    fn emit(&self, env: &Envelope) {
        if let Ok(s) = serde_json::to_string(env) {
            println!("{s}");
        }
    }
}

pub fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
