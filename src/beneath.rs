//! Descriptor-relative path resolution confined beneath a base directory.
//!
//! The base directory is opened ONCE (`Dir::open_base`; the base path itself is
//! operator-chosen and resolved normally, so it may be a symlink). Everything
//! below it is then resolved one component at a time with
//! `openat(dirfd, name, O_NOFOLLOW | O_DIRECTORY)`, creating missing
//! directories with `mkdirat` on the verified descriptor. Consequences:
//!
//! * a symlink at ANY component (intermediate or final), including one that
//!   points inside the base, is refused (stricter than "canonicalise and check
//!   the prefix"); the check and the use are the same system call, so there is
//!   no window in which a swapped component is followed;
//! * `..`, absolute paths and prefixes are refused lexically (`InvalidInput`);
//! * a component that is not a directory is refused (`ENOTDIR`/`ELOOP`).
//!
//! Why not `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`: this walk gives the
//! same guarantee on every Linux/Unix kernel and filesystem with one code path
//! to test; `openat2` would be a second path with different failure modes (and
//! more `unsafe`). The walk costs one syscall per component.
//!
//! This is path-resolution confinement for the harness's own tools. It is NOT
//! an OS sandbox: other processes running as the same user are not confined.
//! The module is Unix-only; on other targets the crate does not build (fail
//! closed) rather than silently using unchecked paths.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

/// An open directory descriptor; every operation resolves beneath it.
pub struct Dir {
    fd: OwnedFd,
}

impl AsRawFd for Dir {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

/// True when the error means "a component is a symlink or not a directory".
pub fn is_component_refusal(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR))
}

/// Split a relative path into its normal components (`.` skipped). Anything
/// else (`..`, root, prefix, NUL) is `InvalidInput`.
fn components(rel: &Path) -> io::Result<Vec<&OsStr>> {
    let mut out = vec![];
    for c in rel.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            Component::ParentDir => return Err(invalid("`..` is not allowed")),
            _ => return Err(invalid("absolute or prefixed path is not allowed")),
        }
    }
    Ok(out)
}

fn cname(n: &OsStr) -> io::Result<CString> {
    CString::new(n.as_bytes()).map_err(|_| invalid("NUL in path"))
}

fn openat(dirfd: RawFd, name: &CStr, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: `dirfd` is a live descriptor owned by the caller for the
        // duration of the call, `name` is a valid NUL-terminated string, and
        // the variadic mode argument is passed as the c_uint openat expects.
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: openat returned a fresh descriptor that nothing else owns.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn mkdirat(dirfd: RawFd, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: as for `openat`: live descriptor, valid C string.
    let r = unsafe { libc::mkdirat(dirfd, name.as_ptr(), mode as libc::mode_t) };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Dir {
    /// Metadata for this already-open directory, not a second path lookup.
    pub fn metadata(&self) -> io::Result<std::fs::Metadata> {
        File::from(self.fd.try_clone()?).metadata()
    }

    /// Open the base directory. The base path is resolved normally (it is the
    /// operator-granted root, not model- or attacker-supplied input).
    pub fn open_base(path: &Path) -> io::Result<Dir> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(path)?;
        Ok(Dir { fd: f.into() })
    }

    /// Open another owned descriptor for this verified directory.
    pub(crate) fn dup_fd(&self) -> io::Result<OwnedFd> {
        self.fd.try_clone()
    }

    /// Resolve `rel` as a directory beneath `self`. With `create_mode`, missing
    /// directories are created (`mkdirat`) and then re-opened without following
    /// symlinks, so a component swapped in between is refused, not followed.
    pub fn walk(&self, rel: &Path, create_mode: Option<u32>) -> io::Result<Dir> {
        self.walk_components(&components(rel)?, create_mode)
    }

    /// Create a private directory chain and persist each child entry before
    /// descending. Sync even existing entries: an earlier attempt may have
    /// created them but failed before its sync completed.
    pub(crate) fn walk_durable(&self, rel: &Path, mode: u32) -> io::Result<Dir> {
        let names = components(rel)?;
        let empty = Path::new("");
        let mut current = self.walk(empty, None)?;
        for name in names {
            let child = current.walk(Path::new(name), Some(mode))?;
            current.sync(empty)?;
            current = child;
        }
        Ok(current)
    }

    fn walk_components(&self, comps: &[&OsStr], create_mode: Option<u32>) -> io::Result<Dir> {
        let mut cur: Option<OwnedFd> = None;
        for c in comps {
            let dfd = cur.as_ref().map_or(self.fd.as_raw_fd(), |f| f.as_raw_fd());
            let name = cname(c)?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
            let next = match openat(dfd, &name, flags, 0) {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) && create_mode.is_some() => {
                    match mkdirat(dfd, &name, create_mode.unwrap_or(0o700)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    openat(dfd, &name, flags, 0)?
                }
                Err(e) => return Err(e),
            };
            cur = Some(next);
        }
        Ok(Dir {
            fd: match cur {
                Some(fd) => fd,
                // A fresh open file description (not a dup): a dup would share
                // the directory read offset with every other user of the base.
                None => openat(
                    self.fd.as_raw_fd(),
                    c".",
                    libc::O_RDONLY | libc::O_DIRECTORY,
                    0,
                )?,
            },
        })
    }

    /// Open the file at `rel` beneath `self`. `flags` are the access/creation
    /// flags (`O_RDONLY`, `O_WRONLY | O_CREAT`, ...); `O_NOFOLLOW`, `O_NONBLOCK`
    /// and `O_NOCTTY` are always added (a FIFO or device never blocks the open;
    /// callers must `fstat` and require a regular file). `create_parents`
    /// creates missing parent directories with that mode.
    pub fn open_file(
        &self,
        rel: &Path,
        flags: libc::c_int,
        mode: u32,
        create_parents: Option<u32>,
    ) -> io::Result<File> {
        let comps = components(rel)?;
        let (last, parents) = comps
            .split_last()
            .ok_or_else(|| invalid("path names the base directory"))?;
        let parent = self.walk_components(parents, create_parents)?;
        let name = cname(last)?;
        let fd = openat(
            parent.fd.as_raw_fd(),
            &name,
            flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
            mode,
        )?;
        Ok(File::from(fd))
    }

    /// Names and kinds of the entries of the directory at `rel` (unsorted,
    /// without `.` and `..`). Symlinks are reported, never followed.
    pub fn list(&self, rel: &Path) -> io::Result<Vec<(OsString, Kind)>> {
        self.list_bounded(rel, usize::MAX)
    }

    /// Stop after at most `limit` entries, so callers can bound large directory walks.
    pub(crate) fn list_bounded(
        &self,
        rel: &Path,
        limit: usize,
    ) -> io::Result<Vec<(OsString, Kind)>> {
        let d = self.walk(rel, None)?;
        let raw = d.fd.into_raw_fd();
        // SAFETY: `raw` is a fresh duplicate we own; on success fdopendir takes
        // ownership of it (released by closedir below), on failure we close it.
        let dirp = unsafe { libc::fdopendir(raw) };
        if dirp.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so `raw` is still ours to close.
            unsafe { libc::close(raw) };
            return Err(e);
        }
        let mut out = vec![];
        let mut err = None;
        while out.len() < limit {
            // SAFETY: errno is thread-local; it is cleared so a NULL return can
            // be told apart (end of stream vs error).
            #[cfg(target_os = "linux")]
            unsafe {
                *libc::__errno_location() = 0
            };
            #[cfg(target_os = "macos")]
            unsafe {
                *libc::__error() = 0
            };
            // SAFETY: `dirp` is a valid open DIR* until closedir; the returned
            // dirent is only read before the next readdir call on this stream.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error().is_some_and(|c| c != 0) {
                    err = Some(e);
                }
                break;
            }
            // SAFETY: `ent` is non-null and d_name is NUL-terminated.
            let (name, ty) = unsafe {
                (
                    CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes().to_vec(),
                    (*ent).d_type,
                )
            };
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match ty {
                libc::DT_REG => Kind::File,
                libc::DT_DIR => Kind::Dir,
                libc::DT_LNK => Kind::Symlink,
                _ => Kind::Other,
            };
            out.push((OsString::from_vec(name), kind));
        }
        // SAFETY: `dirp` is valid and closed exactly once (this also closes `raw`).
        unsafe { libc::closedir(dirp) };
        match err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    /// `fstatat(AT_SYMLINK_NOFOLLOW)` of `rel` beneath `self`: the parent
    /// directories are resolved without following symlinks; the leaf itself
    /// is NOT opened, so no read permission on it is needed (a write-only
    /// file can still be inspected). Returns (file type bits, link count).
    pub fn stat_nofollow(&self, rel: &Path) -> io::Result<(u32, u64)> {
        let comps = components(rel)?;
        let (last, parents) = comps
            .split_last()
            .ok_or_else(|| invalid("path names the base directory"))?;
        let parent = self.walk_components(parents, None)?;
        let name = cname(last)?;
        // SAFETY: zeroed `stat` is a valid out-parameter; live descriptor and
        // NUL-terminated name.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let r = unsafe {
            libc::fstatat(
                parent.fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(((st.st_mode & libc::S_IFMT) as u32, st.st_nlink as u64))
    }

    /// `fsync` the directory at `rel` (so a created entry survives a crash).
    pub fn sync(&self, rel: &Path) -> io::Result<()> {
        File::from(self.walk(rel, None)?.fd).sync_all()
    }

    /// Atomically rename `from` to `to` (both single names directly in the
    /// directory at `dir`), failing with `AlreadyExists` instead of replacing.
    pub fn rename_noreplace(&self, dir: &Path, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let d = self.walk(dir, None)?;
        let (from, to) = (cname(from)?, cname(to)?);
        // SAFETY: `d.fd` is a live directory descriptor and both names are valid
        // NUL-terminated strings for the duration of the call.
        #[cfg(target_os = "linux")]
        let r = unsafe {
            libc::renameat2(
                d.as_raw_fd(),
                from.as_ptr(),
                d.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let r = unsafe {
            libc::renameatx_np(
                d.as_raw_fd(),
                from.as_ptr(),
                d.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Atomically replace a directory entry without following either name.
    pub(crate) fn rename_replace(&self, dir: &Path, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let d = self.walk(dir, None)?;
        let (from, to) = (cname(from)?, cname(to)?);
        // SAFETY: live directory fd and two live NUL-terminated names.
        if unsafe { libc::renameat(d.as_raw_fd(), from.as_ptr(), d.as_raw_fd(), to.as_ptr()) } == 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Exchange two entries in this held directory, keeping each inode named.
    pub(crate) fn exchange(&self, left: &OsStr, right: &OsStr) -> io::Result<()> {
        let (left, right) = (cname(left)?, cname(right)?);
        // SAFETY: this descriptor and both NUL-terminated names remain live.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                self.as_raw_fd(),
                left.as_ptr(),
                self.as_raw_fd(),
                right.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
        // SAFETY: this descriptor and both NUL-terminated names remain live.
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::renameatx_np(
                self.as_raw_fd(),
                left.as_ptr(),
                self.as_raw_fd(),
                right.as_ptr(),
                libc::RENAME_SWAP,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Remove the single non-directory name `name` directly in `dir` (never
    /// follows a symlink; a symlink itself is just unlinked).
    pub fn unlink(&self, dir: &Path, name: &OsStr) -> io::Result<()> {
        let d = self.walk(dir, None)?;
        let name = cname(name)?;
        // SAFETY: live directory fd and a valid NUL-terminated name.
        if unsafe { libc::unlinkat(d.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Is `rel` an existing regular file (no symlink followed at any component)?
    pub fn is_regular_file(&self, rel: &Path) -> bool {
        self.open_file(rel, libc::O_RDONLY, 0, None)
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.is_file())
    }
}
