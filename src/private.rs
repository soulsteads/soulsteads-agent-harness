//! Private creation of harness state, resolved beneath the harness home.
//!
//! Everything the harness creates under its home is owner-only: directories
//! 0700, files 0600, with the mode passed to the creating call (`mkdirat` /
//! `openat(O_CREAT)`), not applied afterwards, so there is no window in which a
//! permissive umask makes the entry visible to other users. The mode is still
//! subject to the umask (a stricter umask only tightens it).
//!
//! Nothing that already exists is ever chmodded: a pre-existing home, parent
//! directory, journal or lock file keeps whatever mode its owner gave it.
//! [`loose_mode`] lets callers report such state instead (see the README).
//!
//! Symlink policy. The HOME PATH is operator-chosen (`--home`, config, default)
//! and is resolved normally: it may itself be a symlink, and missing ancestors
//! of it are created 0700 (documented; the harness does not refuse a missing
//! parent). EVERYTHING BELOW the home (`agents`, the agent directory,
//! `sessions`, `a2a-contexts`, journals, locks, markers, sidecars) is resolved
//! by `crate::beneath` relative to a descriptor for the home, with no symlink
//! followed at any component: a symlinked state directory, or a symlink swapped
//! in between a check and the use, is refused. This is stricter than the M6a
//! behaviour (which followed symlinked state directories).
//!
//! Every function takes the `home` and an absolute `path` that must lie under
//! it. Opened files are `fstat`ed: only regular files are returned.

use crate::beneath::{self, Dir};
use std::fs::{DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

pub const DIR_MODE: u32 = 0o700;
pub const FILE_MODE: u32 = 0o600;

/// Like `create_dir_all`, but every directory this call creates gets mode 0700
/// at creation; directories that already exist are left untouched. Used for the
/// HOME path only (operator-chosen; symlinks in it are followed, and missing
/// ancestors are created at 0700). State below the home goes through
/// [`ensure_dirs`].
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_dir_all(parent)?;
        }
    }
    match DirBuilder::new().mode(DIR_MODE).create(path) {
        Ok(()) => Ok(()),
        // lost a race with another creator: fine if it is now a directory
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

fn refusal(path: &Path, e: io::Error) -> io::Error {
    if beneath::is_component_refusal(&e) {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to follow a symlink (or a non-directory) in harness state path {}: state below the home is never resolved through symlinks",
                path.display()
            ),
        )
    } else {
        e
    }
}

fn split<'a>(home: &Path, path: &'a Path) -> io::Result<&'a Path> {
    path.strip_prefix(home).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "state path is not under the harness home",
        )
    })
}

/// Create `dir` (and missing parents) beneath `home` at 0700 without following
/// a symlink at any component below the home. Creates the home first if needed.
pub fn ensure_dirs(home: &Path, dir: &Path) -> io::Result<()> {
    create_dir_all(home)?;
    let rel = split(home, dir)?;
    Dir::open_base(home)?
        .walk(rel, Some(DIR_MODE))
        .map(|_| ())
        .map_err(|e| refusal(dir, e))
}

fn open(home: &Path, path: &Path, flags: libc::c_int) -> io::Result<File> {
    let rel = split(home, path)?;
    let f = Dir::open_base(home)?
        .open_file(rel, flags, FILE_MODE, None)
        .map_err(|e| refusal(path, e))?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(f)
}

/// Create a NEW file (fails if anything, including a symlink, is there).
pub fn create_new(home: &Path, path: &Path, append: bool) -> io::Result<File> {
    let mut flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    if append {
        flags |= libc::O_APPEND;
    }
    open(home, path, flags)
}

/// Atomically move `from` to `to` (siblings in one directory beneath `home`),
/// refusing to replace anything already at `to`. Used so a journal never
/// appears under its final name before its header is durable.
pub fn rename_new(home: &Path, from: &Path, to: &Path) -> io::Result<()> {
    let (dir, f, t) = match (from.parent(), from.file_name(), to.parent(), to.file_name()) {
        (Some(d), Some(f), Some(d2), Some(t)) if d == d2 => (d, f, t),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "not siblings")),
    };
    let rel = split(home, dir)?;
    Dir::open_base(home)?
        .rename_noreplace(rel, f, t)
        .map_err(|e| refusal(to, e))
}

/// Replace a sibling directory entry atomically without traversing it.
pub(crate) fn rename_replace(home: &Path, from: &Path, to: &Path) -> io::Result<()> {
    let (dir, f, t) = match (from.parent(), from.file_name(), to.parent(), to.file_name()) {
        (Some(d), Some(f), Some(d2), Some(t)) if d == d2 => (d, f, t),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "not siblings")),
    };
    Dir::open_base(home)?
        .rename_replace(split(home, dir)?, f, t)
        .map_err(|e| refusal(to, e))
}

/// Best-effort removal of one file beneath `home` (errors are ignored; used to
/// clean up our own half-created temp file without masking the real error).
pub fn remove_quiet(home: &Path, path: &Path) {
    if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(rel) = split(home, dir) {
            if let Ok(base) = Dir::open_base(home) {
                let _ = base.unlink(rel, name);
            }
        }
    }
}

/// Open an existing file for appending (never follows a symlink).
pub fn open_append(home: &Path, path: &Path) -> io::Result<File> {
    open(home, path, libc::O_WRONLY | libc::O_APPEND)
}

/// Open an existing file to verify and then append through the same descriptor.
pub(crate) fn open_read_append(home: &Path, path: &Path) -> io::Result<File> {
    open(home, path, libc::O_RDWR | libc::O_APPEND)
}

/// Open an existing file for writing (never follows a symlink).
pub fn open_write(home: &Path, path: &Path) -> io::Result<File> {
    open(home, path, libc::O_WRONLY)
}

/// Open (creating privately if absent) a lock file; never follows a symlink.
pub fn open_lock(home: &Path, path: &Path) -> io::Result<File> {
    open(home, path, libc::O_RDWR | libc::O_CREAT)
}

/// Create or replace a small marker file (never follows a symlink).
pub fn write_marker(home: &Path, path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    let mut f = open(home, path, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)?;
    f.write_all(text.as_bytes())
}

/// Open an existing file read-only (never follows a symlink).
pub fn open_read(home: &Path, path: &Path) -> io::Result<File> {
    open(home, path, libc::O_RDONLY)
}

/// Read a whole file without following a symlink at any component below `home`.
pub fn read(home: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let mut f = open_read(home, path)?;
    let mut v = vec![];
    f.read_to_end(&mut v)?;
    Ok(v)
}

/// Is `path` an existing regular file (no symlink followed below `home`)?
pub fn is_file(home: &Path, path: &Path) -> bool {
    open_read(home, path).is_ok()
}

/// Names of the entries of directory `dir` beneath `home` (symlinks are listed
/// as names, never followed; a symlinked `dir` itself is an error).
pub fn list_names(home: &Path, dir: &Path) -> io::Result<Vec<String>> {
    let rel = split(home, dir)?;
    let entries = Dir::open_base(home)?
        .list(rel)
        .map_err(|e| refusal(dir, e))?;
    Ok(entries
        .into_iter()
        .map(|(n, _)| n.to_string_lossy().into_owned())
        .collect())
}

/// `fsync` directory `dir` beneath `home` (no symlink followed below the home).
pub fn sync_dir(home: &Path, dir: &Path) -> io::Result<()> {
    let rel = split(home, dir)?;
    Dir::open_base(home)?.sync(rel).map_err(|e| refusal(dir, e))
}

/// The permission bits of `path` if it exists and is group/world accessible
/// (any of `0o077` set). Report-only. Symlinked final components are reported
/// by the mode of the link target for directories and skipped for files.
pub fn loose_mode(path: &Path, is_dir: bool) -> Option<u32> {
    let md = if is_dir {
        std::fs::metadata(path).ok()?
    } else {
        let md = std::fs::symlink_metadata(path).ok()?;
        if md.file_type().is_symlink() {
            return None;
        }
        md
    };
    let m = md.mode() & 0o7777;
    (m & 0o077 != 0).then_some(m)
}
