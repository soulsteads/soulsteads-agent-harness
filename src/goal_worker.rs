//! Separate, private operator enrollment for one durable goal. This sidecar can
//! only stop or permit worker admission; the session journal remains the sole
//! source of goal identity, budgets, result and effect evidence.

mod review;
pub use review::Review;

use crate::{
    config::Loaded,
    journal::{
        goals::{self, Disposition, Progress},
        SessionStore,
    },
    private, HarnessError,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Armed,
    Paused,
    Draining,
    Cancelled,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    version: u8,
    pub goal_id: String,
    policy_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_identity: Option<(u64, u64)>,
    pub mode: Mode,
    pub revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerPolicy {
    digest: String,
    workspace_identity: (u64, u64),
    has_allow: bool,
}

impl WorkerPolicy {
    pub fn allows_unreviewed(&self) -> bool {
        self.has_allow
    }
}

#[derive(Clone)]
pub struct Gate {
    store: SessionStore,
    session: String,
    marker: PathBuf,
    lock: PathBuf,
    owner: PathBuf,
}

fn invalid(reason: &str) -> HarnessError {
    HarnessError::SessionInvalid(format!("goal worker: {reason}"))
}

impl Gate {
    pub fn new(store: SessionStore, session: String) -> Result<Self, HarnessError> {
        let path = store.inbox_dir(&session)?;
        Ok(Self {
            store,
            session,
            marker: path.with_extension("worker.json"),
            lock: path.with_extension("worker.control.lock"),
            owner: path.with_extension("worker.owner.lock"),
        })
    }

    fn verified_file(&self, file: &File) -> Result<(), HarnessError> {
        let md = file.metadata()?;
        // SAFETY: geteuid takes no pointers and has no side effects.
        let owner = unsafe { libc::geteuid() };
        if !md.is_file() || md.uid() != owner || md.nlink() != 1 || md.mode() & 0o077 != 0 {
            return Err(invalid("state file is not private and single-linked"));
        }
        Ok(())
    }

    fn take(&self, path: &Path) -> Result<File, HarnessError> {
        let file = private::open_lock(self.store.home(), path)?;
        self.verified_file(&file)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(HarnessError::SessionLocked(0)),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn claim_runner(&self) -> Result<File, HarnessError> {
        self.take(&self.owner)
    }

    fn runner_alive(&self) -> Result<bool, HarnessError> {
        let file = match private::open_read(self.store.home(), &self.owner) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        self.verified_file(&file)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn read(&self) -> Result<Option<Enrollment>, HarnessError> {
        let file = match private::open_read(self.store.home(), &self.marker) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        self.verified_file(&file)?;
        let mut bytes = Vec::new();
        file.take(2049).read_to_end(&mut bytes)?;
        if bytes.len() > 2048 {
            return Err(invalid("enrollment is too large"));
        }
        let e: Enrollment =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid enrollment"))?;
        if !matches!((e.version, e.workspace_identity), (1, None) | (2, Some(_)))
            || !crate::journal::valid_session_id(&e.goal_id)
            || e.policy_sha256.len() != 64
            || !e.policy_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || e.revision == 0
        {
            return Err(invalid("invalid enrollment identity"));
        }
        Ok(Some(e))
    }

    fn existing(&self) -> Result<Enrollment, HarnessError> {
        self.read()?
            .ok_or_else(|| invalid("goal was not explicitly enrolled"))
    }

    fn write(&self, value: &Enrollment, prior: bool) -> Result<(), HarnessError> {
        let bytes = serde_json::to_vec(value).map_err(|_| invalid("cannot encode enrollment"))?;
        let dir = self
            .marker
            .parent()
            .ok_or_else(|| invalid("invalid enrollment path"))?;
        let tmp = dir.join(format!(".worker-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut f = private::create_new(self.store.home(), &tmp, false)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            if prior {
                private::rename_replace(self.store.home(), &tmp, &self.marker)?;
            } else {
                private::rename_new(self.store.home(), &tmp, &self.marker)?;
            }
            private::sync_dir(self.store.home(), dir)
        })();
        if result.is_err() {
            private::remove_quiet(self.store.home(), &tmp);
        }
        Ok(result?)
    }

    pub fn verify_journal(&self) -> Result<Progress, HarnessError> {
        if !self.store.loose_state(Some(&self.session)).is_empty() {
            return Err(invalid("session state is not private"));
        }
        let inspected = self.store.inspect(&self.session)?;
        if inspected.effects_unknown()
            || inspected.torn_tail.is_some()
            || inspected.unterminated_tail
        {
            return Err(invalid(
                "ambiguous effects or incomplete journal; manual recovery only",
            ));
        }
        goals::progress(&self.store.records(&self.session)?)?
            .ok_or_else(|| invalid("session has no durable goal"))
    }

    pub fn enroll(&self, policy: WorkerPolicy) -> Result<Enrollment, HarnessError> {
        // Do not create a lock or state directory for an unknown session.
        self.store.inspect(&self.session)?;
        let _session = self.store.lock(&self.session)?;
        let _lock = self.take(&self.lock)?;
        if self.read()?.is_some() {
            return Err(invalid("goal is already enrolled; enrollment is not reset"));
        }
        let goal = self.verify_journal()?;
        if goal.disposition != Disposition::Waiting {
            return Err(invalid("enroll an existing waiting goal"));
        }
        let e = Enrollment {
            version: 2,
            goal_id: goal.binding.goal_id,
            policy_sha256: policy.digest,
            workspace_identity: Some(policy.workspace_identity),
            mode: Mode::Armed,
            revision: 1,
        };
        self.write(&e, false)?;
        Ok(e)
    }

    pub fn set_mode(&self, mode: Mode) -> Result<Enrollment, HarnessError> {
        let _lock = self.take(&self.lock)?;
        let mut e = self.existing()?;
        if mode == Mode::Armed && e.workspace_identity.is_none() {
            return Err(unpinned());
        }
        if e.mode == mode {
            return Ok(e);
        }
        if e.mode == Mode::Cancelled {
            return Err(invalid("cancelled enrollment cannot be rearmed"));
        }
        if e.mode == Mode::Draining && mode == Mode::Paused {
            return Err(invalid(
                "draining enrollment can only be resumed after exit or cancelled",
            ));
        }
        let _runner = if e.mode == Mode::Draining && mode == Mode::Armed {
            Some(self.claim_runner()?)
        } else {
            None
        };
        e.mode = mode;
        e.revision = e
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("enrollment revision exhausted"))?;
        self.write(&e, true)?;
        Ok(e)
    }

    pub fn snapshot(&self, policy: &WorkerPolicy) -> Result<Enrollment, HarnessError> {
        let e = self.existing()?;
        if e.workspace_identity.ok_or_else(unpinned)? != policy.workspace_identity {
            return Err(invalid(
                "worker workspace directory changed; no turn admitted",
            ));
        }
        if e.policy_sha256 != policy.digest {
            return Err(invalid(
                "configured worker policy changed; no turn admitted",
            ));
        }
        Ok(e)
    }

    pub(crate) fn require_armed(&self, pin: &Pin) -> Result<File, HarnessError> {
        let guard = self.take(&self.lock)?;
        let e = self.snapshot(&pin.policy)?;
        if e.goal_id != pin.goal_id || e.revision != pin.revision || e.mode != Mode::Armed {
            return Err(invalid("enrollment changed or stopped before admission"));
        }
        Ok(guard)
    }

    pub(crate) fn validate_scope(
        &self,
        store: &SessionStore,
        session: &str,
    ) -> Result<(), HarnessError> {
        if self.store.home() != store.home()
            || self.store.agent_id() != store.agent_id()
            || self.session != session
        {
            return Err(invalid("gate belongs to a different session"));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Pin {
    pub(crate) gate: Gate,
    pub(crate) goal_id: String,
    policy: WorkerPolicy,
    revision: u64,
    reviewed: bool,
}
impl Gate {
    pub fn pin(&self, policy: &WorkerPolicy, reviewed: bool) -> Result<Pin, HarnessError> {
        let e = self.snapshot(policy)?;
        if e.mode != Mode::Armed {
            return Err(invalid("enrollment is not armed"));
        }
        Ok(Pin {
            gate: self.clone(),
            goal_id: e.goal_id,
            policy: policy.clone(),
            revision: e.revision,
            reviewed,
        })
    }
}

impl Pin {
    pub(crate) fn review_enabled(&self) -> bool {
        self.reviewed
    }

    pub(crate) fn verify_tool_workspace(
        &self,
        registry: &crate::tools::ToolRegistry,
    ) -> Result<(), HarnessError> {
        if registry.file_workspace_identity()? != Some(self.policy.workspace_identity) {
            return Err(invalid(
                "open tool workspace differs from enrollment; no turn admitted",
            ));
        }
        Ok(())
    }
}

fn unpinned() -> HarnessError {
    invalid("legacy enrollment has no workspace identity; create and enroll a new waiting goal")
}

/// Small, explicit file-tool policy only. Hash non-secret grant/limit choices;
/// the engine separately verifies the actual model, endpoint, system and goal
/// identity from the existing journal. Do not persist the raw config hash.
pub fn check_policy(loaded: &Loaded, home: &Path) -> Result<WorkerPolicy, HarnessError> {
    let c = &loaded.config;
    let g = &c.grants;
    if c.goal
        .as_ref()
        .and_then(crate::goal::GoalConfig::workboard)
        .is_none()
        || !c.mcp_servers.is_empty()
        || c.commands.is_some()
        || c.delegation.is_some()
        || c.trusted_launch.is_some()
        || c.memory.is_some()
        || !c.skills.roots.is_empty()
        || !c.a2a_peers.is_empty()
        || c.hooks.before_stop.is_some()
        || c.hooks.before_tool.is_configured()
        || c.provider.extra_body.is_some()
        || !g.tools.iter().all(|t| {
            matches!(
                t.as_str(),
                "read_file" | "write_file" | "edit_file" | "list_dir" | "search_files"
            )
        })
        || !g.tools.iter().any(|t| {
            g.approval
                .get(t)
                .is_none_or(|m| *m != crate::policy::ApprovalMode::Deny)
        })
    {
        return Err(invalid("requires a Workboard goal and only scoped file tools without additional hooks or provider overrides"));
    }
    let ws = g
        .workspace
        .as_ref()
        .ok_or_else(|| invalid("requires an explicit workspace"))?;
    let ws = if ws.is_absolute() {
        ws.clone()
    } else {
        loaded.config_dir.join(ws)
    };
    let workspace = crate::tools::Workspace::new(
        &ws,
        c.limits.tool_output_max_bytes,
        c.limits.max_write_bytes,
    )?;
    let ws = workspace.root();
    let workspace_identity = workspace.directory_identity()?;
    let home = std::fs::canonicalize(home)?;
    let config_file = std::fs::canonicalize(&loaded.config_file)?;
    if home.starts_with(ws) || ws.starts_with(&home) || config_file.starts_with(ws) {
        return Err(invalid(
            "worker home and config must be outside the tool workspace",
        ));
    }
    let modes = g
        .tools
        .iter()
        .map(|tool| {
            (
                tool,
                g.approval
                    .get(tool)
                    .copied()
                    .unwrap_or(crate::policy::ApprovalMode::Allow)
                    .as_str(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let l = &c.limits;
    let mut policy_fields = serde_json::json!({
        "workspace": ws, "home": home, "config_file": config_file, "modes": modes,
        "max_turns": l.max_turns, "max_tool_calls": l.max_tool_calls, "deadline_secs": l.deadline_secs,
        "tool_output_max_bytes": l.tool_output_max_bytes, "max_write_bytes": l.max_write_bytes,
        "max_context_bytes": l.max_context_bytes, "max_model_response_bytes": l.max_model_response_bytes,
        "max_session_tokens": l.max_session_tokens, "retry_interrupted_stream": l.retry_interrupted_stream,
        "api_key_env": c.provider.api_key_env, "base_url_env": c.provider.base_url_env,
        "max_tokens": c.provider.max_tokens, "temperature": c.provider.temperature, "stream": c.provider.stream
    });
    if let Some(checkpoints) = c
        .goal
        .as_ref()
        .and_then(crate::goal::GoalConfig::workboard)
        .and_then(|board| board.checkpoints)
    {
        policy_fields["checkpoints"] = serde_json::to_value(checkpoints)
            .map_err(|_| invalid("cannot encode checkpoint policy"))?;
    }
    let digest = crate::instructions::sha256_hex(
        &serde_json::to_vec(&policy_fields)
            .map_err(|_| invalid("cannot encode policy identity"))?,
    );
    let has_allow = g.tools.iter().any(|t| {
        g.approval
            .get(t)
            .is_none_or(|m| *m == crate::policy::ApprovalMode::Allow)
    });
    Ok(WorkerPolicy {
        digest,
        workspace_identity,
        has_allow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolRegistry, Workspace};
    use std::{fs, sync::Arc};

    #[test]
    fn pin_compares_the_open_workspace_used_by_the_tools() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("workspace");
        fs::create_dir(&path).unwrap();
        let enrolled = Arc::new(Workspace::new(&path, 4096, 4096).unwrap());
        let policy = WorkerPolicy {
            digest: "fixture".into(),
            workspace_identity: enrolled.directory_identity().unwrap(),
            has_allow: true,
        };
        let pin = Pin {
            gate: Gate::new(
                SessionStore::new(fixture.path(), "tester"),
                uuid::Uuid::new_v4().to_string(),
            )
            .unwrap(),
            goal_id: uuid::Uuid::new_v4().to_string(),
            policy,
            revision: 1,
            reviewed: false,
        };
        let original_registry = ToolRegistry::with_file_tools(enrolled);
        fs::rename(&path, fixture.path().join("original-workspace")).unwrap();
        fs::create_dir(&path).unwrap();
        let other_registry =
            ToolRegistry::with_file_tools(Arc::new(Workspace::new(&path, 4096, 4096).unwrap()));

        // The original descriptor is still the enrolled directory. Opening
        // the same path now points to a different directory, not that grant.
        assert!(pin.verify_tool_workspace(&original_registry).is_ok());
        assert!(pin.verify_tool_workspace(&other_registry).is_err());
        assert!(pin.verify_tool_workspace(&ToolRegistry::empty()).is_err());
    }
}
