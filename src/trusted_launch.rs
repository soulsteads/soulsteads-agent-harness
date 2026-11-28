//! Optional Linux command launch under an already-delegated kernel identity.
//! The host launcher remains trusted. Only the foreground command and its
//! descendants enter the disposable user, PID, mount, network and IPC namespaces.

use crate::config::{Config, SandboxMode};
use crate::HarnessError;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

const UNSHARE: &str = "/usr/bin/unshare";
const SETPRIV: &str = "/usr/bin/setpriv";
const SHELL: &str = "/usr/bin/bash";
const SUPERVISOR: &str = "trap 'exit 143' TERM; trap 'exit 130' INT; \"$@\" & wait \"$!\"";
const WRITE_RIGHTS: &str = "write-file,remove-dir,remove-file,make-char,make-dir,make-reg,make-sock,make-fifo,make-block,make-sym,refer,truncate";

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedLaunch {
    uid: u32,
    gid: u32,
}

fn invalid(message: &str) -> HarnessError {
    HarnessError::Config(format!("[trusted_launch] {message}"))
}

impl TrustedLaunch {
    pub(crate) fn validate(self, cfg: &Config) -> Result<(), HarnessError> {
        if cfg.grants.tools != ["run_command"]
            || !cfg.mcp_servers.is_empty()
            || !cfg.skills.roots.is_empty()
            || cfg.delegation.as_ref().is_some_and(|d| d.enabled)
            || cfg.hooks.before_stop.as_ref().is_some_and(|h| h.enabled)
            || cfg.a2a.enabled
            || !cfg.a2a_peers.is_empty()
        {
            return Err(invalid("requires run_command as the only tool; MCP, skills, delegation, before_stop and A2A are unavailable"));
        }
        let commands = cfg
            .commands
            .as_ref()
            .ok_or_else(|| invalid("requires [commands]"))?;
        if commands.sandbox != Some(SandboxMode::Landlock)
            || commands.network
            || !commands.writable.is_empty()
            || !commands.env_pass.is_empty()
            || !commands.env.is_empty()
            || commands.jobs.as_ref().is_some_and(|j| j.enabled)
            || commands.allow.iter().any(|prefix| {
                !prefix
                    .first()
                    .is_some_and(|program| Path::new(program).is_absolute())
            })
        {
            return Err(invalid("requires Landlock, absolute command paths, and no jobs, network, extra writable roots or command environment"));
        }
        Ok(())
    }

    pub(crate) fn admit(self, home: &Path) -> Result<(), HarnessError> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(invalid("requires Linux x86_64"));
        }
        let (uid, gid) = launcher_ids();
        // SAFETY: these functions take no pointers or preconditions.
        let effective = unsafe { (libc::geteuid(), libc::getegid()) };
        if uid == 0 || effective != (uid, gid) {
            return Err(invalid(
                "requires an unprivileged launcher with matching real and effective IDs",
            ));
        }
        let users = fs::read_to_string("/etc/passwd")
            .map_err(|_| invalid("cannot read launcher identity"))?;
        let name = users
            .lines()
            .find_map(|line| {
                let mut parts = line.split(':');
                let name = parts.next()?;
                (parts.nth(1)?.parse::<u32>().ok()? == uid).then_some(name)
            })
            .ok_or_else(|| invalid("launcher must have a local identity"))?;
        if self.uid == uid
            || self.gid == gid
            || self.uid == 0
            || self.gid == 0
            || !delegated("/etc/subuid", name, uid, self.uid)
            || !delegated("/etc/subgid", name, uid, self.gid)
        {
            return Err(invalid(
                "tool UID and GID must be distinct, already-delegated subordinate IDs",
            ));
        }
        for path in [UNSHARE, SETPRIV, SHELL] {
            let meta = fs::metadata(path)
                .map_err(|_| invalid("installed host launch helpers are unavailable"))?;
            if !meta.is_file()
                || meta.uid() != 0
                || meta.mode() & 0o022 != 0
                || meta.mode() & 0o111 == 0
            {
                return Err(invalid(
                    "installed host launch helpers must be root-owned and protected",
                ));
            }
        }
        let canon = home
            .canonicalize()
            .map_err(|_| invalid("requires a precreated private harness home"))?;
        if home != canon {
            return Err(invalid("requires an absolute, canonical home path"));
        }
        for (index, directory) in canon.ancestors().enumerate() {
            let meta = fs::symlink_metadata(directory)
                .map_err(|_| invalid("cannot verify harness home ancestry"))?;
            if !meta.is_dir()
                || (meta.uid() != uid && meta.uid() != 0)
                || meta.mode() & 0o022 != 0
                || (index == 0 && (meta.uid() != uid || meta.mode() & 0o777 != 0o700))
            {
                return Err(invalid(
                    "requires a launcher-owned 0700 home under protected directories",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn identity(self) -> String {
        format!("trusted_launch:v1:{}:{}", self.uid, self.gid)
    }

    pub(crate) fn command(self, argv: &[String], filter: &File) -> Command {
        let (uid, gid) = launcher_ids();
        let mut command = Command::new(UNSHARE);
        command
            .args([
                "--map-users",
                &format!("0:{uid}:1"),
                "--map-users",
                &format!("1000:{}:1", self.uid),
                "--map-groups",
                &format!("0:{gid}:1"),
                "--map-groups",
                &format!("1000:{}:1", self.gid),
                "--pid",
                "--net",
                "--ipc",
                "--fork",
                "--kill-child",
                "--forward-signals",
                "--mount-proc",
                "--propagation",
                "private",
                SHELL,
                "--noprofile",
                "--norc",
                "-c",
                SUPERVISOR,
                "trusted-launch",
                SETPRIV,
                "--reuid",
                "1000",
                "--regid",
                "1000",
                "--clear-groups",
                "--bounding-set=-all",
                "--inh-caps=-all",
                "--ambient-caps=-all",
                "--no-new-privs",
                "--landlock-access",
                &format!("fs:{WRITE_RIGHTS}"),
                "--landlock-rule",
                &format!("path-beneath:{WRITE_RIGHTS}:."),
                "--seccomp-filter",
                &format!("/proc/self/fd/{}", filter.as_raw_fd()),
                "--",
            ])
            .args(argv);
        // unshare uses the installed mapping helpers. No caller-controlled
        // environment is passed to this privileged namespace bootstrap.
        command.env_clear().env("PATH", "/usr/bin:/bin");
        command
    }
}

fn launcher_ids() -> (u32, u32) {
    // SAFETY: these functions take no pointers or preconditions.
    unsafe { (libc::getuid(), libc::getgid()) }
}

fn delegated(file: &str, name: &str, owner: u32, id: u32) -> bool {
    let Ok(text) = fs::read_to_string(file) else {
        return false;
    };
    let numeric = owner.to_string();
    text.lines().any(|line| {
        let mut parts = line.split(':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(account), Some(first), Some(count)) if account == name || account == numeric => {
                first
                    .parse::<u32>()
                    .ok()
                    .zip(count.parse::<u32>().ok())
                    .is_some_and(|(first, count)| {
                        id.checked_sub(first).is_some_and(|delta| delta < count)
                    })
            }
            _ => false,
        }
    })
}

/// A sealed, inert filter handoff. The child has no inherited open sockets or
/// authority descriptors. The filter denies interfaces outside the supported
/// command profile, including metadata operations that Landlock cannot mediate.
pub(crate) fn filter() -> io::Result<File> {
    const LD_W_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x15;
    const JSET_K: u16 = 0x45;
    const RET_K: u16 = 0x06;
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
    const X32_BIT: u32 = 0x4000_0000;
    // Linux x86-64 syscall table. This libc version does not expose these
    // two numbers on x86-64, so keep them local to this architecture's filter.
    const SYS_SETXATTRAT: libc::c_long = 463;
    const SYS_REMOVEXATTRAT: libc::c_long = 466;
    const KILL: u32 = 0x8000_0000;
    const ALLOW: u32 = 0x7fff_0000;
    const DENIED: u32 = 0x0005_0000 | libc::EPERM as u32;
    let mut code = Vec::new();
    let mut insn = |op: u16, yes, no, value: u32| {
        code.extend_from_slice(&op.to_ne_bytes());
        code.extend_from_slice(&[yes, no]);
        code.extend_from_slice(&value.to_ne_bytes());
    };
    insn(LD_W_ABS, 0, 0, 4); // seccomp_data.arch
    insn(JEQ_K, 1, 0, AUDIT_ARCH_X86_64);
    insn(RET_K, 0, 0, KILL);
    insn(LD_W_ABS, 0, 0, 0); // seccomp_data.nr
    insn(JSET_K, 0, 1, X32_BIT);
    insn(RET_K, 0, 0, KILL);
    for syscall in [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_io_uring_setup,
        libc::SYS_ioctl,
        libc::SYS_chmod,
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        libc::SYS_fchmodat2,
        libc::SYS_chown,
        libc::SYS_fchown,
        libc::SYS_lchown,
        libc::SYS_fchownat,
        libc::SYS_utime,
        libc::SYS_utimes,
        libc::SYS_futimesat,
        libc::SYS_utimensat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        SYS_SETXATTRAT,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        SYS_REMOVEXATTRAT,
    ] {
        insn(JEQ_K, 0, 1, syscall as u32);
        insn(RET_K, 0, 0, DENIED);
    }
    insn(RET_K, 0, 0, ALLOW);
    // SAFETY: valid terminated name, checked return, exclusive owned descriptor.
    let raw = unsafe {
        libc::memfd_create(
            c"harness-launch-filter".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a fresh descriptor owned by this function.
    let mut file = unsafe { File::from_raw_fd(raw) };
    file.write_all(&code)?;
    // SAFETY: raw is owned by file and F_ADD_SEALS takes an integer mask.
    if unsafe {
        libc::fcntl(
            raw,
            libc::F_ADD_SEALS,
            libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}
