//! Model-free inspection invariants; no provider, replay or reasoning fixtures.
use serde_json::{json, Value};
use soulsteads_harness::{
    engine::delegation::DelegationConfig,
    journal::{children, SessionStore},
};
use std::{fs, path::PathBuf};

struct Fixture {
    dir: tempfile::TempDir,
    policy: DelegationConfig,
    parent: PathBuf,
    child: PathBuf,
    records: Vec<Value>,
}
fn write(path: &std::path::Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        records.iter().map(|r| format!("{r}\n")).collect::<String>(),
    )
    .unwrap();
}
fn header(agent: &str, session: &str) -> Value {
    json!({"ts_ms":0,"kind":"session_started","agent_id":agent,"session_id":session,"provider":"openai-compat","endpoint_sha256":"test","model":"none","system_sha256":"test","instructions":[],"workspace":null,"tools":[]})
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let root = dir.path().join("children");
        fs::create_dir(&root).unwrap();
        let policy: DelegationConfig = serde_json::from_value(json!({"enabled":true,"children_root":root,"instructions":"test","tools":[],"max_requests":4,"max_tool_calls":4,"deadline_secs":30,"max_output_tokens":128,"artifacts":["result.txt"]})).unwrap();
        let parent = dir
            .path()
            .join("home/agents/parent/sessions/parent-session.jsonl");
        let child = root.join("task-0001/home/agents/child-task-0001/sessions/child-session.jsonl");
        let records = vec![
            header("parent", "parent-session"),
            json!({"ts_ms":1,"kind":"delegation_envelope","policy_sha256":policy.identity(),"max_requests":4,"max_tools":4,"deadline_ms":100}),
            json!({"ts_ms":2,"kind":"child_started","parent_session":"parent-session","parent_attempt":"attempt-0001","task_id":"task-0001","child_session":"child-session","child_agent":"child-task-0001","home":root.join("task-0001/home"),"workspace":root.join("task-0001/workspace"),"requests_remaining":4,"tools_remaining":4,"deadline_ms":100}),
            json!({"ts_ms":3,"kind":"delegation_charge","session_id":"child-session","run_id":"run-0001","resource":"request","ordinal":1}),
        ];
        write(&parent, &records);
        write(
            &child,
            &[
                header("child-task-0001", "child-session"),
                json!({"ts_ms":1,"kind":"child_of","parent_session":"parent-session","parent_attempt":"attempt-0001","task_id":"task-0001"}),
                json!({"ts_ms":2,"kind":"run_admitted","run_id":"run-0001"}),
                json!({"ts_ms":3,"kind":"run_started","run_id":"run-0001","system_sha256":"test"}),
                json!({"ts_ms":4,"kind":"assistant_message","run_id":"run-0001","content":"actual évidence","tool_calls":[],"attempt_ids":[]}),
            ],
        );
        Self {
            dir,
            policy,
            parent,
            child,
            records,
        }
    }
    fn inspect(&self, limit: usize) -> Result<Value, soulsteads_harness::HarnessError> {
        children::inspect(
            &SessionStore::new(&self.dir.path().join("home"), "parent"),
            "parent-session",
            &self.policy,
            None,
            None,
            true,
            limit,
            None,
        )
    }
    fn finish_child(&self) {
        use std::io::Write;
        writeln!(fs::OpenOptions::new().append(true).open(&self.child).unwrap(), "{}", json!({"ts_ms":5,"kind":"run_finished","run_id":"run-0001","status":"completed","reason":null})).unwrap();
    }
}

#[test]
fn orphan_process_loss_stale_pid_active_lock_and_result_bounds_preserve_bytes() {
    let f = Fixture::new();
    let before = fs::read(&f.child).unwrap();
    fs::write(f.child.with_extension("lock"), "1\n").unwrap();
    let view = f.inspect(8).unwrap();
    assert_eq!(view["children"][0]["status"], "unknown");
    assert_eq!(view["children"][0]["effects_unknown"], true);
    assert_eq!(view["children"][0]["result"]["content"], "actual ");
    assert_eq!(view["children"][0]["result"]["truncated"], true);
    assert_eq!(view["charges"]["requests"], 1);
    let lock = fs::File::open(f.child.with_extension("lock")).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(f.inspect(64).unwrap()["children"][0]["status"], "running");
    drop(lock);
    assert_eq!(fs::read(&f.child).unwrap(), before);
    f.finish_child();
    assert_eq!(f.inspect(64).unwrap()["children"][0]["status"], "completed");
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(&f.child)
        .unwrap()
        .write_all(b"{\"kind\":")
        .unwrap();
    let torn = fs::read(&f.child).unwrap();
    let view = f.inspect(64).unwrap();
    assert_eq!(view["children"][0]["status"], "unknown");
    assert_eq!(view["children"][0]["coverage"]["complete"], false);
    assert_eq!(
        view["children"][0]["model_usage_coverage"]["unknown_tail"],
        true
    );
    assert_eq!(fs::read(&f.child).unwrap(), torn);
}

#[test]
fn child_usage_coverage_uses_scoped_response_records_and_dispatch_keys() {
    use std::io::Write;
    let mut f = Fixture::new();
    let usage = |ordinal, prompt: Value, completion: Value| {
        json!({"ts_ms":5,"kind":"model_usage","run_id":"run-0001","ordinal":ordinal,
            "check_id":null,"prompt_tokens":prompt,"completion_tokens":completion,"served_model":null})
    };
    let mut child = fs::OpenOptions::new().append(true).open(&f.child).unwrap();
    for r in [
        usage(1, json!(0), json!(0)),
        usage(2, Value::Null, json!(5)),
        usage(3, Value::Null, Value::Null),
    ] {
        writeln!(child, "{r}").unwrap();
    }
    f.finish_child();
    let dispatch = |session, run, ordinal, status| {
        json!({"ts_ms":4,"kind":"provider_dispatch","session_id":session,
            "run_id":run,"ordinal":ordinal,"status":status})
    };
    let parent_response = |session, prompt: Value, completion: Value| {
        json!({"ts_ms":4,"kind":"child_model_response","session_id":session,
            "response":{"type":"model_response","prompt_tokens":prompt,"completion_tokens":completion}})
    };
    for n in 1..=4 {
        f.records.extend([
            dispatch("child-session", "run-0001", n, "started"),
            dispatch("child-session", "run-0001", n, "returned"),
        ]);
    }
    f.records.extend([
        dispatch("child-session", "run-0001", 5, "started"),
        dispatch("child-session", "other-run", 1, "started"),
        dispatch("foreign-session", "run-0001", 9, "started"),
        parent_response("child-session", json!(0), json!(0)),
        parent_response("child-session", Value::Null, json!(5)),
        parent_response("child-session", Value::Null, Value::Null),
        parent_response("child-session", json!(2), json!(3)),
        parent_response("foreign-session", json!(10), json!(10)),
    ]);
    write(&f.parent, &f.records);
    let covered =
        |f: &Fixture| f.inspect(32).unwrap()["children"][0]["model_usage_coverage"].clone();
    let coverage = covered(&f);
    assert_eq!(
        coverage["child_responses"]["worker"],
        json!({"observed":1,"partial":1,"missing":1})
    );
    assert_eq!(
        coverage["child_responses"]["checker"],
        json!({"observed":0,"partial":0,"missing":0})
    );
    assert_eq!(
        coverage["parent_responses"],
        json!({"observed":2,"partial":1,"missing":1})
    );
    assert_eq!(
        coverage["dispatches_without_child_usage"],
        json!({"without_return":2,"returned":1})
    );
    assert_eq!(coverage["unknown_tail"], true);
    assert_eq!(coverage["total_request_coverage"], "unknown");

    f.records.push(json!({"ts_ms":6,"kind":"child_finished","parent_attempt":"attempt-0001",
        "task_id":"task-0001","result":{"parent_session":"parent-session","parent_attempt":"attempt-0001",
        "task_id":"task-0001","child_agent":"child-task-0001","child_session":"child-session",
        "child_status":"completed","effects_unknown":false,"artifacts":[]}}));
    write(&f.parent, &f.records);
    assert_eq!(covered(&f)["unknown_tail"], true);
    f.records.retain(|r| {
        r["kind"] != "provider_dispatch"
            || r["session_id"] != "child-session"
            || (r["run_id"] == "run-0001" && r["ordinal"].as_u64().unwrap() <= 3)
    });
    write(&f.parent, &f.records);
    assert_eq!(covered(&f)["unknown_tail"], false);
    fs::write(f.child.with_extension("lock"), "1\n").unwrap();
    let lock = fs::File::open(f.child.with_extension("lock")).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(covered(&f)["unknown_tail"], true);
    drop(lock);

    fs::OpenOptions::new()
        .append(true)
        .open(&f.parent)
        .unwrap()
        .write_all(b"{\"kind\":")
        .unwrap();
    assert_eq!(covered(&f)["unknown_tail"], true);
    fs::remove_file(&f.child).unwrap();
    assert_eq!(covered(&f), Value::Null);
}

#[test]
fn parent_scope_and_backlink_are_required_even_with_valid_child_paths() {
    let mut f = Fixture::new();
    let wrong = SessionStore::new(&f.dir.path().join("home"), "other");
    assert!(children::inspect(
        &wrong,
        "parent-session",
        &f.policy,
        None,
        None,
        true,
        64,
        None
    )
    .is_err());
    assert!(children::inspect(
        &SessionStore::new(&f.dir.path().join("home"), "parent"),
        "parent-session",
        &f.policy,
        Some("elsewhere-0001"),
        None,
        true,
        64,
        None
    )
    .is_err());
    f.records[2]["home"] = json!("/outside/home");
    write(&f.parent, &f.records);
    assert!(f
        .inspect(64)
        .unwrap_err()
        .to_string()
        .contains("outside approved scope"));
    f.records[2]["home"] = json!(f.policy.children_root.join("task-0001/home"));
    write(&f.parent, &f.records);
    let bytes = fs::read_to_string(&f.child).unwrap().replace(
        "\"parent_session\":\"parent-session\"",
        "\"parent_session\":\"another-session\"",
    );
    fs::write(&f.child, bytes).unwrap();
    assert!(f
        .inspect(64)
        .unwrap_err()
        .to_string()
        .contains("backlink mismatch"));
}

#[test]
fn child_home_symlink_and_hardlink_denied_missing_child_remains_unknown() {
    let f = Fixture::new();
    let original = f.policy.children_root.join("task-0001/home");
    let moved = f.dir.path().join("moved-home");
    fs::rename(&original, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &original).unwrap();
    assert!(f.inspect(64).is_err());
    fs::remove_file(&original).unwrap();
    fs::rename(&moved, &original).unwrap();
    let link = f.dir.path().join("linked-journal");
    fs::hard_link(&f.child, &link).unwrap();
    assert!(f.inspect(64).is_err());
    fs::remove_file(&link).unwrap();
    fs::remove_file(&f.child).unwrap();
    assert_eq!(f.inspect(64).unwrap()["children"][0]["status"], "unknown");
}

#[test]
fn artifact_hash_must_match_and_summary_cannot_change_child_state() {
    let mut f = Fixture::new();
    let ws = f.policy.children_root.join("task-0001/workspace");
    fs::create_dir(&ws).unwrap();
    fs::write(ws.join("result.txt"), "retained").unwrap();
    let hash = soulsteads_harness::instructions::sha256_hex(b"retained");
    f.records.push(json!({"ts_ms":6,"kind":"child_finished","parent_attempt":"attempt-0001","task_id":"task-0001","result":{"parent_session":"parent-session","parent_attempt":"attempt-0001","task_id":"task-0001","child_session":"child-session","child_agent":"child-task-0001","child_status":"completed","effects_unknown":false,"summary":"Everything passed!","artifacts":[{"path":"result.txt","bytes":8,"sha256":hash}]}}));
    write(&f.parent, &f.records);
    let v = f.inspect(64).unwrap();
    assert_eq!(v["children"][0]["status"], "unknown");
    assert_eq!(v["children"][0]["artifacts"][0]["content"], "retained");
    fs::write(ws.join("result.txt"), "changed!").unwrap();
    let v = f.inspect(64).unwrap();
    assert!(v["children"][0]["artifacts"][0]["content"].is_null());
    assert_eq!(
        v["children"][0]["artifacts"][0]["status"],
        "hash_size_mismatch_or_read_bound"
    );
    f.records.last_mut().unwrap()["result"]["artifacts"][0]["path"] = json!("../outside");
    write(&f.parent, &f.records);
    assert!(f.inspect(64).is_err());
}
