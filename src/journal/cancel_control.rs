//! Explicit same-account cancellation for one live run. The execution owner
//! reads a private exact-match request; a client never signals a discovered PID.

use super::{is_harness_id, SessionStore};
use crate::error::HarnessError;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

fn marker(store: &SessionStore, session: &str, run: &str) -> Result<PathBuf, HarnessError> {
    if !is_harness_id(run) {
        return Err(HarnessError::Config(
            "run must be a canonical UUIDv4".into(),
        ));
    }
    Ok(store.path(session)?.with_extension(format!("cancel.{run}")))
}

fn is_marker(home: &Path, path: &Path) -> bool {
    crate::private::open_read(home, path)
        .and_then(|f| f.metadata())
        .is_ok_and(|md| {
            md.len() == 0
                && md.nlink() == 1
                && md.mode() & 0o077 == 0
                && md.uid() == unsafe { libc::geteuid() }
        })
}

/// Submit an idempotent request under the local state owner's OS account.
/// The caller must independently verify the explicit configuration opt-in.
/// Acceptance is not a terminal status; follow the journal for confirmation.
pub fn request(store: &SessionStore, session: &str, run: &str) -> Result<(), HarnessError> {
    let target = marker(store, session, run)?;
    let state = store.inspect(session)?;
    if state.open_run.as_deref() != Some(run) || !store.writer_live(session)? {
        return Err(HarnessError::SessionInvalid(
            "exact run is not active in this session".into(),
        ));
    }
    if !store.records(session)?.iter().any(|record| {
        matches!(
            record, super::Record::RunControlEnabled { run_id } if run_id == run
        )
    }) {
        return Err(HarnessError::SessionInvalid(
            "the execution owner did not enable local cancellation".into(),
        ));
    }
    if !store.loose_state(Some(session)).is_empty() {
        return Err(HarnessError::SessionInvalid(
            "cancellation requires private session state".into(),
        ));
    }
    match crate::private::create_new(store.home(), &target, false) {
        Ok(marker) => {
            marker.sync_all()?;
            crate::private::sync_dir(store.home(), target.parent().expect("session directory"))?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_marker(store.home(), &target) => {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn watch(
    store: &SessionStore,
    session: &str,
    run: &str,
    cancel_run: CancellationToken,
) -> Result<tokio_util::sync::DropGuard, HarnessError> {
    let target = marker(store, session, run)?;
    if !store.loose_state(Some(session)).is_empty() {
        return Err(HarnessError::SessionInvalid(
            "cancellation requires private session state".into(),
        ));
    }
    let home = store.home().to_path_buf();
    let lifetime = CancellationToken::new();
    let done = lifetime.clone();
    tokio::spawn(async move {
        loop {
            if is_marker(&home, &target) {
                cancel_run.cancel();
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
                _ = done.cancelled() => break,
                _ = cancel_run.cancelled() => break,
            }
        }
    });
    // Marker remains an inspectable durable request. Exact run IDs are never
    // reused. Owner state retention determines its eventual cleanup.
    Ok(lifetime.drop_guard())
}
