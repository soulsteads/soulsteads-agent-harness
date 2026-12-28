//! Workflow owner journals reuse session framing and locking, but are never
//! ordinary model sessions. Their durable authority is a single bounded replay.
use super::{
    corrupt, decode_record_line, encode_line, is_harness_id, now_ms, HarnessError, Journal, Record,
    SessionIdentity, SessionLock, SessionStore,
};
use crate::image::is_sha256_hex;
use crate::RunStatus;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const MAX_BYTES: usize = 128 * 1024;
// v1 follows the route schema's bounds, independently of future Markdown
// syntax or limit changes; historical owner journals keep the v1 contract.
const MAX_STEPS: usize = 32;
const MAX_GATES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowBinding {
    pub version: u8,
    pub route_sha256: String,
    pub policy_sha256: String,
    pub bindings_sha256: String,
    pub boot_id: String,
    pub started_ms: u64,
    pub expires_ms: u64,
    pub verification: WorkflowVerification,
    pub steps: Vec<WorkflowStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStep {
    pub relative_path: String,
    pub sha256: String,
    pub gates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowVerification {
    #[serde(rename = "reply_contract_only")]
    Reply,
    #[serde(rename = "local_artifact_contract_only")]
    Artifact,
    #[serde(rename = "reply_and_local_artifact_contracts")]
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepReservation {
    pub index: usize,
    pub step_sha256: String,
    pub session_id: String,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepDecision {
    pub reservation: StepReservation,
    #[serde(deserialize_with = "deserialize_run_status")]
    pub run_status: RunStatus,
    pub gates: Vec<bool>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub failure: Option<WorkflowFailure>,
}

fn deserialize_run_status<'de, D: Deserializer<'de>>(de: D) -> Result<RunStatus, D::Error> {
    use RunStatus::*;
    match String::deserialize(de)?.as_str() {
        "completed" => Ok(Completed),
        "failed" => Ok(Failed),
        "cancelled" => Ok(Cancelled),
        "timed_out" => Ok(TimedOut),
        "limit_exceeded" => Ok(LimitExceeded),
        "uncertain" => Ok(Uncertain),
        "blocked" => Ok(Blocked),
        _ => Err(serde::de::Error::custom("unknown workflow run status")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowFailure {
    IncompleteTurn,
    ReplyMismatch,
    ArtifactUnavailable,
    ArtifactSha256Mismatch,
    Cancelled,
    DeadlineExceeded,
}

// Public because Record is public; its containing module has crate visibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowEvent {
    Started {
        agent_id: String,
        session_id: String,
    },
    Bound {
        binding: WorkflowBinding,
    },
    StepReserved {
        reservation: StepReservation,
    },
    DecisionPrepared {
        decision: StepDecision,
    },
    DecisionConfirmed {
        reservation: StepReservation,
    },
}

pub(super) fn ordinary_refusal() -> HarnessError {
    HarnessError::SessionInvalid("workflow owner journal requires the workflow controller".into())
}

pub(super) fn has_owner_kind(raw: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Kind {
        kind: String,
    }
    serde_json::from_slice::<Kind>(raw).is_ok_and(|frame| frame.kind == "workflow")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowState {
    pub binding: WorkflowBinding,
    pub decisions: Vec<StepDecision>,
    pub pending: Option<StepReservation>,
    prepared: Option<StepDecision>,
}

fn markdown_id(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

// An inline step is a fragment of one of two fixed entry files. The
// fragment is an ID, never a path to open. Old journals keep Markdown paths.
fn valid_step_location(location: &str) -> bool {
    if let Some((entry, id)) = location.split_once('#') {
        return matches!(entry, "WORKFLOW.yaml" | "WORKFLOW.md") && markdown_id(id);
    }
    location
        .strip_suffix(".md")
        .is_some_and(|path| path.split('/').all(markdown_id))
}

fn validate_binding(binding: &WorkflowBinding) -> Result<(), &'static str> {
    if binding.version != 1 {
        return Err("unsupported workflow binding version");
    }
    if ![
        &binding.route_sha256,
        &binding.policy_sha256,
        &binding.bindings_sha256,
    ]
    .into_iter()
    .all(|digest| is_sha256_hex(digest))
        || !uuid::Uuid::try_parse(&binding.boot_id).is_ok_and(|boot| {
            !boot.is_nil()
                && boot
                    .hyphenated()
                    .to_string()
                    .eq_ignore_ascii_case(&binding.boot_id)
        })
        || binding.started_ms >= binding.expires_ms
        || !(1..=MAX_STEPS).contains(&binding.steps.len())
    {
        return Err("invalid workflow binding");
    }
    // An entry uses one inline list or follows linked documents, never
    // both. Offline status must enforce the same rule as inspection.
    fn fragment_entry(step: &WorkflowStep) -> Option<&str> {
        step.relative_path.split_once('#').map(|(entry, _)| entry)
    }
    let entry = fragment_entry(&binding.steps[0]);
    let mut paths = BTreeSet::new();
    for step in &binding.steps {
        let mut gates = BTreeSet::new();
        if !valid_step_location(&step.relative_path)
            || fragment_entry(step) != entry
            || !paths.insert(&step.relative_path)
            || !is_sha256_hex(&step.sha256)
            || !(1..=MAX_GATES).contains(&step.gates.len())
            || !step
                .gates
                .iter()
                .all(|gate| markdown_id(gate) && gates.insert(gate))
        {
            return Err("invalid or repeated workflow step or gate");
        }
    }
    Ok(())
}

impl WorkflowState {
    /// Exactly one reservation per step, followed by exactly its decision.
    /// A failure is terminal; EOF with a pending reservation is not success.
    fn apply(&mut self, owner: &str, event: WorkflowEvent) -> Result<(), &'static str> {
        let Some(step) = self.binding.steps.get(self.decisions.len()) else {
            return Err("workflow event after completion");
        };
        if self
            .decisions
            .last()
            .is_some_and(|decision| decision.failure.is_some())
        {
            return Err("workflow event after a failed step");
        }
        match event {
            WorkflowEvent::Started { .. } | WorkflowEvent::Bound { .. } => {
                Err("repeated workflow genesis")
            }
            WorkflowEvent::StepReserved { reservation } => {
                if self.pending.is_some()
                    || reservation.index != self.decisions.len()
                    || reservation.step_sha256 != step.sha256
                    || reservation.session_id == reservation.run_id
                    || [&reservation.session_id, &reservation.run_id]
                        .into_iter()
                        .any(|id| {
                            !is_harness_id(id)
                                || id == owner
                                || self.decisions.iter().any(|done| {
                                    id == &done.reservation.session_id
                                        || id == &done.reservation.run_id
                                })
                        })
                {
                    return Err("invalid or repeated workflow step reservation");
                }
                self.pending = Some(reservation);
                Ok(())
            }
            WorkflowEvent::DecisionPrepared { decision } => {
                if self.pending.as_ref() != Some(&decision.reservation) || self.prepared.is_some() {
                    return Err("workflow decision does not identify the pending reservation");
                }
                if !valid_decision(&self.binding, step, &decision) {
                    return Err("workflow decision contradicts its run status or gates");
                }
                self.prepared = Some(decision);
                Ok(())
            }
            WorkflowEvent::DecisionConfirmed { reservation } => {
                if self.prepared.as_ref().map(|decision| &decision.reservation)
                    != Some(&reservation)
                {
                    return Err("workflow confirmation does not identify the prepared decision");
                }
                self.pending = None;
                self.decisions
                    .push(self.prepared.take().expect("matched above"));
                Ok(())
            }
        }
    }
}

fn valid_decision(binding: &WorkflowBinding, step: &WorkflowStep, decision: &StepDecision) -> bool {
    use WorkflowFailure::*;
    let all_checked = decision.gates.len() == step.gates.len();
    let all_passed = decision.gates.iter().all(|passed| *passed);
    let completed = decision.run_status == RunStatus::Completed;
    match decision.failure {
        None => completed && all_checked && all_passed,
        Some(ReplyMismatch) => {
            completed
                && all_checked
                && !all_passed
                && binding.verification != WorkflowVerification::Artifact
        }
        Some(ArtifactUnavailable | ArtifactSha256Mismatch) => {
            completed
                && all_checked
                && !all_passed
                && binding.verification != WorkflowVerification::Reply
        }
        Some(IncompleteTurn) => {
            decision.gates.is_empty()
                && !matches!(
                    decision.run_status,
                    RunStatus::Cancelled | RunStatus::TimedOut
                )
        }
        // The controller can cancel or expire acceptance even when the child
        // finished first. A stop does not admit any gate evidence.
        Some(Cancelled | DeadlineExceeded) => decision.gates.is_empty(),
    }
}

fn require_owner_id(id: &str) -> Result<(), HarnessError> {
    if !is_harness_id(id) {
        return Err(HarnessError::SessionInvalid(
            "invalid workflow owner session id".into(),
        ));
    }
    Ok(())
}

fn check_size(size: usize) -> Result<(), HarnessError> {
    if size > MAX_BYTES {
        return Err(HarnessError::SessionInvalid(
            "workflow journal exceeds its byte limit".into(),
        ));
    }
    Ok(())
}

// Bound the complete run before creating its owner file. This uses the real
// encoder and upper-bounds every byte that will be supplied later by the
// controller: canonical UUIDs, longest enum labels, and false gate booleans.
fn check_future_capacity(
    size: usize,
    from: usize,
    steps: &[WorkflowStep],
) -> Result<(), HarnessError> {
    const ID: &str = "00000000-0000-4000-8000-000000000000";
    let mut size = size;
    for (index, step) in steps.iter().enumerate().skip(from) {
        let reservation = StepReservation {
            index,
            step_sha256: step.sha256.clone(),
            session_id: ID.into(),
            run_id: ID.into(),
        };
        for event in [
            WorkflowEvent::StepReserved {
                reservation: reservation.clone(),
            },
            WorkflowEvent::DecisionPrepared {
                decision: StepDecision {
                    reservation: reservation.clone(),
                    run_status: RunStatus::LimitExceeded,
                    gates: vec![false; step.gates.len()],
                    failure: Some(WorkflowFailure::ArtifactSha256Mismatch),
                },
            },
            WorkflowEvent::DecisionConfirmed { reservation },
        ] {
            size += encode_line(&Record::Workflow { event }, u128::MAX)?.len();
            check_size(size)?;
        }
    }
    Ok(())
}

fn project(bytes: &[u8], agent: &str, owner: &str) -> Result<WorkflowState, HarnessError> {
    require_owner_id(owner)?;
    check_size(bytes.len())?;
    if !bytes.ends_with(b"\n") {
        return Err(HarnessError::SessionInvalid(
            "workflow journal has no complete final frame".into(),
        ));
    }
    let mut state: Option<WorkflowState> = None;
    let mut offset = 0;
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        let line = decode_record_line(raw, offset)
            .map_err(|_| corrupt(offset, "invalid workflow journal frame"))?
            .ok_or_else(|| corrupt(offset, "incomplete workflow journal frame"))?;
        match line.record {
            Record::Workflow {
                event:
                    WorkflowEvent::Started {
                        agent_id,
                        session_id,
                    },
            } if offset == 0 => {
                check_frame_keys(raw, offset, &["ts_ms", "kind", "event"])?;
                if agent_id != agent {
                    return Err(HarnessError::SessionAgentMismatch);
                }
                if !markdown_id(&agent_id) || session_id != owner {
                    return Err(corrupt(offset, "invalid workflow owner header identity"));
                }
            }
            Record::Workflow { event } if offset != 0 => {
                check_frame_keys(raw, offset, &["ts_ms", "kind", "event"])?;
                match (&mut state, event) {
                    (Some(state), event) => state
                        .apply(owner, event)
                        .map_err(|why| corrupt(offset, why))?,
                    (None, WorkflowEvent::Bound { binding }) => {
                        validate_binding(&binding).map_err(|why| corrupt(offset, why))?;
                        state = Some(WorkflowState {
                            binding,
                            decisions: vec![],
                            pending: None,
                            prepared: None,
                        });
                    }
                    (None, _) => {
                        return Err(corrupt(offset, "workflow binding must precede step events"))
                    }
                }
            }
            _ => return Err(corrupt(offset, "unexpected workflow owner journal record")),
        }
        offset += raw.len();
    }
    state.ok_or_else(|| corrupt(offset, "missing workflow binding"))
}

// Keep ordinary Record/Line decoding backwards compatible. The owner reader
// additionally requires the exact emitted envelope keys; typed decoding above
// already rejects duplicate known keys and the nested workflow schemas are closed.
fn check_frame_keys(raw: &[u8], offset: usize, keys: &[&str]) -> Result<(), HarnessError> {
    let fields: BTreeMap<String, serde::de::IgnoredAny> = serde_json::from_slice(raw)
        .map_err(|_| corrupt(offset, "invalid workflow frame envelope"))?;
    if fields.len() != keys.len() || keys.iter().any(|key| !fields.contains_key(*key)) {
        return Err(corrupt(offset, "unexpected workflow frame envelope fields"));
    }
    Ok(())
}

fn load(
    store: &SessionStore,
    id: &str,
    file: &mut File,
    path: &Path,
) -> Result<(WorkflowState, usize), HarnessError> {
    store.check_link(file, path)?;
    if file.metadata()?.mode() & 0o077 != 0 {
        return Err(HarnessError::SessionInvalid(
            "workflow journal is not private".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    Ok((project(&bytes, store.agent_id(), id)?, bytes.len()))
}

fn open_error(id: &str, error: std::io::Error) -> HarnessError {
    if error.kind() == ErrorKind::NotFound {
        HarnessError::SessionNotFound(id.into())
    } else {
        error.into()
    }
}

/// Bounded snapshot; never opens a write descriptor, acquires a lock, or repairs a tail.
pub(crate) fn inspect(store: &SessionStore, id: &str) -> Result<WorkflowState, HarnessError> {
    require_owner_id(id)?;
    let store = store.clone().with_single_link(true);
    let path = store.path(id)?;
    let mut file =
        crate::private::open_read(store.home(), &path).map_err(|err| open_error(id, err))?;
    load(&store, id, &mut file, &path).map(|(state, _)| state)
}

/// Owns the ordinary session's exclusive flock from admission through dispatch
/// and decision publication. No other code receives the append descriptor.
pub(crate) struct WorkflowWriter {
    journal: Journal,
    _lock: SessionLock,
    owner: String,
    state: WorkflowState,
    bytes: usize,
    writable: bool,
}

impl WorkflowWriter {
    pub(crate) fn create(
        store: &SessionStore,
        id: &str,
        identity: &SessionIdentity,
        binding: WorkflowBinding,
    ) -> Result<Self, HarnessError> {
        require_owner_id(id)?;
        if identity.workspace.is_some() || !identity.tools.is_empty() {
            return Err(ordinary_refusal());
        }
        let header = Record::Workflow {
            event: WorkflowEvent::Started {
                agent_id: store.agent_id().into(),
                session_id: id.into(),
            },
        };
        let binding = Record::Workflow {
            event: WorkflowEvent::Bound { binding },
        };
        // Preview the same producer's frames using conservative timestamp widths.
        // No owner lock/file is created before this initial state projects.
        let mut preview = encode_line(&header, u128::MAX)?;
        preview.extend(encode_line(&binding, u128::MAX)?);
        let state = project(&preview, store.agent_id(), id)?;
        check_future_capacity(preview.len(), 0, &state.binding.steps)?;
        let store = store.clone().with_single_link(true);
        let lock = store.lock_session(id, true)?;
        let journal = store.publish_session_records(id, &header, &[binding])?;
        let bytes = journal
            .file
            .lock()
            .map_err(|_| HarnessError::Journal("journal writer poisoned".into()))?
            .metadata()?
            .len() as usize;
        Ok(Self {
            journal,
            _lock: lock,
            owner: id.into(),
            state,
            bytes,
            writable: true,
        })
    }

    pub(crate) fn open(store: &SessionStore, id: &str) -> Result<Self, HarnessError> {
        require_owner_id(id)?;
        let store = store.clone().with_single_link(true);
        let path = store.path(id)?;
        let lock = store.lock_session(id, true)?;
        let mut file = crate::private::open_read_append(store.home(), &path)
            .map_err(|err| open_error(id, err))?;
        let (state, bytes) = load(&store, id, &mut file, &path)?;
        if state.pending.is_none()
            && state
                .decisions
                .last()
                .is_none_or(|decision| decision.failure.is_none())
        {
            check_future_capacity(bytes, state.decisions.len(), &state.binding.steps)?;
        }
        // Confirm any fully observed confirmation frame on the writer's
        // descriptor before it can authorize the next dispatch after restart.
        file.sync_data()?;
        let journal = Journal {
            file: std::sync::Arc::new(std::sync::Mutex::new(file)),
            path,
        };
        Ok(Self {
            journal,
            _lock: lock,
            owner: id.into(),
            state,
            bytes,
            writable: true,
        })
    }

    pub(crate) fn state(&self) -> &WorkflowState {
        &self.state
    }

    pub(crate) fn reserve(&mut self, reservation: StepReservation) -> Result<(), HarnessError> {
        self.append(WorkflowEvent::StepReserved { reservation })
    }

    #[cfg(test)]
    fn decide(&mut self, decision: StepDecision) -> Result<(), HarnessError> {
        self.publish_decision(decision, || true).map(|_| ())
    }

    /// A prepared record contains the gate evidence but never advances the
    /// cursor. Emit its confirmation only after that exact record has synced
    /// and the controller admits it against the original deadline. There is
    /// no second namespace publication and no inference at this boundary.
    pub(crate) fn publish_decision(
        &mut self,
        decision: StepDecision,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, HarnessError> {
        let reservation = decision.reservation.clone();
        self.append(WorkflowEvent::DecisionPrepared { decision })?;
        self.append_if(WorkflowEvent::DecisionConfirmed { reservation }, admit)
    }

    fn append(&mut self, event: WorkflowEvent) -> Result<(), HarnessError> {
        self.append_if(event, || true).map(|_| ())
    }

    fn append_if(
        &mut self,
        event: WorkflowEvent,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, HarnessError> {
        if !self.writable {
            return Err(HarnessError::Journal(
                "workflow writer stopped after a failed append".into(),
            ));
        }
        let mut next = self.state.clone();
        next.apply(&self.owner, event.clone())
            .map_err(|why| HarnessError::SessionInvalid(why.into()))?;
        let bytes = encode_line(&Record::Workflow { event }, now_ms())?;
        check_size(self.bytes + bytes.len())?;
        // A write or fsync error may leave uncertain bytes. Do not attempt
        // another append through this writer, even if the caller ignores it.
        self.writable = false;
        if !admit() {
            return Ok(false);
        }
        self.journal.append_encoded(&bytes)?;
        self.writable = true;
        self.bytes += bytes.len();
        self.state = next;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    const OWNER: &str = "00000000-0000-4000-8000-000000000001";
    const FIRST_SESSION: &str = "00000000-0000-4000-8000-000000000002";
    const FIRST_RUN: &str = "00000000-0000-4000-8000-000000000003";
    const BOOT: &str = "00000000-0000-4000-8000-000000000004";

    fn identity() -> SessionIdentity {
        SessionIdentity {
            provider: "chat_completions".into(),
            endpoint_sha256: "a".repeat(64),
            model: "model".into(),
            system_sha256: "b".repeat(64),
            instructions: vec![],
            workspace: None,
            tools: vec![],
        }
    }

    fn binding() -> WorkflowBinding {
        WorkflowBinding {
            version: 1,
            route_sha256: "b".repeat(64),
            policy_sha256: "c".repeat(64),
            bindings_sha256: "d".repeat(64),
            boot_id: BOOT.into(),
            started_ms: 1,
            expires_ms: 2,
            verification: WorkflowVerification::Reply,
            steps: vec![WorkflowStep {
                relative_path: "steps/one.md".into(),
                sha256: "a".repeat(64),
                gates: vec!["ok".into(), "accepted".into()],
            }],
        }
    }

    #[test]
    fn a_journal_cannot_mix_step_sources() {
        let mut route = binding();
        let mut next = route.steps[0].clone();
        next.relative_path = "WORKFLOW.yaml#two".into();
        route.steps.push(next);
        assert!(validate_binding(&route).is_err());
        route.steps[0].relative_path = "WORKFLOW.md#one".into();
        assert!(validate_binding(&route).is_err());
        route.steps[0].relative_path = "WORKFLOW.yaml#one".into();
        assert!(validate_binding(&route).is_ok());
        for bad in [
            "WORKFLOW.yaml#../one",
            "other.yaml#one",
            "WORKFLOW.yaml#one#two",
            "WORKFLOW.yaml#",
        ] {
            route.steps[0].relative_path = bad.into();
            assert!(validate_binding(&route).is_err());
        }
    }

    fn reservation() -> StepReservation {
        StepReservation {
            index: 0,
            step_sha256: "a".repeat(64),
            session_id: FIRST_SESSION.into(),
            run_id: FIRST_RUN.into(),
        }
    }

    fn success(reservation: StepReservation) -> StepDecision {
        StepDecision {
            reservation,
            run_status: RunStatus::Completed,
            gates: vec![true, true],
            failure: None,
        }
    }

    #[test]
    fn writer_persists_binding_reservation_and_decision_across_reopen() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let binding = binding();
        let mut writer =
            WorkflowWriter::create(&store, OWNER, &identity(), binding.clone()).unwrap();
        let path = store.path(OWNER).unwrap();
        let genesis = std::fs::read(&path).unwrap();
        assert_eq!(genesis.split(|b| *b == b'\n').count(), 3);
        assert_eq!(inspect(&store, OWNER).unwrap().binding, binding);
        assert!(matches!(
            WorkflowWriter::open(&store, OWNER),
            Err(HarnessError::SessionLocked(_))
        ));

        let reservation = reservation();
        writer.reserve(reservation.clone()).unwrap();
        drop(writer);
        let mut writer = WorkflowWriter::open(&store, OWNER).unwrap();
        assert_eq!(writer.state().pending, Some(reservation.clone()));
        let decision = success(reservation);
        writer.decide(decision.clone()).unwrap();
        assert!(writer.state().pending.is_none());
        assert_eq!(writer.state().decisions, [decision]);
        assert_eq!(&inspect(&store, OWNER).unwrap(), writer.state());
        assert!(std::fs::read(path).unwrap().starts_with(&genesis));
    }

    #[test]
    fn rejected_final_decision_preserves_the_reserved_authority() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding()).unwrap();
        let path = store.path(OWNER).unwrap();
        let reservation = reservation();
        writer.reserve(reservation.clone()).unwrap();
        let reserved = std::fs::read(&path).unwrap();
        let accepted = writer
            .publish_decision(success(reservation.clone()), || {
                // The passing evidence is already synced but cannot advance
                // the cursor without a matching confirmation.
                let bytes = std::fs::read(&path).unwrap();
                assert!(bytes.starts_with(&reserved) && bytes.len() > reserved.len());
                assert!(inspect(&store, OWNER).unwrap().decisions.is_empty());
                assert_eq!(
                    inspect(&store, OWNER).unwrap().pending.as_ref(),
                    Some(&reservation)
                );
                false
            })
            .unwrap();
        assert!(!accepted);
        let prepared = std::fs::read(&path).unwrap();
        assert!(prepared.starts_with(&reserved));
        assert!(!String::from_utf8_lossy(&prepared).contains("decision_confirmed"));
        drop(writer);
        let reopened = WorkflowWriter::open(&store, OWNER).unwrap();
        assert!(reopened.state().decisions.is_empty());
        assert_eq!(reopened.state().pending.as_ref(), Some(&reservation));
    }

    #[test]
    fn workflow_owner_lock_probe() {
        let Some(home) = std::env::var_os("HARNESS_WORKFLOW_LOCK_PROBE_HOME") else {
            return;
        };
        let store = SessionStore::new(Path::new(&home), "tester");
        assert!(matches!(
            WorkflowWriter::open(&store, OWNER),
            Err(HarnessError::SessionLocked(_))
        ));
        assert_eq!(inspect(&store, OWNER).unwrap().pending, Some(reservation()));
    }

    #[test]
    fn owner_lock_excludes_an_independent_process_but_not_read_only_status() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding()).unwrap();
        writer.reserve(reservation()).unwrap();
        let path = store.path(OWNER).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "journal::workflows::tests::workflow_owner_lock_probe",
            ])
            .env("HARNESS_WORKFLOW_LOCK_PROBE_HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        drop(writer);
        assert_eq!(
            WorkflowWriter::open(&store, OWNER).unwrap().state().pending,
            Some(reservation())
        );
    }

    #[test]
    fn typed_failures_round_trip_as_terminal_owner_decisions() {
        use WorkflowFailure::*;
        use WorkflowVerification::*;
        for (verification, failure, run_status, gates) in [
            (Reply, IncompleteTurn, RunStatus::Failed, vec![]),
            (Reply, IncompleteTurn, RunStatus::Completed, vec![]),
            (Reply, Cancelled, RunStatus::Cancelled, vec![]),
            (Reply, DeadlineExceeded, RunStatus::TimedOut, vec![]),
            (Mixed, Cancelled, RunStatus::Completed, vec![]),
            (Mixed, DeadlineExceeded, RunStatus::Completed, vec![]),
            (
                Mixed,
                ReplyMismatch,
                RunStatus::Completed,
                vec![false, true],
            ),
            (
                Artifact,
                ArtifactUnavailable,
                RunStatus::Completed,
                vec![false, true],
            ),
            (
                Mixed,
                ArtifactSha256Mismatch,
                RunStatus::Completed,
                vec![true, false],
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            let store = SessionStore::new(home.path(), "tester");
            let mut writer = WorkflowWriter::create(
                &store,
                OWNER,
                &identity(),
                WorkflowBinding {
                    verification,
                    ..binding()
                },
            )
            .unwrap();
            writer.reserve(reservation()).unwrap();
            let expected = StepDecision {
                reservation: reservation(),
                run_status,
                gates,
                failure: Some(failure),
            };
            writer.decide(expected.clone()).unwrap();
            assert_eq!(inspect(&store, OWNER).unwrap().decisions, [expected]);
        }
    }

    #[test]
    fn invalid_genesis_is_never_published() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut with_grant = identity();
        with_grant.tools.push("run_command".into());
        let mut bad_version = binding();
        bad_version.version = 2;
        let mut oversized = binding();
        oversized.steps[0].relative_path = "part/".repeat(MAX_BYTES / 5) + "step.md";
        for (id, identity, binding) in [
            (OWNER, with_grant, binding()),
            (OWNER, identity(), bad_version),
            (OWNER, identity(), oversized),
            ("ordinary-id", identity(), binding()),
        ] {
            assert!(WorkflowWriter::create(&store, id, &identity, binding).is_err());
            assert!(store.list().unwrap().is_empty());
            assert!(!store.path(OWNER).unwrap().with_extension("lock").exists());
        }
    }

    #[test]
    fn a_binding_that_fits_but_cannot_confirm_every_step_is_refused_before_publication() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut binding = binding();
        binding.steps = (0..MAX_STEPS)
            .map(|index| WorkflowStep {
                relative_path: format!("{}{index}.md", format!("{}/", "x".repeat(64)).repeat(46)),
                sha256: "a".repeat(64),
                gates: (0..MAX_GATES)
                    .map(|gate| format!("{}_{gate}", "g".repeat(62)))
                    .collect(),
            })
            .collect();
        let header = Record::Workflow {
            event: WorkflowEvent::Started {
                agent_id: "tester".into(),
                session_id: OWNER.into(),
            },
        };
        let mut bytes = encode_line(&header, u128::MAX).unwrap();
        bytes.extend(
            encode_line(
                &Record::Workflow {
                    event: WorkflowEvent::Bound {
                        binding: binding.clone(),
                    },
                },
                u128::MAX,
            )
            .unwrap(),
        );
        assert!(
            project(&bytes, "tester", OWNER).is_ok(),
            "genesis alone fits"
        );
        assert!(WorkflowWriter::create(&store, OWNER, &identity(), binding).is_err());
        assert!(!store.path(OWNER).unwrap().exists());
        assert!(!store.path(OWNER).unwrap().with_extension("lock").exists());
    }

    #[test]
    fn writer_checks_reservation_order_and_rejects_reused_ids_cross_field() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut binding = binding();
        binding.steps.push(WorkflowStep {
            relative_path: "two.md".into(),
            ..binding.steps[0].clone()
        });
        let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding).unwrap();
        let path = store.path(OWNER).unwrap();
        let first = reservation();
        let genesis = std::fs::read(&path).unwrap();
        assert!(writer.decide(success(first.clone())).is_err());
        for bad in [
            StepReservation {
                index: 1,
                ..first.clone()
            },
            StepReservation {
                step_sha256: "e".repeat(64),
                ..first.clone()
            },
            StepReservation {
                session_id: OWNER.into(),
                ..first.clone()
            },
            StepReservation {
                run_id: FIRST_SESSION.into(),
                ..first.clone()
            },
            StepReservation {
                run_id: "00000000-0000-4000-8000-00000000000A".into(),
                ..first.clone()
            },
        ] {
            assert!(writer.reserve(bad).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), genesis);
        writer.reserve(first.clone()).unwrap();
        let reserved = std::fs::read(&path).unwrap();
        assert!(writer.reserve(first.clone()).is_err());
        assert!(writer
            .decide(success(StepReservation {
                run_id: BOOT.into(),
                ..first.clone()
            }))
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), reserved);
        writer.decide(success(first.clone())).unwrap();
        assert!(writer.decide(success(first.clone())).is_err());
        let second = StepReservation {
            index: 1,
            session_id: FIRST_RUN.into(),
            run_id: BOOT.into(),
            ..first
        };
        assert!(writer.reserve(second.clone()).is_err());
        let second = StepReservation {
            session_id: "00000000-0000-4000-8000-000000000005".into(),
            ..second
        };
        writer.reserve(second.clone()).unwrap();
        writer.decide(success(second.clone())).unwrap();
        assert!(writer.reserve(second).is_err());
        assert_eq!(&inspect(&store, OWNER).unwrap(), writer.state());
    }

    #[test]
    fn decision_requires_consistent_gate_evidence_and_a_failure_is_terminal() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut binding = binding();
        binding.steps.push(WorkflowStep {
            relative_path: "two.md".into(),
            ..binding.steps[0].clone()
        });
        let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding).unwrap();
        let path = store.path(OWNER).unwrap();
        let reservation = reservation();
        writer.reserve(reservation.clone()).unwrap();
        let reserved = std::fs::read(&path).unwrap();
        let ok = success(reservation.clone());
        let mismatch = StepDecision {
            gates: vec![true, false],
            failure: Some(WorkflowFailure::ReplyMismatch),
            ..ok.clone()
        };
        for bad in [
            StepDecision {
                gates: vec![true],
                ..ok.clone()
            },
            StepDecision {
                gates: vec![true, false],
                ..ok.clone()
            },
            StepDecision {
                run_status: RunStatus::Failed,
                ..ok.clone()
            },
            StepDecision {
                failure: mismatch.failure,
                ..ok.clone()
            },
            StepDecision {
                failure: Some(WorkflowFailure::ArtifactUnavailable),
                ..mismatch.clone()
            },
            StepDecision {
                failure: Some(WorkflowFailure::IncompleteTurn),
                ..mismatch.clone()
            },
            StepDecision {
                run_status: RunStatus::Cancelled,
                ..mismatch.clone()
            },
        ] {
            assert!(writer.decide(bad).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), reserved);
        writer.decide(mismatch.clone()).unwrap();
        let failed = std::fs::read(&path).unwrap();
        drop(writer);
        let mut writer = WorkflowWriter::open(&store, OWNER).unwrap();
        assert_eq!(writer.state().decisions, [mismatch]);
        assert!(writer
            .reserve(StepReservation {
                index: 1,
                session_id: BOOT.into(),
                run_id: "00000000-0000-4000-8000-000000000005".into(),
                ..reservation
            })
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), failed);
    }

    #[test]
    fn readers_refuse_malformed_or_unterminated_producer_bytes_without_repairs() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding()).unwrap();
        let path = store.path(OWNER).unwrap();
        let genesis = std::fs::read_to_string(&path).unwrap();
        writer.reserve(reservation()).unwrap();
        let pending = std::fs::read_to_string(&path).unwrap();
        writer.decide(success(reservation())).unwrap();
        drop(writer);
        let valid = std::fs::read_to_string(&path).unwrap();
        let one_frame = genesis.lines().next().unwrap().to_owned() + "\n";
        let final_frame = valid.strip_prefix(&pending).unwrap();
        let cases = [
            ("missing binding", one_frame),
            (
                "unsupported binding version",
                valid.replace("\"version\":1", "\"version\":2"),
            ),
            (
                "unexpected header grant",
                valid.replace(
                    "\"type\":\"started\"",
                    "\"type\":\"started\",\"tools\":[\"run_command\"]",
                ),
            ),
            ("foreign owner", valid.replace(OWNER, BOOT)),
            (
                "foreign agent",
                valid.replace("\"agent_id\":\"tester\"", "\"agent_id\":\"other\""),
            ),
            (
                "duplicate header identity",
                valid.replace("\"agent_id\":", "\"agent_id\":\"other\",\"agent_id\":"),
            ),
            (
                "unknown frame key",
                valid.replace("\"event\":", "\"literal\":\"no\",\"event\":"),
            ),
            (
                "duplicate frame key",
                valid.replace(
                    "\"kind\":\"workflow\"",
                    "\"kind\":\"workflow\",\"kind\":\"workflow\"",
                ),
            ),
            (
                "unknown nested key",
                valid.replace("\"version\":1", "\"version\":1,\"text\":\"no\""),
            ),
            (
                "unknown event",
                valid.replace("decision_prepared", "future_event"),
            ),
            (
                "missing nullable failure",
                valid.replace(",\"failure\":null", ""),
            ),
            (
                "false success",
                valid.replace("\"gates\":[true,true]", "\"gates\":[false,true]"),
            ),
            (
                "decision without reservation",
                genesis.clone() + final_frame,
            ),
            (
                "ordinary event",
                genesis.clone() + "{\"ts_ms\":1,\"kind\":\"run_admitted\",\"run_id\":\"no\"}\n",
            ),
            (
                "torn event",
                pending.clone() + "{\"ts_ms\":1,\"kind\":\"workflow\",\"eve",
            ),
            ("unterminated binding", genesis.trim_end().to_owned()),
            ("unterminated success", valid.trim_end().to_owned()),
            ("oversized", pending + &" ".repeat(MAX_BYTES)),
        ];
        let lock = path.with_extension("lock");
        for (name, bytes) in cases {
            assert_ne!(bytes, valid, "mutation must change the fixture: {name}");
            std::fs::write(&path, bytes.as_bytes()).unwrap();
            std::fs::remove_file(&lock).unwrap();
            assert!(inspect(&store, OWNER).is_err(), "read-only: {name}");
            assert!(
                !lock.exists(),
                "read-only inspection created a lock: {name}"
            );
            assert!(
                WorkflowWriter::open(&store, OWNER).is_err(),
                "writer: {name}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes.as_bytes(), "{name}");
            assert!(!path.with_extension("attention").exists());
        }
    }

    #[test]
    fn ordinary_open_does_not_mark_recognizable_malformed_workflow_frames() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let journal = store.create(OWNER, &identity()).unwrap();
        let path = journal.path();
        let mut bytes = std::fs::read(path).unwrap();
        bytes.extend(b"{\"ts_ms\":1,\"kind\":\"workflow\",\"event\":{\"type\":\"unknown\"}}\n");
        std::fs::write(path, &bytes).unwrap();
        let lock = store.lock(OWNER).unwrap();
        assert!(matches!(
            store.open_for_run(OWNER, &lock),
            Err(HarnessError::SessionInvalid(_))
        ));
        assert!(!path.with_extension("attention").exists());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn ordinary_authority_refuses_every_owner_event_without_repair() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let journal = store.create(OWNER, &identity()).unwrap();
        let path = journal.path();
        let header = std::fs::read(path).unwrap();
        let reservation = serde_json::json!({
            "index": 0, "step_sha256": "a".repeat(64), "session_id": FIRST_SESSION, "run_id": FIRST_RUN,
        });
        let variants = [
            serde_json::json!({"type": "bound", "binding": {
                "version": 1, "route_sha256": "b".repeat(64), "policy_sha256": "c".repeat(64),
                "bindings_sha256": "d".repeat(64), "boot_id": BOOT, "started_ms": 1, "expires_ms": 2,
                "verification": "reply_contract_only",
                "steps": [{"relative_path": "step.md", "sha256": "a".repeat(64), "gates": ["ok"]}],
            }}),
            serde_json::json!({"type": "step_reserved", "reservation": reservation}),
            serde_json::json!({"type": "decision_prepared", "decision": {
                "reservation": reservation, "run_status": "completed", "gates": [true], "failure": null,
            }}),
        ];
        let lock = store.lock(OWNER).unwrap();
        for event in variants {
            let mut bytes = header.clone();
            let line = serde_json::json!({"ts_ms": 10, "kind": "workflow", "event": event});
            bytes.extend(line.to_string().as_bytes());
            bytes.extend(b"\n{\"ts_ms\":10,\"kind\":");
            std::fs::write(path, &bytes).unwrap();
            let refused = |err: Option<HarnessError>| {
                assert!(
                    matches!(err, Some(HarnessError::SessionInvalid(ref detail)) if detail.contains("workflow")),
                    "{err:?}"
                );
            };
            refused(store.inspect(OWNER).err());
            refused(store.records(OWNER).err());
            refused(store.closed_snapshot(OWNER, 8192).err());
            refused(store.open_for_run(OWNER, &lock).err());
            refused(store.recovery_snapshot(OWNER, &lock).err());
            refused(
                store
                    .open_for_recovery(OWNER, &lock, &crate::instructions::sha256_hex(&bytes))
                    .err(),
            );
            refused(store.fork_source(OWNER, None, None, &lock).err());
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            let mut names = crate::private::list_names(&store.home, &store.dir).unwrap();
            names.sort();
            assert_eq!(names, [format!("{OWNER}.jsonl"), format!("{OWNER}.lock")]);
        }
    }
}
