//! Part 1 (M6b): descriptor-relative path resolution for the built-in file
//! tools. Policy under test: every component beneath the granted root is opened
//! with `O_NOFOLLOW`; a symlink at ANY component (even one that points inside
//! the workspace) and `..` are refused; races that swap an intermediate
//! directory for a symlink to an outside directory never read or write outside.
use serde_json::{json, Value};
use soulsteads_harness::tools::{ToolRegistry, Workspace};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn registry(root: &Path) -> ToolRegistry {
    let ws = Arc::new(Workspace::new(root, 1 << 20, 1 << 20).unwrap());
    ToolRegistry::with_file_tools(ws)
}

fn call(reg: &ToolRegistry, tool: &str, args: Value) -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let t = reg.get(tool).unwrap();
    rt.block_on(async {
        t.call(&args, &CancellationToken::new())
            .await
            .map(|o| o.text)
            .map_err(|e| format!("{e:?}"))
    })
}

struct Fx {
    _td: tempfile::TempDir,
    root: std::path::PathBuf,
    outside: std::path::PathBuf,
}

fn fx() -> Fx {
    let td = tempfile::tempdir().unwrap();
    let root = td.path().join("ws");
    let outside = td.path().join("outside");
    std::fs::create_dir_all(root.join("real")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "OUTSIDE-SECRET").unwrap();
    std::fs::write(root.join("real/in.txt"), "inside").unwrap();
    Fx {
        root: root.canonicalize().unwrap(),
        outside,
        _td: td,
    }
}

#[test]
fn in_workspace_intermediate_symlink_is_refused_for_every_tool() {
    let f = fx();
    symlink(f.root.join("real"), f.root.join("alias")).unwrap();
    let reg = registry(&f.root);
    let r = call(&reg, "read_file", json!({"path": "alias/in.txt"}));
    assert!(r.is_err(), "read through in-workspace symlink: {r:?}");
    let r = call(
        &reg,
        "write_file",
        json!({"path": "alias/new.txt", "content": "x"}),
    );
    assert!(r.is_err(), "write through in-workspace symlink: {r:?}");
    assert!(!f.root.join("real/new.txt").exists());
    let r = call(&reg, "list_dir", json!({"path": "alias"}));
    assert!(r.is_err(), "list through in-workspace symlink: {r:?}");
}

#[test]
fn escaping_intermediate_symlink_dotdot_and_absolute_are_refused() {
    let f = fx();
    symlink(&f.outside, f.root.join("out")).unwrap();
    let reg = registry(&f.root);
    assert!(call(&reg, "read_file", json!({"path": "out/secret.txt"})).is_err());
    assert!(call(
        &reg,
        "write_file",
        json!({"path": "out/w.txt", "content": "x"})
    )
    .is_err());
    assert!(!f.outside.join("w.txt").exists());
    assert!(call(&reg, "read_file", json!({"path": "real/../real/in.txt"})).is_err());
    assert!(call(&reg, "read_file", json!({"path": "../outside/secret.txt"})).is_err());
    let abs = f.outside.join("secret.txt");
    assert!(call(&reg, "read_file", json!({"path": abs.to_str().unwrap()})).is_err());
    // an absolute path UNDER the root is still accepted (lexically stripped)
    let inside = f.root.join("real/in.txt");
    assert_eq!(
        call(&reg, "read_file", json!({"path": inside.to_str().unwrap()})).unwrap(),
        "inside"
    );
}

#[test]
fn plain_use_still_works_including_parent_creation_and_listing() {
    let f = fx();
    let reg = registry(&f.root);
    assert_eq!(
        call(&reg, "read_file", json!({"path": "real/in.txt"})).unwrap(),
        "inside"
    );
    call(
        &reg,
        "write_file",
        json!({"path": "a/b/c/new.txt", "content": "hello"}),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(f.root.join("a/b/c/new.txt")).unwrap(),
        "hello"
    );
    call(
        &reg,
        "write_file",
        json!({"path": "a/b/c/new.txt", "content": "bye"}),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(f.root.join("a/b/c/new.txt")).unwrap(),
        "bye"
    );
    let l = call(&reg, "list_dir", json!({"path": "."})).unwrap();
    assert!(l.contains("a/") && l.contains("real/"), "{l}");
    assert!(call(&reg, "read_file", json!({"path": "real"})).is_err());
    assert!(call(&reg, "write_file", json!({"path": "real", "content": "x"})).is_err());
    assert!(call(&reg, "read_file", json!({"path": "nope/x.txt"})).is_err());
}

#[test]
fn symlinked_final_component_fifo_and_device_are_refused() {
    let f = fx();
    symlink(f.outside.join("secret.txt"), f.root.join("link.txt")).unwrap();
    symlink(f.root.join("real/in.txt"), f.root.join("inlink.txt")).unwrap();
    let c = std::ffi::CString::new(f.root.join("fifo").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let reg = registry(&f.root);
    assert!(call(&reg, "read_file", json!({"path": "link.txt"})).is_err());
    assert!(call(&reg, "read_file", json!({"path": "inlink.txt"})).is_err());
    assert!(call(
        &reg,
        "write_file",
        json!({"path": "link.txt", "content": "x"})
    )
    .is_err());
    assert_eq!(
        std::fs::read_to_string(f.outside.join("secret.txt")).unwrap(),
        "OUTSIDE-SECRET"
    );
    assert!(call(&reg, "read_file", json!({"path": "fifo"})).is_err());
    assert!(call(&reg, "write_file", json!({"path": "fifo", "content": "x"})).is_err());
    // /dev/null cannot be placed in the workspace without privileges, but a
    // symlink to it is refused at the final component like any other.
    symlink("/dev/null", f.root.join("null")).unwrap();
    assert!(call(&reg, "read_file", json!({"path": "null"})).is_err());
}

#[test]
fn symlinked_workspace_root_is_resolved_once_at_grant_time() {
    // Policy: the operator-granted root path may itself be a symlink; it is
    // canonicalised once when the workspace is created and the resolved
    // directory is what is confined. Components below it are never followed.
    let f = fx();
    let link = f.root.parent().unwrap().join("wslink");
    symlink(&f.root, &link).unwrap();
    let reg = registry(&link);
    assert_eq!(
        call(&reg, "read_file", json!({"path": "real/in.txt"})).unwrap(),
        "inside"
    );
}

/// Swap `dir` between a real directory (holding `inner`) and a symlink to
/// `outside`, as fast as possible, until told to stop.
fn swapper(
    dir: std::path::PathBuf,
    real: std::path::PathBuf,
    outside: std::path::PathBuf,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let tmp = dir.with_extension("swap");
        while !stop.load(Ordering::Relaxed) {
            // dir -> symlink(outside)
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir(&dir);
            let _ = symlink(&outside, &tmp);
            let _ = std::fs::rename(&tmp, &dir);
            // dir -> symlink(real) (an in-workspace target)
            let _ = std::fs::remove_file(&dir);
            let _ = symlink(&real, &tmp);
            let _ = std::fs::rename(&tmp, &dir);
        }
    })
}

const ITER: usize = 4000;

#[test]
fn race_read_never_returns_outside_content() {
    let f = fx();
    std::fs::create_dir_all(f.root.join("holder")).unwrap();
    std::fs::write(f.root.join("holder/secret.txt"), "inside-copy").unwrap();
    std::fs::write(f.outside.join("secret.txt"), "OUTSIDE-SECRET").unwrap();
    let reg = registry(&f.root);
    let stop = Arc::new(AtomicBool::new(false));
    let h = swapper(
        f.root.join("swapdir"),
        f.root.join("holder"),
        f.outside.clone(),
        stop.clone(),
    );
    let mut leaks = 0;
    for _ in 0..ITER {
        if let Ok(t) = call(&reg, "read_file", json!({"path": "swapdir/secret.txt"})) {
            if t.contains("OUTSIDE") {
                leaks += 1;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    h.join().unwrap();
    assert_eq!(leaks, 0, "outside content was returned {leaks} times");
}

#[test]
fn race_write_never_lands_outside_the_root() {
    let f = fx();
    std::fs::create_dir_all(f.root.join("holder")).unwrap();
    let reg = registry(&f.root);
    let stop = Arc::new(AtomicBool::new(false));
    let h = swapper(
        f.root.join("swapdir"),
        f.root.join("holder"),
        f.outside.clone(),
        stop.clone(),
    );
    for i in 0..ITER {
        let _ = call(
            &reg,
            "write_file",
            json!({"path": format!("swapdir/sub/w{}.txt", i % 8), "content": "x"}),
        );
        let _ = call(
            &reg,
            "write_file",
            json!({"path": "swapdir/w.txt", "content": "x"}),
        );
    }
    stop.store(true, Ordering::Relaxed);
    h.join().unwrap();
    let leaked: Vec<_> = std::fs::read_dir(&f.outside)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n != "secret.txt")
        .collect();
    assert!(
        leaked.is_empty(),
        "files landed outside the root: {leaked:?}"
    );
}

/// The primitive itself, as used for skill packages and harness state: a
/// two-level race (`a/b` swapped for a symlink) never opens outside content.
#[test]
fn race_on_the_primitive_two_levels_deep() {
    use soulsteads_harness::beneath::Dir;
    let f = fx();
    std::fs::create_dir_all(f.root.join("a/hold")).unwrap();
    std::fs::write(f.root.join("a/hold/f.txt"), "inside-copy").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let h = swapper(
        f.root.join("a/b"),
        f.root.join("a/hold"),
        f.outside.clone(),
        stop.clone(),
    );
    let base = Dir::open_base(&f.root).unwrap();
    let mut leaks = 0;
    for _ in 0..ITER {
        if let Ok(mut file) = base.open_file(Path::new("a/b/secret.txt"), libc::O_RDONLY, 0, None) {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut file, &mut s).unwrap();
            if s.contains("OUTSIDE") {
                leaks += 1;
            }
        }
        let _ = base.open_file(
            Path::new("a/b/c/new.txt"),
            libc::O_WRONLY | libc::O_CREAT,
            0o600,
            Some(0o700),
        );
    }
    stop.store(true, Ordering::Relaxed);
    h.join().unwrap();
    assert_eq!(leaks, 0);
    let leaked: Vec<_> = std::fs::read_dir(&f.outside)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n != "secret.txt")
        .collect();
    assert!(leaked.is_empty(), "{leaked:?}");
}
