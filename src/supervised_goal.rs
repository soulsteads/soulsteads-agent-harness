//! The opt-in CLI owns one native Workboard run and at most one replacement.
//! The durable goal, its review policy and the session writer stay in Engine.

use crate::{apply_selection, Format, Selection};
use serde::{Deserialize, Serialize};
use soulsteads_harness::config::{Loaded, McpTransport};
use soulsteads_harness::engine::GoalRecoveryPoint;
use soulsteads_harness::events::{now_ms, EventSink, JsonlSink};
use soulsteads_harness::interactive::TextSink;
use soulsteads_harness::policy::ApprovalMode;
use soulsteads_harness::{
    build_engine_with, build_offline_engine, connect_supervised_workboard, EngineOptions,
    HarnessError, RunOutcome, RunRequest,
};
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, Read};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const CONTROL_LIMIT: usize = 16 * 1024 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(12);
const REAP_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct FileIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl FileIdentity {
    fn new(path: PathBuf, metadata: &Metadata) -> Self {
        Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    fn at(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let metadata = fs::metadata(&path)?;
        Ok(Self::new(path, &metadata))
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct Scope {
    config: FileIdentity,
    config_sha256: String,
    home: FileIdentity,
    workspace: Option<FileIdentity>,
    board: FileIdentity,
    board_mtime: (i64, i64),
    board_ctime: (i64, i64),
    database: FileIdentity,
}

#[derive(Deserialize, Serialize)]
enum Action {
    Start(String),
    Recover(GoalRecoveryPoint),
}

#[derive(Deserialize, Serialize)]
struct Launch {
    scope: Scope,
    action: Action,
}

fn refusal(reason: impl Into<String>) -> HarnessError {
    HarnessError::Config(reason.into())
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn scope(loaded: &mut Loaded, home: &Path, sel: &Selection) -> Result<(Scope, File), HarnessError> {
    let workspace = apply_selection(loaded, home, sel)?
        .or_else(|| loaded.config.grants.workspace.clone())
        .map(|path| FileIdentity::at(&path))
        .transpose()?;
    let cfg = &loaded.config;
    let Some(goal) = cfg
        .goal
        .as_ref()
        .and_then(soulsteads_harness::goal::GoalConfig::workboard)
        .filter(|goal| goal.wait_for_review)
    else {
        return Err(refusal(
            "--recover-once requires [goal] wait_for_review = true",
        ));
    };
    let permitted_file_tools = [
        "read_file",
        "write_file",
        "list_dir",
        "edit_file",
        "search_files",
        "read_batch",
    ];
    if cfg.trusted_launch.is_some()
        || cfg
            .delegation
            .as_ref()
            .is_some_and(|delegation| delegation.enabled)
        || cfg.memory.is_some()
        || !cfg.skills.roots.is_empty()
        || goal.independent_reviewer.is_some()
        || cfg
            .grants
            .tools
            .iter()
            .any(|name| !permitted_file_tools.contains(&name.as_str()))
    {
        return Err(refusal(
            "--recover-once accepts scoped file grants and the bound Workboard writer",
        ));
    }
    let [writer] = cfg.mcp_servers.as_slice() else {
        return Err(refusal(
            "--recover-once requires one native Workboard MCP server",
        ));
    };
    if goal.writer_mcp_server.as_deref() != Some(writer.name.as_str())
        || goal.writer_origin.is_none()
        || writer.transport != McpTransport::Stdio
        || writer.env_pass.as_slice() != ["WORKBOARD_API_KEY"]
        || !writer.env.is_empty()
        || writer.skills
        || writer.default_approval != ApprovalMode::Deny
        || writer.tools.len() != 1
        || writer.tools.get("workboard_execute") != Some(&ApprovalMode::Allow)
    {
        return Err(refusal(
            "--recover-once requires the bound stdio Workboard writer with only workboard_execute allowed",
        ));
    }
    let board = writer
        .command
        .as_deref()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| refusal("--recover-once needs an absolute soulsteads-workboard executable"))?
        .canonicalize()?;
    let mut executable = File::open(&board)?;
    let board_metadata = executable.metadata()?;
    let mut magic = [0; 4];
    if board.file_name().and_then(|name| name.to_str()) != Some("soulsteads-workboard")
        || !board_metadata.is_file()
        || board_metadata.mode() & 0o6000 != 0
        || executable.read_exact(&mut magic).is_err()
        || &magic != b"\x7fELF"
    {
        return Err(refusal(
            "--recover-once needs the native soulsteads-workboard executable",
        ));
    }
    let db = match writer.args.as_slice() {
        [flag, db, mcp] | [mcp, flag, db] if flag == "--db" && mcp == "mcp" => Path::new(db),
        _ => {
            return Err(refusal(
                "--recover-once needs Workboard arguments --db PATH mcp",
            ))
        }
    };
    if !db.is_absolute() || !db.is_file() {
        return Err(refusal(
            "--recover-once needs an absolute existing Workboard database",
        ));
    }
    let database = FileIdentity::at(db)?;
    let config = FileIdentity::at(&loaded.config_file)?;
    let home = FileIdentity::at(home)?;
    if workspace.as_ref().is_some_and(|workspace| {
        [&home.path, &config.path, &board, &database.path]
            .iter()
            .any(|control| overlaps(&workspace.path, control))
    }) {
        return Err(refusal(
            "--recover-once needs control files outside the granted workspace",
        ));
    }
    Ok((
        Scope {
            config,
            config_sha256: loaded.config_sha256.clone(),
            home,
            workspace,
            board: FileIdentity::new(board, &board_metadata),
            board_mtime: (board_metadata.mtime(), board_metadata.mtime_nsec()),
            board_ctime: (board_metadata.ctime(), board_metadata.ctime_nsec()),
            database,
        },
        executable,
    ))
}

pub(super) async fn supervise(
    loaded: &mut Loaded,
    home: &Path,
    sel: Selection,
    format: Format,
    task: String,
) -> Result<ExitCode, HarnessError> {
    if task.trim().is_empty() {
        return Err(refusal("--recover-once requires one original task"));
    }
    // The supervisor has no other child-producing work. Reparented children
    // belong to this one invocation, never to another session or the caller.
    // SAFETY: set this process's subreaper state before spawning any child.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    let children = "/proc/thread-self/children";
    if !fs::read_to_string(children)?.trim().is_empty() {
        return Err(refusal(
            "cannot establish an empty foreground process scope",
        ));
    }
    let mut signals = Signals::new()?;
    let home = std::path::absolute(home)?;
    if !home.exists() {
        // Use the same private directory creation as the normal session store.
        soulsteads_harness::private::ensure_dirs(&home, &home)?;
    }
    let (pinned, _) = scope(loaded, &home, &sel)?;
    let config_path = std::path::absolute(&loaded.config_file)?;
    let session = uuid::Uuid::new_v4().to_string();
    let mut command = Command::new("/proc/self/exe");
    command
        .arg("--config")
        .arg(&config_path)
        .arg("--home")
        .arg(&pinned.home.path)
        .args(["__goal-owner", &session])
        .args([
            "--format",
            match format {
                Format::Jsonl => "jsonl",
                Format::Text => "text",
            },
        ])
        .stdin(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(model) = &sel.model {
        command.arg("--model").arg(model);
    }
    if let Some(workspace) = &sel.workspace {
        command.arg("--workspace").arg(workspace);
    }
    soulsteads_harness::process_lifetime::kill_with_parent(&mut command);
    eprintln!(
        "[recover-once] supervising session {session}. Ctrl-C, SIGTERM or SIGHUP to this supervisor stops the job. A hard kill of the owner can trigger recovery."
    );
    let initial = run_child(
        &mut command,
        &Launch {
            scope: pinned.clone(),
            action: Action::Start(task),
        },
        &mut signals,
    )
    .await?;
    if !initial.unexpected_loss() {
        return Ok(initial.code());
    }

    // Reload fresh local inputs after confirmed process and descendant loss.
    // Claiming is offline and refuses unknown effects before starting the replacement.
    let mut current = soulsteads_harness::config::Config::load_for_home(&config_path, &home)?;
    let (present, _) = scope(&mut current, &home, &sel)?;
    if present != pinned {
        return Err(refusal(
            "the supervised goal scope changed after the original launch",
        ));
    }
    let offline = build_offline_engine(
        &current,
        &present.home.path,
        present.workspace.as_ref().map(|p| p.path.clone()),
    )?;
    let admission = offline.claim_goal_recovery(&session, None)?;
    let point = admission.point.clone();
    drop(admission);
    eprintln!(
        "[recover-once] eligible goal {} after owner loss",
        point.goal_id
    );
    let replacement = run_child(
        &mut command,
        &Launch {
            scope: present,
            action: Action::Recover(point),
        },
        &mut signals,
    )
    .await?;
    if replacement.unexpected_loss() {
        eprintln!(
            "[recover-once] replacement owner lost. Inspect the original session before retrying."
        );
    }
    Ok(replacement.code())
}

pub(super) async fn owner(
    loaded: &mut Loaded,
    home: &Path,
    session: String,
    sel: Selection,
    format: Format,
) -> Result<RunOutcome, HarnessError> {
    // SAFETY: getppid only reads the kernel's current parent identity.
    let parent = unsafe { libc::getppid() };
    let native = fs::metadata("/proc/self/exe")?;
    let supervisor = fs::metadata(format!("/proc/{parent}/exe"))?;
    if (native.dev(), native.ino()) != (supervisor.dev(), supervisor.ino()) {
        return Err(refusal(
            "the foreground owner must be started by its Harness supervisor",
        ));
    }
    let cancel = CancellationToken::new();
    let mut signals = Signals::new()?;
    let signal_cancel = cancel.clone();
    let _signal_task = tokio::spawn(async move {
        signals.recv().await;
        signal_cancel.cancel();
    });
    let launch = read_launch(cancel.clone()).await?;
    let (present, executable) = scope(loaded, home, &sel)?;
    if present != launch.scope || cancel.is_cancelled() {
        return Err(refusal("the supervised goal scope changed or was stopped"));
    }
    let workspace = present.workspace.as_ref().map(|p| p.path.clone());
    let recovery = if let Action::Recover(point) = &launch.action {
        let offline = build_offline_engine(loaded, home, workspace.clone())?;
        Some(Arc::new(
            offline.claim_goal_recovery(&session, Some(point))?,
        ))
    } else {
        None
    };
    let connect = connect_supervised_workboard(
        loaded,
        workspace.as_deref(),
        &executable,
        (present.database.device, present.database.inode),
        &cancel,
    );
    let result = if let Some(recovery) = &recovery {
        let remaining = Duration::from_millis(recovery.deadline_ms.saturating_sub(now_ms() as u64));
        tokio::time::timeout(remaining, connect)
            .await
            .map_err(|_| refusal("the original goal deadline expired before Workboard connected"))?
    } else {
        connect.await
    };
    let host = Arc::new(result?);
    let sink: Arc<dyn EventSink> = match format {
        Format::Jsonl => Arc::new(JsonlSink),
        Format::Text => Arc::new(TextSink::default()),
    };
    let result = async {
        let engine = build_engine_with(
            loaded,
            home,
            sink,
            EngineOptions {
                workspace,
                mcp: Some(host.clone()),
                ..EngineOptions::default()
            },
        )?;
        match (recovery.as_ref(), launch.action) {
            (Some(recovery), Action::Recover(_)) => {
                engine.recover_goal_review(recovery.clone(), cancel).await
            }
            (None, Action::Start(task)) => {
                engine
                    .run_new_session(
                        session,
                        RunRequest {
                            task,
                            session_id: None,
                            ack_interrupted: vec![],
                            allow_instruction_change: false,
                            allow_grants_change: false,
                        },
                        cancel,
                    )
                    .await
            }
            _ => unreachable!("recovery admission follows the typed action"),
        }
    }
    .await;
    host.shutdown().await;
    result
}

async fn read_launch(cancel: CancellationToken) -> Result<Launch, HarnessError> {
    let (send, ready) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("goal-owner-control".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            let mut bytes = Vec::new();
            let launch = (&mut input)
                .take(CONTROL_LIMIT as u64 + 1)
                .read_until(b'\n', &mut bytes)
                .ok()
                .filter(|len| *len <= CONTROL_LIMIT && bytes.last() == Some(&b'\n'))
                .and_then(|_| serde_json::from_slice::<Launch>(&bytes).ok());
            if send.send(launch).is_ok() {
                // EOF (or any second frame) revokes this foreground launch.
                let _ = input.read(&mut [0]);
                cancel.cancel();
            }
        })?;
    ready
        .await
        .ok()
        .flatten()
        .ok_or_else(|| refusal("the foreground supervisor did not provide a valid launch"))
}

struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = self.hangup.recv() => libc::SIGHUP,
        }
    }
}

enum ChildExit {
    Stopped(i32),
    Exited(ExitStatus),
}

impl ChildExit {
    fn code(&self) -> ExitCode {
        let code = match self {
            Self::Stopped(signal) => 128 + signal,
            Self::Exited(status) => status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        };
        ExitCode::from(code as u8)
    }

    fn unexpected_loss(&self) -> bool {
        matches!(
            self,
            Self::Exited(status)
                if matches!(status.signal(), Some(libc::SIGKILL | libc::SIGABRT | libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGFPE))
        )
    }
}

async fn run_child(
    command: &mut Command,
    launch: &Launch,
    signals: &mut Signals,
) -> Result<ChildExit, HarnessError> {
    let mut packet = serde_json::to_vec(launch)
        .map_err(|_| refusal("could not encode the foreground launch"))?;
    packet.push(b'\n');
    if packet.len() > CONTROL_LIMIT {
        return Err(refusal(
            "the foreground launch exceeds the local control limit",
        ));
    }
    tokio::select! {
        biased;
        stop = signals.recv() => return Ok(ChildExit::Stopped(stop)),
        _ = std::future::ready(()) => {}
    }
    let mut child = command.spawn()?;
    let mut control = child.stdin.take().expect("supervised stdin is piped");
    let result = tokio::select! {
        biased;
        stop = signals.recv() => Ok(ChildExit::Stopped(stop)),
        written = control.write_all(&packet) => match written {
            Err(error) => Err(error),
            Ok(()) => tokio::select! {
                biased;
                stop = signals.recv() => Ok(ChildExit::Stopped(stop)),
                status = child.wait() => status.map(ChildExit::Exited),
            }
        }
    };
    drop(control);
    if !matches!(result, Ok(ChildExit::Exited(_))) {
        match tokio::time::timeout(STOP_GRACE, child.wait()).await {
            Ok(reaped) => {
                reaped?;
            }
            Err(_) => {
                child.start_kill()?;
                tokio::time::timeout(REAP_LIMIT, child.wait())
                    .await
                    .map_err(|_| refusal("could not confirm exit of the stopped goal owner"))??;
            }
        }
    }
    reap_descendants().await?;
    Ok(result?)
}

/// Only this dedicated process's own children are signalled. The owned
/// leader has already been reaped. Nobody else reaps the adopted descendants,
/// so an exited child retains its PID until this loop collects it.
async fn reap_descendants() -> Result<(), HarnessError> {
    let deadline = Instant::now() + REAP_LIMIT;
    loop {
        // SAFETY: poll this process's children without writing a status word.
        let reaped = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if reaped == -1 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ECHILD) => return Ok(()),
                Some(libc::EINTR) => continue,
                _ => return Err(error.into()),
            }
        }
        if Instant::now() >= deadline {
            return Err(refusal(
                "could not confirm exit of the previous goal owner's children",
            ));
        }
        if reaped == 0 {
            for pid in fs::read_to_string("/proc/thread-self/children")?.split_whitespace() {
                let pid: libc::pid_t =
                    pid.parse().ok().filter(|pid| *pid > 0).ok_or_else(|| {
                        refusal("could not identify the goal owner's adopted child")
                    })?;
                // SAFETY: this PID is one of this dedicated child's reparented
                // descendants, and remains reserved while we control reaping.
                if unsafe { libc::kill(pid, libc::SIGKILL) } == -1
                    && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                {
                    return Err(io::Error::last_os_error().into());
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
