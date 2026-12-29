//! Terminal surface pieces shared by `run --format text` and `chat`: a
//! readable event printer and an approver that asks the human on the
//! controlling terminal. Both plug into the one engine (no second loop).

mod question;
pub use question::{install_terminal_questions, QuestionInput};

use crate::events::{Envelope, Event, EventSink};
use crate::policy::{ApprovalDecision, ApprovalRequest, Approver};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Human-readable progress. Final assistant text goes to stdout; everything
/// else (tools, approvals, errors, status) to stderr, one line each.
#[derive(Default)]
pub struct TextSink {
    /// Tool calls announced by the latest model response: a non-final
    /// assistant message (one that also calls tools) is printed as progress.
    pending_calls: Mutex<usize>,
    /// Streamed text was printed for the current model response.
    streamed: AtomicBool,
}

/// Make untrusted text (model output, tool output, paths, arguments, error
/// messages) safe to print on a terminal: every C0 control character except
/// `\t` (and `\n` when `keep_newlines`), DEL, every C1 control character
/// (U+0080-U+009F) and the Unicode bidirectional overrides/isolates are shown
/// as visible escapes (`\x1b`, `\u{9b}`) instead of being sent raw, so text
/// cannot move the cursor, erase or rewrite lines, set the title or the
/// clipboard (OSC 52), ring the bell or reorder what is displayed. `\r\n` is
/// treated as `\n`. Only for HUMAN display: JSONL, ACP payloads and the
/// journal keep the exact bytes.
pub fn terminal_safe(s: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' if keep_newlines && it.peek() == Some(&'\n') => {}
            '\n' if keep_newlines => out.push('\n'),
            '\t' => out.push('\t'),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if (0x80..=0x9f).contains(&(c as u32))
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c) =>
            {
                out.push_str(&format!("\\u{{{:x}}}", c as u32))
            }
            c => out.push(c),
        }
    }
    out
}

/// Print one sanitized line on stderr (our own text never contains control
/// characters, so sanitizing the whole line only affects untrusted parts).
macro_rules! say {
    ($($t:tt)*) => {
        eprintln!("{}", terminal_safe(&format!($($t)*), true))
    };
}

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let flat = terminal_safe(&flat, false);
    if flat.chars().count() > max {
        let mut t: String = flat.chars().take(max).collect();
        t.push('…');
        t
    } else {
        flat
    }
}

/// Short human summary of tool arguments (path / argv / pattern first).
pub fn args_summary(name: &str, args: &Value) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
    let main = match name {
        crate::workspace_edit::TOOL => args
            .get("files")
            .or_else(|| args.get("edits"))
            .and_then(Value::as_array)
            .map(|edits| {
                let files = edits
                    .iter()
                    .filter_map(|e| e["path"].as_str())
                    .collect::<BTreeSet<_>>()
                    .len();
                let noun = if files == 1 { "file" } else { "files" };
                if files == edits.len() {
                    format!("{files} {noun}")
                } else {
                    format!("{} edits in {files} {noun}", edits.len())
                }
            }),
        "run_command" => args.get("argv").and_then(Value::as_array).map(|a| {
            a.iter()
                .map(|x| x.as_str().unwrap_or("?").to_string())
                .collect::<Vec<_>>()
                .join(" ")
        }),
        "search_files" => s("pattern")
            .map(|p| format!("{p:?} in {}", s("path").unwrap_or_else(|| ".".to_string()))),
        _ => s("path"),
    };
    one_line(&main.unwrap_or_else(|| args.to_string()), 160)
}

/// The `[result]` progress line for one tool result (`None` for a denial,
/// which already has its own `[denied]` line). `truncated` is the recorded
/// flag of the result (cut at `tool_output_max_bytes`), never inferred from
/// the text.
pub fn tool_result_line(name: &str, status: &str, output: &str, truncated: bool) -> Option<String> {
    if name == crate::workspace_edit::TOOL && !truncated {
        if let Some(review) = workspace_edit_result(output) {
            return Some(format!("[result] {name} {status}\n{review}"));
        }
    }
    (status != "denied").then(|| {
        format!(
            "[result] {name} {status}{}: {}",
            if truncated {
                " [TRUNCATED at the output limit]"
            } else {
                ""
            },
            result_summary(name, output)
        )
    })
}

pub fn workspace_edit_result(output: &str) -> Option<String> {
    let result: Value =
        serde_json::from_str(output.strip_prefix("ERROR: ").unwrap_or(output)).ok()?;
    let id = result["recovery"].as_str()?;
    let files = result["files"].as_array()?;
    let mut text = format!("Workspace edit · recovery {id}");
    for file in files {
        text.push_str(&format!(
            "\n  {} · {}",
            file["path"].as_str()?,
            file["status"].as_str()?
        ));
        if let Some(detail) = file["detail"].as_str() {
            text.push_str(&format!(" · {detail}"));
        }
    }
    Some(terminal_safe(&text, true))
}

/// Bound on the tool rows `show --human` prints per run (the JSON lists all).
pub const SHOW_HUMAN_MAX_TOOLS: usize = 200;

/// Human-readable `show` (`show --human`): the same read-only projection as
/// the JSON (`derive_runs` over the journal), rendered with terminal-safe,
/// bounded text. Prints identities, statuses, the recorded `truncated` flag,
/// unknown-effect warnings and typed provider/context diagnostics; never
/// arguments, prompts or tool output. Fields an old journal lacks are shown
/// as `unavailable`, never guessed.
pub fn show_human(
    st: &crate::journal::SessionState,
    runs: &[crate::journal::RunView],
    writer_live: bool,
    loose: &[(std::path::PathBuf, u32)],
) -> String {
    let f = |s: &str, max: usize| {
        if s.is_empty() {
            "unavailable".to_string()
        } else {
            one_line(s, max)
        }
    };
    let mut o = String::new();
    let mut line = |t: String| {
        o.push_str(&t);
        o.push('\n');
    };
    line(format!(
        "session {}  agent {}  provider {}  model {}",
        f(&st.session_id, 80),
        f(&st.agent_id, 80),
        f(&st.provider, 40),
        f(&st.model, 80)
    ));
    line(format!(
        "records {}  runs {}  status {}",
        st.records,
        runs.len(),
        runs.last().map_or("no_runs", |r| r.status)
    ));
    if writer_live {
        line("NOTE another process holds this session's lock: a run is in progress; statuses are as of this read and the tail may be in flux".into());
    } else {
        if let Some(t) = &st.torn_tail {
            line(format!(
                "WARNING torn journal tail at byte {} ({} bytes){}; the next run preserves and repairs it",
                t.offset,
                t.bytes,
                if t.possible_tool_attempt { ", possibly a tool attempt" } else { "" }
            ));
        }
        if st.unterminated_tail {
            line("NOTE the last record lacks its newline terminator".into());
        }
    }
    for (p, m) in loose {
        line(format!(
            "WARNING state {} has loose permissions {m:04o}",
            one_line(&p.to_string_lossy(), 200)
        ));
    }
    for (i, r) in runs.iter().enumerate() {
        line(String::new());
        let reason = match r.reason.as_deref() {
            None => String::new(),
            // Older journals kept provider error prose in `reason`; show the kind only.
            Some(x) if x.starts_with("provider error (") => format!(
                ": {}",
                one_line(&x[..x.find(')').map_or(x.len(), |e| e + 1)], 80)
            ),
            Some(x) => format!(": {}", one_line(x, 200)),
        };
        line(format!(
            "run {}/{} {}  {} (recorded {}{reason}){}",
            i + 1,
            runs.len(),
            f(&r.run_id, 80),
            r.status.to_uppercase(),
            f(&r.engine_status, 40),
            if r.legacy_no_admission_record {
                "  [legacy journal: no admission record]"
            } else {
                ""
            }
        ));
        if !r.unknown_effect_attempts.is_empty() {
            line(format!(
                "  WARNING {} tool attempt(s) with UNKNOWN effect (interrupted, never replayed): {}. Inspect the real state, then resume with --ack-interrupted <attempt_id>.",
                r.unknown_effect_attempts.len(),
                r.unknown_effect_attempts.iter().map(|a| one_line(a, 80)).collect::<Vec<_>>().join(", ")
            ));
        }
        if let Some(d) = &r.provider_failure {
            line(format!(
                "  provider failure: request #{} stage {} kind {}{}{}",
                d.request_ordinal,
                one_line(&d.stage, 60),
                one_line(&d.kind, 60),
                d.http_status
                    .map(|h| format!(" HTTP {h}"))
                    .unwrap_or_default(),
                d.check_id
                    .as_deref()
                    .map(|c| format!(" (before_stop check {})", one_line(c, 80)))
                    .unwrap_or_default()
            ));
            // `detail` is not printed: journals from builds before the error
            // body was withheld can hold (redacted) provider text there. The
            // JSON `show` keeps the bounded value.
            if !d.detail.is_empty() {
                line("    (bounded detail text: see `show` JSON)".into());
            }
        }
        if let Some(c) = &r.context_limit {
            line(format!(
                "  context limit: turn {} request {} > max {} message-content bytes; NOT sent (system {}, newest user {}, unanswered tool results {} = {} bytes, other {}; {} older message(s) / {} bytes elided first)",
                c.turn, c.request_bytes, c.max_context_bytes, c.system_bytes, c.latest_user_bytes,
                c.trailing_tool_results, c.trailing_tool_bytes, c.other_bytes, c.elided_messages, c.elided_bytes
            ));
            line(format!("    remedy: {}", one_line(&c.remedy, 400)));
        }
        if r.tool_outcomes.is_empty() {
            line("  tools: none recorded".into());
            continue;
        }
        let truncated = r.tool_outcomes.iter().filter(|t| t.truncated).count();
        line(format!(
            "  tools: {} result(s){}",
            r.tool_outcomes.len(),
            if truncated > 0 {
                format!(", {truncated} TRUNCATED at the output limit")
            } else {
                String::new()
            }
        ));
        line(format!(
            "  {:>3}  {:<36}  {:<32}  {:<16}  {:<12}  {}",
            "#", "attempt", "provider call", "tool", "status", "truncated"
        ));
        for (n, t) in r
            .tool_outcomes
            .iter()
            .take(SHOW_HUMAN_MAX_TOOLS)
            .enumerate()
        {
            line(format!(
                "  {:>3}  {:<36}  {:<32}  {:<16}  {:<12}  {}{}",
                n + 1,
                f(&t.attempt_id, 36),
                f(&t.call_id, 64),
                f(&t.tool, 64),
                f(&t.status, 12),
                if t.truncated { "TRUNCATED" } else { "no" },
                t.check_id
                    .as_deref()
                    .map(|c| format!("  (before_stop check {})", one_line(c, 40)))
                    .unwrap_or_default()
            ));
        }
        if r.tool_outcomes.len() > SHOW_HUMAN_MAX_TOOLS {
            line(format!(
                "  … {} more (the JSON `show` lists every result)",
                r.tool_outcomes.len() - SHOW_HUMAN_MAX_TOOLS
            ));
        }
    }
    if !st.dangling.is_empty() {
        line(String::new());
        line("interrupted attempts (effect UNKNOWN):".into());
        for d in st.dangling.iter().take(SHOW_HUMAN_MAX_TOOLS) {
            line(format!(
                "  {}  call {}  tool {}  run {}{}",
                f(&d.attempt_id, 36),
                f(&d.call_id, 64),
                f(&d.name, 64),
                f(&d.run_id, 36),
                if d.from_torn_tail {
                    "  (inferred from a torn tail)"
                } else {
                    ""
                }
            ));
        }
    }
    o
}

/// The most informative line of a tool result for a one-line summary.
fn result_summary(name: &str, output: &str) -> String {
    let lines = output.lines().count();
    let key = if name == "run_command" {
        // The status line (exit / timeout / signal); else the first line
        // (a refusal before the command ran).
        output
            .lines()
            .take(6)
            .find(|l| {
                l.starts_with("exit: ")
                    || l.starts_with("timed out")
                    || l.starts_with("killed by")
                    || l.starts_with("exit status")
            })
            .or_else(|| output.lines().next())
            .unwrap_or("")
            .to_string()
    } else {
        output.lines().next().unwrap_or("").to_string()
    };
    let mut k = one_line(&key, 160);
    if lines > 1 {
        k.push_str(&format!(" (+{} lines)", lines - 1));
    }
    k
}

impl EventSink for TextSink {
    fn emit(&self, env: &Envelope) {
        match &env.event {
            Event::GoalStatus { goal_id, disposition, reason } => {
                say!("[goal] {goal_id} {disposition:?}: {}", reason.as_deref().unwrap_or("no new work"))
            }

            Event::ChildProgress { parent_attempt, task_id, child_session, status, .. } =>
                say!("[delegate] attempt={parent_attempt} task={task_id} child={child_session} status={status}"),
            Event::SessionStarted {
                agent_id,
                model,
                resumed,
                ..
            } => say!("[session] {} agent={agent_id} model={model}{}",
                env.session_id,
                if *resumed { " (resumed)" } else { "" }
            ),
            Event::McpServer { report } => {
                say!("[mcp] {} ({} {}) tools listed={} initially exposed={} deferred={}",
                    report.server,
                    report.transport,
                    report.protocol_version,
                    report.tools_listed,
                    report.tools_exposed.len(),
                    report.tools_deferred.len()
                );
                if let Some(issue) = report.catalog_issue {
                    say!("[mcp] {}: {issue}", report.server);
                }
                for note in report.schema_limit_notes().take(3) {
                    say!("{note}");
                }
            }
            Event::SkillsDiscovered {
                skills,
                diagnostics,
            } => say!("[skills] {} available, {} skipped",
                skills.len(),
                diagnostics.len()
            ),
            Event::StatePermissionsLoose { path, mode } => {
                say!("[warning] state {path} has loose permissions {mode}")
            }
            Event::GrantsChanged { .. } => say!("[grants] changed (recorded)"),
            Event::InstructionsChanged { .. } => {
                say!("[instructions] changed (recorded)")
            }
            Event::ModelRequest { turn, .. } => {
                self.streamed.store(false, Ordering::SeqCst);
                say!("[model] turn {turn} …");
            }
            Event::AssistantDelta { text } => {
                self.streamed.store(true, Ordering::SeqCst);
                eprint!("{}", terminal_safe(text, true));
                let _ = std::io::stderr().flush();
            }
            Event::ModelResponse { tool_calls, .. } => {
                if self.streamed.load(Ordering::SeqCst) {
                    eprintln!();
                }
                *self.pending_calls.lock().unwrap() = *tool_calls;
            }
            Event::AssistantMessage { content } => {
                let calls = *self.pending_calls.lock().unwrap();
                if calls > 0 && !self.streamed.load(Ordering::SeqCst) {
                    if let Some(c) = content.as_deref().filter(|c| !c.trim().is_empty()) {
                        say!("[assistant] {}", one_line(c, 400));
                    }
                }
            }
            Event::ToolAttempt {
                name, arguments, ..
            } => say!("[tool] {name} {}", args_summary(name, arguments)),
            Event::ToolApproval {
                name,
                decision,
                source,
                ..
            } => say!("[approval] {name}: {decision} ({source})"),
            Event::ToolDenied { name, reason, .. } => {
                say!("[denied] {name}: {}", one_line(reason, 300))
            }
            Event::ToolInterrupted { name, reason, .. } => {
                say!("[interrupted] {name}: {reason} (effect unknown)")
            }
            Event::ToolResult {
                name,
                status,
                output,
                truncated,
                ..
            } => {
                if let Some(line) = tool_result_line(name, status, output, *truncated) {
                    say!("{line}");
                }
            }
            Event::Error { code, message } => say!("[error] {code}: {message}"),
            Event::AutoCompaction {
                status,
                reason,
                before_bytes,
                threshold_bytes,
                selection,
            } => {
                let detail = match (selection, reason) {
                    (Some(s), _) => format!(
                        "covered {} original messages (chain {})",
                        s.covered_messages, s.chain_length
                    ),
                    (None, Some(r)) => r.clone(),
                    (None, None) => String::new(),
                };
                say!("[compaction] auto {status}: history {before_bytes} > {threshold_bytes} bytes; {detail}")
            }
            Event::ContextCompacted {
                elided_messages,
                elided_bytes,
                ..
            } => say!("[context] {elided_messages} older tool results elided from the request ({elided_bytes} bytes; kept in the journal)"
            ),
            Event::RunFinished {
                status,
                reason,
                final_text,
                ..
            } => {
                if let Some(t) = final_text {
                    // stdout always carries the final answer. When it was
                    // already streamed to the same terminal, only end the line.
                    // SAFETY: isatty on standard descriptors.
                    let same_tty = unsafe { libc::isatty(1) == 1 && libc::isatty(2) == 1 };
                    if self.streamed.load(Ordering::SeqCst) && same_tty {
                        println!();
                    } else {
                        println!("{}", terminal_safe(t, true));
                    }
                }
                say!("[{status}] session={} {}",
                    env.session_id,
                    reason.clone().unwrap_or_default()
                );
            }
            _ => {}
        }
    }
}

/// Asks on the controlling terminal (`/dev/tty`), never on stdin, so piped
/// task input cannot answer an approval. No terminal = denied (fail closed).
/// `a` approves the tool for the rest of this process (one chat), recorded
/// with source `tty_always`.
pub struct TtyApprover {
    always: Mutex<BTreeSet<String>>,
    chat_input_gate: Option<Arc<Mutex<()>>>,
}

impl TtyApprover {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            always: Mutex::new(BTreeSet::new()),
            chat_input_gate: None,
        })
    }

    /// Coordinate with the chat stdin reader before claiming the controlling
    /// terminal. Approvals still only come from /dev/tty, never a pipe.
    pub fn with_chat_input_gate(gate: Arc<Mutex<()>>) -> Arc<Self> {
        Arc::new(Self {
            always: Mutex::new(BTreeSet::new()),
            chat_input_gate: Some(gate),
        })
    }
}

enum Answer {
    Yes,
    No,
    Always,
    NoTty(String),
    Cancelled,
    StopRequested,
}

/// Characters of rendered arguments an approval may show. Anything longer is
/// DENIED without asking: nobody approves what they could not see.
pub const MAX_APPROVAL_DISPLAY: usize = 8192;

/// The complete, terminal-safe rendering of a request's arguments (pretty
/// JSON: every `run_command` argv element on its own line, escapes visible),
/// or the reason it cannot be shown in full.
pub fn approval_details(req: &ApprovalRequest) -> Result<String, String> {
    let pretty = if req.tool == crate::workspace_edit::TOOL {
        let files = req.arguments["files"]
            .as_array()
            .ok_or("The edit review is unavailable")?;
        let mut text =
            String::from("Each file is changed individually. Recovery is saved locally.\n");
        for file in files {
            text.push('\n');
            text.push_str(
                file["diff"]
                    .as_str()
                    .ok_or("The edit review is unavailable")?,
            );
        }
        text
    } else {
        serde_json::to_string_pretty(&req.arguments).unwrap_or_else(|_| req.arguments.to_string())
    };
    let shown = terminal_safe(&pretty, true);
    let n = shown.chars().count();
    if n > MAX_APPROVAL_DISPLAY {
        return Err(format!(
            "the arguments are {n} characters when shown safely; at most {MAX_APPROVAL_DISPLAY} can be displayed for an informed approval, so the request is denied without asking"
        ));
    }
    Ok(shown
        .lines()
        .map(|l| format!("    {l}\n"))
        .collect::<String>())
}

/// Ask on the controlling terminal. Order matters: the request is written
/// and DRAINED (visible), then input queued before that point (typeahead,
/// the rest of a pasted block) is counted and DISCARDED, and only then is the
/// question written and an answer read. Failure to establish that boundary
/// (not a terminal, drain/flush error) denies (fail closed).
fn ask_tty(details: &str, stop: &AtomicBool, chat: bool, allow_always: bool) -> Answer {
    use std::os::fd::AsRawFd;
    let mut tty = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    {
        Ok(t) => t,
        Err(e) => return Answer::NoTty(e.to_string()),
    };
    let fd = tty.as_raw_fd();
    // SAFETY: isatty/tcdrain/ioctl/tcflush on a descriptor we own.
    if unsafe { libc::isatty(fd) } != 1 {
        return Answer::NoTty("/dev/tty is not a terminal".into());
    }
    if tty
        .write_all(details.as_bytes())
        .and_then(|_| tty.flush())
        .is_err()
        || unsafe { libc::tcdrain(fd) } != 0
    {
        return Answer::NoTty(format!(
            "could not show the request: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut pending: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int.
    if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut pending) } != 0 {
        pending = 0;
    }
    // SAFETY: as above.
    if unsafe { libc::tcflush(fd, libc::TCIFLUSH) } != 0 {
        return Answer::NoTty(format!(
            "could not discard earlier terminal input: {}",
            std::io::Error::last_os_error()
        ));
    }
    if pending > 0 {
        let _ = writeln!(
            tty,
            "  ({pending} bytes typed before this request were discarded; answer below)"
        );
    }
    if chat {
        let _ = tty.write_all(b"  type /stop to cancel the turn\n");
    }
    let hint: &[u8] = if allow_always {
        b"  allow? [y]es / [N]o / [a]lways for this tool in this session: "
    } else {
        b"  apply this review? [y]es / [N]o: "
    };
    let _ = tty.write_all(hint);
    let _ = tty.flush();
    let mut line = Vec::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = tty.write_all(b"\n");
            return Answer::Cancelled;
        }
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; bounded timeout so `stop` is re-checked.
        let r = unsafe { libc::poll(&mut p, 1, 200) };
        if r <= 0 {
            continue;
        }
        let mut b = [0u8; 1];
        // SAFETY: reading one byte into a valid buffer from an open fd.
        let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), 1) };
        if n <= 0 {
            return Answer::NoTty("terminal closed".into());
        }
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
    }
    if chat && String::from_utf8_lossy(&line).trim() == "/stop" {
        return Answer::StopRequested;
    }
    match String::from_utf8_lossy(&line)
        .trim()
        .to_lowercase()
        .as_str()
    {
        "y" | "yes" => Answer::Yes,
        "a" | "always" if allow_always => Answer::Always,
        _ => Answer::No,
    }
}

#[async_trait]
impl Approver for TtyApprover {
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision {
        let allow_always = req.tool != crate::workspace_edit::TOOL;
        if allow_always && self.always.lock().unwrap().contains(&req.tool) {
            return ApprovalDecision::Allow {
                source: "tty_always".into(),
            };
        }
        let header = format!(
            "\n[approve?] {} {}\n  effect: {}\n  complete arguments:\n",
            terminal_safe(&req.tool, false),
            args_summary(&req.tool, &req.arguments),
            req.effect,
        );
        let details = match approval_details(req) {
            Ok(d) => format!("{header}{d}"),
            Err(reason) => {
                if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
                    let _ = writeln!(tty, "{header}    [not shown: {reason}]");
                }
                return ApprovalDecision::Deny {
                    source: "tty".into(),
                    reason,
                };
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let gate = self.chat_input_gate.clone();
        let h = tokio::task::spawn_blocking(move || {
            let _reader = gate.as_ref().map(|g| g.lock().unwrap());
            ask_tty(&details, &s2, gate.is_some(), allow_always)
        });
        let ans = tokio::select! {
            r = h => r.unwrap_or(Answer::NoTty("approval prompt failed".into())),
            _ = cancel.cancelled() => {
                stop.store(true, Ordering::SeqCst);
                Answer::Cancelled
            }
        };
        match ans {
            Answer::Yes => ApprovalDecision::Allow {
                source: "tty".into(),
            },
            Answer::Always => {
                self.always.lock().unwrap().insert(req.tool.clone());
                ApprovalDecision::Allow {
                    source: "tty_always".into(),
                }
            }
            Answer::No => ApprovalDecision::Deny {
                source: "tty".into(),
                reason: "rejected by the operator at the terminal".into(),
            },
            Answer::NoTty(why) => ApprovalDecision::Deny {
                source: "no_tty".into(),
                reason: format!(
                    "approval needed but no terminal is available ({why}); denied (fail closed)"
                ),
            },
            Answer::StopRequested => {
                eprintln!("[cancelling the current turn]");
                cancel.cancel();
                ApprovalDecision::Cancelled {
                    source: "tty".into(),
                }
            }
            Answer::Cancelled => ApprovalDecision::Cancelled {
                source: "tty".into(),
            },
        }
    }
}
