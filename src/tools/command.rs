//! `run_command`: execute an operator-allowlisted argv (no shell) in the
//! workspace, e.g. a formatter, compiler or test runner.
//!
//! Boundaries, exactly:
//! * granted only via `grants.tools` + a `[commands]` table that DECLARES its
//!   sandbox mode; default approval `ask` (set in `build_engine`);
//! * argv must start with one of `[commands].allow` (element-wise prefix);
//! * working directory: a directory beneath the workspace, resolved
//!   descriptor-relative (no symlink) and entered with `fchdir` in the child;
//! * environment: EMPTY except `env_pass` names and `env` literals;
//! * stdin is `/dev/null`; stdout/stderr are captured with a head+tail bound;
//! * the command runs in its own process group; on timeout it gets SIGTERM
//!   then SIGKILL, on cancellation (or if the harness drops the call) SIGKILL;
//!   after the leader exits any remaining group member is SIGKILLed. A
//!   descendant that leaves the group (`setsid`, double fork into another
//!   group) is NOT tracked or killed;
//! * `sandbox = "landlock"`: kernel-enforced write/TCP boundary (see
//!   `crate::sandbox` for what is and is not confined); `sandbox = "none"`:
//!   unconfined, full operator privileges. The workspace cwd is never a
//!   sandbox by itself.

use super::fs::{map_io, Workspace};
use super::*;
use crate::config::{CommandsConfig, SandboxMode};
use crate::sandbox::Ruleset;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::trusted_launch;
use crate::trusted_launch::TrustedLaunch;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Grace between SIGTERM and SIGKILL after a command's own timeout.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for the output pipes to close after the group is gone.
const PIPE_GRACE: Duration = Duration::from_secs(2);

pub struct RunCommand {
    ws: Arc<Workspace>,
    cfg: CommandsConfig,
    ruleset: Option<Arc<Ruleset>>,
    per_stream: usize,
    navigation_output: usize,
    sandbox_desc: String,
    description: String,
    trusted_launch: Option<TrustedLaunch>,
}

impl RunCommand {
    /// `ruleset` must be `Some` exactly when the mode is `landlock`.
    pub fn new(
        ws: Arc<Workspace>,
        cfg: CommandsConfig,
        ruleset: Option<Arc<Ruleset>>,
        tool_output_max_bytes: usize,
    ) -> Self {
        // Both streams plus the header must fit in one tool result, or the
        // engine's head-only truncation would cut the tail (where test
        // failures usually are).
        let per_stream = cfg
            .max_output_bytes
            .min(tool_output_max_bytes.saturating_sub(1024) / 2)
            .max(256);
        let sandbox_desc = match (&ruleset, cfg.mode()) {
            (Some(r), _) => r.describe(cfg.writable.len()),
            (None, _) => "none (UNCONFINED: full operator OS privileges; the workspace is only the working directory)".to_string(),
        };
        let allowed: Vec<String> = cfg.allow.iter().map(|a| a.join(" ")).collect();
        let description = format!(
            "Run a command in the workspace (argv list, NO shell: no pipes, globbing or redirection) and get its exit status and output. Use it for formatters, compilers and test runners. argv must start with one of these allowed prefixes: {}. Default timeout {}s. Sandbox: {}.",
            allowed.join(" | "),
            cfg.timeout_secs,
            if cfg.mode() == SandboxMode::Landlock {
                "landlock (writes only inside the workspace and declared paths; network denied unless enabled)"
            } else {
                "none"
            }
        );
        Self {
            ws,
            cfg,
            ruleset,
            per_stream,
            navigation_output: tool_output_max_bytes.saturating_sub(7),
            sandbox_desc,
            description,
            trusted_launch: None,
        }
    }
}

impl RunCommand {
    pub(crate) fn with_trusted_launch(mut self, launch: TrustedLaunch) -> Self {
        self.trusted_launch = Some(launch);
        self.sandbox_desc =
            "trusted Linux UID launch with Landlock and isolated PID and network namespaces".into();
        self.description
            .push_str(" Uses a delegated OS identity and requires cwd to be the workspace root.");
        self
    }

    /// Argument shape, allowlist and timeout (no effect, no filesystem).
    fn validate(&self, args: &Value) -> Result<(Vec<String>, String, u64), ToolError> {
        self.validate_with(
            args,
            &self.cfg.allow,
            self.cfg.timeout_secs,
            "[commands].allow",
        )
    }

    fn navigation(&self, args: &Value, argv: &[String], cwd: &str) -> Result<bool, ToolError> {
        match args.get("cargo_navigation") {
            None | Some(Value::Bool(false)) => return Ok(false),
            Some(Value::Bool(true)) => {}
            _ => {
                return Err(ToolError::Failed(
                    "cargo_navigation must be a boolean".into(),
                ))
            }
        }
        if argv
            .iter()
            .map(String::as_str)
            .ne(super::cargo_navigation::ARGV)
            || cwd != "."
        {
            return Err(ToolError::Denied(
                "cargo_navigation requires exact argv [cargo, check, --locked, --offline, --message-format=json] and workspace-root cwd".into(),
            ));
        }
        if self.navigation_output < 512 {
            return Err(ToolError::Failed(
                "cargo_navigation requires tool_output_max_bytes of at least 519".into(),
            ));
        }
        Ok(true)
    }

    /// The same validation against an operator-narrowed allowlist and
    /// timeout ceiling (background jobs: `[commands.jobs]`).
    pub(super) fn validate_with(
        &self,
        args: &Value,
        allow: &[Vec<String>],
        max_timeout: u64,
        table: &str,
    ) -> Result<(Vec<String>, String, u64), ToolError> {
        let argv = argv_arg(args)?;
        // Both lists must admit it: a job list can never widen [commands].allow.
        let admitted = |list: &[Vec<String>]| {
            list.iter()
                .any(|p| argv.len() >= p.len() && argv[..p.len()] == p[..])
        };
        if !admitted(&self.cfg.allow) || !admitted(allow) {
            return Err(ToolError::Denied(format!(
                "argv `{}` does not start with any prefix in {table}",
                shell_words(&argv)
            )));
        }
        let cwd_arg = match args.get("cwd") {
            None | Some(Value::Null) => ".".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(ToolError::Failed("`cwd` must be a string".into())),
        };
        if self.trusted_launch.is_some() && cwd_arg != "." {
            return Err(ToolError::Denied(
                "trusted launch requires cwd to be the workspace root".into(),
            ));
        }
        let timeout = match args.get("timeout_secs") {
            None | Some(Value::Null) => max_timeout,
            Some(v) => v
                .as_u64()
                .filter(|t| *t >= 1)
                .ok_or_else(|| {
                    ToolError::Failed("`timeout_secs` must be a positive integer".into())
                })?
                .min(max_timeout),
        };
        Ok((argv, cwd_arg, timeout))
    }

    /// No-effect check that the working directory exists beneath the workspace.
    pub(super) fn check_cwd(&self, cwd_arg: &str) -> Result<(), ToolError> {
        let rel = self.ws.relative(cwd_arg)?;
        self.ws.base().walk(&rel, None).map_err(map_io)?;
        Ok(())
    }

    pub(super) fn sandbox_desc(&self) -> &str {
        &self.sandbox_desc
    }

    pub(super) fn mode(&self) -> SandboxMode {
        self.cfg.mode()
    }

    /// Start `argv` in `cwd_arg` under the configured sandbox, cleared
    /// environment, `/dev/null` stdin and its own process group. Returns the
    /// group (NOT yet guarded) and both output pipes. Nothing has run when
    /// this returns an error.
    pub(super) fn spawn(&self, argv: &[String], cwd_arg: &str) -> Result<Spawned, ToolError> {
        let rel = self.ws.relative(cwd_arg)?;
        let dir = self.ws.base().walk(&rel, None).map_err(map_io)?;
        let cwd_fd = dir.as_raw_fd();
        let rs_fd = self.ruleset.as_ref().map(|r| r.raw_fd());
        if self.cfg.mode() == SandboxMode::Landlock && rs_fd.is_none() {
            return Err(ToolError::Denied(
                "sandbox = \"landlock\" but no ruleset is prepared; refusing to run unconfined"
                    .into(),
            ));
        }

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let filter = self
            .trusted_launch
            .map(|_| trusted_launch::filter())
            .transpose()
            .map_err(|e| {
                ToolError::Failed(format!(
                    "trusted launch could not prepare the kernel filter: {e}"
                ))
            })?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let mut cmd = match (self.trusted_launch, filter.as_ref()) {
            (Some(launch), Some(filter)) => launch.command(argv, filter),
            (None, None) => {
                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]).env_clear();
                cmd
            }
            _ => unreachable!("a trusted launch always has a filter"),
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let filter_fd = filter.as_ref().map(AsRawFd::as_raw_fd);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let (mut cmd, filter_fd) = {
            if self.trusted_launch.is_some() {
                return Err(ToolError::Denied(
                    "trusted launch requires Linux x86_64".into(),
                ));
            }
            let mut cmd = std::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]).env_clear();
            (cmd, None::<libc::c_int>)
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if filter_fd.is_none() {
            cmd.process_group(0);
        }
        for k in &self.cfg.env_pass {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
        for (k, v) in &self.cfg.env {
            cmd.env(k, v);
        }
        // SAFETY: the closure runs in the child between fork and exec and uses
        // only async-signal-safe system calls (setrlimit, fchdir, prctl,
        // landlock_restrict_self) on descriptors that stay open until spawn
        // returns (`dir` and the ruleset live across the call).
        unsafe {
            cmd.pre_exec(move || {
                let lim = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &lim);
                if libc::fchdir(cwd_fd) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(fd) = filter_fd {
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    {
                        // Detach the terminal and preserve the process-group
                        // identity used by the existing command runner.
                        if libc::setsid() < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        // Deny ambient descriptor inheritance; the only handoff is
                        // the sealed, non-secret filter and the capture pipes.
                        if libc::syscall(
                            libc::SYS_close_range,
                            3u32,
                            u32::MAX,
                            libc::CLOSE_RANGE_CLOEXEC,
                        ) != 0
                            || libc::fcntl(fd, libc::F_SETFD, 0) < 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
                    {
                        let _ = fd;
                        return Err(std::io::ErrorKind::Unsupported.into());
                    }
                } else if let Some(fd) = rs_fd {
                    Ruleset::restrict_self_raw(fd)?;
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| {
            ToolError::Failed(format!(
                "could not start `{}` (it did not run): {e}",
                argv[0]
            ))
        })?;
        drop(dir);
        let group = Arc::new(Group {
            pgid: child.id() as libc::pid_t,
            reaped: AtomicBool::new(false),
        });
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // The std Child is not waited on: the waiter thread reaps via libc.
        drop(child);
        Ok(Spawned {
            group,
            stdout,
            stderr,
        })
    }
}

pub(super) struct Spawned {
    pub group: Arc<Group>,
    pub stdout: Option<std::process::ChildStdout>,
    pub stderr: Option<std::process::ChildStderr>,
}

pub(super) struct Group {
    pub pgid: libc::pid_t,
    reaped: AtomicBool,
}

impl Group {
    pub(super) fn kill(&self, sig: libc::c_int) {
        // Never signal after the leader is reaped: its pid (= pgid) could be
        // reused. Until then the zombie leader keeps the pgid reserved.
        if !self.reaped.load(Ordering::SeqCst) {
            // SAFETY: plain syscall on a process group we created.
            unsafe { libc::killpg(self.pgid, sig) };
        }
    }
}

/// Kills the whole group if the call is dropped (run cancelled/deadline).
pub(super) struct KillOnDrop(pub Arc<Group>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.0.kill(libc::SIGKILL);
    }
}

#[derive(Default, Clone)]
pub(super) struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    pub total: usize,
    read_failed: bool,
}

impl Capture {
    fn read_all(mut r: impl Read, budget: usize) -> Capture {
        let mut c = Capture::default();
        let mut buf = [0u8; 8192];
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    c.read_failed = true;
                    break;
                }
            };
            c.push(&buf[..n], budget);
        }
        c.finish(budget);
        c
    }

    /// Account one chunk, keeping at most `budget/2` head bytes and a tail
    /// that `finish` trims to `budget/2` (amortised: at most `budget` held).
    pub(super) fn push(&mut self, chunk: &[u8], budget: usize) {
        let half = budget / 2;
        self.total += chunk.len();
        let mut chunk = chunk;
        if self.head.len() < half {
            let take = (half - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        if !chunk.is_empty() {
            self.tail.extend_from_slice(chunk);
            if self.tail.len() > 2 * half.max(1) {
                let cut = self.tail.len() - half;
                self.tail.drain(..cut);
            }
        }
    }

    pub(super) fn finish(&mut self, budget: usize) {
        let half = budget / 2;
        if self.tail.len() > half {
            let cut = self.tail.len() - half;
            self.tail.drain(..cut);
        }
    }

    /// The last `n` retained bytes (progress view; may cross head/tail).
    pub(super) fn recent(&self, n: usize) -> String {
        let mut all: Vec<u8> = self.head.clone();
        if self.total > self.head.len() + self.tail.len() {
            all.clear();
        }
        all.extend_from_slice(&self.tail);
        let start = all.len().saturating_sub(n);
        String::from_utf8_lossy(&all[start..]).into_owned()
    }

    fn complete_bytes(&self) -> Option<Vec<u8>> {
        (!self.read_failed && self.total == self.head.len() + self.tail.len()).then(|| {
            let mut result = self.head.clone();
            result.extend_from_slice(&self.tail);
            result
        })
    }

    pub(super) fn render(&self) -> String {
        let mut s = String::from_utf8_lossy(&self.head).into_owned();
        let kept = self.head.len() + self.tail.len();
        if self.total > kept {
            s.push_str(&format!(
                "\n[... {} bytes omitted ...]\n",
                self.total - kept
            ));
        }
        s.push_str(&String::from_utf8_lossy(&self.tail));
        s
    }
}

pub(super) enum Exit {
    Code(i32),
    Signal(i32),
}

pub(super) fn wait_group(g: &Group) -> Exit {
    let pid = g.pgid;
    // 1. Wait for the leader to exit WITHOUT reaping it (pid stays reserved).
    loop {
        // SAFETY: zeroed siginfo is a valid out-parameter for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer; P_PID on our own child.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    // 2. Kill whatever is left in the group (background jobs, stragglers).
    g.kill(libc::SIGKILL);
    g.reaped.store(true, Ordering::SeqCst);
    // 3. Reap the leader.
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: valid pointer; our own child.
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r == pid {
            break;
        }
        if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Exit::Code(-1);
    }
    if libc::WIFEXITED(status) {
        Exit::Code(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        Exit::Signal(libc::WTERMSIG(status))
    } else {
        Exit::Code(-1)
    }
}

fn argv_arg(args: &Value) -> Result<Vec<String>, ToolError> {
    let arr = args
        .get("argv")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::Failed("missing `argv` (array of strings)".into()))?;
    if arr.is_empty() {
        return Err(ToolError::Failed("`argv` must not be empty".into()));
    }
    let mut out = vec![];
    for a in arr {
        let s = a
            .as_str()
            .ok_or_else(|| ToolError::Failed("`argv` elements must be strings".into()))?;
        if s.contains('\0') {
            return Err(ToolError::Failed("NUL in argv".into()));
        }
        out.push(s.to_string());
    }
    if out[0].is_empty() {
        return Err(ToolError::Failed("argv[0] must not be empty".into()));
    }
    Ok(out)
}

pub(super) fn shell_words(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[async_trait]
impl Tool for RunCommand {
    fn name(&self) -> &'static str {
        "run_command"
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "argv":{"type":"array","items":{"type":"string"},"minItems":1,
                    "description":"Program and arguments, e.g. [\"cargo\",\"test\"]"},
            "cwd":{"type":"string","description":"Directory relative to the workspace root (default \".\")"},
            "timeout_secs":{"type":"integer","minimum":1,"maximum":self.cfg.timeout_secs},
            "cargo_navigation":{"type":"boolean","description":"Verify Rust locations from the exact already-allowed cargo check --locked --offline --message-format=json command, in the workspace root."}},
            "required":["argv"],"additionalProperties":false})
    }
    fn effect(&self) -> Effect {
        Effect::Mutating
    }

    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        let (argv, cwd_arg, _) = self.validate(args)?;
        self.navigation(args, &argv, &cwd_arg)?;
        // The working directory must exist beneath the workspace (no effect).
        self.check_cwd(&cwd_arg)
    }

    async fn call(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let (argv, cwd_arg, timeout) = self.validate(args)?;
        let navigation = self.navigation(args, &argv, &cwd_arg)?;
        if navigation && cancel.is_cancelled() {
            return Err(ToolError::Failed(
                "Cargo navigation cancelled before launch".into(),
            ));
        }
        let wall_start = std::time::SystemTime::now();
        let started = Instant::now();
        let Spawned {
            group,
            stdout,
            stderr,
        } = self.spawn(&argv, &cwd_arg)?;
        let _guard = KillOnDrop(group.clone());
        let budget = self.per_stream;
        let stdout_budget = if navigation {
            super::cargo_navigation::CAPTURE_LIMIT
        } else {
            budget
        };
        let (out_tx, out_rx) = tokio::sync::oneshot::channel();
        let (err_tx, err_rx) = tokio::sync::oneshot::channel();
        if let Some(o) = stdout {
            std::thread::spawn(move || {
                let _ = out_tx.send(Capture::read_all(o, stdout_budget));
            });
        }
        if let Some(e) = stderr {
            std::thread::spawn(move || {
                let _ = err_tx.send(Capture::read_all(e, budget));
            });
        }
        let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel();
        let g2 = group.clone();
        std::thread::spawn(move || {
            let _ = exit_tx.send(wait_group(&g2));
        });

        let mut timed_out = false;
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
                group.kill(libc::SIGKILL);
                return Err(ToolError::Interrupted(
                    "cancelled while the command was running; its process group was killed; partial effects possible".into(),
                ));
            }
        };
        let elapsed = started.elapsed().as_millis();
        let mut incomplete = false;
        let out = match tokio::time::timeout(PIPE_GRACE, out_rx).await {
            Ok(Ok(c)) => c,
            _ => {
                incomplete = true;
                Capture::default()
            }
        };
        let err = match tokio::time::timeout(PIPE_GRACE, err_rx).await {
            Ok(Ok(c)) => c,
            _ => {
                incomplete = true;
                Capture::default()
            }
        };
        let status_line = match (&exit, timed_out) {
            (_, true) => format!(
                "timed out after {timeout}s: process group terminated (partial effects possible){}",
                match exit {
                    Some(Exit::Signal(s)) => format!(", signal {s}"),
                    Some(Exit::Code(c)) => format!(", exit {c}"),
                    None => String::new(),
                }
            ),
            (Some(Exit::Code(c)), false) => format!("exit: {c}"),
            (Some(Exit::Signal(s)), false) => format!("killed by signal {s}"),
            (None, false) => "exit status unavailable".into(),
        };
        if navigation {
            if cancel.is_cancelled() {
                return Err(ToolError::Interrupted(
                    "cancelled after Cargo check; command effects may already have occurred".into(),
                ));
            }
            let Some(Exit::Code(code)) = exit else {
                return Err(ToolError::Failed(format!(
                    "Cargo navigation unavailable: {status_line}"
                )));
            };
            if timed_out || incomplete {
                return Err(ToolError::Failed(format!(
                    "Cargo navigation unavailable: {status_line} (complete output required)"
                )));
            }
            let bytes = out.complete_bytes().ok_or_else(|| {
                ToolError::Failed(
                    "Cargo navigation stdout exceeded 262144 bytes or could not be read; no partial locations returned"
                        .into(),
                )
            })?;
            let ws = self.ws.clone();
            let cap = self.navigation_output;
            let cancel = cancel.clone();
            let (text, checked) = blocking_value(move || {
                super::cargo_navigation::report(&ws, &bytes, code, wall_start, cap, &cancel)
            })
            .await?;
            return if checked {
                Ok(ToolOutput { text })
            } else {
                Err(ToolError::Failed(text))
            };
        }
        let mut text = format!(
            "$ {}\ncwd: {}\n{status_line}\nduration_ms: {elapsed}\nsandbox: {}\n--- stdout ({} bytes) ---\n{}\n--- stderr ({} bytes) ---\n{}",
            shell_words(&argv),
            cwd_arg,
            self.sandbox_desc,
            out.total,
            out.render(),
            err.total,
            err.render()
        );
        if incomplete {
            text.push_str("\n[output may be incomplete: a pipe was still held open by a process outside the command's process group, which was NOT killed]");
        }
        match (exit, timed_out) {
            (Some(Exit::Code(0)), false) => Ok(ToolOutput { text }),
            _ => Err(ToolError::Failed(text)),
        }
    }
}
