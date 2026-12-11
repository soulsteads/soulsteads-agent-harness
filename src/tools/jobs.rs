//! Background command jobs: the agent starts ONE operator-allowlisted argv
//! (the same validation, sandbox, cleared environment, working-directory and
//! process-group rules as `run_command`, see `command.rs`), continues other
//! work, inspects progress, waits for a bounded result or cancels it.
//!
//! Boundaries, exactly:
//! * granted only via all four job tools in `grants.tools` plus
//!   `[commands.jobs] enabled = true`, whose `allow` must select exact
//!   `[commands].allow` entries (no widening, no shell);
//! * a job belongs to the RUN that started it. Handles are never valid in
//!   another run or session; when the run ends (or is dropped) every running
//!   job's process group is SIGKILLed and reaped before the run's terminal
//!   record. Nothing is ever relaunched;
//! * a job's own timeout sends SIGTERM to its process group, then SIGKILL
//!   after a short grace. A descendant that left the group (`setsid`, double
//!   fork into another group) is NOT tracked or killed;
//! * output: per stream a bounded head+tail is retained plus the SHA-256 and
//!   byte count of the WHOLE stream; status shows a bounded recent tail;
//! * the terminal result is persisted by the monitor as soon as the process
//!   group is reaped, but only while the owning run still holds the journal.

use super::command::{wait_group, Capture, Exit, Group, RunCommand, Spawned};
use super::*;
use crate::config::JobsConfig;
use crate::journal::{Journal, Record};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Grace between SIGTERM and SIGKILL after a job's own timeout.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for the output pipes to close after the group is gone.
const PIPE_GRACE: Duration = Duration::from_secs(2);

pub const NOTE_DESCENDANTS: &str = "only the job's own process group is signalled; a descendant that left the group (setsid/double fork) is not tracked or killed";

/// The operator's job policy bound to the shared command runner.
pub struct CommandJobs {
    runner: Arc<RunCommand>,
    pub cfg: JobsConfig,
    per_stream: usize,
}

impl CommandJobs {
    pub fn new(runner: Arc<RunCommand>, cfg: JobsConfig, tool_output_max_bytes: usize) -> Self {
        // Both streams plus metadata must fit one tool result.
        let per_stream = cfg
            .max_output_bytes
            .min(tool_output_max_bytes.saturating_sub(2048) / 2)
            .max(256);
        Self {
            runner,
            cfg,
            per_stream,
        }
    }

    /// argv/cwd/timeout validation against `[commands.jobs].allow` AND
    /// `[commands].allow` (no effect).
    pub fn validate(&self, args: &Value) -> Result<(Vec<String>, String, u64), ToolError> {
        let mut plain = args.clone();
        if let Value::Object(m) = &mut plain {
            for k in m.keys() {
                if !["argv", "cwd", "timeout_secs"].contains(&k.as_str()) {
                    return Err(ToolError::Failed(format!(
                        "unknown argument `{k}` (job_start accepts argv, cwd, timeout_secs)"
                    )));
                }
            }
        }
        let v = self.runner.validate_with(
            &plain,
            &self.cfg.allow,
            self.cfg.timeout_secs,
            "[commands.jobs].allow",
        )?;
        self.runner.check_cwd(&v.1)?;
        Ok(v)
    }

    pub fn sandbox(&self) -> (&'static str, &str) {
        (self.runner.mode().as_str(), self.runner.sandbox_desc())
    }

    /// Start the process. `persist` receives the terminal record from the
    /// monitor; it is disabled when the owning run lets go of the journal.
    pub fn start(
        &self,
        id: String,
        argv: Vec<String>,
        cwd: String,
        timeout: u64,
        persist: Arc<TerminalJournal>,
    ) -> Result<LiveJob, ToolError> {
        let started = Instant::now();
        let Spawned {
            group,
            stdout,
            stderr,
        } = self.runner.spawn(&argv, &cwd)?;
        // Guard immediately: until the table owns it, a drop kills the group.
        let guard = super::command::KillOnDrop(group.clone());
        let pid = group.pgid;
        let starttime = proc_starttime(pid);
        let out = Arc::new(Mutex::new(StreamState::default()));
        let err = Arc::new(Mutex::new(StreamState::default()));
        let budget = self.per_stream;
        let out_done = reader(stdout, out.clone(), budget);
        let err_done = reader(stderr, err.clone(), budget);
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let g2 = group.clone();
        std::thread::spawn(move || {
            let _ = exit_tx.send(wait_group(&g2));
        });
        let cancel = CancellationToken::new();
        let reason = Arc::new(Mutex::new(None::<&'static str>));
        let monitor = tokio::spawn(monitor(MonitorArgs {
            id: id.clone(),
            group: group.clone(),
            exit_rx,
            out_done,
            err_done,
            out: out.clone(),
            err: err.clone(),
            timeout,
            cancel: cancel.clone(),
            reason: reason.clone(),
            started,
            persist,
        }));
        Ok(LiveJob {
            id,
            argv,
            cwd,
            timeout,
            pid,
            starttime,
            started,
            group: guard,
            out,
            err,
            cancel,
            reason,
            monitor: Some(monitor),
            result: None,
            cancel_requested: false,
            joined: false,
            closed: false,
            notified: false,
        })
    }
}

/// Records the monitor's terminal result through the owning run's journal
/// descriptor, only while that run still owns it.
pub struct TerminalJournal {
    inner: Mutex<Option<(Journal, String)>>,
}

impl TerminalJournal {
    pub fn new(journal: Journal, run_id: String) -> Self {
        Self {
            inner: Mutex::new(Some((journal, run_id))),
        }
    }

    /// Persist `record` (built for `job_id`). False = not persisted.
    fn append(&self, make: impl FnOnce(&str) -> Record) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        match g.as_mut() {
            Some((j, run)) => {
                let r = make(run);
                j.append(&r).is_ok()
            }
            None => false,
        }
    }

    /// The owning run lets go: no later write from a detached monitor.
    pub fn disable(&self) {
        if let Ok(mut g) = self.inner.lock() {
            *g = None;
        }
    }
}

#[derive(Default)]
pub struct StreamState {
    cap: Capture,
    hasher: Sha256,
    eof: bool,
}

impl StreamState {
    fn summary(&self, with_text: bool) -> Value {
        let mut v = json!({
            "bytes": self.cap.total,
            "complete": self.eof,
            "sha256": self.eof.then(|| hex(&self.hasher.clone().finalize())),
        });
        if with_text {
            v["text"] = json!(self.cap.render());
        }
        v
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn reader(
    r: Option<impl Read + Send + 'static>,
    st: Arc<Mutex<StreamState>>,
    budget: usize,
) -> tokio::sync::oneshot::Receiver<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let Some(mut r) = r else {
        if let Ok(mut s) = st.lock() {
            s.eof = true;
        }
        let _ = tx.send(());
        return rx;
    };
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let Ok(mut s) = st.lock() else { return };
            s.cap.push(&buf[..n], budget);
            s.hasher.update(&buf[..n]);
        }
        if let Ok(mut s) = st.lock() {
            s.cap.finish(budget);
            s.eof = true;
        }
        let _ = tx.send(());
    });
    rx
}

#[derive(Clone, Copy)]
struct ProcessInfo {
    start: u64,
    group: i32,
    live: bool,
}

#[cfg(target_os = "linux")]
fn process_info(pid: i32) -> Option<ProcessInfo> {
    let stats = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stats.rsplit_once(')')?.1.split_whitespace();
    let live = !matches!(fields.next()?, "Z" | "X");
    let group = fields.nth(1)?.parse().ok()?;
    let start = fields.nth(16)?.parse().ok()?;
    Some(ProcessInfo { start, group, live })
}

#[cfg(target_os = "macos")]
fn process_info(pid: i32) -> Option<ProcessInfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    if unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    } != size
    {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some(ProcessInfo {
        start: info.pbi_start_tvsec.checked_mul(1_000_000)? + info.pbi_start_tvusec,
        group: info.pbi_pgid as i32,
        live: info.pbi_status != libc::SZOMB,
    })
}

/// Start identifier used with the boot ID to detect reused PIDs.
pub fn proc_starttime(pid: i32) -> Option<u64> {
    process_info(pid).map(|info| info.start)
}

#[cfg(target_os = "linux")]
pub fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_string())
}

#[cfg(target_os = "macos")]
pub fn boot_id() -> Option<String> {
    let mut bytes = [0; 64];
    let mut size = bytes.len();
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size > 1).then(|| String::from_utf8_lossy(&bytes[..size - 1]).into_owned())
}

#[cfg(target_os = "linux")]
fn group_candidates(_group: i32) -> std::io::Result<Vec<i32>> {
    Ok(std::fs::read_dir("/proc")?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect())
}

#[cfg(target_os = "macos")]
fn group_candidates(group: i32) -> std::io::Result<Vec<i32>> {
    let mut pids = vec![0i32; 64];
    for _ in 0..8 {
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        let count = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), bytes) };
        if count < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if (count as usize) < pids.len() {
            pids.truncate(count as usize);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
    Err(std::io::Error::other(
        "process list grew during observation",
    ))
}

/// Observe a recorded process group without signalling or relaunching anything.
pub fn observe(pid: i64, starttime: Option<u64>, boot: Option<&str>) -> Value {
    let Ok(pid) = i32::try_from(pid) else {
        return json!({"observed":"unknown","reason":"invalid recorded process identity","members":[]});
    };
    if pid <= 1 || boot.is_none() || boot != boot_id().as_deref() || starttime.is_none() {
        return json!({"observed":"unknown","reason":"no recorded process identity for this boot","members":[]});
    }
    let leader = process_info(pid);
    let leader_same = leader.is_some_and(|info| Some(info.start) == starttime && info.group == pid);
    if leader.is_some() && !leader_same {
        return json!({"observed":"unknown","reason":"recorded process ID was reused","members":[]});
    }
    let Ok(candidates) = group_candidates(pid) else {
        return json!({"observed":"unknown","reason":"cannot read process group","members":[]});
    };
    let mut members: Vec<_> = candidates
        .into_iter()
        .filter(|&member| process_info(member).is_some_and(|info| info.group == pid && info.live))
        .collect();
    members.sort_unstable();
    let observed = if leader_same && leader.is_some_and(|info| info.live) {
        "surviving"
    } else if !members.is_empty() {
        "members_surviving"
    } else {
        "gone"
    };
    json!({"observed":observed,"pgid":pid,"members":members,
        "note":"read-only process observation; nothing was signalled or relaunched"})
}

struct MonitorArgs {
    id: String,
    group: Arc<Group>,
    exit_rx: tokio::sync::oneshot::Receiver<Exit>,
    out_done: tokio::sync::oneshot::Receiver<()>,
    err_done: tokio::sync::oneshot::Receiver<()>,
    out: Arc<Mutex<StreamState>>,
    err: Arc<Mutex<StreamState>>,
    timeout: u64,
    cancel: CancellationToken,
    reason: Arc<Mutex<Option<&'static str>>>,
    started: Instant,
    persist: Arc<TerminalJournal>,
}

/// Owns the process group until it is reaped, then persists the result.
async fn monitor(a: MonitorArgs) -> Value {
    let MonitorArgs {
        id,
        group,
        mut exit_rx,
        out_done,
        err_done,
        out,
        err,
        timeout,
        cancel,
        reason,
        started,
        persist,
    } = a;
    let mut timed_out = false;
    let mut cancelled = false;
    let exit = tokio::select! {
        r = &mut exit_rx => r.ok(),
        _ = tokio::time::sleep(Duration::from_secs(timeout)) => {
            timed_out = true;
            group.kill(libc::SIGTERM);
            match tokio::time::timeout(TERM_GRACE, &mut exit_rx).await {
                Ok(r) => r.ok(),
                Err(_) => {
                    group.kill(libc::SIGKILL);
                    (&mut exit_rx).await.ok()
                }
            }
        }
        _ = cancel.cancelled() => {
            cancelled = true;
            group.kill(libc::SIGKILL);
            (&mut exit_rx).await.ok()
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let o_ok = tokio::time::timeout(PIPE_GRACE, out_done).await.is_ok();
    let e_ok = tokio::time::timeout(PIPE_GRACE, err_done).await.is_ok();
    let why = reason.lock().ok().and_then(|g| *g);
    let (code, signal) = match exit {
        Some(Exit::Code(c)) => (Some(c), None),
        Some(Exit::Signal(s)) => (None, Some(s)),
        None => (None, None),
    };
    let status = if cancelled {
        match why {
            Some("agent") => "cancelled",
            _ => "killed_at_close",
        }
    } else if timed_out {
        "timed_out"
    } else if code == Some(0) {
        "succeeded"
    } else {
        "failed"
    };
    let (so, se) = (
        out.lock().map(|s| s.summary(true)).unwrap_or(Value::Null),
        err.lock().map(|s| s.summary(true)).unwrap_or(Value::Null),
    );
    let mut result = json!({
        "job_id": id,
        "status": status,
        "exit_code": code,
        "signal": signal,
        "timed_out": timed_out,
        "cancelled_by": if cancelled { Some(why.unwrap_or("owner_close")) } else { None },
        "duration_ms": duration_ms,
        "stdout": so,
        "stderr": se,
        "output_incomplete": !(o_ok && e_ok),
        "process_group_reaped": exit.is_some(),
        "partial_effects_possible": status != "succeeded" && status != "failed",
        "descendants": NOTE_DESCENDANTS,
    });
    let persisted = persist.append(|run| Record::CommandJob {
        run_id: run.to_string(),
        job_id: id.clone(),
        control_attempt: None,
        state: "exited".into(),
        details: result.clone(),
    });
    result["persisted"] = json!(persisted);
    result
}

/// One job owned by one run.
pub struct LiveJob {
    pub id: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub timeout: u64,
    pub pid: i32,
    pub starttime: Option<u64>,
    started: Instant,
    group: super::command::KillOnDrop,
    out: Arc<Mutex<StreamState>>,
    err: Arc<Mutex<StreamState>>,
    cancel: CancellationToken,
    reason: Arc<Mutex<Option<&'static str>>>,
    monitor: Option<tokio::task::JoinHandle<Value>>,
    pub result: Option<Value>,
    pub cancel_requested: bool,
    pub joined: bool,
    pub closed: bool,
    /// A completion notification was injected or rejected for this job.
    pub notified: bool,
}

impl LiveJob {
    pub fn pgid(&self) -> i32 {
        self.group.0.pgid
    }

    pub fn running(&self) -> bool {
        self.result.is_none()
    }

    /// Collect a finished monitor without waiting.
    pub async fn poll(&mut self) {
        if self.monitor.as_ref().is_some_and(|m| m.is_finished()) {
            self.collect().await;
        }
    }

    /// Await the monitor (the group is reaped when it returns).
    pub async fn collect(&mut self) {
        if let Some(m) = &mut self.monitor {
            let r = match m.await {
                Ok(v) => v,
                Err(e) => json!({"job_id":self.id,"status":"uncertain","persisted":false,
                    "reason":format!("job monitor lost: {e}"),"partial_effects_possible":true}),
            };
            self.result = Some(r);
            self.monitor = None;
        }
    }

    /// Ask the monitor to SIGKILL the group (`agent` or `owner_close`).
    pub fn request_kill(&mut self, why: &'static str) {
        if let Ok(mut g) = self.reason.lock() {
            g.get_or_insert(why);
        }
        self.cancel.cancel();
        self.cancel_requested = true;
    }

    /// Terminal result recorded as uncertain (unpersisted or lost monitor)?
    pub fn uncertain(&self) -> bool {
        self.result
            .as_ref()
            .is_some_and(|r| r["persisted"] != true || r["status"] == "uncertain")
    }

    /// Bounded recent output of one stream (`stdout`/`stderr`) and its total
    /// byte count, for the completion notification.
    pub fn recent_output(&self, stderr: bool, tail: usize) -> (String, u64) {
        let s = if stderr { &self.err } else { &self.out };
        s.lock().map_or((String::new(), 0), |s| {
            (s.cap.recent(tail), s.cap.total as u64)
        })
    }

    /// Agent-facing view: terminal result, or bounded live progress.
    pub fn view(&self, tail: usize) -> Value {
        let prog = |s: &Arc<Mutex<StreamState>>| {
            s.lock().map_or(
                Value::Null,
                |s| json!({"bytes_so_far": s.cap.total, "recent": s.cap.recent(tail)}),
            )
        };
        match &self.result {
            Some(r) => json!({"job_id":self.id,"terminal":true,"joined":self.joined,
                "cancel_requested":self.cancel_requested,"result":r}),
            None => json!({"job_id":self.id,"terminal":false,"status":"running",
                "pid":self.pid,"elapsed_ms":self.started.elapsed().as_millis() as u64,
                "timeout_secs":self.timeout,"cancel_requested":self.cancel_requested,
                "stdout":prog(&self.out),"stderr":prog(&self.err)}),
        }
    }
}

impl Drop for LiveJob {
    fn drop(&mut self) {
        // The guard SIGKILLs the group unless it was already reaped.
        self.cancel.cancel();
    }
}

/// Registered tool; only the Engine supplies job lifecycle authority (the
/// owning run's table), never `Tool::call` directly.
pub struct JobTool(pub &'static str, pub Arc<CommandJobs>);

#[async_trait]
impl Tool for JobTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        match self.0 {
            "job_start" => "Start ONE allowlisted command in the background (argv list, NO shell) under the same sandbox/environment/cwd rules as run_command. Returns a job_id at once; continue other work, then job_status / job_wait. The job belongs to this run only: it is killed when the run ends. It has its own timeout; never relaunched.",
            "job_status" => "Inspect one of this run's background jobs without waiting: running (with elapsed time and a bounded tail of recent output) or its terminal result.",
            "job_wait" => "Wait for one of this run's background jobs to finish, at most wait_secs (bounded by policy and the run deadline). Returns the terminal result (exit status, bounded output, SHA-256 of each whole stream) or still running.",
            _ => "Cancel one of this run's background jobs: its process group is killed (SIGKILL) and reaped; partial effects are possible. Descendants that left the group are not killed.",
        }
    }
    fn parameters(&self) -> Value {
        match self.0 {
            "job_start" => json!({"type":"object","properties":{
                "argv":{"type":"array","items":{"type":"string"},"minItems":1,
                    "description":format!("Program and arguments; must start with one of: {}", serde_json::to_string(&self.1.cfg.allow).unwrap())},
                "cwd":{"type":"string","description":"Directory relative to the workspace root (default \".\")"},
                "timeout_secs":{"type":"integer","minimum":1,"maximum":self.1.cfg.timeout_secs}},
                "required":["argv"],"additionalProperties":false}),
            "job_wait" => json!({"type":"object","properties":{
                "job_id":{"type":"string"},
                "wait_secs":{"type":"integer","minimum":1,"maximum":self.1.cfg.max_wait_secs}},
                "required":["job_id"],"additionalProperties":false}),
            _ => json!({"type":"object","properties":{"job_id":{"type":"string"}},
                "required":["job_id"],"additionalProperties":false}),
        }
    }
    fn effect(&self) -> Effect {
        match self.0 {
            "job_status" | "job_wait" => Effect::ReadOnly,
            _ => Effect::Mutating,
        }
    }
    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        if self.0 == "job_start" {
            self.1.validate(args).map(|_| ())
        } else {
            job_args(self.0, args, self.1.cfg.max_wait_secs).map(|_| ())
        }
    }
    async fn call(&self, _: &Value, _: &CancellationToken) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Denied(
            "background jobs require Engine-owned admission".into(),
        ))
    }
}

/// `(job_id, wait_secs)` for status/wait/cancel.
pub fn job_args(name: &str, v: &Value, max_wait: u64) -> Result<(String, Option<u64>), ToolError> {
    let obj = v
        .as_object()
        .ok_or_else(|| ToolError::Failed("arguments must be an object".into()))?;
    for k in obj.keys() {
        if k != "job_id" && !(name == "job_wait" && k == "wait_secs") {
            return Err(ToolError::Failed(format!("unknown argument `{k}`")));
        }
    }
    let id = obj
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|s| crate::journal::valid_session_id(s))
        .ok_or_else(|| ToolError::Failed("missing or invalid `job_id`".into()))?;
    let wait = match obj.get("wait_secs") {
        None | Some(Value::Null) => None,
        Some(w) => Some(
            w.as_u64()
                .filter(|w| (1..=max_wait).contains(w))
                .ok_or_else(|| ToolError::Failed(format!("`wait_secs` must be 1..={max_wait}")))?,
        ),
    };
    Ok((id.to_string(), wait))
}
