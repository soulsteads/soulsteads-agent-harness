//! Read-only inspection of a session's background command jobs, derived from
//! the same journal records the owning Engine writes. No lock, repair, signal,
//! relaunch or model call. Output text is returned only on request and bounded.
use super::{Record, SessionStore};
use crate::error::HarnessError;
use crate::tools::jobs::observe;
use serde_json::{json, Value};

const MAX_JOBS: usize = 64;

/// One job's derived view. `state`:
/// * `exited` — terminal result recorded (status/exit/hashes inside `result`);
/// * `running_owned` — no terminal record yet and a live writer holds the
///   session (as of this read);
/// * `reconciled_unknown` — a later run recorded the loss (outcome unknown);
/// * `unknown_unowned` — no terminal record and no live writer: the harness
///   lost it; `observation` says what of its process group remains now.
pub fn inspect(
    store: &SessionStore,
    session: &str,
    job: Option<&str>,
    with_output: bool,
    max_bytes: usize,
) -> Result<Value, HarnessError> {
    inspect_selection(store, session, None, job, with_output, max_bytes)
}

/// Inspect jobs owned by one recorded run in this session. An optional job ID
/// further narrows the selection; counts and output limits use that selection.
pub fn inspect_run(
    store: &SessionStore,
    session: &str,
    run: &str,
    job: Option<&str>,
    with_output: bool,
    max_bytes: usize,
) -> Result<Value, HarnessError> {
    inspect_selection(store, session, Some(run), job, with_output, max_bytes)
}

fn inspect_selection(
    store: &SessionStore,
    session: &str,
    run: Option<&str>,
    job: Option<&str>,
    with_output: bool,
    max_bytes: usize,
) -> Result<Value, HarnessError> {
    let live = store.writer_live(session)?;
    let st = store.inspect(session)?;
    let recs = store.records_with_ts(session)?;
    if let Some(run) = run {
        if !recs
            .iter()
            .any(|(_, record)| matches!(record, Record::RunStarted { run_id, .. } if run_id == run))
        {
            return Err(HarnessError::SessionInvalid(
                "no such run in this session".into(),
            ));
        }
    }
    let mut order: Vec<String> = vec![];
    let mut views: std::collections::BTreeMap<String, Value> = Default::default();
    for (ts, r) in &recs {
        let Record::CommandJob {
            run_id,
            job_id,
            control_attempt,
            state,
            details,
        } = r
        else {
            continue;
        };
        if run.is_some_and(|r| r != run_id) || job.is_some_and(|j| j != job_id) {
            continue;
        }
        let v = views.entry(job_id.clone()).or_insert_with(|| {
            order.push(job_id.clone());
            json!({"job_id":job_id,"run_id":run_id,"events":[]})
        });
        v["events"]
            .as_array_mut()
            .expect("events")
            .push(json!({"state":state,"ts_ms":ts,"control_attempt":control_attempt}));
        match state.as_str() {
            "started" => v["started"] = details.clone(),
            "exited" => v["result"] = details.clone(),
            "reconciled_unknown" => v["reconciled"] = details.clone(),
            "owner_closed" => v["owner_closed"] = details.clone(),
            "joined" => v["joined"] = json!(true),
            "cancel_requested" => v["cancel_requested"] = json!(true),
            _ => {}
        }
    }
    if let Some(j) = job {
        if views.is_empty() {
            return Err(HarnessError::SessionInvalid(format!(
                "no background job `{j}` in this session"
            )));
        }
    }
    let mut budget = max_bytes;
    let mut out = vec![];
    for id in order.iter().take(MAX_JOBS) {
        let mut v = views.remove(id).expect("view");
        let state = if v.get("result").is_some() {
            "exited"
        } else if v.get("reconciled").is_some() {
            "reconciled_unknown"
        } else if live {
            "running_owned"
        } else {
            "unknown_unowned"
        };
        v["state"] = json!(state);
        if state == "unknown_unowned" || state == "reconciled_unknown" {
            let s = &v["started"];
            v["observation_now"] = observe(
                s["pid"].as_i64().unwrap_or(0),
                s["proc_starttime"].as_u64(),
                s["boot_id"].as_str(),
            );
            v["relaunched"] = json!(false);
        }
        // Output text only on request, within one aggregate byte bound.
        if let Some(r) = v.get_mut("result") {
            for stream in ["stdout", "stderr"] {
                let Some(s) = r.get_mut(stream) else { continue };
                let text = s
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if with_output {
                    let mut end = text.len().min(budget);
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    budget -= end;
                    s["text"] = json!(&text[..end]);
                    s["text_returned_bytes"] = json!(end);
                    s["text_omitted_bytes"] = json!(text.len() - end);
                } else if let Some(o) = s.as_object_mut() {
                    o.remove("text");
                    o.insert("text_recorded_bytes".into(), json!(text.len()));
                }
            }
        }
        out.push(v);
    }
    let unknown_attempts: Vec<_> = st
        .open_jobs
        .iter()
        .filter(|open| run.is_none_or(|r| r == open.run_id && job.is_none_or(|j| j == open.job_id)))
        .map(|open| &open.start_attempt)
        .collect();
    Ok(json!({
        "agent_id": st.agent_id, "session_id": st.session_id,
        "writer_live": live,
        "jobs": out,
        "jobs_omitted": order.len().saturating_sub(MAX_JOBS),
        "unknown_outcome_start_attempts": unknown_attempts,
        "note": "read-only: derived from the session journal and a /proc observation; nothing was signalled, relaunched or modified",
    }))
}
