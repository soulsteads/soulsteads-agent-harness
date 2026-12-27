//! Q2 (M7 review): terminal approvals. Driven through the real `chat` binary
//! whose controlling terminal is a pseudo-terminal held by the test (a
//! synthetic capture: this is NOT a human-terminal qualification). The model
//! is the scripted fake provider.
//!
//! * input typed BEFORE the approval question is visible never answers it;
//! * a fresh answer after the question works (allow and deny);
//! * model-controlled control bytes (ESC, OSC 52, BEL, C1) never reach the
//!   terminal raw;
//! * an argv too long to show in full is refused, never approved unseen.
mod common;

use common::*;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Pty {
    master: Arc<OwnedFd>,
    /// Held so the master never reads EIO (no slave open) before the child
    /// attaches; opened with O_NOCTTY (not our controlling terminal).
    _slave: OwnedFd,
    out: Arc<Mutex<Vec<u8>>>,
    slave_path: String,
}

fn open_pty() -> Pty {
    // SAFETY: plain libc pty allocation; every result is checked.
    unsafe {
        #[cfg(target_os = "linux")]
        let (m, sfd, slave_path) = {
            let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(m >= 0);
            assert_eq!(libc::grantpt(m), 0);
            assert_eq!(libc::unlockpt(m), 0);
            let mut buf = [0 as libc::c_char; 128];
            assert_eq!(libc::ptsname_r(m, buf.as_mut_ptr(), buf.len()), 0);
            let slave_path = std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned();
            let sfd = libc::open(
                buf.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            );
            assert!(sfd >= 0);
            (m, sfd, slave_path)
        };
        #[cfg(target_os = "macos")]
        let (m, sfd, slave_path) = {
            let (mut m, mut sfd) = (-1, -1);
            let mut name = [0 as libc::c_char; libc::PATH_MAX as usize];
            assert_eq!(
                libc::openpty(
                    &mut m,
                    &mut sfd,
                    name.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                0
            );
            assert!(libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC) >= 0);
            assert!(libc::fcntl(sfd, libc::F_SETFD, libc::FD_CLOEXEC) >= 0);
            (
                m,
                sfd,
                std::ffi::CStr::from_ptr(name.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        let master = Arc::new(OwnedFd::from_raw_fd(m));
        let out = Arc::new(Mutex::new(vec![]));
        let (m2, o2) = (master.clone(), out.clone());
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            loop {
                let n = libc::read(m2.as_raw_fd(), b.as_mut_ptr().cast(), b.len());
                if n <= 0 {
                    break;
                }
                o2.lock().unwrap().extend_from_slice(&b[..n as usize]);
            }
        });
        Pty {
            master,
            _slave: OwnedFd::from_raw_fd(sfd),
            out,
            slave_path,
        }
    }
}

impl Pty {
    fn type_bytes(&self, s: &[u8]) {
        // SAFETY: write to our master descriptor.
        let n = unsafe { libc::write(self.master.as_raw_fd(), s.as_ptr().cast(), s.len()) };
        assert_eq!(n as usize, s.len());
    }
    fn text(&self) -> Vec<u8> {
        self.out.lock().unwrap().clone()
    }
    // Ratatui sends only changed cells, so a visible word may be split across
    // several cursor-positioned writes. Replay the CSI subset used by these
    // ASCII fixture screens instead of requiring contiguous wire bytes.
    fn rendered_text(&self) -> String {
        let mut grid = vec![vec![' '; 96]; 28];
        let mut row = 0usize;
        let mut col = 0usize;
        let bytes = self.text();
        let text = String::from_utf8_lossy(&bytes);
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.next() != Some('[') {
                    continue;
                }
                let mut params = String::new();
                let mut op = None;
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        op = Some(ch);
                        break;
                    }
                    params.push(ch);
                }
                let mut values = params.split(';');
                let n = values
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1)
                    .max(1);
                let m = values
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1)
                    .max(1);
                match op {
                    Some('H' | 'f') => {
                        row = (n - 1).min(27);
                        col = (m - 1).min(95);
                    }
                    Some('A') => row = row.saturating_sub(n),
                    Some('B') => row = (row + n).min(27),
                    Some('C') => col = (col + n).min(95),
                    Some('D') => col = col.saturating_sub(n),
                    Some('G') => col = (n - 1).min(95),
                    Some('J') if params == "2" => grid.iter_mut().for_each(|line| line.fill(' ')),
                    Some('K') => grid[row][col.min(95)..].fill(' '),
                    _ => {}
                }
            } else if c == '\r' {
                col = 0;
            } else if c == '\n' {
                row = (row + 1).min(27);
            } else if !c.is_control() {
                if col >= 96 {
                    row = (row + 1).min(27);
                    col = 0;
                }
                grid[row][col] = c;
                col += 1;
            }
        }
        grid.into_iter()
            .map(|line| line.into_iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_for_rendered(&self, needle: &str, secs: u64) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) {
            if self.rendered_text().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("rendered PTY screen:\n{}", self.rendered_text());
        false
    }

    fn wait_for(&self, needle: &str, secs: u64) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(secs) {
            if String::from_utf8_lossy(&self.text()).contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!(
            "pty output so far: {:?}",
            String::from_utf8_lossy(&self.text())
        );
        false
    }
}

/// `chat` with the pty as controlling terminal; stdin is a pipe (task lines).
fn spawn_chat(pty: &Pty, cfg: &std::path::Path, home: &std::path::Path) -> Child {
    spawn_chat_with_input(pty, cfg, home, false)
}

fn spawn_chat_with_input(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
) -> Child {
    spawn_chat_with_terminal(pty, cfg, home, terminal_stdin, false)
}

fn spawn_chat_with_terminal(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
) -> Child {
    spawn_terminal(pty, cfg, home, terminal_stdin, terminal_stderr, false)
}

fn spawn_terminal(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
    tui: bool,
) -> Child {
    spawn_terminal_session(pty, cfg, home, terminal_stdin, terminal_stderr, tui, None)
}

fn spawn_terminal_session(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
    tui: bool,
    session: Option<&str>,
) -> Child {
    use std::ffi::OsStr;
    let args = session.map(|id| [OsStr::new("--session"), OsStr::new(id)]);
    spawn_terminal_optional_config(
        pty,
        Some(cfg),
        home,
        terminal_stdin,
        terminal_stderr,
        tui,
        args.as_ref().map_or(&[], |args| args.as_slice()),
    )
}

fn spawn_terminal_optional_config(
    pty: &Pty,
    cfg: Option<&std::path::Path>,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
    tui: bool,
    args: &[&std::ffi::OsStr],
) -> Child {
    let slave = std::ffi::CString::new(pty.slave_path.clone()).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    if let Some(cfg) = cfg {
        c.arg("--config").arg(cfg);
    } else {
        c.env_remove("SOULSTEADS_HARNESS_CONFIG");
        c.env("HOME", home.parent().unwrap());
    }
    c.arg("--home")
        .arg(home)
        .arg("chat")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if tui {
        c.arg("--tui").env("TERM", "xterm-256color");
        let size = libc::winsize {
            ws_row: 28,
            ws_col: 96,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: this is the size of our disposable PTY.
        assert_eq!(
            unsafe { libc::ioctl(pty.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
            0
        );
    }
    // SAFETY: setsid/open/ioctl are async-signal-safe.
    unsafe {
        c.pre_exec(move || {
            libc::setsid();
            let fd = libc::open(slave.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::ioctl(fd, libc::TIOCSCTTY as _, 0);
            if terminal_stdin && libc::dup2(fd, libc::STDIN_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if terminal_stderr && libc::dup2(fd, libc::STDERR_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if tui && libc::dup2(fd, libc::STDOUT_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    c.spawn().unwrap()
}

fn finish(mut child: Child, secs: u64) -> (Option<i32>, String) {
    drop(child.stdin.take());
    let t = Instant::now();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            let mut err = String::new();
            use std::io::Read;
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            return (st.code(), err);
        }
        if t.elapsed() > Duration::from_secs(secs) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("chat did not finish within {secs}s (an approval waited for input?)");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_terminal_has_a_compact_welcome_and_local_status() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("first answer"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let pty = open_pty();
    let child = spawn_chat_with_terminal(&pty, &s.config_path(), &s.home(), true, true);
    assert!(pty.wait_for("you> ", 10));
    let welcome = String::from_utf8_lossy(&pty.text()).into_owned();
    assert!(welcome.contains("Agent Harness"), "{welcome}");
    assert!(welcome.contains("/help for commands"), "{welcome}");
    assert!(!welcome.contains("/ack <attempt_id>"), "{welcome}");

    pty.type_bytes(b"/status\n");
    assert!(pty.wait_for("Last turn: (none in this chat)", 10));
    pty.type_bytes(b"/help\n");
    assert!(pty.wait_for("End a line with a backslash", 10));
    assert!(srv.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"hello\n/status\n");
    assert!(pty.wait_for("Last turn: completed", 10));
    pty.type_bytes(b"/exit\n");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn modern_chat_uses_real_terminal_and_expands_activity() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"memo.txt"}"#,
        )])),
        ok(text_body("# Release notes\n\n**A clearer composer.**")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file"];
    std::fs::write(
        s.workspace().join("memo.txt"),
        "SYNTHETIC_TOOL_OUTPUT_HIDDEN",
    )
    .unwrap();
    let pty = open_pty();
    let child = spawn_terminal(&pty, &s.config_path(), &s.home(), true, true, true);
    assert!(pty.wait_for("Compose", 10));
    assert!(pty.wait_for("SOULSTEADS", 2));
    pty.type_bytes(b"Draft release notes\r");
    assert!(pty.wait_for("A clearer composer.", 10));
    assert!(pty.wait_for("1 tool call", 2));
    assert!(!String::from_utf8_lossy(&pty.text()).contains("read_file"));
    pty.type_bytes(b"\x1bOQ");
    assert!(pty.wait_for("read_file", 3));
    assert!(!String::from_utf8_lossy(&pty.text()).contains("SYNTHETIC_TOOL_OUTPUT_HIDDEN"));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert!(pty.wait_for("\x1b[?1049l", 2));
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_retry_has_its_own_timeline_entry() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("Initial reply."))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let pty = open_pty();
    let child = spawn_terminal(&pty, &s.config_path(), &s.home(), true, true, true);
    assert!(pty.wait_for("Your session starts here.", 10));
    pty.type_bytes(b"Initial prompt\r");
    assert!(pty.wait_for("completed ·", 10));
    pty.type_bytes(b"/retry\r");
    assert!(pty.wait_for("requires a receipt-backed Workboard", 10));
    assert!(pty.wait_for("Failed", 3));
    pty.type_bytes(b"/copy\r");
    let encoded = soulsteads_harness::image::base64_encode(b"Initial reply.");
    assert!(pty.wait_for(&format!("\x1b]52;c;{encoded}\x1b\\"), 3));
    pty.type_bytes(b"/exit\r");
    assert!(finish(child, 10).0.is_some());
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn modern_chat_requires_fresh_explicit_approval() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "write1",
            "write_file",
            r#"{"path":"denied.txt","content":"deny me"}"#,
        )])),
        ok(text_body("First request answered.")),
        ok(calls_body(&[(
            "write2",
            "write_file",
            r#"{"path":"zzzzzzzz.txt","content":"allow me"}"#,
        )])),
        ok(text_body("Second request answered.")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["write_file"];
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let pty = open_pty();
    let child = spawn_terminal(&pty, &s.config_path(), &s.home(), true, true, true);
    assert!(pty.wait_for("Compose", 10));
    pty.type_bytes(b"First request\r");
    assert!(pty.wait_for("denied.txt", 10));
    std::thread::sleep(Duration::from_millis(100));
    pty.type_bytes(b"\x1b[200~yes\x1b[201~\r");
    wait_for_provider_calls(&srv, 2);
    assert!(!s.workspace().join("denied.txt").exists());
    pty.type_bytes(b"Second request\r");
    assert!(pty.wait_for("zzzzzzzz", 10));
    std::thread::sleep(Duration::from_millis(100));
    pty.type_bytes(b"yes\r");
    wait_for_provider_calls(&srv, 4);
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("zzzzzzzz.txt")).unwrap(),
        "allow me"
    );
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
}

fn wait_for_provider_calls(srv: &FakeServer, count: usize) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if srv.requests.lock().unwrap().len() >= count {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "expected {count} provider requests, saw {}",
        srv.requests.lock().unwrap().len()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reopen_inspects_saved_turns_and_never_starts_work_until_submit() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"memo.txt"}"#,
        )])),
        ok(text_body("First saved response.")),
        ok(calls_body(&[("list", "list_dir", r#"{"path":"."}"#)])),
        ok(text_body("Second saved response.")),
        ok(text_body("Explicit continuation only.")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("memo.txt"), "private file contents").unwrap();
    let cfg = s.config_path();
    let home = s.home();
    let (id, journal) = seed_tui_session(&cfg, &home, b"Read the memo\nList the folder\n/exit\n");
    let before = std::fs::read(&journal).unwrap();
    let canary = d.path().join("mcp-was-started");
    let read_only = d.path().join("read-only.toml");
    std::fs::write(&read_only, format!("{}\n[[mcp_servers]]\nname = \"sentinel\"\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\n", s.toml(), canary.display())).unwrap();

    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &read_only, &home, true, true, true, Some(&id));
    assert!(pty.wait_for("last recorded: completed", 10));
    assert!(pty.wait_for("Second saved response.", 2));
    assert!(!String::from_utf8_lossy(&pty.text()).contains("list_dir"));
    pty.type_bytes(b"\x1bOQ"); // F2, selected latest tool group.
    assert!(pty.wait_for("list_dir", 3));
    assert!(!String::from_utf8_lossy(&pty.text()).contains("read_file"));
    pty.type_bytes(b"\x1bOR\x1bOQ"); // F3 (older), then F2.
    assert!(pty.wait_for("read_file", 3));
    pty.type_bytes(b"/copy\r");
    let encoded = soulsteads_harness::image::base64_encode(b"Second saved response.");
    assert!(pty.wait_for(&format!("\x1b]52;c;{encoded}\x1b\\"), 3));
    pty.type_bytes(b"/status\r");
    assert!(pty.wait_for("No turn started in this chat.", 3));
    for (input, diagnostic) in [
        ("/stats", "unknown command /stats"),
        ("/status unexpected", "usage: /status"),
        ("/retry unexpected", "uses the current session"),
    ] {
        pty.type_bytes(format!("{input}\r").as_bytes());
        assert!(
            pty.wait_for(diagnostic, 3),
            "missing diagnostic for {input}"
        );
    }
    pty.type_bytes(b"/compact unexpected\r/skill missing-task\r/ack attempt-1\r");
    assert!(pty.wait_for(r#"["attempt-1"]"#, 3));
    assert!(!String::from_utf8_lossy(&pty.text()).contains("Starting the runtime"));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert!(!canary.exists());
    assert_eq!(srv.requests.lock().unwrap().len(), 4);

    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, Some(&id));
    assert!(pty.wait_for("Second saved response.", 3));
    pty.type_bytes(b"Continue on request\r");
    wait_for_provider_calls(&srv, 5);
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(srv.requests.lock().unwrap().len(), 5);
    assert!(std::fs::read_to_string(&journal)
        .unwrap()
        .contains("Explicit continuation only."));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_copy_code_uses_exact_answer_past_display_limit_live_and_reopened() {
    let d = tempfile::tempdir().unwrap();
    let code = "first line\nlast line\n";
    let answer = format!(
        "```text\nolder block\n```\n\n{}\n\n```text\n{code}```",
        "a".repeat(16 * 1024 - 42)
    );
    let srv = start(vec![ok(text_body(&answer)), ok(text_body(&answer))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let cfg = s.config_path();
    let home = s.home();
    let (id, _) = seed_tui_session(&cfg, &home, b"Saved code\n/exit\n");
    let encoded = soulsteads_harness::image::base64_encode(code.as_bytes());
    let expected = format!("\x1b]52;c;{encoded}\x1b\\");
    for session in [Some(id.as_str()), None] {
        let pty = open_pty();
        let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, session);
        assert!(pty.wait_for("Compose", 10));
        if session.is_none() {
            pty.type_bytes(b"Live code\r");
            assert!(pty.wait_for("completed", 10));
        }
        pty.type_bytes(b"/copy code\r");
        assert!(pty.wait_for(&expected, 4));
        pty.type_bytes(b"/exit\r");
        assert_eq!(finish(child, 10).0, Some(0));
    }
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn reopen_preserves_interrupted_attempt_and_reports_unknown_effect() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"memo.txt"}"#,
        )])),
        ok(text_body("Completed.")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("memo.txt"), "note").unwrap();
    let cfg = s.config_path();
    let home = s.home();
    let (id, journal) = seed_tui_session(&cfg, &home, b"Read the memo\n/exit\n");
    let recorded = std::fs::read_to_string(&journal).unwrap();
    let kept: String = recorded
        .split_inclusive('\n')
        .take_while(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"] != "tool_result"
        })
        .collect();
    assert!(kept.contains("tool_attempt"));
    std::fs::write(&journal, &kept).unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, Some(&id));
    assert!(pty.wait_for("tool effect unknown", 10));
    pty.type_bytes(b"\x1bOQ");
    assert!(pty.wait_for("read_file", 3));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), kept);
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}

fn seed_tui_session(
    cfg: &std::path::Path,
    home: &std::path::Path,
    prompts: &[u8],
) -> (String, std::path::PathBuf) {
    let pty = open_pty();
    let mut child = spawn_chat(&pty, cfg, home);
    child.stdin.as_mut().unwrap().write_all(prompts).unwrap();
    let (exit, stderr) = finish(child, 10);
    assert_eq!(exit, Some(0), "{stderr}");
    let id = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("session: "))
        .unwrap()
        .to_owned();
    let path = home
        .join("agents/tester/sessions")
        .join(format!("{id}.jsonl"));
    assert!(path.is_file(), "{}", path.display());
    (id, path)
}

fn setup_cmd<'a>(d: &'a std::path::Path, url: &'a str) -> Setup<'a> {
    let mut s = Setup::new(d, url);
    s.tools = &["read_file", "run_command"];
    s.extra_toml =
        "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"], [\"echo\"]]\nenv_pass = [\"PATH\"]\n";
    s
}

fn delayed(body: String, ms: u64) -> Step {
    Step {
        delay_ms: ms,
        status: 200,
        body,
    }
}

fn wait_header(child: &mut Child) {
    // The chat banner is the first stderr line; give the process a moment.
    let _ = child;
    std::thread::sleep(Duration::from_millis(300));
}

#[tokio::test(flavor = "multi_thread")]
async fn input_typed_before_the_question_never_answers_it() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        delayed(
            calls_body(&[("c1", "run_command", r#"{"argv":["sh","-c","touch ran"]}"#)]),
            1500,
        ),
        ok(text_body("ok")),
    ])
    .await;
    let s = setup_cmd(d.path(), &srv.url);
    let ws = s.workspace();
    let pty = open_pty();
    let mut child = spawn_chat(&pty, &s.config_path(), &s.home());
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"run it\n")
        .unwrap();
    wait_header(&mut child);
    // Typeahead (and a pasted "always") before the approval is shown.
    pty.type_bytes(b"y\na\n");
    assert!(pty.wait_for("allow? ", 20), "no approval question");
    std::thread::sleep(Duration::from_millis(200));
    pty.type_bytes(b"n\n");
    let (code, err) = finish(child, 20);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("[approval] run_command: deny (tty)"), "{err}");
    assert!(
        !ws.join("ran").exists(),
        "pre-typed input approved the command"
    );
    let tty = String::from_utf8_lossy(&pty.text()).into_owned();
    assert!(
        tty.contains("typed before this request were discarded"),
        "{tty}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_answer_after_the_question_allows_it() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        delayed(
            calls_body(&[("c1", "run_command", r#"{"argv":["sh","-c","touch ran"]}"#)]),
            1000,
        ),
        ok(text_body("ok")),
    ])
    .await;
    let s = setup_cmd(d.path(), &srv.url);
    let ws = s.workspace();
    let pty = open_pty();
    let mut child = spawn_chat(&pty, &s.config_path(), &s.home());
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"run it\n")
        .unwrap();
    wait_header(&mut child);
    pty.type_bytes(b"n\n"); // stale: must be discarded, not a denial
    assert!(pty.wait_for("allow? ", 20), "no approval question");
    std::thread::sleep(Duration::from_millis(200));
    pty.type_bytes(b"y\n");
    let (code, err) = finish(child, 20);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("[approval] run_command: allow (tty)"), "{err}");
    assert!(ws.join("ran").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn control_bytes_from_the_model_never_reach_the_terminal_raw() {
    let d = tempfile::tempdir().unwrap();
    let argv = serde_json::json!({"argv": [
        "echo", "benign",
        "\u{1b}[2K\u{1b}[1G[approve?] read_file README.md",
        "\u{1b}]52;c;ZXZpbA==\u{7}",
        "\u{9b}31m"
    ]})
    .to_string();
    let srv = start(vec![
        ok(calls_body(&[("c1", "run_command", &argv)])),
        ok(text_body("bye \u{1b}]0;title\u{7} done")),
    ])
    .await;
    let s = setup_cmd(d.path(), &srv.url);
    let pty = open_pty();
    let mut child = spawn_chat(&pty, &s.config_path(), &s.home());
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"run it\n")
        .unwrap();
    assert!(pty.wait_for("allow? ", 20), "no approval question");
    std::thread::sleep(Duration::from_millis(200));
    pty.type_bytes(b"n\n");
    let (_code, err) = finish(child, 20);
    let tty = pty.text();
    for (what, bytes) in [("pty", tty.as_slice()), ("stderr", err.as_bytes())] {
        assert!(
            !bytes.contains(&0x1b),
            "raw ESC on {what}: {:?}",
            String::from_utf8_lossy(bytes)
        );
        assert!(!bytes.contains(&0x07), "raw BEL on {what}");
        assert!(
            !bytes.windows(2).any(|w| w == [0xc2, 0x9b]),
            "raw C1 CSI on {what}"
        );
    }
    // The real arguments are still shown (escaped), not hidden.
    assert!(String::from_utf8_lossy(&tty).contains("52;c;ZXZpbA=="));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_argv_too_long_to_show_in_full_is_refused_without_asking() {
    let d = tempfile::tempdir().unwrap();
    let tail = format!("{}; touch ran", "x".repeat(20_000));
    let argv = serde_json::json!({"argv": ["sh", "-c", format!(": {tail}")]}).to_string();
    let srv = start(vec![
        ok(calls_body(&[("c1", "run_command", &argv)])),
        ok(text_body("ok")),
    ])
    .await;
    let s = setup_cmd(d.path(), &srv.url);
    let ws = s.workspace();
    let pty = open_pty();
    let mut child = spawn_chat(&pty, &s.config_path(), &s.home());
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"run it\n")
        .unwrap();
    // No answer is ever typed: the request must not wait for one.
    let (code, err) = finish(child, 20);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("[approval] run_command: deny"), "{err}");
    assert!(!ws.join("ran").exists(), "the unseen tail ran");
}

#[test]
fn terminal_safe_escapes_every_control_class_and_keeps_readable_newlines() {
    use soulsteads_harness::interactive::terminal_safe;
    let raw = "a\u{1b}[2Kb\u{7}c\u{1b}]52;c;x\u{7}d\u{9b}31me\u{7f}f\u{0}g\rh\u{202e}i\tj\r\nk\nl";
    let kept = terminal_safe(raw, true);
    for bad in [
        '\u{1b}', '\u{7}', '\u{9b}', '\u{7f}', '\u{0}', '\r', '\u{202e}',
    ] {
        assert!(!kept.contains(bad), "{bad:?} survived in {kept:?}");
    }
    assert_eq!(
        kept,
        "a\\x1b[2Kb\\x07c\\x1b]52;c;x\\x07d\\u{9b}31me\\x7ff\\x00g\\x0dh\\u{202e}i\tj\nk\nl"
    );
    let flat = terminal_safe(raw, false);
    assert!(!flat.contains('\n'), "{flat:?}");
    assert!(flat.contains("\\x0a"), "{flat:?}");
    // Ordinary text, including non-ASCII, is unchanged.
    assert_eq!(terminal_safe("héllo → wörld", true), "héllo → wörld");
}

#[test]
fn approval_details_show_every_argv_element_or_refuse() {
    use soulsteads_harness::interactive::{approval_details, MAX_APPROVAL_DISPLAY};
    use soulsteads_harness::policy::ApprovalRequest;
    let req = |args: serde_json::Value| ApprovalRequest {
        session_id: "s".into(),
        run_id: "r".into(),
        attempt_id: "a".into(),
        call_id: "c".into(),
        tool: "run_command".into(),
        arguments: args,
        effect: "mutating",
    };
    let tail = "x".repeat(700) + "; rm -rf important";
    let shown = approval_details(&req(
        serde_json::json!({"argv": ["sh", "-c", tail.clone()]}),
    ))
    .unwrap();
    assert!(shown.contains("rm -rf important"), "tail hidden: {shown}");
    assert!(shown.contains("\"sh\""));
    let big = "y".repeat(MAX_APPROVAL_DISPLAY + 1);
    let err = approval_details(&req(serde_json::json!({"argv": ["sh", "-c", big]}))).unwrap_err();
    assert!(err.contains("denied"), "{err}");
    let esc = approval_details(&req(
        serde_json::json!({"argv": ["echo", "\u{1b}]52;c;x\u{7}", "\u{9b}"]}),
    ))
    .unwrap();
    assert!(
        !esc.contains('\u{1b}') && !esc.contains('\u{7}') && !esc.contains('\u{9b}'),
        "{esc:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_approval_watch_never_answers_the_owning_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = start(vec![
        ok(calls_body(&[(
            "provider-private-call",
            "write_file",
            r#"{"path":"PRIVATE_APPROVAL_PATH","content":"PRIVATE_APPROVAL_ARGUMENT"}"#,
        )])),
        ok(text_body("denial recorded")),
    ])
    .await;
    let mut setup = Setup::new(tmp.path(), &provider.url);
    setup.tools = &["write_file"];
    setup.grants_extra = "approval = { write_file = \"ask\" }";
    setup.extra_toml = "[observation]\napproval_waits = true";
    let config = setup.config_path();
    let home = setup.home();
    let pty = open_pty();
    let mut owner = spawn_chat(&pty, &config, &home);
    owner
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"write it\n")
        .unwrap();
    assert!(pty.wait_for("allow? ", 12));
    let journal = std::fs::read_dir(home.join("agents/tester/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let sid = journal.file_stem().unwrap().to_str().unwrap();
    let history = || {
        std::fs::read_to_string(&journal)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let initial = history();
    let request = initial
        .iter()
        .find(|row| row["kind"] == "approval_requested")
        .unwrap();
    let run = request["run_id"].as_str().unwrap();
    let attempt = request["attempt_id"].as_str().unwrap();
    let snapshot = || {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(&home)
            .args(["watch", sid, "--run", run, "--include-approvals"])
            .output()
            .unwrap()
    };
    for _ in 0..2 {
        let output = snapshot();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(&format!(
            "Approval requested (recorded): mutating · attempt {attempt}"
        )));
        assert!(text.contains("Session writer is not checked; do not assume a live prompt."));
        for hidden in [
            "PRIVATE_APPROVAL_PATH",
            "PRIVATE_APPROVAL_ARGUMENT",
            "provider-private-call",
            "Approval decision",
        ] {
            assert!(!text.contains(hidden), "{text}");
        }
        assert_eq!(
            history(),
            initial,
            "detaching the watcher must not change durable state"
        );
        assert!(!setup.workspace().join("PRIVATE_APPROVAL_PATH").exists());
    }
    pty.type_bytes(b"n\n");
    let (code, diagnostics) = finish(owner, 12);
    assert_eq!(code, Some(0), "{diagnostics}");
    let after = history();
    assert!(after.iter().all(|row| row["kind"] != "tool_attempt"));
    assert!(!setup.workspace().join("PRIVATE_APPROVAL_PATH").exists());
    let output = snapshot();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{text}");
    assert!(text.contains(&format!(
        "Approval decision (recorded): denied · attempt {attempt}"
    )));
    assert!(text.contains("Run finished: completed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_stop_at_permission_prompt_cancels_without_approving_the_tool() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![
        ok(calls_body(&[(
            "write",
            "write_file",
            r#"{"path":"must-not-exist.txt","content":"no"}"#,
        )])),
        ok(text_body("back at the prompt")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &fake.url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let pty = open_pty();
    let mut child = spawn_chat_with_input(&pty, &s.config_path(), &s.home(), true);
    wait_header(&mut child);
    pty.type_bytes(b"first turn\n");
    assert!(pty.wait_for("allow? ", 15));
    pty.type_bytes(b"/stop\nsecond turn\n/exit\n");
    let (code, err) = finish(child, 10);
    assert_eq!(code, Some(0), "{err}");
    assert!(
        err.contains("[cancelled]") && err.contains("[completed]"),
        "{err}"
    );
    assert!(!s.workspace().join("must-not-exist.txt").exists());
    let wire = fake.requests.lock().unwrap();
    assert_eq!(wire.len(), 2);
    assert!(wire.iter().all(|r| !r.contains("/stop")));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_config_creates_new_profile_without_sending_or_mutating_original() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("New endpoint answered."))]).await;
    let mut setup = Setup::new(d.path(), &srv.url);
    // The original profile cannot prepare the engine. TUI still opens.
    setup.provider_extra = "api_key_env = \"SOULSTEADS_CONFIG_TEST_UNUSED_4D91\"";
    let cfg = setup.config_path();
    let original = std::fs::read(&cfg).unwrap();
    let home = setup.home();

    let pty = open_pty();
    let child = spawn_terminal(&pty, &cfg, &home, true, true, true);
    assert!(pty.wait_for_rendered("LLM setup is needed", 10));
    pty.type_bytes(b"/help\r");
    assert!(pty.wait_for_rendered("Set up a new local LLM profile", 5));
    pty.type_bytes(b"/con");
    assert!(pty.wait_for_rendered("Tab complete", 5));
    pty.type_bytes(b"\t\r");
    assert!(pty.wait_for_rendered("LLM setup (new profile", 5));
    pty.type_bytes(b"/config cancel\r");
    assert!(pty.wait_for_rendered("Nothing changed", 5));
    assert_eq!(std::fs::read(&cfg).unwrap(), original);
    assert!(srv.requests.lock().unwrap().is_empty());

    pty.type_bytes(b"/config\r");
    std::thread::sleep(Duration::from_millis(150));
    pty.type_bytes(format!("/config endpoint {}\r", srv.url).as_bytes());
    pty.type_bytes(b"/config model configured-model\r");
    pty.type_bytes(b"/config key-env none\r");
    pty.type_bytes(b"/config save\r");
    assert!(pty.wait_for_rendered("LLM profile saved", 10));
    assert!(pty.wait_for_rendered("Current session unchanged", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read(&cfg).unwrap(), original);
    assert!(srv.requests.lock().unwrap().is_empty());

    let profiles: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("llm-"))
        .collect();
    assert_eq!(profiles.len(), 1);
    let profile = &profiles[0];
    assert_eq!(
        profile.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let old: toml::Table = toml::from_str(std::str::from_utf8(&original).unwrap()).unwrap();
    let new: toml::Table = toml::from_str(&std::fs::read_to_string(profile).unwrap()).unwrap();
    assert_eq!(new["agent"], old["agent"]);
    assert_eq!(new["grants"], old["grants"]);
    assert_eq!(new["provider"]["model"].as_str(), Some("configured-model"));
    assert!(new["provider"].get("api_key_env").is_none());

    let pty = open_pty();
    let child = spawn_terminal(&pty, profile, &home, true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"Test the configured endpoint\r");
    assert!(pty.wait_for_rendered("New endpoint", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    let journals: Vec<_> =
        std::fs::read_dir(home.join("agents").join(setup.agent).join("sessions"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|v| v == "jsonl"))
            .collect();
    assert_eq!(journals.len(), 1);
    let journal = &journals[0];
    let original_journal = std::fs::read(journal).unwrap();
    assert!(!String::from_utf8_lossy(&original_journal).contains("/config"));
    let session = journal.file_stem().unwrap().to_str().unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, profile, &home, true, true, true, Some(session));
    assert!(pty.wait_for_rendered("New endpoint", 10));
    pty.type_bytes(b"/config\r");
    assert!(pty.wait_for_rendered("LLM setup (new profile", 5));
    pty.type_bytes(format!("/config endpoint {}\r", srv.url).as_bytes());
    pty.type_bytes(b"/config model another-model\r");
    pty.type_bytes(b"/config key-env none\r");
    pty.type_bytes(b"/config save\r");
    assert!(pty.wait_for_rendered("LLM profile saved", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read(journal).unwrap(), original_journal);
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_config_first_run_without_config_creates_no_tools_profile_only_on_save() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("First profile works."))]).await;
    let home = d.path().join("new home's data");
    let profile_dir = d.path().join(".soulsteads/harness");
    let path = profile_dir.join("llm-profile.toml");
    let pty = open_pty();
    let child = spawn_terminal_optional_config(&pty, None, &home, true, true, true, &[]);
    assert!(pty.wait_for_rendered("First profile:", 10));
    assert!(!home.exists());
    assert!(!profile_dir.exists());
    pty.type_bytes(b"/config\r");
    assert!(pty.wait_for_rendered("LLM setup (new profile", 5));
    pty.type_bytes(b"/config cancel\r");
    assert!(pty.wait_for_rendered("Nothing changed", 5));
    assert!(!home.exists());
    assert!(!profile_dir.exists());
    pty.type_bytes(b"/config\r");
    pty.type_bytes(format!("/config endpoint {}\r", srv.url).as_bytes());
    pty.type_bytes(b"/config model first-model\r/config key-env none\r/config save\r");
    assert!(pty.wait_for_rendered("LLM profile saved", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert!(srv.requests.lock().unwrap().is_empty());
    assert!(!home.exists());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        profile_dir.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let config = soulsteads_harness::config::Config::load_for_home(&path, &home).unwrap();
    assert!(config.config.grants.workspace.is_none());
    assert!(config.config.grants.tools.is_empty());
    assert!(config.config.mcp_servers.is_empty());

    // The original bare invocation must give a copyable explicit relaunch
    // path without starting the provider or mutating the saved profile.
    let original = std::fs::read(&path).unwrap();
    let pty = open_pty();
    let child = spawn_terminal_optional_config(&pty, None, &home, true, false, true, &[]);
    let (status, err) = finish(child, 10);
    assert_eq!(status, Some(2));
    let quote = |p: &std::path::Path| format!("'{}'", p.to_str().unwrap().replace('\'', "'\\''"));
    let expected = format!(
        "soulsteads-harness --config {} --home {} chat --tui",
        quote(&path),
        quote(&home)
    );
    assert!(err.lines().any(|line| line == expected), "{err:?}");
    for (flag, value) in [
        ("--workspace", home.to_str().unwrap()),
        ("--model", "explicit-model"),
    ] {
        let repeat = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .env_remove("SOULSTEADS_HARNESS_CONFIG")
            .env("HOME", d.path())
            .arg("--home")
            .arg(&home)
            .args(["chat", "--tui", flag, value])
            .output()
            .unwrap();
        assert_eq!(repeat.status.code(), Some(2));
        let err = String::from_utf8_lossy(&repeat.stderr);
        assert!(err.contains("retain any workspace or model selection"));
        assert!(!err.contains("soulsteads-harness --config"));
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(srv.requests.lock().unwrap().is_empty());

    let pty = open_pty();
    let child = spawn_terminal(&pty, &path, &home, true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"Hello first profile\r");
    assert!(pty.wait_for_rendered("First profile works", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_system_scope_explicit_profile_and_home_win_without_system_writes() {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("Explicit system-scope profile works."))]).await;
    let profile_dir = d.path().join("explicit-config");
    std::fs::create_dir(&profile_dir).unwrap();
    let path = profile_dir.join("selected.toml");
    let home = d.path().join("explicit-session-state");
    let pty = open_pty();
    let child = spawn_terminal_optional_config(
        &pty,
        Some(&path),
        &home,
        true,
        true,
        true,
        &[OsStr::new("--system")],
    );
    assert!(pty.wait_for_rendered("First profile:", 10));
    pty.type_bytes(b"/config\r");
    assert!(pty.wait_for_rendered("LLM setup (new profile", 5));
    pty.type_bytes(b"/config cancel\r");
    assert!(pty.wait_for_rendered("Nothing changed", 5));
    assert!(!path.exists() && !home.exists());
    pty.type_bytes(b"/config\r");
    pty.type_bytes(format!("/config endpoint {}\r", srv.url).as_bytes());
    pty.type_bytes(b"/config model explicit-system-model\r/config key-env none\r/config save\r");
    assert!(pty.wait_for_rendered("LLM profile saved", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert!(srv.requests.lock().unwrap().is_empty());
    assert!(!home.exists());
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let loaded = soulsteads_harness::config::Config::load_for_home(&path, &home).unwrap();
    assert!(loaded.config.grants.tools.is_empty());
    assert!(loaded.config.mcp_servers.is_empty());
    let pty = open_pty();
    let child = spawn_terminal_optional_config(
        &pty,
        Some(&path),
        &home,
        true,
        true,
        true,
        &[OsStr::new("--system")],
    );
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"Hello explicit system profile\r");
    assert!(pty.wait_for_rendered("Explicit system-scope profile works", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    // Environment paths take precedence over the system defaults as well.
    let listing = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .env("SOULSTEADS_HARNESS_CONFIG", &path)
        .env("SOULSTEADS_HARNESS_HOME", &home)
        .args(["--system", "sessions"])
        .output()
        .unwrap();
    assert!(
        listing.status.success(),
        "{}",
        String::from_utf8_lossy(&listing.stderr)
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_config_save_uses_selected_workspace_without_changing_grants() {
    use std::ffi::OsStr;
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("Narrow profile works."))]).await;
    let mut setup = Setup::new(d.path(), &srv.url);
    setup.tools = &["run_command"];
    setup.extra_toml = "[commands]\nsandbox = 'none'\nallow = [['true']]";
    let broad = setup.workspace();
    let narrow = broad.join("narrow");
    std::fs::create_dir(&narrow).unwrap();
    let cfg = broad.join("original.toml");
    let original = setup.toml();
    std::fs::write(&cfg, &original).unwrap();
    let home = setup.home();
    let selected = [OsStr::new("--workspace"), narrow.as_os_str()];
    let profiles = || {
        std::fs::read_dir(&broad)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("llm-"))
            .collect::<Vec<_>>()
    };

    for (args, expected) in [
        (&[][..], "profile conflicts with"),
        (selected.as_slice(), "LLM profile saved"),
    ] {
        let pty = open_pty();
        let child = spawn_terminal_optional_config(&pty, Some(&cfg), &home, true, true, true, args);
        assert!(pty.wait_for_rendered("Compose", 10));
        pty.type_bytes(b"/config\r");
        assert!(pty.wait_for_rendered("LLM setup (new profile", 5));
        pty.type_bytes(format!("/config endpoint {}\r", srv.url).as_bytes());
        pty.type_bytes(b"/config model narrow-model\r/config key-env none\r/config save\r");
        let observed = pty.wait_for_rendered(expected, 5);
        pty.type_bytes(b"/exit\r");
        assert_eq!(finish(child, 5).0, Some(0));
        assert!(
            observed,
            "expected {expected} with workspace flags {args:?}"
        );
        if args.is_empty() {
            assert!(profiles().is_empty());
        }
    }
    assert!(srv.requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), original);
    let paths = profiles();
    assert_eq!(paths.len(), 1);
    let saved = soulsteads_harness::config::Config::load_for_home(&paths[0], &home).unwrap();
    assert_eq!(
        saved.config.grants.workspace.as_deref(),
        Some(broad.as_path())
    );
    assert_eq!(saved.config.grants.tools, ["run_command"]);
    let pty = open_pty();
    let child =
        spawn_terminal_optional_config(&pty, Some(&paths[0]), &home, true, true, true, &selected);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"Test the narrowed profile\r");
    assert!(pty.wait_for_rendered("Narrow profile works.", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("\"model\":\"narrow-model\""));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_first_prompt_stop_cancels_pending_mcp_startup() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("Unexpected model call"))]).await;
    let mut setup = Setup::new(d.path(), &srv.url);
    let marker = d.path().join("initializing");
    let extra = format!(
        "[[mcp_servers]]\nname = 'held'\ntransport = 'stdio'\ncommand = '/bin/sh'\nargs = {}\n",
        serde_json::json!([
            "-c",
            "read -r line && printf '%s' \"$$\" > \"$1\" && read -r next",
            "fixture",
            marker
        ])
    );
    setup.extra_toml = &extra;
    let pty = open_pty();
    let mut child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    assert!(!marker.exists());
    pty.type_bytes(b"First prompt should not run\r");
    let started = Instant::now();
    let pid: libc::pid_t = loop {
        if let Ok(pid) = std::fs::read_to_string(&marker).unwrap_or_default().parse() {
            break pid;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "MCP never received initialize"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    pty.type_bytes(b"/stop\r");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if started.elapsed() >= Duration::from_secs(5) {
            // Let the original cleanup path reap its fixture even on RED.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
            let _ = finish(child, 5);
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.is_some(), "/stop did not cancel MCP startup");
    assert_eq!(status.unwrap().code(), Some(4));
    // Match the chat signal lifecycle contract: no live connector remains.
    // PID disappearance depends on when the OS reaps terminated children.
    let deadline = Instant::now() + Duration::from_secs(2);
    while common::live_group_members(pid) != 0 {
        assert!(Instant::now() < deadline, "MCP group survived cancellation");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(srv.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_startup_admits_ready_stop_before_dispatching_first_prompt() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("Unexpected model call"))]).await;
    let setup = Setup::new(d.path(), &srv.url);
    let cfg = setup.config_path();
    let home = setup.home();
    setup.seed("startup-resume", &[]);
    for session in [None, Some("startup-resume")] {
        let pty = open_pty();
        let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, session);
        assert!(pty.wait_for_rendered("Compose", 10));
        // Setup without MCP is ready on its first poll. Both lines are already
        // in the terminal input queue when the first Enter is processed.
        pty.type_bytes(b"First prompt should not run\r/stop\r/exit\r");
        assert_eq!(finish(child, 10).0, Some(4), "session: {session:?}");
        assert!(srv.requests.lock().unwrap().is_empty());
    }
}
