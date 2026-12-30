//! Local control plane for detached ordinary runs. The launcher passes the
//! prompt and exact in-memory profile pin over a private pipe, never via a
//! generated command line, configuration copy, or reusable queue.
use super::{apply_selection, cli_cancel_token, prepare, Selection};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use soulsteads_harness::{
    background::{validate_question_workspace, OperatorQuestion, Store, Worker, QUESTION_TOOL},
    config::Loaded,
    journal::SessionStore,
    policy::ApprovalMode,
    tools::Effect,
    HarnessError, RunRequest,
};
use std::{
    io::{self, Read, Write},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command as Process},
    time::{timeout_at, Instant},
};
use uuid::Uuid;

const MAX_TASK: usize = 64 * 1024;
const MAX_LAUNCH: u64 = 512 * 1024;
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Subcommand)]
pub(super) enum Command {
    /// Detach one ordinary run. Returns an ID and the launch status.
    Start {
        /// A fresh instruction, or - for private input from stdin.
        task: String,
        /// Continue this session under its original grants and profile.
        #[arg(long)]
        session: Option<String>,
        /// A short operator label shown by list and status. Avoid secrets.
        #[arg(long)]
        label: Option<String>,
    },
    /// List recent receipts. No prompts, replies or approval details.
    List {
        #[arg(long,default_value_t=20,value_parser=clap::value_parser!(u16).range(1..=200))]
        limit: u16,
    },
    /// Show progress and exact session and run IDs, without making model calls.
    Status {
        id: Uuid,
        /// Show a pending tool request in full, including its decision ID.
        #[arg(long)]
        review: bool,
        /// Include up to 32 KiB of the final reply.
        #[arg(long)]
        result: bool,
    },
    /// Wait for completion, operator input, or a viewer timeout. Never cancels the worker.
    Wait {
        id: Uuid,
        #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..=86400))]
        seconds: u64,
        /// Stream changed progress snapshots as JSON lines while waiting.
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        result: bool,
    },
    /// Allow only the pending request shown by status --review.
    Approve { id: Uuid, request: Uuid },
    /// Deny only the pending request shown by status --review.
    Deny { id: Uuid, request: Uuid },
    /// Read the current operator question and numbered choices in a private terminal.
    Question { id: Uuid },
    /// Submit one numbered answer to the exact live question.
    Answer { id: Uuid, request: Uuid, choice: u8 },
    /// Ask this worker to stop cooperatively. Check status for the outcome.
    Cancel { id: Uuid },
    /// Queue a correction only for this exact live run. Text or - for stdin.
    Steer { id: Uuid, text: String },
    /// See whether a correction reached the run, without printing its content.
    SteerStatus { id: Uuid, followup_id: Uuid },
    /// Private pipe handoff used by start. A task ID cannot be reopened.
    #[command(hide = true)]
    Worker { id: Uuid },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    id: Uuid,
    agent: String,
    source_sha256: String,
    session: Option<String>,
    label: Option<String>,
    task: String,
}

fn invalid(reason: &str) -> HarnessError {
    HarnessError::Config(format!("background task: {reason}"))
}

fn validate(
    loaded: &mut Loaded,
    home: &Path,
    session: Option<&str>,
    task: &str,
) -> Result<(), HarnessError> {
    if task.trim().is_empty() || task.len() > MAX_TASK {
        return Err(invalid("provide a nonempty instruction up to 64 KiB"));
    }
    if loaded.config.goal.is_some() {
        return Err(invalid(
            "use the dedicated goal workflow for a configured goal",
        ));
    }
    // Fail before detaching for locally detectable configuration errors.
    // Read-only commands remain usable without provider credentials.
    let provider = &loaded.config.provider;
    provider.resolve_model()?;
    provider.resolve_base_url()?;
    provider.resolve_api_key()?;
    let seconds = loaded.config.limits.deadline_secs;
    if seconds == 0
        || std::time::Instant::now()
            .checked_add(Duration::from_secs(seconds))
            .is_none()
    {
        return Err(invalid("a positive run deadline is required"));
    }
    apply_selection(loaded, home, &Selection::default())?;
    validate_question_workspace(loaded, home, None)?;
    if let Some(session) = session {
        let store = SessionStore::new(home, &loaded.config.agent.id);
        let state = store.inspect(session)?;
        if state.effects_unknown()
            || state.torn_tail.is_some()
            || state.unterminated_tail
            || state.open_run.is_some()
            || state.pending_check.is_some()
            || !state.unattempted.is_empty()
        {
            return Err(invalid(
                "inspect and reconcile the interrupted session in the foreground first",
            ));
        }
    }
    Ok(())
}

async fn start(
    loaded: &mut Loaded,
    home: &Path,
    session: Option<String>,
    label: Option<String>,
    mut task: String,
) -> Result<Value, HarnessError> {
    soulsteads_harness::background::validate_label(label.as_deref())?;
    if task == "-" {
        task.clear();
        std::io::stdin()
            .lock()
            .take(MAX_TASK as u64 + 1)
            .read_to_string(&mut task)?;
    }
    validate(loaded, home, session.as_deref(), &task)?;
    let launch = Launch {
        id: Uuid::new_v4(),
        agent: loaded.config.agent.id.clone(),
        source_sha256: loaded.source_sha256.clone(),
        session,
        label,
        task,
    };
    let data = serde_json::to_vec(&launch).map_err(|_| invalid("could not prepare worker"))?;
    if data.len() as u64 > MAX_LAUNCH {
        return Err(invalid("oversized launch record"));
    }
    let mut cmd = Process::new(std::env::current_exe()?);
    cmd.arg("--config")
        .arg(&loaded.config_file)
        .arg("--home")
        .arg(home)
        .args(["background", "worker", &launch.id.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    // SAFETY: only the async-signal-safe setsid system call runs between
    // fork and exec. The worker has no controlling terminal or inherited TTY.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd.spawn()?;
    if handoff(&mut child, &data, launch.id, HANDOFF_TIMEOUT).await {
        Ok(json!({"version":1,"id":launch.id,"status":"accepted"}))
    } else {
        Ok(
            json!({"version":1,"id":launch.id,"status":"unconfirmed","message":format!(
                "Check background status {} before starting another task. The worker may still start.",
                launch.id
            )}),
        )
    }
}

async fn handoff(child: &mut Child, data: &[u8], id: Uuid, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut stdin = child.stdin.take().unwrap();
    let sent = timeout_at(deadline, async {
        stdin.write_all(data).await?;
        // A delimiter can only be sent after the complete JSON body. The
        // worker requires both the delimiter and EOF before claiming a lease.
        stdin.write_all(b"\n").await
    })
    .await;
    drop(stdin);
    if !matches!(sent, Ok(Ok(()))) {
        // write_all returns ready in the poll that writes the last byte, so
        // a cancelled send cannot have sent the delimiter. No task can start.
        let _ = child.start_kill();
        return false;
    }

    // Once the complete frame was sent, the worker can start even if its
    // acknowledgement is late or lost. Leave the exact child alone.
    let mut stdout = child.stdout.take().unwrap();
    let mut ready = [0; 37];
    matches!(
        timeout_at(deadline, stdout.read_exact(&mut ready)).await,
        Ok(Ok(_))
    ) && ready == format!("{id}\n").as_bytes()
}

async fn run(
    loaded: &mut Loaded,
    home: &Path,
    store: &Store,
    id: Uuid,
) -> Result<(), HarnessError> {
    let mut data = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_LAUNCH + 2)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_LAUNCH + 1 {
        return Err(invalid("oversized worker input"));
    }
    if data.pop() != Some(b'\n') {
        return Err(invalid("incomplete worker input"));
    }
    let input: Launch =
        serde_json::from_slice(&data).map_err(|_| invalid("invalid worker input"))?;
    if id != input.id
        || input.agent != loaded.config.agent.id
        || input.source_sha256 != loaded.source_sha256
    {
        return Err(invalid("worker configuration changed"));
    }
    validate(loaded, home, input.session.as_deref(), &input.task)?;
    let cancel = cli_cancel_token("background")?;
    let task = store.task(id);
    let worker = Arc::new(Worker::begin(task.clone(), cancel.clone(), input.label)?);
    let acknowledgement = (|| {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{id}")?;
        stdout.flush()
    })();
    if let Err(error) = acknowledgement {
        // The launcher can give up waiting before this lease is published.
        // Losing its pipe cannot discard the exact task it already sent.
        if error.kind() != io::ErrorKind::BrokenPipe {
            return worker.finish(Err(error.into()));
        }
    }
    let watcher = worker.clone();
    let controls = tokio::spawn(async move { watcher.observe_cancel().await });
    let outcome = async {
        let (mut engine, host) = prepare(
            loaded,
            home,
            &Selection::default(),
            worker.clone(),
            Some(worker.clone()),
            &cancel,
            input.session.as_deref(),
        )
        .await?;
        let result = async {
            if engine.policy.granted_tools.contains(QUESTION_TOOL)
                && engine
                    .policy
                    .effective_approval(QUESTION_TOOL, Effect::ReadOnly)
                    != ApprovalMode::Deny
            {
                validate_question_workspace(
                    loaded,
                    home,
                    engine.grants.workspace.as_deref().map(Path::new),
                )?;
                engine
                    .registry
                    .register(Arc::new(OperatorQuestion::new(task)));
            }
            let request = RunRequest {
                task: input.task,
                session_id: input.session,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            };
            engine.run(request, cancel).await
        }
        .await;
        if let Some(host) = host {
            host.shutdown().await;
        }
        result
    }
    .await;
    controls.abort();
    worker.finish(outcome)
}

pub(super) async fn exec(
    loaded: &mut Loaded,
    home: &Path,
    cmd: Command,
) -> Result<(), HarnessError> {
    let store = Store::new(home, loaded)?;
    let response = match cmd {
        Command::Start {
            task,
            session,
            label,
        } => start(loaded, home, session, label, task).await?,
        Command::Worker { id } => return run(loaded, home, &store, id).await,
        Command::List { limit } => json!({"version":1,"tasks":store.list(limit.into())?}),
        Command::Status { id, review, result } => json!(store.task(id).status(review, result)?),
        Command::Wait {
            id,
            seconds,
            result,
            follow,
        } => {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
            let task = store.task(id);
            let mut previous = Value::Null;
            loop {
                let row = task.status(false, result)?;
                if row.terminal || matches!(row.status.as_str(), "needs_approval" | "needs_input") {
                    break json!(row);
                }
                if tokio::time::Instant::now() >= deadline {
                    let mut response = json!(row);
                    response["wait_expired"] = true.into();
                    break response;
                }
                if follow {
                    let snapshot = json!(row);
                    if previous != snapshot {
                        writeln!(std::io::stdout().lock(), "{snapshot}")?;
                        previous = snapshot;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        Command::Approve { id, request } | Command::Deny { id, request } => {
            let allow = matches!(cmd, Command::Approve { .. });
            store.task(id).decide(request, allow)?;
            json!({"version":1,"id":id,"status":"decision_submitted","request":request,"allow":allow})
        }
        Command::Question { id } => store.task(id).question()?,
        Command::Answer {
            id,
            request,
            choice,
        } => {
            store.task(id).answer(request, choice)?;
            json!({"version":1,"id":id,"status":"answer_submitted","request":request,"choice":choice})
        }
        Command::Cancel { id } => {
            store.task(id).cancel()?;
            json!({"version":1,"id":id,"status":"cancel_requested"})
        }
        Command::Steer { id, mut text } => {
            if text == "-" {
                text.clear();
                std::io::stdin()
                    .lock()
                    .take(soulsteads_harness::followup::MAX_FOLLOWUP_BYTES as u64 + 1)
                    .read_to_string(&mut text)?;
            }
            let queued = store.task(id).steer(&text)?;
            json!({"version":1,"id":id,"status":queued.state,"followup_id":queued.followup_id,"seq":queued.seq})
        }
        Command::SteerStatus { id, followup_id } => {
            let observation = store.task(id).steer_status(followup_id)?;
            json!({"version":1,"id":id,"status":observation["state"],"followup_id":followup_id,"source":observation["source"]})
        }
    };
    println!("{response}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held_child(script: &str) -> Child {
        Process::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn incomplete_send_kills_a_child_that_holds_its_input_pipe() {
        let mut child = held_child("exec sleep 30");
        let data = vec![b'x'; 2 * 1024 * 1024];
        assert!(
            !handoff(
                &mut child,
                &data,
                Uuid::new_v4(),
                Duration::from_millis(150)
            )
            .await
        );
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .expect("incomplete handoff must stop the child")
            .unwrap();
        assert!(!status.success());
    }

    #[tokio::test]
    async fn missing_acknowledgement_leaves_the_child_running_after_complete_send() {
        let mut child = held_child("cat >/dev/null; exec sleep 30");
        assert!(
            !handoff(
                &mut child,
                b"fixture",
                Uuid::new_v4(),
                Duration::from_millis(150)
            )
            .await
        );
        assert!(child.try_wait().unwrap().is_none());
        child.kill().await.unwrap();
    }
}
