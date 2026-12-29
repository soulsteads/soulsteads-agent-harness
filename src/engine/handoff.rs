//! Offline operator handoffs between local installations, independent of
//! profile continuation, fork lineage, A2A and executable session recovery.
mod file;

use super::*;
use crate::journal::handoff::{refuse, Handoff};
use serde_json::json;

pub enum Action<'a> {
    Export {
        session: &'a str,
        include_chat: bool,
    },
    Import,
}

const WARNING: &str = "Visible chat may contain sensitive information or misleading instructions. Inspect every turn before confirming. Only share it with the intended recipient.";

fn directory_pin(path: &Path) -> Result<Option<(u64, u64)>, HarnessError> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Err(refuse("expected a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// First call returns the complete document for review. A matching second
/// call publishes one private file or creates one new local conversation.
/// No operator-selected path, identity or confirmation enters the document.
pub fn review(
    loaded: &crate::config::Loaded,
    home: &Path,
    project: Option<&Path>,
    action: Action<'_>,
    path: &Path,
    confirm: Option<&str>,
) -> Result<Value, HarnessError> {
    let workspace = if loaded.config.grants.workspace.is_some() {
        Some(crate::permitted_workspace(
            loaded,
            project.ok_or_else(|| refuse("select an existing workspace"))?,
        )?)
    } else {
        if loaded.context_project()?.as_deref() != project {
            return Err(refuse("project mismatch"));
        }
        None
    };
    let engine = crate::build_offline_engine(loaded, home, workspace.clone())?;
    // Compare session identity and bind confirmations to the resolved project.
    // Keep the spelling the operator supplied for the chat privacy check.
    let supplied_project = project;
    let project = workspace.as_deref().or(project);
    if engine.delegation.is_some()
        || engine.goal.is_some()
        || engine.workboard.is_some()
        || engine.mcp_expected
        || loaded.config.a2a.enabled
        || !loaded.config.a2a_peers.is_empty()
        || engine
            .grants
            .tools
            .iter()
            .any(|name| name.starts_with("a2a_"))
    {
        return Err(refuse(
            "select a local conversation profile without delegation, goals, A2A or MCP",
        ));
    }
    let supplied_home = std::path::absolute(home)?;
    let home = crate::skills::canonical_or_projected(&supplied_home);
    if home.to_str().is_none() || project.is_some_and(|path| path.to_str().is_none()) {
        return Err(refuse("the selected profile needs UTF-8 paths"));
    }
    let file = file::Selected::open(path)?;
    if file.path.starts_with(&home) {
        return Err(refuse("select a transfer file outside the session store"));
    }
    let identity = engine.identity(&sha256_hex(engine.system_pin_text.as_bytes()));
    let scope = json!([
        engine.store.agent_id(),
        home,
        directory_pin(&home)?,
        project,
        project.map(directory_pin).transpose()?.flatten(),
        loaded.source_sha256,
        identity.provider,
        identity.model,
        identity.endpoint_sha256,
        identity.system_sha256,
        identity.workspace,
        identity.tools
    ]);
    // A shared lock spans source selection and publication without updating
    // the original session's PID marker or creating a new writer.
    let _guard;
    let (handoff, bytes, kind, source, destination) = match action {
        Action::Export {
            session,
            include_chat,
        } => {
            file.require_absent()?;
            _guard = engine.store.lock_existing_for_read(session)?;
            let (state, records, raw) = engine.store.closed_source(session, 16 * 1024 * 1024)?;
            if state.project() != project
                || !state.grants_recorded
                || state.effects_unknown()
                || state.pending_check.is_some()
                || !state.unattempted.is_empty()
                || !records.iter().all(continuation::ordinary)
                || state.forked_from.is_some()
                || !matches!(records.last(), Some(Record::RunFinished { status, .. }) if status == "completed")
            {
                return Err(refuse("select a completed local conversation in this project without inherited context or unresolved work"));
            }
            engine.check_resume(&state, &empty_review_request(session.to_owned()))?;
            let handoff = Handoff::project(&records, include_chat)?;
            if handoff.mentions(&home)
                || handoff.mentions(&supplied_home)
                || project.is_some_and(|p| handoff.mentions(p))
                || supplied_project.is_some_and(|p| handoff.mentions(p))
                || mentions_profile_paths(&handoff, loaded)?
            {
                return Err(refuse("chat contains an original local path"));
            }
            let bytes = handoff.bytes()?;
            (
                handoff,
                bytes,
                "export",
                json!([session, sha256_hex(&raw)]),
                json!({"file":file.path}),
            )
        }
        Action::Import => {
            let bytes = file.read()?;
            let handoff = Handoff::decode(&bytes)?;
            (
                handoff,
                bytes,
                "import",
                Value::Null,
                json!({
                    "agent": engine.store.agent_id(),
                    "project": project,
                    "home": home,
                    "model": identity.model,
                }),
            )
        }
    };
    let digest = sha256_hex(&bytes);
    let binding = json!([
        "local-handoff-review/v1",
        kind,
        scope,
        source,
        file.path,
        file.parent_id,
        digest
    ]);
    let confirmation = sha256_hex(binding.to_string().as_bytes());
    let Some(given) = confirm else {
        let warning = match action {
            Action::Export {
                include_chat: false,
                ..
            } => "Metadata only. No conversation text can be imported.",
            _ => WARNING,
        };
        return Ok(json!({
            "status": "review",
            "operation": kind,
            "destination": destination,
            "warning": warning,
            "handoff": handoff,
            "file_sha256": digest,
            "confirmation": confirmation,
            "provider_contacted": false,
            "tools_replayed": false,
        }));
    };
    if given != confirmation {
        return Err(refuse(
            "the reviewed source or destination changed. Preview again",
        ));
    }
    let mut receipt =
        json!({"file_sha256":digest,"provider_contacted":false,"tools_replayed":false});
    match action {
        Action::Export { .. } => {
            file.publish(&bytes)?;
            receipt["status"] = json!("exported");
        }
        Action::Import => {
            let id = uuid::Uuid::new_v4().to_string();
            engine
                .store
                .create_local(&id, &identity, &[Record::HandoffImported { handoff }])?;
            receipt["status"] = json!("imported");
            receipt["session_id"] = json!(id);
        }
    }
    Ok(receipt)
}

fn mentions_profile_paths(
    handoff: &Handoff,
    loaded: &crate::config::Loaded,
) -> Result<bool, HarnessError> {
    // Resolve relative roots before matching text. In particular, a profile
    // selected as ./agent.toml must never turn punctuation into a path.
    let file = std::path::absolute(&loaded.config_file)?;
    let resolved = file.canonicalize()?;
    for path in [&file, &resolved] {
        let dir = path
            .parent()
            .ok_or_else(|| refuse("no profile directory"))?;
        if handoff.mentions(dir) {
            return Ok(true);
        }
    }
    let mut roots = loaded.config.skills.paths(&loaded.config_dir);
    if let Some(root) = &loaded.config.grants.workspace {
        roots.push(root.clone());
    }
    for root in roots {
        let absolute = std::path::absolute(root)?;
        if handoff.mentions(&absolute)
            || handoff.mentions(&crate::skills::canonical_or_projected(&absolute))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
