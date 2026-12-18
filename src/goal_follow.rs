//! A bounded foreground wait for a single existing Workboard goal.
//! The normal engine is still the only writer and checks Workboard under its
//! existing admission lock before it can spend a request or call a tool.

use super::{prepare, Selection};
use soulsteads_harness::config::{Config, Loaded};
use soulsteads_harness::events::JsonlSink;
use soulsteads_harness::journal::{
    goals::{self, Disposition, Progress},
    SessionStore,
};
use soulsteads_harness::{HarnessError, RunStatus};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const POLL_INTERVAL: Duration = Duration::from_millis(750);

fn inspect(store: &SessionStore, session: &str) -> Result<Progress, HarnessError> {
    goals::progress(&store.records(session)?)?
        .ok_or_else(|| HarnessError::SessionInvalid("session has no durable goal".into()))
}

fn load_unchanged(
    path: &Path,
    home: &Path,
    original_sha256: Option<&str>,
) -> Result<Loaded, HarnessError> {
    let loaded = Config::load_for_home(path, home)?;
    if original_sha256.is_some_and(|sha| loaded.source_sha256 != sha) {
        return Err(HarnessError::Config(
            "foreground goal configuration changed; no turn admitted".into(),
        ));
    }

    let c = &loaded.config;
    if c.goal.is_none()
        || !c.mcp_servers.is_empty()
        || c.commands.is_some()
        || c.delegation.is_some()
        || c.trusted_launch.is_some()
        || !c.grants.tools.iter().any(|tool| {
            c.grants
                .approval
                .get(tool)
                .is_none_or(|mode| matches!(mode, soulsteads_harness::policy::ApprovalMode::Allow))
        })
        || c.grants.tools.iter().any(|tool| {
            !matches!(
                tool.as_str(),
                "read_file" | "write_file" | "edit_file" | "list_dir" | "search_files"
            )
        })
    {
        return Err(HarnessError::Config(
            "goal-follow requires a Workboard goal and only scoped local file tools".into(),
        ));
    }
    Ok(loaded)
}

pub(super) fn waiting_reason(status: RunStatus, reason: Option<&str>) -> bool {
    status == RunStatus::Blocked
        && reason.is_some_and(|reason| {
            reason.starts_with("goal_awaiting_review:")
                || reason.starts_with("goal_no_actionable_work:")
        })
}

pub(super) async fn run(
    path: &Path,
    home: &Path,
    session: String,
    wait_seconds: u64,
    task: Option<String>,
) -> Result<RunStatus, HarnessError> {
    let loaded = load_unchanged(path, home, None)?;
    let original = loaded.source_sha256.clone();
    let store = SessionStore::new(home, &loaded.config.agent.id);
    let initial = inspect(&store, &session)?;
    if initial.disposition != Disposition::Waiting {
        return Err(HarnessError::SessionInvalid(
            "goal-follow requires an existing waiting goal".into(),
        ));
    }

    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt =
        signal(SignalKind::interrupt()).map_err(|e| HarnessError::Io(e.to_string()))?;
    let mut terminate =
        signal(SignalKind::terminate()).map_err(|e| HarnessError::Io(e.to_string()))?;
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_task = tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
        signal_cancel.cancel();
    });

    let result = async {
        let deadline = Instant::now() + Duration::from_secs(wait_seconds);
        loop {
            if cancel.is_cancelled() {
                return Ok(RunStatus::Cancelled);
            }
            let current = inspect(&store, &session)?;
            if current.binding.goal_id != initial.binding.goal_id {
                return Err(HarnessError::SessionInvalid("durable goal identity changed".into()));
            }
            if current.disposition != Disposition::Waiting {
                // Another process moved the goal. This follower may not infer
                // or certify the result on behalf of that process.
                return Err(HarnessError::SessionInvalid("goal is no longer waiting".into()));
            }
            if Instant::now() >= deadline
                || u64::try_from(soulsteads_harness::events::now_ms()).unwrap_or(u64::MAX)
                    >= current.binding.deadline_ms
            {
                println!("{}", serde_json::json!({"type":"goal_follow_stopped","session_id":session,"reason":"wait_expired"}));
                return Ok(RunStatus::TimedOut);
            }

            let mut loaded = load_unchanged(path, home, Some(&original))?;
            // No MCP, provider selection, new grants or approval overrides.
            let (engine, _) = prepare(
                &mut loaded,
                home,
                &Selection::default(),
                Arc::new(JsonlSink),
                None,
                &cancel,
            )
            .await?;
            let outcome = engine
                .follow_waiting_goal(session.clone(), initial.binding.goal_id.clone(), task.clone(), deadline, cancel.clone())
                .await?;

            if !waiting_reason(outcome.status, outcome.reason.as_deref()) {
                return Ok(outcome.status);
            }
            let wake = (Instant::now() + POLL_INTERVAL).min(deadline);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(RunStatus::Cancelled),
                _ = tokio::time::sleep_until(wake) => {},
            }
        }
    }
    .await;
    signal_task.abort();
    result
}
