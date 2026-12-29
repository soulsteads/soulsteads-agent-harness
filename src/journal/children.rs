//! Offline child inspection. Journal paths are evidence, never read authority.
use super::{derive_runs, evidence::*, Line, Record, SessionState, SessionStore};
use crate::usage::ResponseCoverage;
use crate::{engine::delegation::DelegationConfig, error::HarnessError, instructions::sha256_hex};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Component, Path},
};

const MAX_CHILDREN: usize = 16;
const MAX_GROUPS: usize = 8;
const MAX_CONTENT: usize = 65536;

fn invalid(s: &str) -> HarnessError {
    HarnessError::SessionInvalid(format!("child inspection: {s}"))
}

struct Snapshot {
    state: SessionState,
    records: Vec<(u128, Record)>,
    sources: Vec<Value>,
    coverage: Value,
    complete: bool,
}

// One descriptor and one bounded byte observation; validate and derive from those
// exact bytes. Never inspect()/records() twice against a changing journal.
fn snapshot(
    root: &Path,
    path: &Path,
    agent: &str,
    session: &str,
) -> Result<Snapshot, HarnessError> {
    let file = crate::private::open_read(root, path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            HarnessError::SessionNotFound(session.into())
        } else {
            e.into()
        }
    })?;
    crate::config::require_single_link(&file.metadata()?, "inspection journal")
        .map_err(HarnessError::Config)?;
    let size = file.metadata()?.len();
    let mut bytes = vec![];
    file.take(size.min(MAX_SCAN_BYTES as u64))
        .read_to_end(&mut bytes)?;
    let mut end = 0;
    let mut records = vec![];
    let mut sources = vec![];
    while records.len() < MAX_RECORDS && end < bytes.len() {
        let Some(n) = bytes[end..].iter().position(|b| *b == b'\n') else {
            break;
        };
        if n > MAX_RECORD_BYTES {
            return Err(invalid("record exceeds scan bound"));
        }
        let raw = &bytes[end..end + n];
        let line: Line =
            serde_json::from_slice(raw).map_err(|_| invalid("malformed complete record"))?;
        sources.push(json!({"agent_id":agent,"session_id":session,"record_offset":end,"record_sha256":sha256_hex(raw),"kind":serde_json::to_value(&line.record).expect("record")["kind"]}));
        records.push((line.ts_ms, line.record));
        end += n + 1;
    }
    let state = super::parse_state(&bytes[..end])?;
    if state.agent_id != agent || state.session_id != session {
        return Err(invalid("journal identity mismatch"));
    }
    let complete = end as u64 == size;
    Ok(Snapshot {
        state,
        records,
        sources,
        complete,
        coverage: json!({
            "journal":path,"journal_bytes_at_read":size,"scanned_bytes":bytes.len(),
            "covered_end":end,"covered_records":sources_len(end, &bytes),
            "omitted_tail_bytes":size.saturating_sub(end as u64),"complete":complete,
            "prefix_sha256":sha256_hex(&bytes[..end]),"observed_sha256":sha256_hex(&bytes),
            "scan_byte_limit":MAX_SCAN_BYTES,"scan_record_limit":MAX_RECORDS,"record_byte_limit":MAX_RECORD_BYTES
        }),
    })
}
fn sources_len(end: usize, bytes: &[u8]) -> usize {
    bytes[..end].iter().filter(|b| **b == b'\n').count()
}

fn writer_live(root: &Path, journal: &Path) -> Result<bool, HarnessError> {
    let file = match crate::private::open_read(root, &journal.with_extension("lock")) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    crate::config::require_single_link(&file.metadata()?, "inspection lock")
        .map_err(HarnessError::Config)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// An operator-selected D04 handle, bound to one child journal and its only run.
pub struct SteeringTarget {
    pub(crate) store: SessionStore,
    pub(crate) session_id: String,
    pub(crate) run_id: String,
    pub(crate) accepting: bool,
    pub(crate) ended: bool,
}

fn exact_child_attempt<'a>(
    records: &'a [(u128, Record)],
    target: &str,
    tools: &[&str],
    role: Option<&str>,
) -> Option<&'a str> {
    let mut matching = records.iter().filter_map(|(_, record)| match record {
        Record::ToolAttempt { attempt_id, .. } if attempt_id == target => Some(record),
        _ => None,
    });
    let Record::ToolAttempt {
        run_id,
        name,
        arguments,
        check_id: None,
        ..
    } = matching.next()?
    else {
        return None;
    };
    if matching.next().is_some() || !tools.contains(&name.as_str()) {
        return None;
    }
    let arguments: Value = serde_json::from_str(arguments).ok()?;
    let selected = arguments.as_object()?.get("role");
    match role {
        Some(role) if selected.and_then(Value::as_str) == Some(role) => Some(run_id),
        None if selected.is_none_or(Value::is_null) => Some(run_id),
        _ => None,
    }
}

/// Resolve under the configured parent identity and original delegation policy.
/// A copied snapshot or a direct path is never a steering destination.
pub fn steering_target(
    store: &SessionStore,
    session: &str,
    policy: &DelegationConfig,
    handle: &str,
) -> Result<SteeringTarget, HarnessError> {
    if !policy.enabled || !super::valid_session_id(handle) {
        return Err(invalid(
            "enabled delegation and a valid owned handle are required",
        ));
    }
    let parent_path = store.path(session)?;
    let parent = snapshot(store.home(), &parent_path, store.agent_id(), session)?;
    let denied = || invalid("handle does not belong to this parent session and delegation policy");
    let mut policies = parent
        .records
        .iter()
        .filter_map(|(_, record)| match record {
            Record::DelegationEnvelope { policy_sha256, .. }
            | Record::GoalTeamBound {
                delegation_sha256: policy_sha256,
                ..
            } => Some(policy_sha256),
            _ => None,
        });
    if policies.next() != Some(&policy.identity()) || policies.next().is_some() {
        return Err(denied());
    }
    let mut matches = parent.records.iter().enumerate().filter(
        |(_, (_, record))| matches!(record, Record::ChildStarted { task_id, .. } if task_id == handle),
    );
    let Some((
        start_index,
        (
            _,
            Record::ChildStarted {
                group_id: None,
                role,
                parent_session,
                parent_attempt,
                child_agent,
                child_session,
                home,
                workspace,
                ..
            },
        ),
    )) = matches.next()
    else {
        return Err(denied());
    };
    let selected_role = role.as_deref();
    let role = selected_role.unwrap_or("child");
    let root = policy.children_root.canonicalize()?;
    let child_home = root.join(handle).join("home");
    if matches.next().is_some()
        || parent_session != session
        || selected_role.is_some_and(|role| !policy.roles.contains_key(role))
        || child_agent != &format!("{role}-{handle}")
        || Path::new(home) != child_home
        || Path::new(workspace) != root.join(handle).join("workspace")
    {
        return Err(denied());
    }
    let owner_run = exact_child_attempt(
        &parent.records[..start_index],
        parent_attempt,
        &["child_start"],
        selected_role,
    )
    .ok_or_else(denied)?;
    let lifecycle: Vec<_> = parent
        .records
        .iter()
        .filter_map(|(_, record)| match record {
            Record::ChildLifecycle {
                task_id,
                parent_attempt: attempt,
                state,
                ..
            } if task_id == handle && attempt == parent_attempt => Some(state.as_str()),
            _ => None,
        })
        .collect();
    if lifecycle
        .iter()
        .filter(|state| **state == "started")
        .count()
        != 1
    {
        return Err(denied());
    }
    // Use the same confinement root when inspecting and when opening the inbox.
    let destination = SessionStore {
        home: root.clone(),
        dir: child_home.join("agents").join(child_agent).join("sessions"),
        agent_id: child_agent.clone(),
        single_link: true,
        local_project: None,
    };
    let child_path = destination.path(child_session)?;
    let child = snapshot(&root, &child_path, child_agent, child_session)?;
    check_backlink(&child, parent_session, parent_attempt, handle)?;
    let mut runs = child.records.iter().filter_map(|(_, record)| match record {
        Record::RunStarted { run_id, .. } => Some(run_id),
        _ => None,
    });
    let run_id = runs
        .next()
        .ok_or_else(|| invalid("child run has not started"))?;
    if runs.next().is_some() {
        return Err(invalid(
            "child journal does not identify one complete run observation",
        ));
    }
    let parent_active = active_run(parent.records.iter().map(|(_, r)| r), owner_run);
    let child_active = active_run(child.records.iter().map(|(_, r)| r), run_id);
    let parent_live = writer_live(store.home(), &parent_path)?;
    let child_live = writer_live(&root, &child_path)?;
    if (!parent.complete || !child.complete) && (parent_live || child_live) {
        return Err(invalid(
            "active child steering requires complete journal observations",
        ));
    }
    let ended = !parent_active
        || !child_active
        || !parent_live
        || !child_live
        || parent
            .records
            .iter()
            .any(|(_, r)| matches!(r,Record::ChildFinished {task_id,..} if task_id == handle));
    let accepting = !ended
        && !lifecycle
            .iter()
            .any(|state| matches!(*state, "cancel_requested" | "joined" | "owner_closed"));
    Ok(SteeringTarget {
        store: destination,
        session_id: child_session.clone(),
        run_id: run_id.clone(),
        accepting,
        ended,
    })
}

pub(crate) fn active_run<'a>(
    records: impl DoubleEndedIterator<Item = &'a Record> + Clone,
    run: &str,
) -> bool {
    records.clone().rev().find_map(|record| match record {
        Record::RunStarted { run_id, .. } => Some(run_id == run),
        _ => None,
    }) == Some(true)
        && !records
            .into_iter()
            .any(|record| matches!(record,Record::RunFinished {run_id,..} if run_id == run))
}

fn check_backlink(
    snap: &Snapshot,
    session: &str,
    attempt: &str,
    task: &str,
) -> Result<(), HarnessError> {
    let mut links = snap.records.iter().filter_map(|(_, record)| match record {
        Record::ChildOf {
            parent_session,
            parent_attempt,
            task_id,
        } => Some((
            parent_session.as_str(),
            parent_attempt.as_str(),
            task_id.as_str(),
        )),
        _ => None,
    });
    if links.next() != Some((session, attempt, task)) || links.next().is_some() {
        return Err(invalid("child backlink mismatch"));
    }
    Ok(())
}

fn content(s: &str, remaining: &mut usize, source: Value) -> Value {
    let mut end = s.len().min(*remaining);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    *remaining -= end;
    json!({"content":&s[..end],"bytes":s.len(),"returned_bytes":end,
        "sha256":sha256_hex(s.as_bytes()),"returned_sha256":sha256_hex(&s.as_bytes()[..end]),
        "truncated":end < s.len(),"source":source})
}
fn status(s: &str) -> &str {
    match s {
        "completed" | "failed" | "cancelled" | "blocked" | "limit_exceeded" | "uncertain"
        | "running" | "admitted" | "reserved" | "reviewing" | "partial" | "reviewed" => s,
        _ => "unknown",
    }
}
fn safe_relative(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && Path::new(s)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn model_usage_coverage(
    parent_records: &[(u128, Record)],
    child: &Snapshot,
    session: &str,
    unknown_tail: bool,
) -> Value {
    let mut worker = ResponseCoverage::default();
    let mut checker = ResponseCoverage::default();
    let mut child_usage = BTreeSet::new();
    for (_, record) in &child.records {
        if let Record::ModelUsage {
            run_id,
            ordinal,
            check_id,
            prompt_tokens,
            completion_tokens,
            ..
        } = record
        {
            child_usage.insert((run_id.as_str(), *ordinal));
            let actor = if check_id.is_some() {
                &mut checker
            } else {
                &mut worker
            };
            actor.record(*prompt_tokens, *completion_tokens);
        }
    }
    let mut parent_responses = ResponseCoverage::default();
    let mut unmatched = BTreeMap::new();
    for (_, record) in parent_records {
        match record {
            Record::ProviderDispatch {
                session_id,
                run_id,
                ordinal,
                status,
            } if session_id == session && matches!(status.as_str(), "started" | "returned") => {
                let key = (run_id.as_str(), *ordinal);
                if !child_usage.contains(&key) {
                    *unmatched.entry(key).or_insert(false) |= status == "returned";
                }
            }
            Record::ChildModelResponse {
                session_id,
                response,
            } if session_id == session && response["type"] == "model_response" => {
                let prompt = &response["prompt_tokens"];
                let completion = &response["completion_tokens"];
                // Only absent or null fields indicate absent usage. An
                // invalid value in the untyped parent event proves neither.
                if [prompt, completion]
                    .iter()
                    .all(|v| v.is_null() || v.is_u64())
                {
                    parent_responses.record(prompt.as_u64(), completion.as_u64());
                }
            }
            _ => {}
        }
    }
    let returned = unmatched.values().filter(|&&returned| returned).count();
    json!({
        "child_responses": {"worker": worker, "checker": checker},
        "parent_responses": parent_responses,
        "dispatches_without_child_usage": {
            "without_return": unmatched.len() - returned,
            "returned": returned,
        },
        "unknown_tail": unknown_tail || !unmatched.is_empty(),
        "total_request_coverage": "unknown",
    })
}

/// All children are discovered in THIS parent's journal. `snapshot_root` is an
/// explicit operator relocation of children_root; it cannot change membership.
/// No provider construction, locks created, recovery, acknowledgements or replay.
pub fn inspect(
    store: &SessionStore,
    session: &str,
    policy: &DelegationConfig,
    task: Option<&str>,
    group: Option<&str>,
    include_result: bool,
    max_bytes: usize,
    snapshot_root: Option<&Path>,
) -> Result<Value, HarnessError> {
    if !policy.enabled {
        return Err(invalid("enabled operator delegation policy required"));
    }
    if !(1..=MAX_CONTENT).contains(&max_bytes) {
        return Err(invalid("max-bytes must be 1..65536"));
    }
    if task
        .into_iter()
        .chain(group)
        .any(|id| !super::valid_session_id(id))
    {
        return Err(invalid("invalid child/group id"));
    }
    let parent_path = store.path(session)?;
    let parent_live = writer_live(&store.home, &parent_path)?;
    let parent = snapshot(&store.home, &parent_path, &store.agent_id, session)?;
    let approved_root = policy.children_root.canonicalize()?;
    let read_root = snapshot_root.unwrap_or(&approved_root).canonicalize()?;
    let mut children = vec![];
    let mut groups = std::collections::BTreeMap::new();
    let mut tasks = BTreeSet::new();
    let mut sessions = BTreeSet::new();
    let mut counts = [0u32; 2];
    let mut envelope = None;
    let mut charges = std::collections::BTreeMap::<String, [u32; 2]>::new();
    for (i, (_, r)) in parent.records.iter().enumerate() {
        match r {
            Record::DelegationEnvelope {
                policy_sha256,
                max_requests,
                max_tools,
                deadline_ms,
            } => {
                if envelope.is_some() || policy_sha256 != &policy.identity() {
                    return Err(invalid("envelope policy mismatch or duplicate"));
                }
                envelope = Some(
                    json!({"max_requests":max_requests,"max_tools":max_tools,"deadline_ms":deadline_ms,"policy_sha256":policy_sha256,"source":parent.sources[i]}),
                );
            }
            Record::GoalTeamBound {
                binding,
                delegation_sha256,
            } => {
                if envelope.is_some()
                    || delegation_sha256 != &policy.identity()
                    || binding.version != 2
                {
                    return Err(invalid("goal team envelope policy mismatch or duplicate"));
                }
                envelope = Some(
                    json!({"max_requests":binding.max_requests,"max_tools":binding.max_tools,"deadline_ms":binding.deadline_ms,"policy_sha256":delegation_sha256,"source":parent.sources[i]}),
                );
            }
            Record::DelegationCharge {
                session_id,
                resource,
                ordinal,
                ..
            } => {
                let index = match resource.as_str() {
                    "request" => 0,
                    "tool" => 1,
                    _ => return Err(invalid("unknown budget resource")),
                };
                if *ordinal != counts[index] + 1 {
                    return Err(invalid("non-contiguous budget charges"));
                }
                counts[index] = *ordinal;
                charges.entry(session_id.clone()).or_default()[index] += 1;
            }
            Record::GroupState {
                group_id,
                parent_attempt,
                status: st,
                ..
            } => {
                if !super::valid_session_id(group_id) || !super::valid_session_id(parent_attempt) {
                    return Err(invalid("invalid group identity"));
                }
                groups.insert(group_id.clone(), json!({"group_id":group_id,"parent_attempt":parent_attempt,"recorded_status":status(st),"source":parent.sources[i]}));
                if groups.len() > MAX_GROUPS {
                    return Err(invalid("group count exceeds bound"));
                }
            }
            Record::ChildStarted {
                task_id,
                child_session,
                ..
            } => {
                if !tasks.insert(task_id.clone())
                    || !sessions.insert(child_session.clone())
                    || tasks.len() > MAX_CHILDREN
                {
                    return Err(invalid(
                        "duplicate child identity or child count exceeds bound",
                    ));
                }
            }
            _ => {}
        }
    }
    if !tasks.is_empty() && envelope.is_none() {
        return Err(invalid("missing shared envelope"));
    }
    if task.is_some_and(|id| !tasks.contains(id))
        || group.is_some_and(|id| !groups.contains_key(id))
    {
        return Err(invalid("child/group is outside this agent session"));
    }
    let mut remaining = max_bytes;
    for (i, (_, r)) in parent.records.iter().enumerate() {
        let Record::ChildStarted {
            group_id,
            role,
            parent_session,
            parent_attempt,
            task_id,
            child_session,
            child_agent,
            home,
            workspace,
            ..
        } = r
        else {
            continue;
        };
        let selected_role = role.as_deref();
        let role = selected_role.unwrap_or("child");
        let named = group_id.is_none() && selected_role.is_some();
        let role_valid = if group_id.is_some() {
            matches!(role, "worker_1" | "worker_2" | "reviewer")
        } else if named {
            policy.roles.contains_key(role)
                && exact_child_attempt(
                    &parent.records[..i],
                    parent_attempt,
                    &["delegate", "child_start"],
                    selected_role,
                )
                .is_some()
        } else {
            true
        };
        if !role_valid
            || !super::valid_session_id(task_id)
            || !super::valid_session_id(child_session)
            || !super::valid_session_id(parent_attempt)
            || parent_session != session
            || child_agent != &format!("{role}-{task_id}")
            || Path::new(home) != approved_root.join(task_id).join("home")
            || Path::new(workspace) != approved_root.join(task_id).join("workspace")
            || group_id.as_ref().is_some_and(|g| {
                !groups.contains_key(g) || groups[g]["parent_attempt"] != *parent_attempt
            })
        {
            return Err(invalid("child identity/home is outside approved scope"));
        }
        if task.is_some_and(|t| t != task_id)
            || group.is_some_and(|g| group_id.as_deref() != Some(g))
        {
            continue;
        }
        let child_home = read_root.join(task_id).join("home");
        let child_path = child_home
            .join("agents")
            .join(child_agent)
            .join("sessions")
            .join(format!("{child_session}.jsonl"));
        let mut finishes = parent
            .records
            .iter()
            .enumerate()
            .filter_map(|(n, (_, r))| match r {
                Record::ChildFinished {
                    parent_attempt: a,
                    task_id: t,
                    result,
                } if t == task_id && (named || a == parent_attempt) => Some((n, a, result)),
                _ => None,
            });
        let finish = finishes.next();
        if finishes.next().is_some() {
            return Err(invalid("duplicate child finish"));
        }
        if let Some((n, attempt, f)) = finish {
            if n <= i
                || attempt != parent_attempt
                || f["child_agent"] != *child_agent
                || f["child_session"] != *child_session
                || f["task_id"] != *task_id
                || f["parent_session"] != session
                || f["parent_attempt"] != *parent_attempt
                || (named && f["role"] != role)
            {
                return Err(invalid("child finish identity mismatch"));
            }
        }
        let charged = charges.get(child_session).copied().unwrap_or_default();
        let mut child = json!({"task_id":task_id,"group_id":group_id,"role":role,"child_agent":child_agent,"child_session":child_session,
            "parent_attempt":parent_attempt,"recorded_home":home,"read_home":child_home,"source":parent.sources[i],
            "coverage":null,"run_id":null,"engine_status":null,"diagnostic":null,"unknown_effect_attempts":[],
            "model_usage_coverage":null,
            "charges":{"requests":charged[0],"tools":charged[1],"complete":parent.complete},
            "status":"unknown","effects_unknown":true,"writer_live":false,"parent_completion_proven":false,
            "parent_recorded_status":finish.map(|(_, _, f)| status(f["child_status"].as_str().unwrap_or("unknown")))});
        let lifecycle: Vec<Value> = parent.records.iter().enumerate().filter_map(|(n, (_, r))| {
            match r {
                Record::ChildLifecycle { parent_attempt: a, task_id: t, control_attempt, state, details }
                    if t == task_id && a == parent_attempt => Some(json!({"state":state,"control_attempt":control_attempt,"details":details,"source":parent.sources[n]})),
                _ => None,
            }
        }).collect();
        child["lifecycle"] = json!(lifecycle);
        child["cancel_requested"] =
            json!(lifecycle.iter().any(|r| r["state"] == "cancel_requested"));
        child["joined"] = json!(lifecycle
            .iter()
            .any(|r| r["state"] == "joined" || r["state"] == "owner_closed"));
        child["remote_cancellation_confirmed"] = json!(false);
        let observation = (|| -> Result<(Snapshot, bool), HarnessError> {
            let live = writer_live(&read_root, &child_path)?;
            let snap = snapshot(&read_root, &child_path, child_agent, child_session)?;
            check_backlink(&snap, parent_session, parent_attempt, task_id)?;
            Ok((snap, live))
        })();
        match observation {
            Err(e) => {
                // Missing/orphan state is uncertainty. Boundary/corruption errors
                // fail closed instead of exposing another journal's contents.
                if matches!(&e, HarnessError::SessionNotFound(_)) {
                    child["diagnostic"] =
                        json!("child journal unavailable; reservation is not completion");
                } else {
                    return Err(e);
                }
            }
            Ok((snap, live)) => {
                let runs = derive_runs(&snap.records, &snap.state.dangling, live);
                let run = runs.last();
                let derived = run.map_or("unknown", |r| r.status);
                let parent_unknown = finish.is_some_and(|(_, _, f)| {
                    f["effects_unknown"] != false || f["child_status"] == "uncertain"
                });
                let historical_unknown =
                    snap.state.effects_unknown() || runs.iter().any(|r| r.status == "uncertain");
                let uncertain = historical_unknown
                    || !snap.complete
                    || !parent.complete
                    || parent_unknown
                    || derived == "uncertain";
                let mismatch = finish.is_some_and(|(_, _, f)| {
                    run.is_some_and(|r| f["child_status"] != r.engine_status)
                });
                child["status"] = json!(if uncertain || mismatch {
                    "unknown"
                } else {
                    derived
                });
                child["effects_unknown"] = json!(uncertain || mismatch || derived == "unknown");
                child["writer_live"] = json!(live);
                child["coverage"] = snap.coverage.clone();
                child["run_id"] = json!(run.map(|r| &r.run_id));
                child["engine_status"] = json!(run.map(|r| &r.engine_status));
                let usage_tail_unknown = live
                    || !parent.complete
                    || !snap.complete
                    || finish.is_none()
                    || mismatch
                    || run.is_none()
                    || runs.iter().any(|r| {
                        matches!(r.engine_status.as_str(), "none" | "cancelled" | "timed_out")
                            || r.reason
                                .as_deref()
                                .is_some_and(|s| s.starts_with("run interrupted"))
                    });
                child["model_usage_coverage"] = model_usage_coverage(
                    &parent.records[i + 1..],
                    &snap,
                    child_session,
                    usage_tail_unknown,
                );
                child["unknown_effect_attempts"] = json!(snap
                    .state
                    .dangling
                    .iter()
                    .map(|d| &d.attempt_id)
                    .collect::<Vec<_>>());
                child["diagnostic"] = json!(if !snap.complete || !parent.complete {
                    Some("incomplete journal observation")
                } else if mismatch {
                    Some("parent/child terminal mismatch")
                } else if !live && finish.is_none() {
                    Some("no parent finish; child may be orphaned, never relaunched")
                } else {
                    None
                });
                if include_result {
                    // Last actual assistant text in the last run, never the parent's
                    // abbreviated summary. It remains evidence, not work verification.
                    child["result"] = snap
                        .records
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(n, (_, r))| match r {
                            Record::AssistantMessage {
                                run_id,
                                content: Some(text),
                                check_id: None,
                                ..
                            } if run.is_some_and(|r| r.run_id == *run_id) => {
                                Some(content(text, &mut remaining, snap.sources[n].clone()))
                            }
                            _ => None,
                        })
                        .unwrap_or(Value::Null);
                }
            }
        }
        if include_result {
            let mut artifacts = vec![];
            if let Some((n, _, f)) = finish {
                let items = f["artifacts"]
                    .as_array()
                    .ok_or_else(|| invalid("invalid artifact manifest"))?;
                if items.len() > 8 {
                    return Err(invalid("artifact count exceeds bound"));
                }
                for a in items {
                    let path = a["path"]
                        .as_str()
                        .ok_or_else(|| invalid("invalid artifact path"))?;
                    if !safe_relative(path) || !policy.artifacts.iter().any(|p| p == path) {
                        return Err(invalid("artifact outside approved scope"));
                    }
                    let mut artifact = json!({"path":path,"status":"unavailable","source":parent.sources[n],"recorded_sha256":a["sha256"],"recorded_bytes":a["bytes"]});
                    if let Some(text) = a["content"].as_str() {
                        if a["sha256"] != sha256_hex(text.as_bytes()) || a["bytes"] != text.len() {
                            return Err(invalid("artifact snapshot hash/size mismatch"));
                        }
                        artifact = content(text, &mut remaining, parent.sources[n].clone());
                        artifact["path"] = json!(path);
                        artifact["status"] = json!("recorded_snapshot");
                    } else if a["sha256"].is_string() {
                        // D01 retained metadata only. Read the approved file under
                        // the trusted root, bounded, and compare before returning.
                        let file_path = read_root.join(task_id).join("workspace").join(path);
                        let read = (|| -> Result<Vec<u8>, HarnessError> {
                            let file =
                                crate::private::open_read(&read_root, &file_path).map_err(|e| {
                                    if e.kind() == std::io::ErrorKind::NotFound {
                                        HarnessError::SessionNotFound("artifact".into())
                                    } else {
                                        e.into()
                                    }
                                })?;
                            crate::config::require_single_link(&file.metadata()?, "child artifact")
                                .map_err(HarnessError::Config)?;
                            let mut bytes = vec![];
                            file.take(MAX_RECORD_BYTES as u64 + 1)
                                .read_to_end(&mut bytes)?;
                            Ok(bytes)
                        })();
                        match read {
                            Ok(bytes)
                                if bytes.len() <= MAX_RECORD_BYTES
                                    && a["sha256"] == sha256_hex(&bytes)
                                    && a["bytes"] == bytes.len() =>
                            {
                                if let Ok(text) = std::str::from_utf8(&bytes) {
                                    artifact = content(
                                        text,
                                        &mut remaining,
                                        json!({"journal_record":parent.sources[n],"artifact":file_path}),
                                    );
                                    artifact["path"] = json!(path);
                                    artifact["status"] = json!("current_bytes_match_recorded_hash");
                                } else {
                                    artifact["status"] = json!("non_utf8");
                                }
                            }
                            Ok(bytes) => {
                                artifact["status"] = json!("hash_size_mismatch_or_read_bound");
                                artifact["observed_prefix_sha256"] = json!(sha256_hex(&bytes));
                                artifact["observed_prefix_bytes"] = json!(bytes.len());
                            }
                            Err(HarnessError::SessionNotFound(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    artifacts.push(artifact);
                }
            }
            child["artifacts"] = json!(artifacts);
        }
        children.push(child);
    }
    if task.is_some() && children.is_empty() {
        return Err(invalid("child is outside selected group"));
    }
    for (id, g) in &mut groups {
        // Group terminal prose cannot establish child completion. Filtering a
        // child makes the group view incomplete, so never derive group success.
        let members: Vec<_> = children.iter().filter(|c| c["group_id"] == *id).collect();
        let all_terminal = members.len() == 3
            && members
                .iter()
                .all(|c| c["status"] == "completed" && c["effects_unknown"] == false);
        let active = members
            .iter()
            .any(|c| c["status"] == "running" || c["status"] == "admitted");
        g["status"] = json!(if task.is_some() || !parent.complete {
            "unknown"
        } else if all_terminal && g["recorded_status"] == "reviewed" {
            "reviewed"
        } else if active {
            "active"
        } else if g["recorded_status"] == "partial"
            && !members.is_empty()
            && members.iter().all(|c| matches!(
                c["status"].as_str(),
                Some("completed" | "failed" | "blocked" | "cancelled")
            ) && c["effects_unknown"] == false)
        {
            "partial"
        } else {
            "unknown"
        });
        g["parent_completion_proven"] = json!(false);
    }
    let groups: Vec<_> = groups
        .into_iter()
        .filter(|(id, _)| group.is_none_or(|g| g == id))
        .map(|(_, v)| v)
        .collect();
    Ok(
        json!({"schema_version":1,"agent_id":store.agent_id,"parent_session":session,
        "parent_writer_live":parent_live,"coverage":parent.coverage,"envelope":envelope,
        "charges":{"requests":counts[0],"tools":counts[1],"complete":parent.complete,"refunded":false},
        "children":children,"groups":groups,"result_requested":include_result,
        "content_byte_limit":max_bytes,"content_bytes_returned":max_bytes-remaining,
        "observation_only":true,"parent_completion_proven":false}),
    )
}

pub fn human(view: &Value) -> String {
    let mut out = format!(
        "Children of {} / {}\nBudget charges: requests {}, tools {} (complete: {})\n",
        view["agent_id"].as_str().unwrap_or(""),
        view["parent_session"].as_str().unwrap_or(""),
        view["charges"]["requests"],
        view["charges"]["tools"],
        view["charges"]["complete"]
    );
    for g in view["groups"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "Group {}: {} (recorded {})\n",
            g["group_id"], g["status"], g["recorded_status"]
        ));
    }
    for c in view["children"].as_array().into_iter().flatten() {
        out.push_str(&format!("\n{} {}\n  agent {} / session {}\n  state {} | live {} | effects unknown {}\n  charges: requests {}, tools {}\n", c["role"],c["task_id"],c["child_agent"],c["child_session"],c["status"],c["writer_live"],c["effects_unknown"],c["charges"]["requests"],c["charges"]["tools"]));
        // Full bounded evidence metadata/content remains inspectable in human
        // output too. Escape all terminal controls, including artifact content.
        out.push_str(&serde_json::to_string_pretty(c).expect("JSON value"));
        out.push('\n');
    }
    out.push_str("Read-only observation; recorded completion is not proof of successful work.\n");
    out.push_str("Journal model usage coverage may include overlapping parent and child response records. Total request coverage and upstream charges are unknown.\n");
    crate::interactive::terminal_safe(&out, true)
}
