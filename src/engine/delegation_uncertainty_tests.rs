//! NH2-D04-R1: controlled tool outcome and retained journals, no model requests.
//! Final text/terminal records are diagnostic inputs, not model reasoning or a
//! historical incident. Exercise the shared role reduction and real handle/fence.
use super::*;
use crate::config::Limits;
use crate::events::VecSink;
use crate::provider::{Capabilities, ModelResponse};

struct NoRequests;
#[async_trait]
impl Provider for NoRequests {
    fn capabilities(&self) -> Capabilities {
        panic!("this diagnostic must not enter provider dispatch")
    }
    fn model(&self) -> &str {
        "none"
    }
    fn endpoint_id(&self) -> String {
        "no-network".into()
    }
    async fn complete(&self, _: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        panic!("zero provider requests permitted")
    }
}
struct DiagnosticUncertain;
#[async_trait]
impl Tool for DiagnosticUncertain {
    fn name(&self) -> &str {
        "diagnostic_uncertain"
    }
    fn description(&self) -> &str {
        "Controlled unknown outcome; performs no external effect"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    async fn call(&self, _: &Value, _: &CancellationToken) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Uncertain(
            "derived diagnostic outcome; no external side effect".into(),
        ))
    }
}
fn engine(home: &Path, agent: &str) -> Engine {
    let grants = Grants {
        workspace: None,
        tools: vec!["diagnostic_uncertain".into()],
        approval: Default::default(),
    };
    let mut registry = ToolRegistry::empty();
    registry.register(Arc::new(DiagnosticUncertain));
    Engine {
        session_identity_model: None,
        jobs: None,
        delegation: None,
        provider: Arc::new(NoRequests),
        registry,
        policy: Policy::new(&grants, &Limits::default()),
        store: SessionStore::new(home, agent),
        system_prompt: String::new(),
        system_pin_text: String::new(),
        instruction_provenance: vec![],
        sink: Arc::new(VecSink::default()),
        approver: Arc::new(crate::policy::DenyAsk),
        record_approval_waits: false,
        grants: GrantsIdentity {
            workspace: None,
            tools: grants.tools,
        },
        mcp: None,
        mcp_expected: false,
        skills: None,
        before_stop: None,
        goal: None,
        goal_reviewer: None,
        workboard: None,
    }
}
fn context<'a>(e: &'a Engine, session: &str) -> Ctx<'a> {
    let journal = e
        .store
        .create(
            session,
            &SessionIdentity {
                provider: "diagnostic".into(),
                endpoint_sha256: "no-network".into(),
                model: "none".into(),
                system_sha256: "derived".into(),
                instructions: vec![],
                workspace: None,
                tools: e.grants.tools.clone(),
            },
        )
        .unwrap();
    Ctx {
        goal_team: None,
        goal_progress: None,
        acp_cancellation: None,
        goal_view: None,
        child: None,
        jobs: None,
        budget: None,
        sink: e.sink.as_ref(),
        journal,
        registry: e.registry.clone(),
        session_id: session.into(),
        run_id: Some("run-0001".into()),
        seq: Arc::new(AtomicU64::new(0)),
        keep: false,
        transcript: vec![],
        uncertain: vec![],
        goal_permission_denied: false,
        check_id: None,
        check_transcript: vec![],
        check_attempts: vec![],
        provider_requests: 0,
        provider_failure: None,
        context_limit: None,
        workboard_budget: None,
        usage: Default::default(),
    }
}
fn admit(ctx: &mut Ctx<'_>) {
    ctx.journal
        .append(&Record::RunAdmitted {
            run_id: "run-0001".into(),
        })
        .unwrap();
}
fn assistant(
    ctx: &mut Ctx<'_>,
    content: Option<String>,
    calls: Vec<ToolCall>,
    attempts: Vec<String>,
) {
    ctx.journal
        .append(&Record::AssistantMessage {
            run_id: "run-0001".into(),
            content,
            tool_calls: calls,
            attempt_ids: attempts,
            check_id: None,
        })
        .unwrap();
}

async fn retained_uncertainty(
    child_status: RunStatus,
    parent_status: RunStatus,
    explicit_join: bool,
) {
    let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let label = format!(
        "{}-{}-{}",
        child_status.as_str(),
        parent_status.as_str(),
        explicit_join
    );
    // Optional retained diagnostic evidence for the installed read-only CLI.
    let root = std::env::var_os("NH2_R1_FIXTURE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| temp.path().to_owned())
        .join(label);
    std::fs::create_dir_all(root.join("children/task-0001/workspace")).unwrap();
    let child_home = root.join("children/task-0001/home");
    let child = engine(&child_home, "child-task-0001");
    let mut child_ctx = context(&child, "child-session");
    child_ctx
        .journal
        .append(&Record::ChildOf {
            parent_session: "parent-session".into(),
            parent_attempt: "start-0001".into(),
            task_id: "task-0001".into(),
        })
        .unwrap();
    admit(&mut child_ctx);
    let call = ToolCall {
        id: "tool-0001".into(),
        name: "diagnostic_uncertain".into(),
        arguments: "{}".into(),
    };
    assistant(
        &mut child_ctx,
        None,
        vec![call.clone()],
        vec!["attempt-0001".into()],
    );
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut used = 1; // The caller has already charged this ordinary tool proposal.
    assert!(child
        .execute_one(
            &mut child_ctx,
            &mut vec![],
            "run-0001",
            "attempt-0001",
            &call,
            &mut used,
            &cancel,
            deadline,
            None
        )
        .await
        .unwrap()
        .is_none());
    let state = child.store.inspect("child-session").unwrap();
    assert!(state.dangling.is_empty());
    assert!(state.unattempted.is_empty());
    assert!(state.recorded_uncertainty && state.effects_unknown());
    assert!(child
        .store
        .records("child-session")
        .unwrap()
        .iter()
        .any(|r| matches!(r, Record::ToolResult { status, .. } if status == "uncertain")));
    assistant(
        &mut child_ctx,
        Some("Derived later final text does not reconcile effects".into()),
        vec![],
        vec![],
    );
    let run = child
        .finish(
            &mut child_ctx,
            "run-0001",
            child_status,
            None,
            Some("Derived later final text does not reconcile effects".into()),
            0,
            1,
            None,
        )
        .await;
    let state = child.store.inspect("child-session");
    let (status, summary, reason, effects_unknown) = role_outcome(&run, &state, false);
    assert_eq!(status, child_status.as_str());
    assert!(effects_unknown);
    assert!(state.as_ref().unwrap().dangling.is_empty());
    let result = json!({"child_status":status,"effects_unknown":effects_unknown,"summary":summary,"reason":reason,
        "parent_session":"parent-session","parent_attempt":"start-0001","task_id":"task-0001",
        "child_session":"child-session","child_agent":"child-task-0001","artifacts":[],"parent_completion_proven":false});
    // Legacy delegate/group use the same reduction and error decoder. They
    // must not gain false certainty from completed/cancelled terminal status.
    for role in ["child", "worker_a", "worker_b", "reviewer"] {
        let decoded = role_result(Err(ToolError::Uncertain(result.to_string())), role);
        assert_eq!(decoded["effects_unknown"], true);
        assert_eq!(decoded["child_status"], status);
    }
    let child_bytes = std::fs::read(child_ctx.journal.path()).unwrap();
    drop(child_ctx);
    let parent = engine(&root.join("home"), "parent");
    let mut ctx = context(&parent, "parent-session");
    let policy: DelegationConfig = serde_json::from_value(json!({"enabled":true,"children_root":root.join("children"),
        "instructions":"derived diagnostic only","tools":[],"max_requests":1,"max_tool_calls":12,"deadline_secs":30,"max_output_tokens":128})).unwrap();
    ctx.budget = Budget::open(Some(&policy), &[], &ctx.journal, false, None).unwrap();
    admit(&mut ctx);
    ctx.journal
        .append(&Record::ChildStarted {
            group_id: None,
            role: None,
            parent_session: "parent-session".into(),
            parent_attempt: "start-0001".into(),
            task_id: "task-0001".into(),
            child_session: "child-session".into(),
            child_agent: "child-task-0001".into(),
            home: child_home.display().to_string(),
            workspace: root
                .join("children/task-0001/workspace")
                .display()
                .to_string(),
            requests_remaining: 1,
            tools_remaining: 12,
            deadline_ms: ctx.budget.as_ref().unwrap().deadline_ms,
        })
        .unwrap();
    let token = CancellationToken::new();
    let child_token = token.clone();
    let budget = ctx.budget.as_ref().unwrap().clone();
    let task = tokio::spawn(async move {
        // For cancelled/owner-closed cases, require an actual local cancellation
        // request before collecting the retained diagnostic role outcome.
        if child_status == RunStatus::Cancelled || !explicit_join {
            child_token.cancelled().await;
        }
        budget
            .append(&Record::ChildFinished {
                parent_attempt: "start-0001".into(),
                task_id: "task-0001".into(),
                result: result.clone(),
            })
            .unwrap();
        Err(ToolError::Uncertain(result.to_string()))
    });
    ctx.child = Some(ChildHandle {
        id: "task-0001".into(),
        start_attempt: "start-0001".into(),
        cancel: token,
        parent_store: parent.store.clone(),
        parent_session: ctx.session_id.clone(),
        role: None,
        activity: Arc::new(ChildActivity::default()),
        task: Some(task),
        result: None,
        cancel_requested: false,
        joined: false,
        closed: false,
    });
    if explicit_join {
        if child_status == RunStatus::Cancelled {
            let pending = parent
                .execute_lifecycle(
                    &mut ctx,
                    "cancel-inflight",
                    "child_cancel",
                    &json!({"handle":"task-0001"}),
                    &cancel,
                    deadline,
                )
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&pending.text).unwrap()["cancel_requested"],
                true
            );
        }
        for name in [
            "child_wait",
            "child_status",
            "child_cancel",
            "child_wait",
            "child_status",
        ] {
            let output = parent
                .execute_lifecycle(
                    &mut ctx,
                    name,
                    name,
                    &json!({"handle":"task-0001"}),
                    &cancel,
                    deadline,
                )
                .await;
            let Err(ToolError::Uncertain(text)) = output else {
                panic!("{name} lost uncertainty")
            };
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["result"]["effects_unknown"], true);
            assert_eq!(value["result"]["child_status"], status);
            assert_eq!(value["terminal"], true);
            assert_eq!(value["joined"], true);
            assert_eq!(value["remote_cancellation_confirmed"], false);
        }
    }
    let out = parent
        .finish(
            &mut ctx,
            "run-0001",
            parent_status,
            None,
            Some("Derived parent final text".into()),
            0,
            0,
            None,
        )
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Uncertain);
    assert!(out
        .reason
        .unwrap()
        .contains("owned child has unknown effects"));
    assert!(close_child(&mut ctx).await.unwrap()); // cached/repeated closure retains it
    let records = parent.store.records("parent-session").unwrap();
    assert!(records
        .iter()
        .any(|r| matches!(r, Record::RunFinished { status, .. } if status == "uncertain")));
    assert!(!records
        .iter()
        .any(|r| matches!(r, Record::RunFinished { status, .. } if status == "completed")));
    assert_eq!(
        records
            .iter()
            .filter(
                |r| matches!(r, Record::ChildLifecycle { state, .. } if state == "owner_closed")
            )
            .count(),
        1
    );
    assert_eq!(
        ctx.budget.as_ref().unwrap().counts.lock().unwrap().requests,
        0
    );
    assert_eq!(ctx.provider_requests, 0);
    let inspection = crate::journal::children::inspect(
        &parent.store,
        "parent-session",
        &policy,
        None,
        None,
        true,
        4096,
        None,
    )
    .unwrap();
    assert_eq!(inspection["children"][0]["status"], "unknown");
    assert_eq!(inspection["children"][0]["effects_unknown"], true);
    assert_eq!(inspection["children"][0]["joined"], true);
    assert_eq!(
        std::fs::read(child.store.path("child-session").unwrap()).unwrap(),
        child_bytes
    );
    std::fs::write(
        root.join("fixture.json"),
        serde_json::to_vec_pretty(&json!({
            "evidence_class":"derived supporting diagnostic; not historical real incident",
            "provider_requests":0,"external_effects":0,"child_terminal":status,
            "parent_requested_terminal":parent_status.as_str(),"explicit_join":explicit_join,
            "delegation":policy,"home":root.join("home"),"inspection":inspection,
        }))
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn recorded_uncertainty_survives_final_text_cached_controls_and_parent_completion() {
    retained_uncertainty(RunStatus::Completed, RunStatus::Completed, true).await;
}
#[tokio::test]
async fn recorded_uncertainty_survives_cancel_join_and_parent_cancellation() {
    retained_uncertainty(RunStatus::Cancelled, RunStatus::Cancelled, true).await;
}
#[tokio::test]
async fn recorded_uncertainty_fences_owner_completion_without_explicit_join() {
    retained_uncertainty(RunStatus::Completed, RunStatus::Completed, false).await;
    retained_uncertainty(RunStatus::Cancelled, RunStatus::Completed, false).await;
}
