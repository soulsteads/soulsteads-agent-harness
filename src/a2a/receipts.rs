//! Correlation of bounded coordinator journal evidence for inspection and task reads.

use super::client::{valid_brief, valid_task_id, valid_task_state, OUTPUT_BYTES, SEND_TOOL};
use crate::config::valid_a2a_alias;
use crate::instructions::sha256_hex;
use crate::journal::{evidence::Coverage, Record, SessionStore};
use crate::provider::ToolCall;
use crate::HarnessError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const MAX_ATTEMPTS: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArguments {
    peer: String,
    brief: String,
    #[serde(rename = "return_immediately", default)]
    _return_immediately: bool,
    #[serde(default)]
    workboard: Option<super::workboard::Target>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerReceipt {
    task_id: String,
    state: String,
    #[serde(default)]
    peer_context_sha256: Option<String>,
    #[serde(default, rename = "peer_workboard_delivery_verified")]
    _peer_workboard_delivery_verified: Option<bool>,
    #[serde(rename = "untrusted_peer_text", default)]
    _peer_text: String,
}

impl PeerReceipt {
    fn context_binding(&self) -> Option<&str> {
        self.peer_context_sha256.as_deref().filter(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
    }
}

#[derive(Serialize)]
struct RecordRef {
    record_offset: usize,
    record_sha256: String,
}

impl RecordRef {
    fn new(record_offset: usize, raw: &[u8]) -> Self {
        Self {
            record_offset,
            record_sha256: sha256_hex(raw),
        }
    }
}

struct Send {
    run_id: String,
    call: ToolCall,
    peer: String,
    approval: Option<RecordRef>,
    attempt: Option<RecordRef>,
    peer_pin: Option<String>,
    result: Option<(RecordRef, Resolution)>,
    conflicted: bool,
}

enum Resolution {
    Receipt(PeerReceipt),
    Unknown,
    NoReceipt,
}

impl Resolution {
    fn recorded(status: &str, truncated: bool, content: &str) -> Self {
        if status == "ok" && !truncated && content.len() <= OUTPUT_BYTES {
            if let Ok(receipt) = serde_json::from_str::<PeerReceipt>(content) {
                if valid_task_id(&receipt.task_id) && valid_task_state(&receipt.state) {
                    return Self::Receipt(receipt);
                }
            }
        }
        match status {
            "denied" | "error" | "cancelled" => Self::NoReceipt,
            _ => Self::Unknown,
        }
    }
}

impl Send {
    fn asynchronous(&self, receipt: &PeerReceipt) -> bool {
        matches!(
            receipt.state.as_str(),
            "TASK_STATE_SUBMITTED" | "TASK_STATE_WORKING"
        ) || (receipt.state == "TASK_STATE_COMPLETED"
            && serde_json::from_str::<SendArguments>(&self.call.arguments)
                .is_ok_and(|args| args._return_immediately))
    }

    fn new(run_id: &str, call: ToolCall) -> Option<Self> {
        let args: SendArguments = serde_json::from_str(&call.arguments).ok()?;
        if !valid_a2a_alias(&args.peer)
            || !valid_brief(&args.brief)
            || args.workboard.is_some_and(|target| !target.valid())
        {
            return None;
        }
        Some(Self {
            run_id: run_id.into(),
            call,
            peer: args.peer,
            approval: None,
            attempt: None,
            peer_pin: None,
            result: None,
            conflicted: false,
        })
    }

    fn matches(&self, run_id: &str, call_id: &str) -> bool {
        self.run_id == run_id && self.call.id == call_id
    }

    fn project(self, attempt_id: String) -> Option<(usize, Value)> {
        let (attempt, approval) = (self.attempt?, self.approval?);
        let mut view = json!({
            "peer": self.peer, "run_id": self.run_id, "attempt_id": attempt_id,
            "approval": approval, "attempt": attempt, "outcome": "unknown",
        });
        if self.conflicted {
            return Some((attempt.record_offset, view));
        }
        if let Some((result, resolution)) = self.result {
            match resolution {
                Resolution::Receipt(receipt) => {
                    view["outcome"] = json!("receipt");
                    view["task_id"] = json!(receipt.task_id);
                    view["state"] = json!(receipt.state);
                }
                Resolution::Unknown => {}
                Resolution::NoReceipt => return None,
            }
            view["result"] = json!(result);
        }
        Some((attempt.record_offset, view))
    }
}

fn native_id(id: &str) -> bool {
    id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()
}

struct Evidence {
    coverage: Coverage,
    sends: HashMap<String, Send>,
    grants: Vec<String>,
    endings: HashMap<String, String>,
}

/// The same send, approval, attempt and result checks apply when reading
/// a stored review as when authorizing its first network read.
#[derive(Default)]
pub(crate) struct ReceiptTrace {
    proposals: HashSet<String>,
    premature: HashSet<String>,
    sends: HashMap<String, Send>,
    grants: Vec<String>,
    endings: HashMap<String, String>,
}

impl ReceiptTrace {
    pub(crate) fn observe(
        &mut self,
        record: Record,
        offset: usize,
        raw: &[u8],
    ) -> Result<bool, HarnessError> {
        let Self {
            proposals,
            premature,
            sends,
            grants,
            endings,
        } = self;
        let event_id = match &record {
            Record::ApprovalDecision { attempt_id, .. }
            | Record::ToolAttempt { attempt_id, .. }
            | Record::ToolResult { attempt_id, .. } => Some(attempt_id),
            _ => None,
        };
        if let Some(id) = event_id.filter(|id| !proposals.contains(*id)) {
            premature.insert(id.clone());
            return Ok(false);
        }
        let source = || RecordRef::new(offset, raw);
        match record {
            Record::SessionStarted { tools, .. } => *grants = tools.unwrap_or_default(),
            Record::GrantsChanged { new_tools, .. } => *grants = new_tools,
            Record::RunFinished { run_id, status, .. } => {
                endings
                    .entry(run_id)
                    .and_modify(|recorded| *recorded = "ambiguous".into())
                    .or_insert(status);
            }
            Record::AssistantMessage {
                run_id,
                tool_calls,
                attempt_ids,
                check_id,
                ..
            } => {
                for id in &attempt_ids {
                    if !proposals.insert(id.clone()) {
                        return Err(HarnessError::JournalCorrupt {
                            offset,
                            detail: "duplicate proposal attempt ID".into(),
                        });
                    }
                }
                if check_id.is_none() && native_id(&run_id) && tool_calls.len() == attempt_ids.len()
                {
                    for (call, id) in tool_calls.into_iter().zip(attempt_ids) {
                        if call.name == SEND_TOOL && native_id(&id) {
                            if let Some(mut send) = Send::new(&run_id, call) {
                                send.conflicted = premature.contains(&id);
                                sends.insert(id, send);
                            }
                        }
                    }
                }
            }
            Record::ApprovalDecision {
                run_id,
                attempt_id,
                call_id,
                tool,
                decision,
                check_id,
                ..
            } => {
                if let Some(send) = sends.get_mut(&attempt_id) {
                    if check_id.is_none()
                        && send.matches(&run_id, &call_id)
                        && tool == SEND_TOOL
                        && decision == "allow"
                        && send.approval.is_none()
                    {
                        send.approval = Some(source());
                    } else {
                        send.conflicted = true;
                    }
                }
            }
            Record::ToolAttempt {
                run_id,
                attempt_id,
                call_id,
                name,
                arguments,
                effect,
                check_id,
            } => {
                if let Some(send) = sends.get_mut(&attempt_id) {
                    if check_id.is_none()
                        && send.matches(&run_id, &call_id)
                        && name == SEND_TOOL
                        && effect == "unknown"
                        && arguments == send.call.arguments
                        && send.approval.is_some()
                        && send.attempt.is_none()
                    {
                        send.attempt = Some(source());
                        if grants.iter().any(|grant| grant == SEND_TOOL) {
                            let prefix = format!("a2a_peer:{}@", send.peer);
                            let mut pins = grants.iter().filter(|pin| pin.starts_with(&prefix));
                            if let Some(pin) = pins.next().filter(|_| pins.next().is_none()) {
                                send.peer_pin = Some(pin.clone());
                            }
                        }
                    } else {
                        send.conflicted = true;
                    }
                }
            }
            Record::ToolResult {
                run_id,
                attempt_id,
                call_id,
                status,
                content,
                truncated,
                check_id,
            } => {
                if let Some(send) = sends.get_mut(&attempt_id) {
                    if check_id.is_none()
                        && send.matches(&run_id, &call_id)
                        && send.attempt.is_some()
                        && send.result.is_none()
                    {
                        send.result =
                            Some((source(), Resolution::recorded(&status, truncated, &content)));
                    } else {
                        send.conflicted = true;
                    }
                }
            }
            _ => {}
        }
        Ok(false)
    }

    pub(crate) fn supports(&self, review: &crate::journal::review::Review) -> bool {
        let Some(send) = self.sends.get(&review.attempt_id) else {
            return false;
        };
        let Some((source, Resolution::Receipt(receipt))) = &send.result else {
            return false;
        };
        !send.conflicted
            && send.approval.is_some()
            && send.attempt.is_some()
            && send.peer == review.peer
            && receipt.task_id == review.task_id
            && receipt.context_binding().is_some()
            && send.asynchronous(receipt)
            && source.record_sha256 == review.receipt_sha256
            && send
                .peer_pin
                .as_ref()
                .is_some_and(|pin| self.grants.contains(pin))
            && self.grants.iter().any(|grant| grant == SEND_TOOL)
            && self.grants.iter().any(|grant| grant == super::GET_TOOL)
            && !matches!(
                self.endings.get(&send.run_id).map(String::as_str),
                Some("cancelled" | "ambiguous")
            )
    }
}

fn correlate(store: &SessionStore, session_id: &str) -> Result<Evidence, HarnessError> {
    let mut trace = ReceiptTrace::default();
    let coverage = store.visit_evidence_prefix(session_id, |record, _, offset, raw| {
        trace.observe(record, offset, raw)
    })?;
    if coverage.oversized_records != 0 {
        return Err(HarnessError::Journal(
            "A2A receipt inspection cannot correlate evidence across an oversized record".into(),
        ));
    }
    Ok(Evidence {
        coverage,
        sends: trace.sends,
        grants: trace.grants,
        endings: trace.endings,
    })
}

/// Bind a read to the complete, correlated send receipt for this session,
/// configured peer, and task. An old receipt remains visible offline, but
/// without a context binding it cannot authorize a new worker read.
pub(super) fn read_context_binding(
    store: &SessionStore,
    session_id: &str,
    peer: &str,
    peer_pin: &str,
    task_id: &str,
) -> Result<Option<String>, HarnessError> {
    let Evidence {
        coverage, sends, ..
    } = correlate(store, session_id)?;
    if coverage.omitted_tail_bytes != 0 {
        return Ok(None);
    }
    let mut binding: Option<&str> = None;
    for send in sends.values() {
        if send.peer != peer || send.peer_pin.as_deref() != Some(peer_pin) {
            continue;
        }
        let Some((_, Resolution::Receipt(receipt))) = &send.result else {
            continue;
        };
        if receipt.task_id != task_id {
            continue;
        }
        if send.conflicted {
            return Ok(None);
        }
        let Some(candidate) = receipt.context_binding() else {
            return Ok(None);
        };
        if binding.is_some_and(|prior| prior != candidate) {
            return Ok(None);
        }
        binding = Some(candidate);
    }
    Ok(binding.map(str::to_owned))
}

pub(crate) struct Reconciliation {
    pub(crate) peer: String,
    pub(crate) run_id: String,
    pub(crate) task_id: String,
    pub(crate) context_sha256: String,
    pub(crate) receipt_offset: usize,
    pub(crate) receipt_sha256: String,
    pub(crate) asynchronous: bool,
}

pub(crate) fn reconciliation(
    store: &SessionStore,
    session: &str,
    attempt: &str,
    current_peers: &std::collections::BTreeMap<String, crate::config::A2aPeerConfig>,
) -> Result<Reconciliation, HarnessError> {
    let error = HarnessError::A2aReadback;
    if !native_id(attempt) {
        return Err(error("attempt_invalid: use the exact Harness attempt UUID"));
    }
    let Evidence {
        coverage,
        sends,
        grants,
        endings,
    } = correlate(store, session)?;
    if coverage.omitted_tail_bytes != 0 {
        return Err(error(
            "journal_incomplete: a complete coordinator journal is required",
        ));
    }
    let send = sends
        .get(attempt)
        .filter(|send| send.approval.is_some() && send.attempt.is_some())
        .ok_or_else(|| {
            error("dispatch_missing: the attempt is not an approved independent A2A send")
        })?;
    match endings.get(&send.run_id).map(String::as_str) {
        Some("cancelled") => {
            return Err(error("parent_cancelled: the coordinator run was cancelled"))
        }
        Some("ambiguous") => {
            return Err(error(
                "dispatch_unknown: the coordinator run has conflicting ending records",
            ))
        }
        _ => {}
    }
    if send.conflicted {
        return Err(error(
            "dispatch_unknown: the journal has conflicting dispatch evidence",
        ));
    }
    let peer = current_peers
        .get(&send.peer)
        .ok_or_else(|| error("peer_changed: the original peer alias is no longer configured"))?;
    let pin = peer.identity(&send.peer);
    if send.peer_pin.as_deref() != Some(&pin) {
        return Err(error(
            "peer_changed: the configured peer is not the recorded dispatch peer",
        ));
    }
    if !grants.contains(&pin)
        || !grants.iter().any(|grant| grant == SEND_TOOL)
        || !grants.iter().any(|grant| grant == super::GET_TOOL)
    {
        return Err(error(
            "grant_revoked: the current journal grant no longer permits reconciliation",
        ));
    }
    let Some((receipt_ref, Resolution::Receipt(receipt))) = &send.result else {
        return Err(error("dispatch_unknown: no successful send acknowledgement was recorded; no resend attempted"));
    };
    let context_sha256 = receipt.context_binding().ok_or_else(|| {
        error("receipt_unbound: the historical receipt has no peer context binding")
    })?;
    Ok(Reconciliation {
        peer: send.peer.clone(),
        run_id: send.run_id.clone(),
        task_id: receipt.task_id.clone(),
        context_sha256: context_sha256.into(),
        receipt_offset: receipt_ref.record_offset,
        receipt_sha256: receipt_ref.record_sha256.clone(),
        asynchronous: send.asynchronous(receipt),
    })
}

/// An offline view of genuine A2A sends in one explicitly selected session.
/// This reads the existing bounded prefix and exposes only whitelisted data.
pub fn inspect(store: &SessionStore, session_id: &str) -> Result<Value, HarnessError> {
    let Evidence {
        coverage, sends, ..
    } = correlate(store, session_id)?;
    let mut attempts: Vec<_> = sends
        .into_iter()
        .filter_map(|(id, send)| send.project(id))
        .collect();
    attempts.sort_unstable_by_key(|(offset, _)| *offset);
    let omitted_attempts = attempts.len().saturating_sub(MAX_ATTEMPTS);
    Ok(json!({
        "session_id": session_id,
        "covered_records": coverage.covered_records,
        "omitted_tail_bytes": coverage.omitted_tail_bytes,
        "omitted_attempts": omitted_attempts,
        "attempts": attempts.into_iter().skip(omitted_attempts).map(|(_, row)| row).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::evidence::{MAX_RECORDS, MAX_RECORD_BYTES};
    use std::io::Write;

    const SESSION: &str = "session-0001";
    const RUN: &str = "8dbda845-5321-4694-bbd7-99e6eb212ed1";
    const ATTEMPT: &str = "6b1d551b-2443-45d9-83d0-94598fe44de3";

    fn chain(id: &str) -> [Value; 4] {
        let args = json!({"peer":"reviewer","brief":"PRIVATE BRIEF","return_immediately":true});
        [
            json!({"kind":"assistant_message","run_id":RUN,"tool_calls":[{
                "id":"provider-call","name":SEND_TOOL,"arguments":args.to_string()
            }],"attempt_ids":[id]}),
            json!({"kind":"approval_decision","run_id":RUN,"attempt_id":id,
                "call_id":"provider-call","tool":SEND_TOOL,"decision":"allow","source":"test"}),
            json!({"kind":"tool_attempt","run_id":RUN,"attempt_id":id,"call_id":"provider-call",
                "name":SEND_TOOL,"arguments":args.to_string(),"effect":"unknown"}),
            json!({"kind":"tool_result","run_id":RUN,"attempt_id":id,"call_id":"provider-call",
                "status":"ok","content":r#"{"task_id":"known-task","state":"TASK_STATE_WORKING","untrusted_peer_text":"PRIVATE TEXT"}"#,"truncated":false}),
        ]
    }

    fn journal(rows: impl IntoIterator<Item = Value>) -> (tempfile::TempDir, SessionStore) {
        journal_with_grants(rows, &[])
    }

    fn journal_with_grants(
        rows: impl IntoIterator<Item = Value>,
        grants: &[&str],
    ) -> (tempfile::TempDir, SessionStore) {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "coordinator");
        let path = store.path(SESSION).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        let header = json!({"kind":"session_started","session_id":SESSION,
            "agent_id":"coordinator","model":"fixture","provider":"openai-compat",
            "instructions":[],"workspace":null,"tools":grants});
        for mut record in std::iter::once(header).chain(rows) {
            record["ts_ms"] = json!(1);
            writeln!(file, "{record}").unwrap();
        }
        (home, store)
    }

    #[test]
    fn task_readback_requires_the_matching_complete_receipt() {
        let pin = format!("a2a_peer:reviewer@{}", "a".repeat(64));
        let grants = [SEND_TOOL, pin.as_str()];
        let context = "c".repeat(64);
        let other_context = "d".repeat(64);
        let bound = |id: &str, digest: &str| {
            let mut rows = chain(id);
            rows[3]["content"] = json!(json!({
                "task_id": "known-task", "state": "TASK_STATE_WORKING",
                "peer_context_sha256": digest,
            })
            .to_string());
            rows
        };
        let (_home, store) = journal_with_grants(bound(ATTEMPT, &context), &grants);
        let lets_read = |store: &SessionStore| {
            read_context_binding(store, SESSION, "reviewer", &pin, "known-task").unwrap()
        };
        assert_eq!(lets_read(&store), Some(context.clone()));
        for (alias, fingerprint, task) in [
            ("other", pin.clone(), "known-task"),
            ("reviewer", pin.clone(), "other-task"),
        ] {
            assert_eq!(
                read_context_binding(&store, SESSION, alias, &fingerprint, task).unwrap(),
                None
            );
        }
        let changed_pin = format!("a2a_peer:reviewer@{}", "b".repeat(64));
        assert_eq!(
            read_context_binding(&store, SESSION, "reviewer", &changed_pin, "known-task").unwrap(),
            None
        );
        let (_empty, store) = journal_with_grants([], &grants);
        assert_eq!(lets_read(&store), None);
        let (_unpinned, store) = journal(bound(ATTEMPT, &context));
        assert_eq!(lets_read(&store), None);
        let (_historical, store) = journal_with_grants(chain(ATTEMPT), &grants);
        assert_eq!(lets_read(&store), None);
        assert_eq!(
            inspect(&store, SESSION).unwrap()["attempts"][0]["task_id"],
            "known-task"
        );
        let mut incomplete = bound(ATTEMPT, &context);
        incomplete[3]["truncated"] = json!(true);
        let (_truncated, store) = journal_with_grants(incomplete, &grants);
        assert_eq!(lets_read(&store), None);
        let extra = (0..MAX_RECORDS).map(|_| json!({"kind":"run_admitted","run_id":RUN}));
        let (_out_of_bounds, store) =
            journal_with_grants(bound(ATTEMPT, &context).into_iter().chain(extra), &grants);
        assert_eq!(lets_read(&store), None);
        let another = "cfeb2b4d-f01a-400d-a090-86f582dcf6e1";
        for (digest, expected) in [
            (context.as_str(), Some(context.clone())),
            (other_context.as_str(), None),
            ("invalid-hash", None),
        ] {
            let (_repeat, store) = journal_with_grants(
                bound(ATTEMPT, &context)
                    .into_iter()
                    .chain(bound(another, digest)),
                &grants,
            );
            assert_eq!(lets_read(&store), expected);
        }
    }

    #[test]
    fn only_correlated_approved_attempts_can_publish_a_receipt() {
        let mut cases = vec![];
        for (index, field, value) in [
            (0, "check_id", json!("checker")),
            (1, "decision", json!("deny")),
            (1, "call_id", json!("different")),
            (2, "name", json!("read_file")),
            (
                2,
                "arguments",
                json!(r#"{"peer":"foreign","brief":"other"}"#),
            ),
            (2, "effect", json!("unknown_torn_tail")),
        ] {
            let mut rows = chain(ATTEMPT);
            rows[index][field] = value;
            cases.push(rows.to_vec());
        }
        let [propose, approve, attempt, result] = chain(ATTEMPT);
        cases.extend([
            vec![propose.clone(), approve.clone(), result.clone()],
            vec![propose.clone(), attempt.clone(), result.clone()],
        ]);
        for rows in cases {
            let (_home, store) = journal(rows);
            assert_eq!(inspect(&store, SESSION).unwrap()["attempts"], json!([]));
        }
        let (_home, store) = journal([propose.clone(), propose, approve, attempt]);
        assert_eq!(
            inspect(&store, SESSION).unwrap_err().code(),
            "journal_corrupt"
        );
    }

    #[test]
    fn conflicting_or_premature_records_preserve_unknown_attempt() {
        let [propose, approve, attempt, result] = chain(ATTEMPT);
        let mut cases = vec![];
        for premature in [&approve, &attempt, &result] {
            cases.push(vec![
                premature.clone(),
                propose.clone(),
                approve.clone(),
                attempt.clone(),
                result.clone(),
            ]);
        }
        cases.push(vec![
            propose.clone(),
            approve.clone(),
            result.clone(),
            attempt.clone(),
        ]);
        for (field, value) in [
            ("call_id", json!("different")),
            ("run_id", json!("different")),
            ("check_id", json!("checker")),
        ] {
            let mut conflict = result.clone();
            conflict[field] = value;
            cases.push(vec![
                propose.clone(),
                approve.clone(),
                attempt.clone(),
                conflict.clone(),
            ]);
            cases.push(vec![
                propose.clone(),
                approve.clone(),
                attempt.clone(),
                result.clone(),
                conflict,
            ]);
        }
        cases.push(vec![propose, approve, attempt, result.clone(), result]);
        for rows in cases {
            let (_home, store) = journal(rows);
            let view = inspect(&store, SESSION).unwrap();
            let [row] = view["attempts"].as_array().unwrap().as_slice() else {
                panic!("expected one verified attempt: {view}");
            };
            assert_eq!(row["attempt_id"], ATTEMPT);
            assert_eq!(row["outcome"], "unknown");
            assert!(row.get("task_id").is_none() && row.get("result").is_none());
        }
    }

    #[test]
    fn unusable_success_and_missing_durable_result_stay_unknown() {
        for content in [
            r#"{"task_id":"first","task_id":"second","state":"TASK_STATE_WORKING"}"#,
            r#"{"task_id":"first","state":"bad-state"}"#,
            r#"{"task_id":"bad/id","state":"TASK_STATE_WORKING"}"#,
            r#"{"task_id":"first","state":"TASK_STATE_WORKING","unexpected":"PRIVATE TEXT"}"#,
            r#"{"task_id":"first","state":"TASK_STATE_WORKING","untrusted_peer_text":null}"#,
        ] {
            let mut chain = chain(ATTEMPT);
            chain[3]["content"] = json!(content);
            let (_home, store) = journal(chain);
            let view = inspect(&store, SESSION).unwrap();
            assert_eq!(view["attempts"][0]["outcome"], "unknown");
            assert!(view["attempts"][0].get("task_id").is_none());
        }

        let [propose, approve, attempt, mut result] = chain(ATTEMPT);
        result["truncated"] = json!(true);
        {
            let (_home, store) = journal([
                propose.clone(),
                approve.clone(),
                attempt.clone(),
                result.clone(),
            ]);
            assert_eq!(
                inspect(&store, SESSION).unwrap()["attempts"][0]["outcome"],
                "unknown"
            );
        }
        let (_home, store) = journal([propose, approve, attempt]);
        result["truncated"] = json!(false);
        result["ts_ms"] = json!(1);
        let tail = result.to_string();
        write!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(store.path(SESSION).unwrap())
                .unwrap(),
            "{tail}"
        )
        .unwrap();
        let view = inspect(&store, SESSION).unwrap();
        assert_eq!(view["attempts"][0]["outcome"], "unknown");
        assert!(view["attempts"][0].get("result").is_none());
        assert_eq!(view["omitted_tail_bytes"], tail.len());
    }

    #[test]
    fn latest_rows_and_scan_are_bounded() {
        let ids: Vec<_> = (0..MAX_ATTEMPTS + 3)
            .map(|i| uuid::Uuid::from_u128(i as u128).to_string())
            .collect();
        let rows = ids
            .iter()
            .flat_map(|id| chain(id))
            .chain((0..MAX_RECORDS).map(|_| json!({"kind":"run_admitted","run_id":RUN})));
        let (_home, store) = journal(rows);
        let view = inspect(&store, SESSION).unwrap();
        assert_eq!(view["omitted_attempts"], 3);
        assert_eq!(view["covered_records"], MAX_RECORDS);
        assert!(view["omitted_tail_bytes"].as_u64().unwrap() > 0);
        let rows = view["attempts"].as_array().unwrap();
        assert_eq!(rows.len(), MAX_ATTEMPTS);
        assert_eq!(rows[0]["attempt_id"], ids[3]);
        assert_eq!(rows.last().unwrap()["attempt_id"], *ids.last().unwrap());
        assert!(rows.iter().all(|r| r["task_id"] == "known-task"));
        let data = view.to_string();
        assert!(!data.contains("PRIVATE") && !data.contains("provider-call"));
    }

    #[test]
    fn oversized_record_refuses_join_and_identity_must_match() {
        let large =
            json!({"kind":"user_message","run_id":RUN,"content":"x".repeat(MAX_RECORD_BYTES)});
        let (home, store) = journal(chain(ATTEMPT).into_iter().chain([large]));
        assert!(inspect(&store, SESSION)
            .unwrap_err()
            .to_string()
            .contains("oversized record"));
        let foreign = SessionStore::new(home.path(), "foreign");
        let wrong_path = foreign.path(SESSION).unwrap();
        std::fs::create_dir_all(wrong_path.parent().unwrap()).unwrap();
        std::fs::copy(store.path(SESSION).unwrap(), wrong_path).unwrap();
        assert!(inspect(&foreign, SESSION)
            .unwrap_err()
            .to_string()
            .contains("identity mismatch"));
    }
}
