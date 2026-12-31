//! Operator-started, read-only recovery of an existing independent peer send.
use super::{client, receipts, GET_TOOL, SEND_TOOL};
use crate::config::Config;
use crate::journal::SessionStore;
use crate::policy::{ApprovalMode, Policy};
use crate::tools::Effect;
use crate::HarnessError;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// This is a qualified observation of a peer's report, not proof that the
/// reviewer is correct or authorization to advance any goal or run.
#[derive(Debug, Serialize)]
pub struct ReconciledTask {
    pub session_id: String,
    pub run_id: String,
    pub attempt_id: String,
    pub peer: String,
    pub task_id: String,
    pub receipt_offset: usize,
    pub receipt_sha256: String,
    pub observation: Value,
}

impl ReconciledTask {
    pub fn peer_reported_completed(&self) -> bool {
        self.observation["state"] == "TASK_STATE_COMPLETED"
    }
}

/// Read at most one task snapshot, deriving its peer, task and context
/// exclusively from the selected local journal attempt.
pub async fn reconcile_peer_task(
    config: &Config,
    home: &Path,
    session: &str,
    attempt: &str,
    cancel: &CancellationToken,
) -> Result<ReconciledTask, HarnessError> {
    reconcile_selected_task(config, home, session, attempt, None, cancel).await
}

/// Bind an interactive selection to the same receipt even if the journal
/// changed between opening a report and asking for a network read.
pub struct ReceiptPin<'a> {
    pub project: Option<&'a Path>,
    pub peer: &'a str,
    pub task_id: &'a str,
    pub run_id: &'a str,
    pub receipt_offset: usize,
    pub receipt_sha256: &'a str,
}

pub async fn reconcile_selected_task(
    config: &Config,
    home: &Path,
    session: &str,
    attempt: &str,
    selection: Option<ReceiptPin<'_>>,
    cancel: &CancellationToken,
) -> Result<ReconciledTask, HarnessError> {
    let error = HarnessError::A2aReadback;
    if cancel.is_cancelled() {
        return Err(error("reconciliation_cancelled: no task read dispatched"));
    }
    config.validate()?;
    let policy = Policy::from_config(config);
    authorize(&policy)?;
    if config
        .grants
        .workspace
        .as_ref()
        .is_some_and(|workspace| crate::workspace_overlaps_home(&crate::resolved(workspace), home))
    {
        return Err(error("unsafe_workspace: A2A receipt recovery requires a workspace separate from the Harness home"));
    }
    let store = SessionStore::new(home, &config.agent.id).with_single_link(true);
    let _lock = store.lock_existing_for_read(session)?;
    if let Some(pin) = &selection {
        check_selected_project(&store, session, pin.project)?;
    }
    let binding = receipts::reconciliation(&store, session, attempt, &config.a2a_peers)?;
    if selection.is_some_and(|pin| {
        pin.peer != binding.peer
            || pin.task_id != binding.task_id
            || pin.run_id != binding.run_id
            || pin.receipt_offset != binding.receipt_offset
            || pin.receipt_sha256 != binding.receipt_sha256
    }) {
        return Err(error("receipt changed, reopen the report"));
    }
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(error("reconciliation_cancelled: task read stopped; no resend attempted"));
        }
        result = client::reconcile_task(config, &binding.peer, &binding.task_id, &binding.context_sha256) => result?,
    };
    let observation = serde_json::from_str(&response)
        .map_err(|_| error("response_invalid: expected a validated peer receipt projection"))?;
    Ok(ReconciledTask {
        session_id: session.into(),
        run_id: binding.run_id,
        attempt_id: attempt.into(),
        peer: binding.peer,
        task_id: binding.task_id,
        receipt_offset: binding.receipt_offset,
        receipt_sha256: binding.receipt_sha256,
        observation,
    })
}

// Call under the existing session read lock, before resolving the selected receipt.
fn check_selected_project(
    store: &SessionStore,
    session: &str,
    project: Option<&Path>,
) -> Result<(), HarnessError> {
    let snapshot = store.display_snapshot(session)?;
    if !snapshot.state.grants_recorded || snapshot.state.project() != project {
        return Err(HarnessError::A2aReadback(
            "session project changed, reopen the report",
        ));
    }
    Ok(())
}

pub(crate) fn authorize(policy: &Policy) -> Result<(), HarnessError> {
    let error = HarnessError::A2aReadback;
    if policy.authorize_tool(GET_TOOL).is_err()
        || policy.authorize_tool(SEND_TOOL).is_err()
        || policy.effective_approval(SEND_TOOL, Effect::Unknown) == ApprovalMode::Deny
    {
        return Err(error("grant_revoked: a2a_send and a2a_get_task must remain granted and send policy must not deny"));
    }
    if policy.effective_approval(GET_TOOL, Effect::ReadOnly) != ApprovalMode::Allow {
        return Err(error("read_permission_required: read policy must allow reconciliation; this command does not bypass approval"));
    }
    Ok(())
}

#[cfg(test)]
mod project_tests {
    use super::*;
    use crate::journal::SessionIdentity;

    #[test]
    fn selected_project_is_checked_under_a_read_only_session_lock() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path(), "tester").with_single_link(true);
        let project = root.path().join("synthetic-project");
        let session = "session-0001";
        let identity = SessionIdentity {
            provider: "synthetic".into(),
            endpoint_sha256: "fixture-endpoint".into(),
            model: "fixture".into(),
            system_sha256: "fixture-system".into(),
            instructions: vec![],
            workspace: Some(project.to_str().unwrap().into()),
            tools: vec![],
        };
        let writer = store.lock(session).unwrap();
        drop(store.create(session, &identity).unwrap());
        drop(writer);
        let journal = store.path(session).unwrap();
        let marker = journal.with_extension("lock");
        let before = std::fs::read(&journal).unwrap();
        let marker_before = std::fs::read(&marker).unwrap();
        let _reader = store.lock_existing_for_read(session).unwrap();
        assert!(check_selected_project(&store, session, Some(&project)).is_ok());
        assert!(check_selected_project(&store, session, None).is_err());
        assert!(check_selected_project(&store, session, Some(&root.path().join("other"))).is_err());
        assert_eq!(std::fs::read(journal).unwrap(), before);
        assert_eq!(std::fs::read(marker).unwrap(), marker_before);
    }
}
