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
    let slave = std::ffi::CString::new(pty.slave_path.clone()).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    c.arg("--config")
        .arg(cfg)
        .arg("--home")
        .arg(home)
        .arg("chat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
