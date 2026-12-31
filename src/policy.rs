//! Policy layer: grants, per-tool approval modes and limits, enforced in code.
//! Prompts are never relied on.
//!
//! A tool must first be *granted* (`grants.tools`). A granted tool then has an
//! approval mode: `allow` (run), `ask` (an [`Approver`] must say yes before the
//! effect; no approver means denied) or `deny` (never runs). The default mode
//! of a granted tool is `allow`, preserving the explicit-grant semantics of M1;
//! operators who want a human in the loop set `ask` per tool.

use crate::config::{ApprovalFloor, BeforeToolConfig, Grants, Limits};
use crate::tools::Effect;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Allow,
    Ask,
    Deny,
}

impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub granted_tools: BTreeSet<String>,
    /// Tools the operator's policy denies and that are therefore never shown
    /// to the model (deny-listed MCP tools). A call to one by name is refused
    /// with a message that says so, instead of "not granted" (unknown).
    pub denied_by_policy: BTreeSet<String>,
    pub approval: BTreeMap<String, ApprovalMode>,
    pub limits: Limits,
    pub(crate) before_tool: BeforeToolConfig,
}

impl Policy {
    pub fn new(grants: &Grants, limits: &Limits) -> Self {
        let mut approval = grants.approval.clone();
        if grants
            .tools
            .iter()
            .any(|t| t == crate::tools::searxng::NAME)
        {
            approval
                .entry(crate::tools::searxng::NAME.into())
                .or_insert(ApprovalMode::Ask);
        }
        Self {
            granted_tools: grants.tools.iter().cloned().collect(),
            denied_by_policy: BTreeSet::new(),
            approval,
            limits: limits.clone(),
            before_tool: BeforeToolConfig::default(),
        }
    }

    /// Configured grants and hook floors for offline checks of built-in tools.
    pub fn from_config(config: &crate::config::Config) -> Self {
        let mut policy = Self::new(&config.grants, &config.limits);
        policy.before_tool = config.hooks.before_tool;
        policy
    }

    /// Err(reason) when the call must not run.
    pub fn authorize_tool(&self, name: &str) -> Result<(), String> {
        if self.granted_tools.contains(name) {
            Ok(())
        } else if self.denied_by_policy.contains(name) {
            Err(format!(
                "tool `{name}` is denied by operator policy (explicit `deny`, or its server's default_approval is deny); it exists but is never offered or run"
            ))
        } else {
            Err(format!("tool `{name}` is not granted to this agent"))
        }
    }

    pub fn approval_mode(&self, name: &str) -> ApprovalMode {
        self.approval
            .get(name)
            .copied()
            .unwrap_or(ApprovalMode::Allow)
    }

    /// Approval after the hook. Check the grant separately; a mode is not a grant.
    pub fn effective_approval(&self, name: &str, effect: Effect) -> ApprovalMode {
        let floor = match effect {
            Effect::ReadOnly => self.before_tool.read_only,
            Effect::Mutating => self.before_tool.mutating,
            Effect::Unknown => self.before_tool.unknown,
        };
        let floor = match floor {
            None => ApprovalMode::Allow,
            Some(ApprovalFloor::Ask) => ApprovalMode::Ask,
            Some(ApprovalFloor::Deny) => ApprovalMode::Deny,
        };
        let required = if name == crate::workspace_edit::TOOL {
            ApprovalMode::Ask
        } else {
            ApprovalMode::Allow
        };
        self.approval_mode(name).max(floor).max(required)
    }
}

/// What an approver is asked to decide.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub session_id: String,
    pub run_id: String,
    /// Harness attempt id (unique; the provider call id may repeat).
    pub attempt_id: String,
    pub call_id: String,
    pub tool: String,
    pub arguments: Value,
    pub effect: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow {
        source: String,
    },
    Deny {
        source: String,
        reason: String,
    },
    /// The approver (or the human behind it) cancelled the turn instead of
    /// answering. The tool does not run and the run ends as cancelled.
    Cancelled {
        source: String,
    },
}

#[async_trait]
pub trait Approver: Send + Sync {
    /// Decide whether `req` may run. The engine races this against run
    /// cancellation and the deadline and drops it when either wins.
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision;
}

/// Fail-closed default: nobody is there to approve, so every `ask` is denied.
pub struct DenyAsk;

#[async_trait]
impl Approver for DenyAsk {
    async fn approve(&self, _: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
        ApprovalDecision::Deny {
            source: "no_approver".into(),
            reason: "tool requires approval but no interactive approver is attached; denied (fail closed)".into(),
        }
    }
}

/// Explicitly configured blanket approval (the CLI `--approve-ask` flag).
pub struct ApproveAll;

#[async_trait]
impl Approver for ApproveAll {
    async fn approve(&self, _: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
        ApprovalDecision::Allow {
            source: "cli_flag_approve_ask".into(),
        }
    }
}
