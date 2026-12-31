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
    dimensions: Mutex<(usize, usize)>,
}

fn open_pty() -> Pty {
    // SAFETY: plain libc pty allocation; every result is checked.
    unsafe {
        #[cfg(target_os = "linux")]
        let (m, sfd, slave_path) = {
            let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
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
            dimensions: Mutex::new((96, 28)),
        }
    }
}

// Drop kills and reaps a fixture child even when an assertion panics before
// finish. Dropping std::process::Child alone does neither.
struct PtyChild(Child);

impl std::ops::Deref for PtyChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for PtyChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        // SAFETY: try_wait has not reaped our child, so the PID is still ours.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Pty {
    fn resize(&self, columns: u16, rows: u16) {
        let size = libc::winsize {
            ws_col: columns,
            ws_row: rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        *self.dimensions.lock().unwrap() = (columns.into(), rows.into());
        self.out.lock().unwrap().clear();
        // SAFETY: the fixture owns this PTY and provides a complete winsize.
        assert_eq!(
            unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
            0
        );
    }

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
        let (width, height) = *self.dimensions.lock().unwrap();
        let mut grid = vec![vec![' '; width]; height];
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
                        row = (n - 1).min(height - 1);
                        col = (m - 1).min(width - 1);
                    }
                    Some('A') => row = row.saturating_sub(n),
                    Some('B') => row = (row + n).min(height - 1),
                    Some('C') => col = (col + n).min(width - 1),
                    Some('D') => col = col.saturating_sub(n),
                    Some('G') => col = (n - 1).min(width - 1),
                    Some('J') if params == "2" => grid.iter_mut().for_each(|line| line.fill(' ')),
                    Some('K') => grid[row][col.min(width - 1)..].fill(' '),
                    _ => {}
                }
            } else if c == '\r' {
                col = 0;
            } else if c == '\n' {
                row = (row + 1).min(height - 1);
            } else if !c.is_control() {
                if col >= width {
                    row = (row + 1).min(height - 1);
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
fn spawn_chat(pty: &Pty, cfg: &std::path::Path, home: &std::path::Path) -> PtyChild {
    spawn_chat_with_input(pty, cfg, home, false)
}

fn spawn_chat_with_input(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
) -> PtyChild {
    spawn_chat_with_terminal(pty, cfg, home, terminal_stdin, false)
}

fn spawn_chat_with_terminal(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
) -> PtyChild {
    spawn_terminal(pty, cfg, home, terminal_stdin, terminal_stderr, false)
}

fn spawn_terminal(
    pty: &Pty,
    cfg: &std::path::Path,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
    tui: bool,
) -> PtyChild {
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
) -> PtyChild {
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
) -> PtyChild {
    spawn_terminal_configured(
        pty,
        cfg,
        home,
        terminal_stdin,
        terminal_stderr,
        tui,
        args,
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_terminal_configured(
    pty: &Pty,
    cfg: Option<&std::path::Path>,
    home: &std::path::Path,
    terminal_stdin: bool,
    terminal_stderr: bool,
    tui: bool,
    args: &[&std::ffi::OsStr],
    configure: impl FnOnce(&mut Command),
) -> PtyChild {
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
    configure(&mut c);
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
    PtyChild(c.spawn().unwrap())
}

fn finish(mut child: PtyChild, secs: u64) -> (Option<i32>, String) {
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
async fn abandoned_pty_fixture_reaps_its_child() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![]).await;
    let setup = Setup::new(dir.path(), &server.url);
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 5));
    let pid = child.id() as libc::pid_t;
    drop(child);
    // SAFETY: null signal checks existence and does not change the target.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_explains_the_workspace_status_after_a_tool_free_turn() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Chat without tools."))]).await;
    let mut profile = Setup::new(dir.path(), &server.url);
    profile.tools = &[];
    let pty = open_pty();
    let child = spawn_terminal(
        &pty,
        &profile.config_path(),
        &profile.home(),
        true,
        true,
        true,
    );
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"hello\r");
    assert!(pty.wait_for_rendered("Chat without tools.", 5));
    assert!(pty.wait_for_rendered("No workspace granted", 3));
    pty.resize(42, 14);
    assert!(pty.wait_for_rendered("Ctrl-F find", 3));
    assert!(pty.rendered_text().contains("No workspace granted"));
    pty.resize(108, 30);
    assert!(pty.wait_for_rendered("F8 storage", 3));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_stashes_and_edits_without_executing_or_sending_draft_text() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Reviewed draft reply."))]).await;
    let profile = Setup::new(dir.path(), &server.url);
    let config = profile.config_path();
    let home = profile.home();
    let editor = dir.path().join("test draft editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\n[ \"$#\" = 1 ] || exit 9\nprintf 'DRAFT EDITOR READY\\n'\nread -r action\nprintf '/exit\\nReview this.\\n' > \"$1\"\n[ \"$action\" = save ]\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o700)).unwrap();
    let open = |pty: &Pty| {
        spawn_terminal_configured(
            pty,
            Some(&config),
            &home,
            true,
            true,
            true,
            &[],
            |command| {
                command.env("SOULSTEADS_HARNESS_EDITOR", &editor);
            },
        )
    };
    let menu = |pty: &Pty| {
        pty.type_bytes(b"\x1b[20~"); // F9
        assert!(pty.wait_for_rendered("Stash and clear the composer", 5));
    };

    let pty = open_pty();
    let child = open(&pty);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"Unsent original draft");
    menu(&pty);
    pty.type_bytes(b"s\r"); // Enter already in the input queue.
    assert!(pty.wait_for_rendered("Draft stashed", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    assert!(server.requests.lock().unwrap().is_empty());

    let pty = open_pty();
    let child = open(&pty);
    assert!(pty.wait_for_rendered("Compose", 5));
    menu(&pty);
    pty.type_bytes(b"r\r");
    assert!(pty.wait_for_rendered("Draft restored", 5));
    assert!(pty.wait_for_rendered("Unsent original draft", 5));
    menu(&pty);
    pty.type_bytes(b"s");
    assert!(pty.wait_for_rendered("A draft is already stashed", 5));
    assert!(pty.wait_for_rendered("Unsent original draft", 5));
    menu(&pty);
    pty.type_bytes(b"e");
    assert!(pty.wait_for("DRAFT EDITOR READY", 5));
    pty.type_bytes(b"cancel\r");
    assert!(pty.wait_for_rendered("Composer kept.", 5));
    assert!(pty.wait_for_rendered("Unsent original draft", 5));
    pty.out.lock().unwrap().clear();
    menu(&pty);
    pty.type_bytes(b"e");
    assert!(pty.wait_for("DRAFT EDITOR READY", 5));
    pty.type_bytes(b"save\r\r");
    assert!(pty.wait_for_rendered("Edited draft ready to review", 5));
    assert!(pty.wait_for_rendered("Review this.", 5));
    assert!(server.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Reviewed draft reply.", 5));

    menu(&pty);
    pty.type_bytes(b"dy");
    assert!(pty.wait_for_rendered("Delete the stashed draft", 5));
    pty.type_bytes(b"y");
    assert!(pty.wait_for_rendered("Stashed draft deleted", 5));
    menu(&pty);
    pty.type_bytes(b"r");
    assert!(pty.wait_for_rendered("There is no stashed draft", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"],
        "/exit\nReview this.\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_escape_cancels_active_work_and_keeps_an_unsent_draft() {
    let directory = tempfile::tempdir().unwrap();
    let server = start(vec![
        Step {
            delay_ms: 10_000,
            ..ok(text_body("Late reply from cancelled turn"))
        },
        ok(text_body("Reply to the preserved draft")),
    ])
    .await;
    let setup = Setup::new(directory.path(), &server.url);
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"Hold the first turn\r");
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.requests.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "the first provider request did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pty.type_bytes(b"Keep this unsent draft");
    assert!(pty.wait_for_rendered("Keep this unsent draft", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("cancelling the current turn", 3));
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Reply to the preserved draft", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("Keep this unsent draft"));
    assert!(requests.iter().all(|request| !request.contains("/stop")));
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
async fn tui_tool_browser_filters_and_jumps_without_sending_the_draft() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("missing", "read_file", r#"{"path":"private-argument.txt"}"#),
            ("list", "list_dir", r#"{"path":"."}"#),
        ])),
        ok(text_body("Finished looking.")),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    std::fs::write(setup.workspace().join("private-output.txt"), "hidden").unwrap();
    let pty = open_pty();
    let child = spawn_terminal_configured(
        &pty,
        Some(&setup.config_path()),
        &setup.home(),
        true,
        true,
        true,
        &[],
        |command| {
            command
                .env_remove("NO_COLOR")
                .env_remove("SOULSTEADS_HARNESS_NO_EMOJI");
        },
    );
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"Check the files\r");
    assert!(pty.wait_for_rendered("Finished looking.", 10));
    assert!(pty.wait_for_rendered("1 to review", 5));
    assert!(pty.wait_for_rendered("tokens (partial)", 5));
    assert!(pty.wait_for("38;2;", 5));
    pty.type_bytes(b"Keep my draft\x1bOP"); // F1
    assert!(pty.wait_for_rendered("Chat help", 5));
    // Wait for the help footer so the old composer has finished clearing.
    assert!(pty.wait_for_rendered("PgUp/PgDn · Esc", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Keep my draft", 5));
    pty.type_bytes(b"\x1b[15~"); // F5
    assert!(pty.wait_for_rendered("All 1/2", 5));
    assert!(pty.wait_for_rendered("list_dir", 5));
    assert!(pty.wait_for("📄", 5));
    pty.type_bytes(b"\t");
    assert!(pty.wait_for_rendered("Issues 1/1", 5));
    assert!(pty.wait_for_rendered("read_file", 5));
    pty.type_bytes(b"ERROR\r");
    assert!(pty.wait_for_rendered("Keep my draft", 5));
    assert!(pty.wait_for_rendered("read_file", 5));
    assert!(pty.wait_for_rendered("error", 5));
    pty.type_bytes(b"\x01\x0b/t");
    assert!(pty.wait_for_rendered("/timeline", 5));
    assert!(pty.wait_for_rendered("/tools", 5));
    pty.type_bytes(b"\tLiSt\r");
    assert!(pty.wait_for_rendered("All 1/1", 5));
    assert!(pty.wait_for_rendered("list_dir", 5));
    assert!(pty.wait_for_rendered("Enter jump", 5));
    assert!(
        !pty.rendered_text().contains("read_file"),
        "{}",
        pty.rendered_text()
    );
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let wire = String::from_utf8_lossy(&pty.text()).into_owned();
    assert!(!wire.contains("private-argument") && !wire.contains("private-output"));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_reopening_preserves_turn_usage_with_a_completion_check() {
    let dir = tempfile::tempdir().unwrap();
    let answer = "The fixture answer is ready.";
    let decision = r#"{"decision":"complete","reason":"answered","evidence":[{"ref":"final_message","claim":"contains the requested answer"}]}"#;
    let mut checker_reply: serde_json::Value = serde_json::from_str(&text_body(decision)).unwrap();
    checker_reply["usage"] = serde_json::json!({"prompt_tokens":30,"completion_tokens":7});
    let server = start(vec![ok(text_body(answer)), ok(checker_reply.to_string())]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &[];
    setup.extra_toml = "[hooks.before_stop]\nenabled = true\nprompt = \"Check the answer.\"\n";
    let config = setup.config_path();
    let home = setup.home();
    let pty = open_pty();
    let child = spawn_terminal(&pty, &config, &home, true, true, true);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"Give the fixture answer.\r");
    assert!(pty.wait_for_rendered(answer, 5));
    assert!(pty.wait_for_rendered("completed", 5));
    assert!(pty.wait_for_rendered("31 in / 8 out", 5));
    pty.type_bytes(b"/exit\r");
    let (exit, stderr) = finish(child, 5);
    assert_eq!(exit, Some(0), "{stderr}");

    let mut journals = std::fs::read_dir(home.join("agents/tester/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"));
    let journal = journals.next().unwrap();
    assert!(journals.next().is_none());
    let session = journal.file_stem().unwrap().to_str().unwrap();
    let saved = std::fs::read_to_string(&journal).unwrap();
    assert!(saved.lines().any(|line| {
        let record: serde_json::Value = serde_json::from_str(line).unwrap();
        record["kind"] == "model_usage"
            && record["check_id"].is_string()
            && record["prompt_tokens"] == 30
            && record["completion_tokens"] == 7
    }));
    assert_eq!(server.requests.lock().unwrap().len(), 2);

    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &config, &home, true, true, true, Some(session));
    assert!(pty.wait_for_rendered(answer, 5));
    assert!(pty.wait_for_rendered("31 in / 8 out", 5));
    pty.type_bytes(b"/exit\r");
    let (exit, stderr) = finish(child, 5);
    assert_eq!(exit, Some(0), "{stderr}");
    assert_eq!(std::fs::read_to_string(journal).unwrap(), saved);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_find_searches_restored_chat_without_sending_or_replacing_a_draft() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("First saved reply.")),
        ok(text_body("Latest [TRACE] reply.")),
        ok(text_body("Draft was sent explicitly.")),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    let profile = setup.config_path();
    let home = setup.home();
    let (session, journal) = seed_tui_session(
        &profile,
        &home,
        b"First [TRACE] prompt\nSecond prompt\n/exit\n",
    );
    let saved = std::fs::read(&journal).unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &profile, &home, true, true, true, Some(&session));
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.resize(42, 14);
    assert!(pty.wait_for_rendered("Ctrl-F find", 5));
    pty.type_bytes(b"/help\r");
    assert!(pty.wait_for_rendered("/find [text]", 5));
    assert!(pty.wait_for_rendered("/copy [code]", 5));
    // The bottom of the previous composer can still be visible mid-redraw.
    assert!(pty.wait_for_rendered("PgUp/PgDn · Esc", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Ctrl-F find", 5));

    pty.type_bytes(b"/find [tRaCe]\r");
    assert!(pty.wait_for_rendered("1/2", 5));
    assert!(pty.wait_for_rendered("[TRACE] reply.", 5));
    assert!(pty.wait_for_rendered("Esc close", 5));
    pty.type_bytes(b"\x1b[B");
    assert!(pty.wait_for_rendered("2/2", 5));
    assert!(pty.wait_for_rendered("[TRACE] prompt", 5));
    pty.type_bytes(b"\x1b[A");
    assert!(pty.wait_for_rendered("1/2", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));

    pty.type_bytes(b"Keep this unsent draft");
    // Escape and SIGWINCH can both be pending in the same input poll. No
    // additional keystroke should be required to reveal the unchanged draft.
    for _ in 0..6 {
        pty.type_bytes(b"\x06absent");
        assert!(pty.wait_for_rendered("No matching prompts", 5));
        pty.resize(28, 10);
        assert!(pty.wait_for_rendered("Find in transcript", 5));
        pty.resize(27, 9);
        assert!(pty.wait_for_rendered("Esc returns to chat", 5));
        pty.type_bytes(b"\x1b");
        pty.resize(42, 14);
        assert!(pty.wait_for_rendered("Keep this unsent draft", 5));
    }
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read(&journal).unwrap(), saved);

    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Draft was sent explicitly.", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].contains("Keep this unsent draft"));
    assert!(!requests[2].contains("find [tRaCe]") && !requests[2].contains("absent"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_escape_and_find_in_one_read_keep_the_query_local() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Unexpected model request"))]).await;
    let setup = Setup::new(dir.path(), &server.url);
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Ctrl-F find", 5));
    for from_help in [true, false] {
        if from_help {
            pty.type_bytes(b"/help\r");
            assert!(pty.wait_for_rendered("PgUp/PgDn · Esc", 5));
        } else {
            // Slash commands also accept leading whitespace.
            pty.type_bytes(b"  ");
        }
        // A terminal may deliver Escape and the next slash as Alt+/.
        pty.type_bytes(b"\x1b/find cobalt\r");
        assert!(pty.wait_for_rendered("Find: cobalt", 5));
        assert!(pty.wait_for_rendered("Esc close", 5));
        pty.type_bytes(b"\x1b");
        assert!(pty.wait_for_rendered("Ctrl-F find", 5));
    }
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(setup.engine().0.store.list().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_find_yields_to_a_new_approval_without_answering_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        Step {
            delay_ms: 900,
            ..ok(calls_body(&[(
                "write",
                "write_file",
                r#"{"path":"find-approval.txt","content":"should not be written"}"#,
            )]))
        },
        ok(text_body("The edit was declined.")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.grants_extra = r#"approval = { write_file = "ask" }"#;
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"Should I say yes?\r\x06yes");
    assert!(pty.wait_for_rendered("Find: yes", 5));
    assert!(pty.wait_for_rendered("Type yes, then Enter to allow once.", 10));
    pty.type_bytes(b"\x06\r");
    assert!(pty.wait_for_rendered("Find: yes", 5));
    assert!(!setup.workspace().join("find-approval.txt").exists());
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("The edit was declined.", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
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
    assert!(pty.wait_for_rendered("completed ·", 10));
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
    pty.type_bytes(b"/tools LIST\r");
    assert!(pty.wait_for_rendered("All 1/1", 5));
    assert!(pty.wait_for_rendered("list_dir", 5));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Compose", 5));
    assert!(pty.wait_for_rendered("tokens (partial)", 5));
    pty.type_bytes(b"/copy\r");
    let encoded = soulsteads_harness::image::base64_encode(b"Second saved response.");
    assert!(pty.wait_for(&format!("\x1b]52;c;{encoded}\x1b\\"), 3));
    pty.type_bytes(b"/status\r");
    assert!(pty.wait_for("No turn started in this chat.", 3));
    for (input, diagnostic) in [
        ("/stats", "unknown command /stats. Use /help."),
        ("/status unexpected", "usage: /status"),
        ("/retry unexpected", "uses the current session"),
    ] {
        pty.type_bytes(format!("{input}\r").as_bytes());
        assert!(
            pty.wait_for_rendered(diagnostic, 3),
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
    assert!(pty.wait_for_rendered("Explicit continuation only.", 5));
    pty.resize(42, 15);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/stats\r");
    assert!(pty.wait_for_rendered("unknown command /stats. Use /help.", 5));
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
    pty.type_bytes(b"\x1b[15~\t");
    assert!(pty.wait_for_rendered("Issues 1/1", 5));
    assert!(pty.wait_for_rendered("! effect unknown", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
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

#[tokio::test(flavor = "multi_thread")]
async fn tui_picker_resumes_and_switches_without_crossing_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("alpha answer")),
        ok(text_body("beta answer")),
        ok(text_body("alpha continued")),
        ok(text_body("standalone answer")),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    let cfg = setup.config_path();
    let home = setup.home();
    let (alpha, alpha_path) = seed_tui_session(&cfg, &home, b"alpha project\n/exit\n");
    let (beta, beta_path) = seed_tui_session(&cfg, &home, b"beta project\n/exit\n");
    let original_alpha = std::fs::read(&alpha_path).unwrap();
    let original_beta = std::fs::read(&beta_path).unwrap();

    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, None);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"unsent draft\x1b[17~");
    assert!(pty.wait_for_rendered("Saved sessions", 5));
    assert!(pty.wait_for_rendered("beta project", 5));
    pty.type_bytes(b"no matches");
    assert!(pty.wait_for_rendered("No matching sessions", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("unsent draft", 5));

    pty.resize(38, 14);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"\x1b[17~alpha");
    assert!(pty.wait_for_rendered("Filter: alpha", 5));
    assert!(pty.wait_for_rendered("alpha project", 5));
    assert!(!pty.rendered_text().contains("beta project"));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("alpha answer", 5));
    assert!(!pty.rendered_text().contains("unsent draft"));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read(&alpha_path).unwrap(), original_alpha);
    assert_eq!(std::fs::read(&beta_path).unwrap(), original_beta);
    pty.type_bytes(b"continue alpha\r");
    assert!(pty.wait_for_rendered("alpha continued", 10));
    pty.type_bytes(b"/ack queued-before-switch\r");
    assert!(pty.wait_for_rendered("will acknowledge", 5));

    pty.resize(110, 28);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(format!("/resume {beta}\r").as_bytes());
    assert!(pty.wait_for_rendered("beta answer", 5));
    assert!(!pty.rendered_text().contains("alpha continued"));
    assert!(pty.wait_for_rendered("Cleared queued input and acknowledgements", 5));
    pty.type_bytes(b"/resume missing-session\r");
    assert!(pty.wait_for_rendered("Could not open saved session", 5));
    assert!(pty.rendered_text().contains("beta answer"));
    pty.type_bytes(b"/new\r");
    assert!(pty.wait_for_rendered("New chat. Type a message", 5));
    assert!(!pty.rendered_text().contains("beta answer"));
    pty.type_bytes(b"fresh prompt\r");
    assert!(pty.wait_for_rendered("standalone answer", 10));
    pty.type_bytes(format!("/resume {alpha}\r").as_bytes());
    assert!(pty.wait_for_rendered("alpha continued", 5));
    assert!(!pty.rendered_text().contains("standalone answer"));
    pty.type_bytes(b"/exit\r");
    let (exit, stderr) = finish(child, 10);
    assert_eq!(exit, Some(0), "{stderr}");

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].contains("alpha project"));
    assert!(!requests[2].contains("beta project"));
    assert!(requests[3].contains("fresh prompt"));
    assert!(!requests[3].contains("alpha project"));
    assert!(!requests[3].contains("beta project"));
    assert_eq!(std::fs::read(beta_path).unwrap(), original_beta);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_model_continuation_requires_a_visible_review_and_an_explicit_next_prompt() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let initial = start(vec![ok(text_body("Copper answer"))]).await;
    let second = start(vec![ok(text_body("Maple answer"))]).await;
    let setup = Setup::new(dir.path(), &initial.url);
    let cfg = setup.config_path();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut other = Setup::new(dir.path(), &second.url);
    other.model = "next-model";
    let path = dir.path().join("alt.toml");
    std::fs::write(&path, other.toml()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let home = setup.home();
    let (id, journal) = seed_tui_session(&cfg, &home, b"Copper question\n/exit\n");
    let before = std::fs::read(&journal).unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, Some(&id));
    assert!(pty.wait_for_rendered("Copper answer", 10));
    for attempt in 0..3 {
        pty.type_bytes(b"/continue alt.toml\ryqueued\r");
        assert!(
            pty.wait_for_rendered("y creates child", 5),
            "{}",
            pty.rendered_text()
        );
        assert!(pty
            .rendered_text()
            .contains("2 messages including 0 tool results"));
        if attempt < 2 {
            pty.type_bytes(b"\x1b");
            assert!(pty.wait_for_rendered("Copper answer", 5));
            assert!(pty.wait_for_rendered("Enter send", 5));
            assert_eq!(setup.engine().0.store.list().unwrap().len(), 1);
        }
    }
    pty.resize(42, 14);
    assert!(pty.wait_for_rendered("Enlarge", 5));
    pty.type_bytes(b"y");
    pty.resize(96, 28);
    assert!(pty.wait_for_rendered("y creates child", 5));
    pty.type_bytes(b"\x1b[200~y\x1b[201~");
    std::thread::sleep(Duration::from_millis(100));
    assert!(pty.rendered_text().contains("y creates child"));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Copper answer", 5));
    // The answer can reappear before the old confirmation line is
    // erased. Wait for the chat controls below it before reopening.
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/continue alt.toml\r");
    assert!(pty.wait_for_rendered("y creates child", 5));
    std::fs::write(&path, format!("{}\n", other.toml())).unwrap();
    pty.type_bytes(b"y");
    assert!(
        pty.wait_for_rendered("profile changed", 5),
        "{}",
        pty.rendered_text()
    );
    assert_eq!(setup.engine().0.store.list().unwrap().len(), 1);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/continue alt.toml\r");
    assert!(pty.wait_for_rendered("y creates child", 5));
    pty.type_bytes(b"yqueued prompt\r");
    assert!(pty.wait_for_rendered("Opened child", 5));
    assert!(
        pty.wait_for_rendered("Model: next-model", 5),
        "{}",
        pty.rendered_text()
    );
    assert!(second.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"Explicit next request\r");
    assert!(pty.wait_for_rendered("Maple answer", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    let sent = second.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("Copper question") && sent[0].contains("Copper answer"));
    assert!(sent[0].contains("Explicit next request") && !sent[0].contains("queued"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_profile_picker_reviews_before_starting_a_separate_chat() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let initial = start(vec![
        ok(text_body("reply from initial")),
        ok(text_body("continued with saved model")),
    ])
    .await;
    let alternate = start(vec![ok(text_body("reply from alternate"))]).await;
    let setup = Setup::new(dir.path(), &initial.url);
    let cfg = setup.config_path();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let home = setup.home();
    let bytes = std::fs::read_to_string(&cfg).unwrap();
    let mut profile = bytes.parse::<toml::Table>().unwrap();
    profile["provider"]["base_url"] = alternate.url.clone().into();
    profile["provider"]["model"] = "alternate-review-model".into();
    profile["provider"]
        .as_table_mut()
        .unwrap()
        .insert("vision".into(), true.into());
    let path = dir.path().join("alternate.toml");
    std::fs::write(&path, toml::to_string(&profile).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut other_endpoint = profile.clone();
    other_endpoint["provider"]["model"] = "fake-model".into();
    let path = dir.path().join("other-endpoint.toml");
    std::fs::write(&path, toml::to_string(&other_endpoint).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut incompatible = profile;
    incompatible["agent"]["id"] = "unexpected-agent".into();
    incompatible["provider"]["model"] = "different-authority-model".into();
    let other = dir.path().join("different.toml");
    std::fs::write(&other, toml::to_string(&incompatible).unwrap()).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();

    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, None);
    assert!(pty.wait_for_rendered("Compose", 10));
    assert!(pty.wait_for_rendered("Model: fake-model", 5));
    pty.type_bytes(b"first private transcript\r");
    assert!(pty.wait_for_rendered("reply from initial", 10));
    pty.type_bytes(b"saved draft\x1b[18~");
    assert!(pty.wait_for_rendered("Saved model profiles", 5));
    pty.type_bytes(b"different-authority-model");
    assert!(pty.wait_for_rendered("No matching profiles", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("saved draft", 5));
    pty.resize(42, 16);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"\x01\x0b/mod");
    assert!(pty.wait_for_rendered("Review saved model profiles", 5));
    pty.type_bytes(b"\t\ralternate");
    assert!(pty.wait_for_rendered("alternate-review-model", 5));
    pty.type_bytes(b"\ryqueued\r");
    assert!(pty.wait_for_rendered("Review new chat", 5));
    assert!(pty.wait_for_rendered("Profile: alternate.toml", 5));
    let origin = |url: &str| {
        reqwest::Url::parse(url)
            .unwrap()
            .origin()
            .ascii_serialization()
    };
    assert!(pty.wait_for_rendered(&format!("From: {}", origin(&initial.url)), 5));
    assert!(pty.wait_for_rendered(&format!("Endpoint: {}", origin(&alternate.url)), 5));
    assert!(pty.wait_for_rendered("Vision off → on · Stream off", 5));
    assert!(pty.wait_for_rendered("Declared settings · same grants", 5));
    assert!(pty.wait_for_rendered("y starts fresh", 5));
    assert!(alternate.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"yqueued prompt\r");
    assert!(pty.wait_for_rendered("no work started", 5));
    assert!(pty.wait_for_rendered("Model: alternate-review-model", 5));
    assert!(!pty.rendered_text().contains("reply from initial"));
    assert!(alternate.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"second private transcript\r");
    assert!(pty.wait_for_rendered("reply from alternate", 10));
    pty.type_bytes(b"\x1b[17~first private");
    assert!(pty.wait_for_rendered("Saved sessions", 5));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Saved model: fake-model", 5));
    pty.type_bytes(b"held for saved model\r");
    assert!(pty.wait_for_rendered("held for saved model", 5));
    assert!(pty.wait_for_rendered("Choose this chat's saved model", 5));
    assert_eq!(initial.requests.lock().unwrap().len(), 1);
    assert_eq!(alternate.requests.lock().unwrap().len(), 1);
    pty.type_bytes(b"\x1b[18~other-endpoint\r");
    assert!(pty.wait_for_rendered("Review new chat", 5));
    assert!(pty.wait_for_rendered("Profile: other-endpoint.toml", 5));
    assert!(pty.wait_for_rendered("Same endpoint", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("held for saved model", 5));
    pty.type_bytes(b"\x1b[18~tester.toml\r");
    assert!(pty.wait_for_rendered("Review saved model", 5));
    assert!(pty.wait_for_rendered("Vision on → off · Stream off", 5));
    assert!(pty.wait_for_rendered("y uses saved model", 5));
    pty.type_bytes(b"y");
    assert!(pty.wait_for_rendered("Model: fake-model", 5));
    assert!(pty.wait_for_rendered("held for saved model", 5));
    assert_eq!(initial.requests.lock().unwrap().len(), 1);
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("continued with saved model", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    let first = initial.requests.lock().unwrap();
    let second = alternate.requests.lock().unwrap();
    assert_eq!((first.len(), second.len()), (2, 1));
    assert!(first[0].contains("first private transcript"));
    assert!(first[1].contains("first private transcript"));
    assert!(first[1].contains("held for saved model"));
    assert!(!first[1].contains("second private transcript"));
    assert!(second[0].contains("alternate-review-model"));
    assert!(second[0].contains("second private transcript"));
    assert!(!second[0].contains("first private transcript"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_resizing_guards_hidden_input_and_keeps_editing_and_scrolling_available() {
    let dir = tempfile::tempdir().unwrap();
    let report = std::iter::once("report start".to_owned())
        .chain((1..24).map(|i| format!("result line {i}")))
        .chain(std::iter::once("report end".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    let server = start(vec![ok(text_body(&report))]).await;
    let setup = Setup::new(dir.path(), &server.url);
    let profile = setup.config_path();
    let pty = open_pty();
    let child = spawn_terminal(&pty, &profile, &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));

    pty.resize(24, 8);
    assert!(pty.wait_for_rendered("Enlarge terminal", 5));
    pty.type_bytes(b"hidden submission\r");
    std::thread::sleep(Duration::from_millis(350));
    assert!(server.requests.lock().unwrap().is_empty());

    pty.resize(44, 16);
    assert!(pty.wait_for_rendered("Alt+Enter", 5));
    pty.type_bytes(b"firstX\x7f\x1b\r\x1b[200~second line\x1b[201~\r");
    assert!(pty.wait_for_rendered("report end", 10));
    pty.type_bytes(b"\x1b[5~\x1b[5~\x1b[5~\x1b[5~");
    assert!(pty.wait_for_rendered("Earlier", 5));
    assert!(pty.wait_for_rendered("report start", 5));
    pty.type_bytes(b"\x1b[6~\x1b[6~\x1b[6~\x1b[6~");
    assert!(pty.wait_for_rendered("report end", 5));
    pty.type_bytes(b"\x1b[5~\x1b[5~");
    assert!(pty.wait_for_rendered("Earlier", 5));
    pty.type_bytes(b"\x1b[1;5F"); // Ctrl-End
    assert!(pty.wait_for_rendered("report end", 5));
    pty.type_bytes(b"/exit\r");
    let (exit, stderr) = finish(child, 10);
    let requests = server.requests.lock().unwrap();
    assert_eq!(
        exit,
        Some(0),
        "{stderr}\nRequests: {requests:?}\n{}",
        pty.rendered_text()
    );
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].contains("first\\nsecond line"),
        "{}",
        requests[0]
    );
    assert!(!requests[0].contains("hidden submission"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_narrow_restored_session_shows_arguments_before_approval() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("seed transcript")),
        ok(calls_body(&[(
            "write",
            "write_file",
            r#"{"path":"narrow.txt","content":"verified"}"#,
        )])),
        ok(text_body("completed")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.grants_extra = r#"approval = { write_file = "ask" }"#;
    let profile = setup.config_path();
    let home = setup.home();
    let (session, _) = seed_tui_session(&profile, &home, b"previous turn\n/exit\n");
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &profile, &home, true, true, true, Some(&session));
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.resize(28, 10);
    assert!(pty.wait_for_rendered("Enter send", 5));
    pty.type_bytes(b"make the edit\r");
    assert!(pty.wait_for_rendered("Approval required", 10));
    assert!(pty.wait_for_rendered("write_file", 5));
    assert!(!pty.rendered_text().contains("Type yes"));
    assert!(!setup.workspace().join("narrow.txt").exists());
    for _ in 0..40 {
        if pty.rendered_text().contains("Type yes, then Enter.") {
            break;
        }
        pty.type_bytes(b"\x1b[6~");
        std::thread::sleep(Duration::from_millis(35));
    }
    assert!(pty.wait_for_rendered("Type yes, then Enter.", 5));
    pty.type_bytes(b"yes\r");
    assert!(pty.wait_for_rendered("completed", 10));
    pty.resize(96, 28);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join("narrow.txt")).unwrap(),
        "verified"
    );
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
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let srv = start(vec![
        ok(text_body("First profile works.")),
        ok(text_body("Reviewed restart works.")),
    ])
    .await;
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
    assert!(pty.wait_for_rendered("Review saved profile", 5));
    assert!(pty.wait_for_rendered(&srv.url, 5));
    assert!(pty.wait_for_rendered("Model: first-model", 5));
    assert!(srv.requests.lock().unwrap().is_empty());
    assert!(!home.exists());
    pty.type_bytes(b"/config start\r");
    assert!(pty.wait_for_rendered("Profile ready", 5));
    assert!(!home.exists());
    assert!(srv.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"Hello first profile\r");
    assert!(pty.wait_for_rendered("First profile works", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    assert_eq!(
        profile_dir.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let config = soulsteads_harness::config::Config::load_for_home(&path, &home).unwrap();
    assert!(config.config.grants.workspace.is_none());
    assert!(config.config.grants.tools.is_empty());
    assert!(config.config.mcp_servers.is_empty());

    // A noninteractive invocation still requires an explicit relaunch.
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
    assert_eq!(srv.requests.lock().unwrap().len(), 1);

    let pty = open_pty();
    let child = spawn_terminal_optional_config(
        &pty,
        None,
        &home,
        true,
        true,
        true,
        &[
            std::ffi::OsStr::new("--model"),
            std::ffi::OsStr::new("explicit-model"),
        ],
    );
    assert!(pty.wait_for_rendered("Review saved profile", 10));
    assert!(pty.wait_for_rendered("Model: explicit-model", 5));
    pty.resize(48, 16);
    assert!(pty.wait_for_rendered(&srv.url, 5));
    pty.type_bytes(b"/config cancel\r");
    assert!(pty.wait_for_rendered("Profile selection canceled", 5));
    pty.type_bytes(b"do not send this\r");
    assert!(pty.wait_for_rendered("Review the first profile", 5));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    pty.type_bytes(b"/config review\r");
    assert!(pty.wait_for_rendered("Review saved profile", 5));

    // A pending review is invalidated even by a mode change.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    pty.type_bytes(b"/config start\r");
    assert!(pty.wait_for_rendered("changed or became unsafe", 5));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    pty.type_bytes(b"/config review\r/status\r");
    assert!(pty.wait_for_rendered("No turn started in this chat", 5));
    let changed = String::from_utf8(original.clone())
        .unwrap()
        .replace("first-model", "changed-model");
    std::fs::write(&path, changed).unwrap();
    pty.type_bytes(b"/config start\r");
    assert!(pty.wait_for_rendered("The saved profile changed.", 5));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    std::fs::write(&path, &original).unwrap();

    pty.resize(112, 22);
    pty.type_bytes(b"/config review\r");
    assert!(pty.wait_for_rendered("Review saved profile", 5));
    pty.type_bytes(b"/config start\r");
    assert!(pty.wait_for_rendered("Profile ready", 5));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    pty.type_bytes(b"Hello reviewed restart\r");
    assert!(pty.wait_for_rendered("Reviewed restart works", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("first-model"));
    assert!(requests[1].contains("explicit-model"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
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

#[tokio::test(flavor = "multi_thread")]
async fn tui_reviews_every_fragment_of_a_file_before_writing_it_once() {
    let temp = tempfile::tempdir().unwrap();
    let args = r#"{"edits":[{"path":"a.txt","old_string":"end","new_string":"done"},{"path":"a.txt","old_string":"old","new_string":"new\nrow"}]}"#;
    let srv = start(vec![
        ok(calls_body(&[("request", "edit_files", args)])),
        ok(text_body("All edits complete")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &srv.url);
    s.tools = &["edit_files", "read_file"];
    let a = s.workspace().join("a.txt");
    let original = "before767\nλ old\tend after934";
    std::fs::write(&a, original).unwrap();
    let pty = open_pty();
    let child = spawn_terminal(&pty, &s.config_path(), &s.home(), true, true, true);
    pty.resize(112, 36);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"edit both parts\r");
    assert!(pty.wait_for_rendered("Review workspace edits", 5));
    assert!(pty.wait_for_rendered("Type yes", 5));
    let screen = pty.rendered_text();
    for row in [
        "part 1 of 2",
        "part 2 of 2",
        "- line 2, column 7",
        "+ line 3, column 5",
        r#"+ 3 | "done""#,
    ] {
        assert!(screen.contains(row), "missing {row} in {screen}");
    }
    assert!(!screen.contains("before767") && !screen.contains("after934"));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), original);
    assert!(!s.home().join("workspace-edits").exists());
    pty.type_bytes(b"yes\r");
    assert!(pty.wait_for_rendered("All edits complete", 5));
    assert_eq!(
        std::fs::read_to_string(&a).unwrap(),
        "before767\nλ new\nrow\tdone after934"
    );
    assert_eq!(std::fs::read_dir(s.workspace()).unwrap().count(), 2);
    pty.type_bytes(b"/agents\r");
    assert!(
        pty.wait_for_rendered("Enter related", 5),
        "{}",
        pty.rendered_text()
    );
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("File a.txt", 5));
    assert!(pty.rendered_text().contains("matches_edit"));
    assert!(!pty.rendered_text().contains("before767"));
    pty.resize(52, 16);
    assert!(pty.wait_for_rendered("Local comparison", 5));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("tool results", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_reviews_multi_file_edits_and_refuses_stale_or_unapproved_changes() {
    let temp = tempfile::tempdir().unwrap();
    let arguments = r#"{"edits":[{"path":"a.txt","old_string":"apple","new_string":"pear"},{"path":"b.txt","old_string":"berry","new_string":"plum"}]}"#;
    let srv = start(vec![
        ok(calls_body(&[("declined", "edit_files", arguments)])),
        ok(text_body("Declined round complete")),
        ok(calls_body(&[("stale", "edit_files", arguments)])),
        ok(text_body("Stale round complete")),
        ok(calls_body(&[("fresh", "edit_files", arguments)])),
        ok(text_body("Fresh round complete")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &srv.url);
    s.tools = &["edit_files"];
    let root = s.workspace();
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    std::fs::write(&a, "apple\n").unwrap();
    std::fs::write(&b, "berry\n").unwrap();
    std::fs::write(root.join("untouched"), "unchanged").unwrap();
    let cfg = s.config_path();
    let pty = open_pty();
    let child = spawn_terminal(&pty, &cfg, &s.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.resize(52, 16);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"request edit once\r");
    // Respond immediately when the title appears. The usual 20 ms polling
    // interval would hide a redraw that discards fresh input as typeahead.
    let start = Instant::now();
    loop {
        let raw = pty.text();
        if String::from_utf8_lossy(&raw).contains("Review workspace edits") {
            pty.type_bytes(b"\x1b");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{}",
            pty.rendered_text()
        );
        std::thread::yield_now();
    }
    assert!(pty.wait_for_rendered("Declined round complete", 5));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "apple\n");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "berry\n");
    assert!(!s.home().join("workspace-edits").exists());
    pty.type_bytes(b"request edit again\r");
    assert!(pty.wait_for_rendered("Review workspace edits", 5));
    std::fs::write(&b, "berry\nconcurrent edit\n").unwrap();
    for _ in 0..20 {
        if pty.rendered_text().contains("Type yes") {
            break;
        }
        pty.type_bytes(b"\x1b[6~");
        std::thread::sleep(Duration::from_millis(35));
    }
    assert!(pty.wait_for_rendered("Type yes", 5));
    pty.type_bytes(b"yes\r");
    assert!(pty.wait_for_rendered("Stale round complete", 5));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "apple\n");
    assert_eq!(
        std::fs::read_to_string(&b).unwrap(),
        "berry\nconcurrent edit\n"
    );
    assert!(!s.home().join("workspace-edits").exists());
    pty.resize(112, 26);
    assert!(pty.wait_for_rendered("F2 activity", 5));
    pty.type_bytes(b"review fresh source\r");
    assert!(pty.wait_for_rendered("Review workspace edits", 5));
    assert!(pty.wait_for_rendered("Type yes", 5));
    for row in [
        "line 1, column 1",
        r#"- 1 | "apple""#,
        r#"+ 1 | "pear""#,
        r#"- 1 | "berry""#,
        r#"+ 1 | "plum""#,
    ] {
        assert!(pty.wait_for_rendered(row, 5), "missing {row}");
    }
    pty.type_bytes(b"yes\r");
    assert!(pty.wait_for_rendered("Fresh round complete", 5));
    assert!(pty.wait_for_rendered("Workspace edit", 5));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "pear\n");
    assert_eq!(
        std::fs::read_to_string(&b).unwrap(),
        "plum\nconcurrent edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("untouched")).unwrap(),
        "unchanged"
    );
    let journals = std::fs::read_dir(s.home().join("agents/tester/sessions"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .collect::<Vec<_>>();
    assert_eq!(journals.len(), 1);
    let records = std::fs::read_to_string(journals[0].path()).unwrap();
    let effects = records
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["kind"] == "tool_attempt" && record["name"] == "edit_files")
        .count();
    assert_eq!(effects, 2);
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_excerpt_drops_typeahead_before_review_and_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Unexpected dispatch"))]).await;
    let setup = Setup::new(dir.path(), &server.url);
    std::fs::write(setup.workspace().join("sample"), "selection382").unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(
        &pty,
        &setup.config_path(),
        &setup.home(),
        true,
        true,
        true,
        None,
    );
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"/attach sample:1-1\ry\r");
    assert!(pty.wait_for_rendered("Review excerpt", 5));
    std::thread::sleep(Duration::from_millis(200));
    let visible = pty.rendered_text();
    assert!(
        visible.contains("y to draft") && !visible.contains("Excerpt in draft"),
        "{visible}"
    );
    assert!(server.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"y\r");
    assert!(pty.wait_for_rendered("Excerpt in draft", 5));
    std::thread::sleep(Duration::from_millis(200));
    assert!(pty.rendered_text().contains("selection382"));
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(!setup.home().join("agents/tester/sessions").exists());
    pty.type_bytes(b"\x03");
    let _ = finish(child, 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_excerpt_reviews_a_snapshot_before_inserting_an_unsent_draft() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Excerpt received"))]).await;
    let setup = Setup::new(dir.path(), &server.url);
    let file = setup.workspace().join("notes");
    std::fs::write(setup.workspace().join("long"), "review this ".repeat(95)).unwrap();
    std::fs::write(&file, "hidden-before\ncancelled412\nhidden-after").unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(
        &pty,
        &setup.config_path(),
        &setup.home(),
        true,
        true,
        true,
        None,
    );
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.resize(44, 16);
    pty.type_bytes(b"/attach long:1-1\r");
    assert!(pty.wait_for_rendered("PgDn to review", 5));
    pty.type_bytes(b"y");
    std::thread::sleep(Duration::from_millis(80));
    assert!(pty.rendered_text().contains("Review excerpt"));
    for _ in 0..8 {
        if pty.rendered_text().contains("y to draft") {
            break;
        }
        pty.type_bytes(b"\x1b[6~");
        std::thread::sleep(Duration::from_millis(65));
    }
    assert!(pty.wait_for_rendered("y to draft", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.resize(96, 28);
    pty.type_bytes(b"/attach notes:2-2\r");
    assert!(pty.wait_for_rendered("y to draft", 5));
    assert!(pty.wait_for_rendered("cancelled412", 5));
    let visible = pty.rendered_text();
    assert!(visible.contains("fake-model"));
    assert!(!visible.contains("hidden"));
    pty.type_bytes(b"\x1b[200~y\r\x1b[201~");
    std::thread::sleep(Duration::from_millis(80));
    assert!(pty.rendered_text().contains("Review excerpt"));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    assert!(server.requests.lock().unwrap().is_empty());
    // A partial redraw can show Compose with the previous review's footer.
    // Wait for this snapshot before changing the source or confirming it.
    std::fs::write(&file, "hidden-before\nselected418\nhidden-after").unwrap();
    pty.type_bytes(b"/attach notes:2-2\r");
    assert!(pty.wait_for_rendered("selected418", 5));
    assert!(pty.wait_for_rendered("y to draft", 5));
    std::fs::write(&file, "hidden-before\nchanged\nhidden-after").unwrap();
    pty.type_bytes(b"y");
    assert!(pty.wait_for_rendered("Excerpt in draft", 5));
    assert!(server.requests.lock().unwrap().is_empty());
    pty.type_bytes(b"Describe this selection\r");
    assert!(pty.wait_for_rendered("Excerpt received", 10));
    pty.type_bytes(b"/attach notes:2-2\r");
    assert!(pty.wait_for_rendered("y to draft", 5));
    assert!(pty.wait_for_rendered("changed", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    assert!(sent.contains("Describe this selection") && sent.contains("selected418"));
    assert!(
        !sent.contains("hidden-after")
            && !sent.contains("hidden-before")
            && !sent.contains("cancelled412")
            && !sent.contains("changed")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_timeline_forks_only_the_reviewed_turn_and_never_replays_work() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("Copper answer")),
        ok(text_body("Opal answer")),
        ok(text_body("Branch reply")),
        ok(text_body("Second branch reply")),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    let cfg = setup.config_path();
    let home = setup.home();
    let (id, journal) = seed_tui_session(&cfg, &home, b"Copper question\nOpal question\n/exit\n");
    let original = std::fs::read(&journal).unwrap();
    let count = || {
        std::fs::read_dir(journal.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|x| x == "jsonl"))
            .count()
    };
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, Some(&id));
    assert!(pty.wait_for_rendered("Opal answer", 10));
    pty.type_bytes(b"/timeline\r");
    assert!(pty.wait_for_rendered("Recent completed turns", 5));
    pty.type_bytes(b"Copper");
    assert!(pty.wait_for_rendered("Filter: Copper", 5));
    assert!(!pty.rendered_text().contains("Opal question"));
    pty.type_bytes(b"\ryqueued\r");
    assert!(pty.wait_for_rendered("Review fork", 5));
    pty.resize(25, 8);
    assert!(pty.wait_for_rendered("Enlarge terminal", 5));
    pty.type_bytes(b"y");
    std::thread::sleep(Duration::from_millis(100));
    pty.resize(100, 28);
    assert!(pty.wait_for_rendered("Review fork", 5));
    pty.type_bytes(b"\x1b[200~y\x1b[201~");
    std::thread::sleep(Duration::from_millis(100));
    assert!(pty.rendered_text().contains("Review fork"));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Opal answer", 5));
    assert_eq!(count(), 1);

    pty.type_bytes(b"/fork\r");
    assert!(pty.wait_for_rendered("Recent completed turns", 5));
    pty.type_bytes(b"\x1b[B\r");
    assert!(pty.wait_for_rendered("Prompt: Copper question", 5));
    assert!(pty.wait_for_rendered("y forks", 5));
    pty.type_bytes(b"yqueued prompt\r");
    assert!(pty.wait_for_rendered("Opened fork", 5));
    assert_eq!(count(), 2);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    pty.type_bytes(b"Continue branch\r");
    assert!(pty.wait_for_rendered("Branch reply", 10));
    pty.type_bytes(b"/timeline\r");
    assert!(pty.wait_for_rendered("Recent completed turns", 5));
    assert!(pty.rendered_text().contains("Continue branch"));
    assert!(!pty.rendered_text().contains("Copper question"));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("y forks", 5));
    pty.type_bytes(b"y");
    assert!(pty.wait_for_rendered("Opened fork", 5));
    assert_eq!(count(), 3);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
    pty.type_bytes(b"Continue again\r");
    assert!(pty.wait_for_rendered("Second branch reply", 10));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for request in &requests[2..] {
        assert!(request.contains("Copper question"));
        assert!(request.contains("Copper answer"));
        assert!(request.contains("Continue branch"));
        assert!(!request.contains("Opal"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_manages_project_sessions_without_a_provider_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Maple answer"))]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &[];
    let cfg = setup.config_path();
    let home = setup.home();
    let (id, journal) = seed_tui_session(&cfg, &home, b"Maple prompt\n/exit\n");
    let original = std::fs::read(&journal).unwrap();
    let pty = open_pty();
    let child = spawn_terminal_session(&pty, &cfg, &home, true, true, true, Some(&id));
    assert!(pty.wait_for_rendered("Maple answer", 10));
    pty.type_bytes(b"/rename Maple parent\r");
    assert!(pty.wait_for_rendered("Renamed session", 5));
    pty.type_bytes(b"/timeline\r");
    assert!(pty.wait_for_rendered("Recent completed turns", 5));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("y forks", 5));
    pty.type_bytes(b"y");
    assert!(pty.wait_for_rendered("Opened fork", 5));
    pty.type_bytes(b"/rename Maple branch\r");
    assert!(pty.wait_for_rendered("Renamed session", 5));
    pty.type_bytes(b"/parent\r");
    assert!(pty.wait_for_rendered("Maple answer", 5));
    pty.type_bytes(b"/branches\r");
    assert!(pty.wait_for_rendered("Maple branch", 5));
    assert!(!pty.rendered_text().contains("Maple parent"));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Opened saved session", 5));
    pty.type_bytes(b"/archive\r");
    assert!(pty.wait_for_rendered("Archived session", 5));
    pty.type_bytes(b"/sessions\r");
    assert!(pty.wait_for_rendered("Maple parent", 5));
    assert!(!pty.rendered_text().contains("Maple branch"));
    assert!(pty.wait_for_rendered("Enter open · Esc back", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/sessions archived\r");
    assert!(pty.wait_for_rendered("Archived · Maple branch", 5));
    assert!(pty.wait_for_rendered("Enter open · Esc back", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/restore\r");
    assert!(pty.wait_for_rendered("Restored session", 5));
    pty.type_bytes(b"/sessions\r");
    assert!(pty.wait_for_rendered("Maple branch", 5));
    assert!(pty.wait_for_rendered("Maple parent", 5));
    assert!(pty.wait_for_rendered("Enter open · Esc back", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(0));
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_separates_hermes_projects_even_without_project_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Fir answer"))]).await;
    let setup = Setup::new(dir.path(), &server.url);
    let cfg = dir.path().join("hermes.toml");
    let home = setup.home();
    for name in ["profile", "fir", "ivy"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    std::fs::write(dir.path().join("profile/SOUL.md"), "Assistant").unwrap();
    let select = |project: &str| {
        let text = format!(
            "[agent]\nid='tester'\n[agent.context]\nformat='hermes'\nroot='profile'\n\
             project='{project}'\n[provider]\nmodel='fake-model'\nbase_url='{}'\n",
            server.url,
        );
        std::fs::write(&cfg, text).unwrap();
    };
    select("fir");
    let (_, journal) = seed_tui_session(&cfg, &home, b"Fir notes\n/exit\n");
    let original = std::fs::read(&journal).unwrap();
    select("ivy");
    let pty = open_pty();
    let child = spawn_terminal(&pty, &cfg, &home, true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"/sessions\r");
    assert!(pty.wait_for_rendered("Enter open", 5));
    assert!(pty.rendered_text().contains("No saved sessions"));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/sessions all\r");
    assert!(pty.wait_for_rendered("Fir notes", 5));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Opened saved session", 5));
    pty.type_bytes(b"Continue in ivy\r");
    assert!(pty.wait_for_rendered("another project", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 10).0, Some(3));
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[path = "tty/questions.rs"]
mod questions;

#[tokio::test(flavor = "multi_thread")]
async fn tui_searches_saved_project_replies_locally_and_reopens_the_match() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("Cobalt [note] on Tuesday")),
        ok(text_body("Separate reply")),
        ok(text_body("Continued selected chat")),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    let cfg = setup.config_path();
    let home = setup.home();
    let (_, first) = seed_tui_session(&cfg, &home, b"Project Alpha\n/exit\n");
    let (_, second) = seed_tui_session(&cfg, &home, b"Project Beta\n/exit\n");
    let originals = [
        std::fs::read(&first).unwrap(),
        std::fs::read(&second).unwrap(),
    ];
    let pty = open_pty();
    let child = spawn_terminal(&pty, &cfg, &home, true, true, true);
    assert!(pty.wait_for_rendered("Compose", 8));
    pty.type_bytes(b"/history absent\r");
    assert!(pty.wait_for_rendered("No project matches", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.resize(42, 14);
    assert!(pty.wait_for_rendered("Ctrl-F find", 5));
    pty.type_bytes(b"/history [NoTe]\r");
    assert!(pty.wait_for_rendered("Project matches", 5));
    assert!(pty.wait_for_rendered("Cobalt [note]", 5));
    assert!(!pty.rendered_text().contains("Separate reply"));
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.resize(108, 30);
    assert!(pty.wait_for_rendered("Project Alpha", 5));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read(&first).unwrap(), originals[0]);
    assert_eq!(std::fs::read(&second).unwrap(), originals[1]);
    pty.type_bytes(b"Continue\r");
    assert!(pty.wait_for_rendered("Continued selected chat", 8));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].contains("Project Alpha"));
    assert!(!requests[2].contains("Project Beta") && !requests[2].contains("/history"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_can_draft_a_handoff_without_dispatch_or_replacing_the_composer() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &["a2a_send"];
    setup.extra_toml =
        "[a2a_peers.reviewer]\naddress='127.0.0.1:1'\ntoken_env='UNSET_REVIEW_TOKEN'\n";
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.type_bytes(b"/agents\r");
    assert!(pty.wait_for_rendered("d draft task", 5));
    pty.type_bytes(b"d\r");
    assert!(pty.wait_for_rendered("Use a2a_send with peer reviewer", 5));
    pty.type_bytes(b"\x1b[21~");
    assert!(pty.wait_for_rendered("Agent network", 5));
    pty.type_bytes(b"d");
    assert!(pty.wait_for_rendered("Save or clear your draft first", 5));
    pty.type_bytes(b"\x1b");
    assert!(pty.wait_for_rendered("Use a2a_send with peer reviewer", 5));
    pty.type_bytes(b"\x15/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    assert!(server.requests.lock().unwrap().is_empty());
}
