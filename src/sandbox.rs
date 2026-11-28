//! Kernel-enforced confinement for `run_command` subprocesses, via Linux
//! Landlock (raw system calls; no new dependency). What it enforces, exactly:
//!
//! * **Filesystem writes** (create, write, truncate, remove, rename/link,
//!   mkdir, mknod, symlink) are permitted only beneath the declared paths: the
//!   effective workspace plus the operator's `commands.writable` list (and
//!   writing to `/dev/null`). Everything else is read-only for the command and
//!   all of its descendants.
//! * **TCP** `connect` and `bind` are denied (unless `commands.network = true`).
//! * With Landlock ABI >= 6: the command cannot send signals to, or connect to
//!   abstract UNIX sockets of, processes outside its own Landlock domain.
//!
//! What it does NOT enforce: reads (a command can read any file the user can,
//! including secrets outside the workspace), UDP and other non-TCP network
//! traffic, pathname UNIX sockets of existing services, CPU/memory use, or the
//! number of processes. Landlock rules are inherited by every descendant and
//! cannot be removed by them. If the running kernel lacks Landlock (or an ABI
//! older than 4, which has no TCP rules), the `landlock` mode is REFUSED: the
//! harness fails closed instead of running the command unconfined.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const SYS_CREATE_RULESET: libc::c_long = 444;
const SYS_ADD_RULE: libc::c_long = 445;
const SYS_RESTRICT_SELF: libc::c_long = 446;
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: libc::c_int = 1;

const FS_WRITE_FILE: u64 = 1 << 1;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
const FS_REFER: u64 = 1 << 13; // ABI 2
const FS_TRUNCATE: u64 = 1 << 14; // ABI 3
const NET_BIND_TCP: u64 = 1 << 0; // ABI 4
const NET_CONNECT_TCP: u64 = 1 << 1; // ABI 4
const SCOPE_ABSTRACT_UNIX: u64 = 1 << 0; // ABI 6
const SCOPE_SIGNAL: u64 = 1 << 1; // ABI 6

/// Minimum ABI the `landlock` mode accepts (TCP rules exist from ABI 4).
pub const MIN_ABI: i32 = 4;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The Landlock ABI version the running kernel supports, `None` when
/// Landlock is unavailable (not built, disabled, or blocked).
pub fn landlock_abi() -> Option<i32> {
    // SAFETY: the version query takes no attribute pointer and size 0.
    let r = unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    (r > 0).then_some(r as i32)
}

/// A prepared Landlock ruleset (a descriptor). It is built in the parent;
/// the child only calls [`Ruleset::restrict_self_raw`] between fork and exec.
pub struct Ruleset {
    fd: OwnedFd,
    pub abi: i32,
    pub network_denied: bool,
    pub scoped: bool,
}

/// Human/journal summary of what a ruleset enforces.
impl Ruleset {
    pub fn describe(&self, writable: usize) -> String {
        format!(
            "landlock abi {} (writes: workspace + {writable} declared path(s) + /dev/null; tcp connect/bind: {}; signals/abstract sockets outside the sandbox: {}; reads and UDP NOT confined)",
            self.abi,
            if self.network_denied { "denied" } else { "allowed" },
            if self.scoped { "denied" } else { "not scoped (abi < 6)" },
        )
    }

    /// Build a ruleset permitting writes beneath `writable_dirs` only.
    pub fn new(writable_dirs: &[&Path], deny_network: bool) -> io::Result<Ruleset> {
        let abi = landlock_abi().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "Landlock is not available on this kernel",
            )
        })?;
        if abi < MIN_ABI {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("Landlock ABI {abi} < {MIN_ABI} (no TCP rules)"),
            ));
        }
        let mut write = FS_WRITE_FILE
            | FS_REMOVE_DIR
            | FS_REMOVE_FILE
            | FS_MAKE_CHAR
            | FS_MAKE_DIR
            | FS_MAKE_REG
            | FS_MAKE_SOCK
            | FS_MAKE_FIFO
            | FS_MAKE_BLOCK
            | FS_MAKE_SYM
            | FS_REFER;
        if abi >= 3 {
            write |= FS_TRUNCATE;
        }
        let scoped = abi >= 6;
        let attr = RulesetAttr {
            handled_access_fs: write,
            handled_access_net: if deny_network {
                NET_BIND_TCP | NET_CONNECT_TCP
            } else {
                0
            },
            scoped: if scoped {
                SCOPE_ABSTRACT_UNIX | SCOPE_SIGNAL
            } else {
                0
            },
        };
        let size = if scoped {
            std::mem::size_of::<RulesetAttr>()
        } else {
            // ABI 4/5 know only the first two fields.
            2 * std::mem::size_of::<u64>()
        };
        // SAFETY: `attr` is a valid, initialised struct of at least `size` bytes.
        let fd =
            unsafe { libc::syscall(SYS_CREATE_RULESET, &attr as *const RulesetAttr, size, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel returned a fresh descriptor (O_CLOEXEC) we own.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        let rs = Ruleset {
            fd,
            abi,
            network_denied: deny_network,
            scoped,
        };
        for d in writable_dirs {
            rs.allow(d, write, true)?;
        }
        // Writing to /dev/null is harmless and many tools need it.
        let file_rights = FS_WRITE_FILE | if abi >= 3 { FS_TRUNCATE } else { 0 };
        if Path::new("/dev/null").exists() {
            rs.allow(Path::new("/dev/null"), file_rights, false)?;
        }
        Ok(rs)
    }

    fn allow(&self, p: &Path, access: u64, dir: bool) -> io::Result<()> {
        let c = CString::new(p.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        let flags = libc::O_PATH | libc::O_CLOEXEC | if dir { libc::O_DIRECTORY } else { 0 };
        // SAFETY: valid C string; the result is checked.
        let raw = unsafe { libc::open(c.as_ptr(), flags) };
        if raw < 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(
                e.kind(),
                format!("cannot open {} for a Landlock rule: {e}", p.display()),
            ));
        }
        // SAFETY: fresh descriptor we own.
        let pfd = unsafe { OwnedFd::from_raw_fd(raw) };
        let attr = PathBeneathAttr {
            allowed_access: access,
            parent_fd: pfd.as_raw_fd(),
        };
        // SAFETY: valid ruleset fd and a valid packed attribute struct.
        let r = unsafe {
            libc::syscall(
                SYS_ADD_RULE,
                self.fd.as_raw_fd(),
                RULE_PATH_BENEATH,
                &attr as *const PathBeneathAttr,
                0u32,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Apply the ruleset to the CALLING thread/process. Only async-signal-safe
    /// system calls: intended for the child between fork and exec.
    ///
    /// # Safety
    /// `fd` must be a Landlock ruleset descriptor valid in this process.
    pub unsafe fn restrict_self_raw(fd: RawFd) -> io::Result<()> {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(SYS_RESTRICT_SELF, fd, 0u32) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
