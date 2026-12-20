//! Explicit operator-only, local file content checkpoints. No agent tools or remote calls.
use crate::{
    beneath::{Dir, Kind},
    private,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX_FILES: usize = 32;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const MAX_DEPTH: usize = 32;
// JSON encodes each stored byte as up to four bytes (including separator).
const MAX_RECORD: usize = 25 * 1024 * 1024;

type Map<T> = BTreeMap<String, T>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    len: u64,
    links: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn read(meta: &Metadata, dir: bool) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
            len: if dir { 0 } else { meta.len() },
            links: if dir { 0 } else { meta.nlink() },
            mtime: if dir {
                (0, 0)
            } else {
                (meta.mtime(), meta.mtime_nsec())
            },
            ctime: if dir {
                (0, 0)
            } else {
                (meta.ctime(), meta.ctime_nsec())
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    root: PathBuf,
    root_dev: u64,
    root_ino: u64,
    outside: String,
    files: Map<Vec<u8>>,
}

struct Current {
    outside: String,
    files: Map<(Stamp, Vec<u8>)>,
}

struct Workspace {
    root: PathBuf,
    dir: Dir,
    dev: u64,
    ino: u64,
}

fn refuse(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn path_key(path: &Path) -> io::Result<String> {
    let s = path
        .to_str()
        .ok_or_else(|| refuse("workspace paths must be UTF-8"))?;
    if s.len() > 512
        || s.chars().any(char::is_control)
        || s.split('/').count() > MAX_DEPTH
        || s.split('/')
            .any(|c| c.is_empty() || matches!(c, "." | "..") || c.eq_ignore_ascii_case(".git"))
    {
        return Err(refuse(
            "paths must be bounded, workspace-relative file names outside .git",
        ));
    }
    Ok(s.into())
}

// Resolve existing ancestors without creating a state directory. For a first
// capture, append only missing normal components to the physical ancestor.
fn prospective_home(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::env::current_dir()?.join(path);
    let mut prefix = absolute.as_path();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(prefix) {
            Ok(_) => {
                let mut resolved = fs::canonicalize(prefix)?;
                if !resolved.is_dir() {
                    return Err(refuse("Harness home ancestor is not a directory"));
                }
                resolved.extend(missing.into_iter().rev());
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(
                    prefix
                        .file_name()
                        .ok_or_else(|| refuse("cannot resolve Harness home"))?,
                );
                prefix = prefix
                    .parent()
                    .ok_or_else(|| refuse("cannot resolve Harness home"))?;
            }
            Err(e) => return Err(e),
        }
    }
}

fn git_metadata_component(path: &Path) -> bool {
    path.iter().any(|name| name.eq_ignore_ascii_case(".git"))
}

fn has_entry(dir: &Path, name: &str) -> io::Result<bool> {
    match fs::symlink_metadata(dir.join(name)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn git_metadata_layout(mut has_entry: impl FnMut(&str) -> io::Result<bool>) -> io::Result<bool> {
    // Recognize ordinary bare/separate Git directories and linked worktree
    // administrative directories without running Git or reading metadata.
    Ok(has_entry("HEAD")?
        && ((has_entry("objects")? && has_entry("refs")?)
            || (has_entry("commondir")? && has_entry("gitdir")?)))
}

fn git_metadata_root(path: &Path) -> io::Result<bool> {
    if git_metadata_component(path) {
        return Ok(true);
    }
    for ancestor in path.ancestors() {
        if git_metadata_layout(|name| has_entry(ancestor, name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open_workspace(home: &Path, path: &Path) -> io::Result<Workspace> {
    let root = fs::canonicalize(path)?;
    if git_metadata_component(path) || git_metadata_root(&root)? {
        return Err(refuse("Git metadata cannot be a checkpoint workspace"));
    }
    let home = prospective_home(home)?;
    if root == Path::new("/") || home.starts_with(&root) || root.starts_with(&home) {
        return Err(refuse(
            "workspace and Harness home must be separate directory trees",
        ));
    }
    let dir = Dir::open_base(&root)?;
    let meta = File::from(dir.dup_fd()?).metadata()?;
    Ok(Workspace {
        root,
        dir,
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn verify_identity(ws: &Workspace) -> io::Result<()> {
    let meta = fs::symlink_metadata(&ws.root).map_err(|_| refuse("workspace identity changed"))?;
    if !meta.is_dir() || (meta.dev(), meta.ino()) != (ws.dev, ws.ino) {
        return Err(refuse("workspace identity changed"));
    }
    Ok(())
}

fn open_owned(dir: &Dir, rel: &Path, flags: libc::c_int) -> io::Result<(File, Stamp)> {
    let file = dir.open_file(rel, flags, 0, None)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no arguments and returns the process's effective UID.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != uid || meta.mode() & 0o7000 != 0 {
        return Err(refuse(format!(
            "not a singly linked, operator-owned regular file: {}",
            rel.display()
        )));
    }
    Ok((file, Stamp::read(&meta, false)))
}

fn read_owned(file: &File, before: &Stamp) -> io::Result<Vec<u8>> {
    if before.len > MAX_BYTES as u64 {
        return Err(refuse("checkpoint content budget exceeded"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES
        || bytes.len() as u64 != before.len
        || Stamp::read(&file.metadata()?, false) != *before
    {
        return Err(refuse(
            "approved file changed during inspection or exceeded the content budget",
        ));
    }
    Ok(bytes)
}

fn refuse_git_metadata_paths(ws: &Workspace, allow: &BTreeSet<String>) -> io::Result<()> {
    // Check selected parents by descriptor, including alternative spellings
    // resolved by the filesystem. The workspace root was checked at admission.
    let mut inspected = BTreeSet::new();
    for path in allow {
        for parent in Path::new(path)
            .ancestors()
            .skip(1)
            .take_while(|parent| !parent.as_os_str().is_empty())
        {
            if !inspected.insert(parent) {
                break;
            }
            let directory = ws.dir.walk(parent, None)?;
            if git_metadata_layout(|name| match directory.stat_nofollow(Path::new(name)) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            })? {
                return Err(refuse("Git metadata cannot be a checkpoint path"));
            }
        }
    }
    Ok(())
}

fn scan(ws: &Workspace, allow: &BTreeSet<String>) -> io::Result<String> {
    verify_identity(ws)?;
    refuse_git_metadata_paths(ws, allow)?;
    let mut pending = vec![PathBuf::new()];
    let mut names = 0;
    let mut outside = Map::new();
    while let Some(folder) = pending.pop() {
        let list = ws.dir.list_bounded(&folder, MAX_ENTRIES - names + 1)?;
        names += list.len();
        if names > MAX_ENTRIES {
            return Err(refuse("workspace entry budget exceeded"));
        }
        for (name, kind) in list {
            if name.eq_ignore_ascii_case(".git") {
                if folder.as_os_str().is_empty() {
                    continue;
                }
                return Err(refuse("nested .git entries are outside checkpoint scope"));
            }
            let path = folder.join(name);
            let key = path_key(&path)?;
            let meta = match kind {
                Kind::Dir => File::from(ws.dir.walk(&path, None)?.dup_fd()?).metadata()?,
                Kind::File => ws
                    .dir
                    .open_file(&path, libc::O_RDONLY, 0, None)?
                    .metadata()?,
                _ => {
                    return Err(refuse(format!(
                        "symlink or special entry outside checkpoint scope: {key}"
                    )))
                }
            };
            if meta.dev() != ws.dev
                || (kind == Kind::Dir && !meta.is_dir())
                || (kind == Kind::File && !meta.is_file())
            {
                return Err(refuse(
                    "workspace contains a mount or changed during inspection",
                ));
            }
            if kind == Kind::Dir {
                pending.push(path);
            }
            if !allow.contains(&key) || kind != Kind::File {
                outside.insert(key, Stamp::read(&meta, kind == Kind::Dir));
            }
        }
    }
    Ok(hash(&serde_json::to_vec(&outside)?))
}

fn inspect(ws: &Workspace, allow: &BTreeSet<String>) -> io::Result<Current> {
    let outside = scan(ws, allow)?;
    let mut files = Map::new();
    let mut total = 0;
    for path in allow {
        let (file, stamp) = open_owned(&ws.dir, Path::new(path), libc::O_RDONLY)?;
        if stamp.dev != ws.dev {
            return Err(refuse("approved file crosses a mount"));
        }
        total += stamp.len.min(MAX_BYTES as u64 + 1);
        if total > MAX_BYTES as u64 {
            return Err(refuse("checkpoint content budget exceeded"));
        }
        let bytes = read_owned(&file, &stamp)?;
        files.insert(path.clone(), (stamp, bytes));
    }
    if scan(ws, allow)? != outside {
        return Err(refuse(
            "unrelated workspace entries changed during inspection",
        ));
    }
    Ok(Current { outside, files })
}

fn state_dir(home: &Path) -> PathBuf {
    home.join("workspace-checkpoints")
}

fn save(home: &Path, final_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let physical_dir = state_dir(&prospective_home(home)?);
    let relative_dir = physical_dir
        .strip_prefix("/")
        .map_err(|_| refuse("checkpoint state directory must be absolute"))?;
    let dir = Dir::open_base(Path::new("/"))?.walk_durable(relative_dir, private::DIR_MODE)?;
    let name = final_path
        .file_name()
        .ok_or_else(|| refuse("checkpoint record must have a file name"))?;
    let tmp = format!(".{}.tmp", Uuid::new_v4());
    let tmp = OsStr::new(&tmp);
    let empty = Path::new("");
    let mut out = dir.open_file(
        Path::new(tmp),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        private::FILE_MODE,
        None,
    )?;
    let result = (|| {
        out.write_all(bytes)?;
        out.sync_all()?;
        dir.rename_noreplace(empty, tmp, name)?;
        dir.sync(empty)
    })();
    if result.is_err() {
        let _ = dir.unlink(empty, tmp);
    }
    result
}

pub fn create(home: &Path, root: &Path, paths: &[PathBuf]) -> io::Result<Value> {
    let allow = paths
        .iter()
        .map(|p| path_key(p))
        .collect::<io::Result<BTreeSet<_>>>()?;
    if allow.is_empty() || allow.len() != paths.len() || allow.len() > MAX_FILES {
        return Err(refuse("choose 1 to 32 distinct existing regular files"));
    }
    let ws = open_workspace(home, root)?;
    let current = inspect(&ws, &allow)?;
    let snapshot = Snapshot {
        version: 1,
        root: ws.root,
        root_dev: ws.dev,
        root_ino: ws.ino,
        outside: current.outside,
        files: current
            .files
            .into_iter()
            .map(|(k, (_, v))| (k, v))
            .collect(),
    };
    let id = Uuid::new_v4();
    save(
        home,
        &state_dir(home).join(format!("{id}.json")),
        &serde_json::to_vec(&snapshot)?,
    )?;
    Ok(json!({"checkpoint": id.to_string(), "paths": allow, "local_only": true}))
}

pub fn restore(home: &Path, root: &Path, id: &str, approval: Option<&str>) -> io::Result<Value> {
    let uuid = Uuid::parse_str(id).map_err(|_| refuse("invalid checkpoint ID"))?;
    let mut record = Vec::new();
    private::open_read(home, &state_dir(home).join(format!("{uuid}.json")))?
        .take(MAX_RECORD as u64 + 1)
        .read_to_end(&mut record)?;
    if record.len() > MAX_RECORD {
        return Err(refuse("checkpoint record exceeds budget"));
    }
    let snapshot: Snapshot = serde_json::from_slice(&record)?;
    if snapshot.version != 1
        || snapshot.files.is_empty()
        || snapshot.files.len() > MAX_FILES
        || snapshot.files.values().map(Vec::len).sum::<usize>() > MAX_BYTES
    {
        return Err(refuse("invalid checkpoint record"));
    }
    for key in snapshot.files.keys() {
        path_key(Path::new(key))?;
    }

    let ws = open_workspace(home, root)?;
    if (ws.dev, ws.ino) != (snapshot.root_dev, snapshot.root_ino) || ws.root != snapshot.root {
        return Err(refuse("workspace identity changed"));
    }
    let allow = snapshot.files.keys().cloned().collect();
    let current = inspect(&ws, &allow)?;
    if current.outside != snapshot.outside {
        return Err(refuse(
            "unrelated workspace entries changed since the checkpoint",
        ));
    }
    let changes: Map<_> = current
        .files
        .iter()
        .filter_map(|(path, (_, current))| {
            let saved = &snapshot.files[path];
            (saved != current).then(|| {
                (
                    path.clone(),
                    json!({
                        "before_sha256": hash(current), "after_sha256": hash(saved),
                        "before_bytes": current.len(), "after_bytes": saved.len(),
                    }),
                )
            })
        })
        .collect();
    let token = hash(&serde_json::to_vec(&(
        uuid.to_string(),
        hash(&record),
        &current.outside,
        &current.files,
    ))?);
    let Some(approved) = approval else {
        return Ok(
            json!({"checkpoint": uuid.to_string(), "plan": token, "changes": changes, "local_only": true}),
        );
    };
    if approved != token {
        return Err(refuse("restore plan is stale or incorrect; preview again"));
    }
    if changes.is_empty() {
        return Ok(json!({"applied": [], "local_only": true}));
    }

    // Durable conservative recovery evidence: always save every affected preimage
    // before touching the workspace. This is not an automatic rollback.
    let attempt = Uuid::new_v4();
    let dir = state_dir(home);
    let recovery = dir.join(format!("restore-{attempt}.json"));
    let before: BTreeMap<_, _> = changes.keys().map(|k| (k, &current.files[k].1)).collect();
    save(
        home,
        &recovery,
        &serde_json::to_vec(&json!({
            "version": 1, "status": "started", "workspace": ws.root,
            "checkpoint": uuid.to_string(), "plan": token, "changes": changes, "before": before
        }))?,
    )?;
    let apply = (|| {
        for path in changes.keys() {
            if scan(&ws, &allow)? != snapshot.outside {
                return Err(refuse("unrelated workspace entries changed before writing"));
            }
            let (mut file, stamp) = open_owned(&ws.dir, Path::new(path), libc::O_RDWR)?;
            // SAFETY: fd belongs to file and remains open until after the write.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let (old_stamp, old_bytes) = &current.files[path];
            if &stamp != old_stamp || &read_owned(&file, &stamp)? != old_bytes {
                return Err(refuse(format!(
                    "approved path changed before writing: {path}"
                )));
            }
            verify_identity(&ws)?;
            file.rewind()?;
            file.write_all(&snapshot.files[path])?;
            file.set_len(snapshot.files[path].len() as u64)?;
            file.sync_all()?;
        }
        Ok::<_, io::Error>(())
    })();
    let outcome = match &apply {
        Ok(()) => "complete",
        Err(_) => "failed_or_partial",
    };
    save(
        home,
        &dir.join(format!("restore-{attempt}.{outcome}.json")),
        &serde_json::to_vec(&json!({
            "status": outcome, "error": apply.as_ref().err().map(ToString::to_string)
        }))?,
    )
    .map_err(|e| {
        refuse(format!(
            "could not record outcome; inspect {}: {e}",
            recovery.display()
        ))
    })?;
    apply.map_err(|e| {
        refuse(format!(
            "restore interrupted; inspect {}: {e}",
            recovery.display()
        ))
    })?;
    Ok(
        json!({"applied": changes.keys().collect::<Vec<_>>(), "recovery": recovery, "local_only": true}),
    )
}
