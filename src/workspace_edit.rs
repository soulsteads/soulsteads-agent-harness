//! Exact, operator-reviewed replacements and new workspace files.
use crate::{beneath::Dir, private};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{File, Metadata, Permissions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub mod history;
pub mod verification;

pub const MAX_INPUT: usize = 8 * 1024;
pub const TOOL: &str = "edit_files";

pub(crate) struct Tool {
    workspace: std::sync::Arc<crate::tools::Workspace>,
    home: PathBuf,
    max_write: usize,
}

impl Tool {
    pub(crate) fn new(
        workspace: std::sync::Arc<crate::tools::Workspace>,
        home: PathBuf,
        max_write: usize,
    ) -> Self {
        Self {
            workspace,
            home,
            max_write,
        }
    }

    pub(crate) fn preview(
        &self,
        arguments: &str,
        cancel: &CancellationToken,
    ) -> io::Result<Review> {
        let review = preview(
            self.workspace.root(),
            read_edits(arguments.as_bytes())?,
            self.max_write,
            cancel,
        )?;
        if self.workspace.directory_identity()? != (review.directory.device, review.directory.inode)
        {
            return Err(refuse("granted workspace identity changed"));
        }
        Ok(review)
    }

    pub(crate) fn apply(
        &self,
        mut review: Review,
        origin: history::TurnOrigin,
        cancel: &CancellationToken,
    ) -> io::Result<Report> {
        let id = origin.original;
        review.turn = Some(origin);
        apply_named(&self.home, review, id, cancel)
    }
}

#[async_trait::async_trait]
impl crate::tools::Tool for Tool {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Propose up to eight changes for operator review. For an existing UTF-8 file, read it first and provide path, old_string and new_string. Each old string must match once without overlapping other replacements. To create an absent file in an existing directory, provide path, create=true and new_string with the complete contents. Omit old_string for creation. A batch may mix replacements and creations."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"edits":{"type":"array","minItems":1,"maxItems":MAX_EDITS,"items":{
            "type":"object","properties":{
                "path":{"type":"string"},
                "old_string":{"type":"string","minLength":1,"description":"Exact existing text for a replacement. Omit for creation."},
                "new_string":{"type":"string","description":"Replacement text or complete contents of a new file."},
                "create":{"type":"boolean","enum":[true],"description":"Set true to create an absent file. Omit for a replacement."}
            },
            "required":["path","new_string"],"oneOf":[{"required":["old_string"]},{"required":["create"]}],
            "additionalProperties":false
        }}},"required":["edits"],"additionalProperties":false})
    }
    fn effect(&self) -> crate::tools::Effect {
        crate::tools::Effect::Mutating
    }
    async fn call(
        &self,
        _: &serde_json::Value,
        _: &CancellationToken,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        Err(crate::tools::ToolError::Denied(
            "edit_files needs a prepared and approved review".into(),
        ))
    }
}
const MAX_EDITS: usize = 8;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_RECORD: usize = MAX_TEXT * 12 + 32 * 1024;
const MAX_RESULT: usize = 32 * 1024;
const AREA: &str = "workspace-edits";
const TEMP: &str = ".harness-edit-";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edits {
    edits: Vec<RequestedEdit>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestedEdit {
    path: String,
    old_string: Option<String>,
    new_string: String,
    #[serde(default)]
    create: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    old_string: String,
    new_string: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    len: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

impl Stamp {
    fn new(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            links: m.nlink(),
            len: m.len(),
            changed: (m.ctime(), m.ctime_nsec()),
            modified: (m.mtime(), m.mtime_nsec()),
        }
    }

    fn matches_displaced(&self, mut other: Self) -> bool {
        // Exchange may update the inode's change timestamp without changing data.
        other.changed = self.changed;
        *self == other
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Directory {
    device: u64,
    inode: u64,
}

impl Directory {
    fn new(dir: &Dir) -> io::Result<Self> {
        let meta = dir.metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Fragment {
    edit: Edit,
    line: usize,
    // Preserve input order in the confirmation even after grouping by path
    // and sorting the fragments into source order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_position: Option<usize>,
    // Old records can derive the offset from the original unique match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offset: Option<usize>,
    // These display coordinates are only needed for fresh previews.
    #[serde(skip)]
    column: usize,
    #[serde(skip)]
    updated: (usize, usize),
}

#[derive(Deserialize, Serialize)]
struct FileEdit {
    // Keep the first fragment in the original v1 manifest fields. Each file
    // still has one stamp, one exchange and one recovery entry.
    #[serde(flatten)]
    first: Fragment,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additional: Vec<Fragment>,
    parent: Directory,
    #[serde(default, skip_serializing_if = "Operation::is_replace")]
    operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<Stamp>,
    before: String,
    after: String,
}

#[derive(Clone, Copy, Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    #[default]
    Replace,
    Create,
    Remove,
}

impl Operation {
    fn is_replace(&self) -> bool {
        *self == Self::Replace
    }
}

#[derive(Deserialize, Serialize)]
pub struct Review {
    root: PathBuf,
    directory: Directory,
    files: Vec<FileEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reverts: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<history::TurnOrigin>,
}

/// The operator's selection belongs to the standalone confirmation only.
/// Neither profile data nor its fingerprint belongs in recovery manifests.
pub struct CliConfirmation {
    pub home: PathBuf,
    pub profile: PathBuf,
    pub code: String,
}

#[derive(Debug, Serialize)]
pub struct Change<'a> {
    pub path: &'a str,
    pub line: usize,
    pub column: usize,
    pub diff: String,
    pub old_string: &'a str,
    pub new_string: &'a str,
    pub before_sha256: String,
    pub after_sha256: String,
    #[serde(skip_serializing_if = "Operation::is_replace")]
    operation: Operation,
    #[serde(flatten)]
    pub position: Option<Part>,
}

#[derive(Debug, Serialize)]
pub struct Part {
    pub part: usize,
    pub parts: usize,
    pub updated_line: usize,
    pub updated_column: usize,
}

#[derive(Serialize)]
pub struct Report {
    pub recovery: String,
    pub status: &'static str,
    pub files: Vec<FileReport>,
}

#[derive(Serialize)]
pub struct FileReport {
    pub path: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    version: u8,
    review: Review,
}

#[derive(Serialize)]
struct SavedResult<'a> {
    #[serde(flatten)]
    report: &'a Report,
    installed: BTreeMap<String, Stamp>,
}

#[derive(Deserialize)]
struct PriorResult {
    recovery: Uuid,
    files: Vec<PriorFile>,
    #[serde(default)]
    installed: BTreeMap<String, Stamp>,
}

#[derive(Deserialize, Serialize)]
struct PriorFile {
    path: String,
    status: String,
}

fn refuse(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn read_edits(mut input: impl Read) -> io::Result<Edits> {
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_INPUT {
        return Err(refuse("edit request exceeds 8192 bytes"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::from)
}

fn approved_path(path: &str) -> io::Result<(&Path, &OsStr)> {
    if path.len() > 240
        || path.chars().any(char::is_control)
        || path.split('/').count() > 24
        || path.split('/').any(|name| {
            matches!(name, "" | "." | "..")
                || name.eq_ignore_ascii_case(".git")
                || name.starts_with(TEMP)
        })
    {
        return Err(refuse("choose a bounded relative file path outside .git"));
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Err(refuse("choose a workspace-relative file path"));
    }
    Ok((
        path.parent().ok_or_else(|| refuse("missing file path"))?,
        path.file_name()
            .ok_or_else(|| refuse("missing file name"))?,
    ))
}

fn attributes(file: &File) -> io::Result<bool> {
    // SAFETY: zero-sized query on a descriptor that is valid for this call.
    #[cfg(target_os = "linux")]
    let n = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    // SAFETY: zero-sized query on a descriptor that is valid for this call.
    #[cfg(target_os = "macos")]
    let n = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
    if n >= 0 {
        Ok(n > 0)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_owned(dir: &Dir, name: &OsStr, device: u64) -> io::Result<(File, Stamp)> {
    let file = dir.open_file(Path::new(name), libc::O_RDONLY, 0, None)?;
    let meta = file.metadata()?;
    let stamp = Stamp::new(&meta);
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || stamp.device != device
        || stamp.links != 1
        || stamp.uid != uid
        || stamp.mode & 0o7000 != 0
        || attributes(&file)?
    {
        return Err(refuse("expected an owned, single-link regular file on the workspace device with ordinary permissions and no extended attributes"));
    }
    Ok((file, stamp))
}

fn require_absent(parent: &Dir, name: &OsStr) -> io::Result<()> {
    match parent.stat_nofollow(Path::new(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the creation target already exists",
        )),
    }
}

fn load_file(file: &File, stamp: &Stamp, cap: usize) -> io::Result<String> {
    if stamp.len > cap as u64 {
        return Err(refuse("file exceeds the edit budget"));
    }
    let mut text = String::new();
    file.take(cap as u64 + 1).read_to_string(&mut text)?;
    if text.len() > cap || Stamp::new(&file.metadata()?) != *stamp {
        return Err(refuse("file changed while it was being read"));
    }
    if text.contains('\0') {
        return Err(refuse("file contains binary data"));
    }
    Ok(text)
}

fn describe_path(path: &str, error: io::Error) -> io::Error {
    refuse(format!("{path}: {error}"))
}

struct FileRequest {
    path: String,
    create: bool,
    edits: Vec<(usize, Edit)>,
}

fn group_edits(edits: Edits) -> io::Result<Vec<FileRequest>> {
    if !(1..=MAX_EDITS).contains(&edits.edits.len()) {
        return Err(refuse("choose one to eight replacements or file creations"));
    }
    // Preserve the first appearance of each file for approval and partial writes.
    let mut files = Vec::<FileRequest>::new();
    for (
        index,
        RequestedEdit {
            path,
            old_string,
            new_string,
            create,
        },
    ) in edits.edits.into_iter().enumerate()
    {
        let old_string = match (create, old_string) {
            (true, None) => String::new(),
            (false, Some(old)) if !old.is_empty() && old != new_string => old,
            _ => return Err(refuse("provide distinct old and new text for each replacement, or create=true and complete new text for a new file")),
        };
        if new_string.contains('\0') || old_string.len() + new_string.len() > MAX_INPUT {
            return Err(refuse("each change needs bounded text without NUL bytes"));
        }
        let edit = Edit {
            path,
            old_string,
            new_string,
        };
        if let Some(file) = files.iter_mut().find(|file| file.path == edit.path) {
            if create || file.create {
                return Err(describe_path(
                    &edit.path,
                    refuse("a creation needs a unique path in the batch"),
                ));
            }
            file.edits.push((index + 1, edit));
        } else {
            files.push(FileRequest {
                path: edit.path.clone(),
                create,
                edits: vec![(index + 1, edit)],
            });
        }
    }
    Ok(files)
}

fn position(prefix: &str) -> (usize, usize) {
    let line = 1 + prefix.bytes().filter(|b| *b == b'\n').count();
    let column = 1 + prefix.rsplit('\n').next().unwrap().chars().count();
    (line, column)
}

fn replacements(
    before: &str,
    edits: Vec<(usize, Edit)>,
    cap: usize,
) -> io::Result<(String, Vec<Fragment>)> {
    let mut matches = Vec::new();
    for (number, edit) in edits {
        let Some(index) = before.find(&edit.old_string) else {
            return Err(refuse("exact old text was not found"));
        };
        // A second occurrence can overlap the first, e.g. "aaa" in "aaaa".
        let next = index + edit.old_string.chars().next().unwrap().len_utf8();
        if before[next..].contains(&edit.old_string) {
            return Err(refuse("include more context to make the old text unique"));
        }
        matches.push((index, number, edit));
    }
    // Read only the original when locating matches. Copy source ranges in
    // order so previously inserted text cannot become another match.
    matches.sort_by_key(|m| m.0);
    replacements_at(before, matches, cap)
}

fn replacements_at(
    before: &str,
    matches: Vec<(usize, usize, Edit)>,
    cap: usize,
) -> io::Result<(String, Vec<Fragment>)> {
    let multiple = matches.len() > 1;
    let mut cursor = 0;
    let mut after = String::with_capacity(before.len());
    let mut fragments = Vec::new();
    for (index, number, edit) in matches {
        if index < cursor {
            return Err(refuse("replacements overlap in the original file"));
        }
        let end = index
            .checked_add(edit.old_string.len())
            .ok_or_else(|| refuse("replacement position is out of range"))?;
        if before.get(index..end) != Some(edit.old_string.as_str()) {
            return Err(refuse(
                "replacement text does not match its recorded position",
            ));
        }
        after.push_str(&before[cursor..index]);
        let (line, column) = position(&before[..index]);
        let updated = position(&after);
        after.push_str(&edit.new_string);
        cursor = end;
        fragments.push(Fragment {
            edit,
            line,
            column,
            updated,
            request_position: multiple.then_some(number),
            offset: Some(index),
        });
    }
    after.push_str(&before[cursor..]);
    if after.len() > cap {
        return Err(refuse("edited file exceeds the edit budget"));
    }
    if after == before {
        return Err(refuse("combined replacements leave the file unchanged"));
    }
    Ok((after, fragments))
}

pub fn preview(
    root: &Path,
    edits: Edits,
    max_write: usize,
    cancel: &CancellationToken,
) -> io::Result<Review> {
    let requests = group_edits(edits)?;
    let root = root.canonicalize()?;
    let base = Dir::open_base(&root)?;
    let directory = Directory::new(&base)?;
    let mut inodes = BTreeSet::new();
    let mut files = Vec::new();
    let mut budget = 0;
    for FileRequest {
        path,
        create,
        mut edits,
    } in requests
    {
        if cancel.is_cancelled() {
            return Err(refuse("edit review cancelled"));
        }
        let (parent, name) = approved_path(&path)?;
        let parent = base
            .walk(parent, None)
            .map_err(|e| describe_path(&path, e))?;
        let identity = Directory::new(&parent)?;
        if identity.device != directory.device {
            return Err(refuse("file path crosses a mount"));
        }
        let cap = max_write.min(MAX_TEXT - budget);
        if create {
            require_absent(&parent, name).map_err(|error| describe_path(&path, error))?;
            let (_, edit) = edits.remove(0);
            if edit.new_string.len() > cap {
                return Err(describe_path(
                    &path,
                    refuse("new file exceeds the edit budget"),
                ));
            }
            budget += edit.new_string.len();
            files.push(FileEdit {
                after: edit.new_string.clone(),
                before: String::new(),
                first: Fragment::whole_file(edit),
                additional: Vec::new(),
                parent: identity,
                operation: Operation::Create,
                stamp: None,
            });
            continue;
        }
        let (file, stamp) =
            open_owned(&parent, name, directory.device).map_err(|e| describe_path(&path, e))?;
        if !inodes.insert((stamp.device, stamp.inode)) {
            return Err(refuse("two paths resolve to the same file"));
        }
        let before = load_file(&file, &stamp, cap).map_err(|e| describe_path(&path, e))?;
        let (after, mut fragments) =
            replacements(&before, edits, cap).map_err(|e| describe_path(&path, e))?;
        budget += before.len().max(after.len());
        files.push(FileEdit {
            first: fragments.remove(0),
            additional: fragments,
            parent: identity,
            operation: Operation::Replace,
            stamp: Some(stamp),
            before,
            after,
        });
    }
    Ok(Review {
        root,
        directory,
        files,
        reverts: None,
        turn: None,
    })
}

impl FileEdit {
    fn path(&self) -> &str {
        &self.first.edit.path
    }

    fn expected_stamp(&self) -> io::Result<&Stamp> {
        self.stamp
            .as_ref()
            .ok_or_else(|| refuse("reviewed file identity is missing"))
    }

    fn current_parent<'a>(&'a self, base: &Dir) -> io::Result<(Dir, &'a OsStr)> {
        let (relative, name) = approved_path(self.path())?;
        let parent = base.walk(relative, None)?;
        if Directory::new(&parent)? != self.parent {
            return Err(refuse("The parent directory changed. Review again."));
        }
        Ok((parent, name))
    }

    fn preflight(&self, base: &Dir) -> io::Result<()> {
        if self.operation == Operation::Create {
            let (parent, name) = self.current_parent(base)?;
            require_absent(&parent, name)
        } else {
            check_file(base, self).map(drop)
        }
    }

    fn reversed_fragments(&self) -> io::Result<Vec<Fragment>> {
        let mut matches = Vec::new();
        let (mut prior_end, mut updated_end) = (0usize, 0usize);
        for (index, fragment) in std::iter::once(&self.first)
            .chain(&self.additional)
            .enumerate()
        {
            let edit = &fragment.edit;
            let offset = fragment
                .offset
                .or_else(|| self.before.find(&edit.old_string))
                .ok_or_else(|| refuse("recovery fragment has no original position"))?;
            let end = offset
                .checked_add(edit.old_string.len())
                .ok_or_else(|| refuse("recovery fragment position is out of range"))?;
            if offset < prior_end
                || self.before.get(offset..end) != Some(edit.old_string.as_str())
                || edit.path != self.path()
            {
                return Err(refuse("recovery fragment does not match the original"));
            }
            let updated_offset = updated_end + (offset - prior_end);
            matches.push((
                updated_offset,
                fragment.request_position.unwrap_or(index + 1),
                Edit {
                    path: edit.path.clone(),
                    old_string: edit.new_string.clone(),
                    new_string: edit.old_string.clone(),
                },
            ));
            prior_end = end;
            updated_end = updated_offset + edit.new_string.len();
        }
        let (restored, fragments) = replacements_at(&self.after, matches, self.before.len())?;
        if restored != self.before {
            return Err(refuse("recovery fragments do not reconstruct the original"));
        }
        Ok(fragments)
    }

    fn current_version(&self, parent: &Dir, name: &OsStr) -> io::Result<&'static str> {
        let (current, stamp) = match (self.operation, open_owned(parent, name, self.parent.device))
        {
            (Operation::Create, Err(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok("original");
            }
            (Operation::Remove, Err(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok("proposed");
            }
            (_, other) => other?,
        };
        // A different length rules out both versions without reading an
        // arbitrarily large file that the user saved after applying the edit.
        if stamp.len != self.before.len() as u64 && stamp.len != self.after.len() as u64 {
            return Ok("changed");
        }
        let text = load_file(&current, &stamp, stamp.len as usize)?;
        Ok(
            if self.operation != Operation::Create && text == self.before {
                "original"
            } else if self.operation != Operation::Remove && text == self.after {
                "proposed"
            } else {
                "changed"
            },
        )
    }
}

impl Fragment {
    fn whole_file(edit: Edit) -> Self {
        Self {
            edit,
            line: 1,
            request_position: None,
            offset: Some(0),
            column: 1,
            updated: (1, 1),
        }
    }

    fn change(
        &self,
        part: usize,
        parts: usize,
        before: &str,
        after: &str,
        operation: Operation,
    ) -> Change<'_> {
        use std::fmt::Write;
        let column = self.column;
        let (updated_line, updated_column) = self.updated;
        let mut diff = match operation {
            Operation::Create => format!("{:?} · create file\n", self.edit.path),
            Operation::Remove => format!("{:?} · remove file\n", self.edit.path),
            Operation::Replace if parts == 1 => format!(
                "{:?} · line {}, column {column}\n",
                self.edit.path, self.line
            ),
            Operation::Replace => format!("{:?} · part {part} of {parts}\n", self.edit.path),
        };
        for (marker, fragment, line, col) in [
            ('-', &self.edit.old_string, self.line, column),
            ('+', &self.edit.new_string, updated_line, updated_column),
        ] {
            if matches!(
                (operation, marker),
                (Operation::Create, '-') | (Operation::Remove, '+')
            ) {
                continue;
            }
            if parts > 1 {
                writeln!(diff, "{marker} line {line}, column {col}").unwrap();
            }
            if fragment.is_empty() {
                diff.push_str(match (operation, marker) {
                    (Operation::Replace, '-') => "- (insert)\n",
                    (Operation::Replace, _) => "+ (delete)\n",
                    (Operation::Create, _) => "+ (empty file)\n",
                    (Operation::Remove, _) => "- (empty file)\n",
                });
                continue;
            }
            for (index, part) in fragment.split_inclusive('\n').enumerate() {
                // Quote every row separately. Tabs, control characters, line endings
                // and whitespace at either end must stay visible during approval.
                writeln!(diff, "{marker} {} | {part:?}", line + index).unwrap();
            }
        }
        Change {
            path: &self.edit.path,
            line: self.line,
            column,
            diff,
            old_string: &self.edit.old_string,
            new_string: &self.edit.new_string,
            before_sha256: before.to_owned(),
            after_sha256: after.to_owned(),
            operation,
            position: (parts > 1).then_some(Part {
                part,
                parts,
                updated_line,
                updated_column,
            }),
        }
    }
}

impl Review {
    pub fn changes(&self) -> Vec<Change<'_>> {
        let mut changes = Vec::new();
        for file in &self.files {
            let before = digest(file.before.as_bytes());
            let after = digest(file.after.as_bytes());
            let parts = 1 + file.additional.len();
            for (index, fragment) in std::iter::once(&file.first)
                .chain(&file.additional)
                .enumerate()
            {
                changes.push(fragment.change(index + 1, parts, &before, &after, file.operation));
            }
        }
        changes
    }

    pub fn receipt(&self) -> io::Result<String> {
        Ok(digest(&serde_json::to_vec(&("harness-edit-v1", self))?))
    }

    pub fn cli_confirmation(
        &self,
        loaded: &crate::config::Loaded,
        home: &Path,
    ) -> io::Result<CliConfirmation> {
        // Resolve operator aliases without creating a missing home at preview.
        // Bind both name and identity so moving or replacing an existing home
        // requires reviewing the recovery destination again.
        let home = crate::skills::canonical_or_projected(&std::path::absolute(home)?);
        if home
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(refuse(
                "cannot resolve '..' through a missing home component",
            ));
        }
        let identity = match std::fs::metadata(&home) {
            Ok(m) if m.is_dir() => Some((m.dev(), m.ino())),
            Ok(_) => return Err(refuse("the Harness home must be a directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let profile = loaded.config_file.canonicalize()?;
        let code = digest(&serde_json::to_vec(&(
            "harness-cli-edit-v2",
            &home,
            identity,
            &profile,
            &loaded.config.agent.id,
            &loaded.source_sha256,
            self.receipt()?,
        ))?);
        Ok(CliConfirmation {
            home,
            profile,
            code,
        })
    }

    fn current_base(&self) -> io::Result<Dir> {
        let base = Dir::open_base(&self.root)?;
        if Directory::new(&base)? != self.directory {
            return Err(refuse("workspace identity changed"));
        }
        Ok(base)
    }
}

fn check_file<'a>(base: &Dir, file: &'a FileEdit) -> io::Result<(Dir, &'a OsStr, File)> {
    let (parent, name) = file.current_parent(base)?;
    let expected = file.expected_stamp()?;
    let (opened, stamp) = open_owned(&parent, name, expected.device)?;
    if stamp != *expected || load_file(&opened, &stamp, file.before.len())? != file.before {
        return Err(refuse("The file changed. Review again."));
    }
    Ok((parent, name, opened))
}

fn state(home: &Path, id: Uuid) -> PathBuf {
    home.join(AREA).join(id.to_string())
}

fn save(home: &Path, directory: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let tmp = directory.join(Uuid::new_v4().to_string());
    let mut file = private::create_new(home, &tmp, false)?;
    let result = (|| {
        serde_json::to_writer(&mut file, value)?;
        file.sync_all()?;
        private::rename_new(home, &tmp, &directory.join(name))?;
        private::sync_dir(home, directory)
    })();
    if result.is_err() {
        private::remove_quiet(home, &tmp);
    }
    result
}

fn temporary(id: Uuid, index: usize) -> String {
    format!("{TEMP}{id}-{index}")
}

enum Replacement {
    Applied(Option<Stamp>),
    Conflict(String),
    Uncertain(String),
}

fn stage_file(parent: &Dir, temporary: &OsStr, file: &FileEdit) -> io::Result<File> {
    let mut staged = parent.open_file(
        Path::new(temporary),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
        None,
    )?;
    staged.write_all(file.after.as_bytes())?;
    if let Some(stamp) = &file.stamp {
        if staged.metadata()?.gid() != stamp.gid {
            // SAFETY: valid descriptor; -1 keeps the creator's uid.
            if unsafe { libc::fchown(staged.as_raw_fd(), !0, stamp.gid as libc::gid_t) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        staged.set_permissions(Permissions::from_mode(stamp.mode & 0o777))?;
    } else {
        staged.set_permissions(Permissions::from_mode(0o600))?;
    }
    if attributes(&staged)? {
        return Err(refuse(
            "The temporary file inherited unsupported extended attributes",
        ));
    }
    staged.sync_all()?;
    Ok(staged)
}

fn check_staged(
    file: &FileEdit,
    parent: &Dir,
    temporary: &OsStr,
    staged: &File,
) -> io::Result<Stamp> {
    let (current, stamp) = open_owned(parent, temporary, file.parent.device)?;
    if Stamp::new(&staged.metadata()?) != stamp
        || load_file(&current, &stamp, file.after.len())? != file.after
    {
        return Err(refuse(
            "The staged file changed. Inspect the recovery copies before reviewing again.",
        ));
    }
    Ok(stamp)
}

fn verify_installed(
    review: &Review,
    file: &FileEdit,
    parent: &Dir,
    target: &OsStr,
    staged: &File,
) -> io::Result<Stamp> {
    file.current_parent(&review.current_base()?)?;
    check_staged(file, parent, target, staged)
}

fn swap_staged(
    review: &Review,
    file: &FileEdit,
    parent: &Dir,
    target: &OsStr,
    temporary: &OsStr,
    staged: &File,
    cancel: &CancellationToken,
) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(refuse("Cancelled before replacing this file"));
    }
    check_file(&review.current_base()?, file)?;
    check_staged(file, parent, temporary, staged)?;
    if cancel.is_cancelled() {
        return Err(refuse("Cancelled before replacing this file"));
    }
    parent.exchange(temporary, target)
}

fn apply_file(
    review: &Review,
    file: &FileEdit,
    name: &str,
    cancel: &CancellationToken,
) -> io::Result<Replacement> {
    if file.operation == Operation::Create {
        return create_file(review, file, name, cancel);
    }
    let (parent, target, locked) = check_file(&review.current_base()?, file)?;
    // SAFETY: the open file remains live while the lock is held.
    if unsafe { libc::flock(locked.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(refuse("file is in use by another reviewed edit"));
    }
    let temporary = OsStr::new(name);
    if file.operation == Operation::Remove {
        return remove_created_file(review, file, &parent, target, temporary, cancel);
    }
    // Preserve this recovery name on errors as well. A concurrent writer
    // may have replaced it, and unlink has no conditional-inode variant.
    let staged = stage_file(&parent, temporary, file)?;
    swap_staged(review, file, &parent, target, temporary, &staged, cancel)?;
    if let Err(error) = parent.sync(Path::new("")) {
        return Ok(Replacement::Uncertain(format!(
            "{error}. Inspect {name} in this file's directory."
        )));
    }
    // Any writer uncoordinated with flock may have reached the name in the
    // last window. Keep its inode at the recovery name instead of deleting it.
    if check_displaced(file, &parent, temporary).is_err() {
        return Ok(Replacement::Conflict(format!(
            "Concurrent change preserved at {name} in this file's directory. Inspect both copies."
        )));
    }
    match verify_installed(review, file, &parent, target, &staged) {
        Ok(stamp) => Ok(Replacement::Applied(Some(stamp))),
        Err(error) => Ok(Replacement::Uncertain(format!(
            "{error}. Inspect {name} in this file's directory."
        ))),
    }
}

fn check_displaced(file: &FileEdit, parent: &Dir, temporary: &OsStr) -> io::Result<()> {
    let expected = file.expected_stamp()?;
    let (old, stamp) = open_owned(parent, temporary, expected.device)?;
    if !expected.matches_displaced(stamp.clone())
        || load_file(&old, &stamp, file.before.len())? != file.before
    {
        return Err(refuse("another writer changed the displaced file"));
    }
    Ok(())
}

fn create_file(
    review: &Review,
    file: &FileEdit,
    name: &str,
    cancel: &CancellationToken,
) -> io::Result<Replacement> {
    let (parent, target) = file.current_parent(&review.current_base()?)?;
    require_absent(&parent, target)?;
    let temp = OsStr::new(name);
    let staged = stage_file(&parent, temp, file)?;
    file.current_parent(&review.current_base()?)?;
    check_staged(file, &parent, temp, &staged)?;
    if cancel.is_cancelled() {
        return Err(refuse("Cancelled before creating this file"));
    }
    match parent.rename_noreplace(Path::new(""), temp, target) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(Replacement::Conflict(format!(
                "Creation target exists. The staged contents were kept at {name}."
            )));
        }
        other => other?,
    }
    match parent
        .sync(Path::new(""))
        .and_then(|()| verify_installed(review, file, &parent, target, &staged))
    {
        Ok(stamp) => Ok(Replacement::Applied(Some(stamp))),
        Err(error) => Ok(Replacement::Uncertain(format!(
            "{error}. Inspect the creation target and recovery record."
        ))),
    }
}

fn remove_created_file(
    review: &Review,
    file: &FileEdit,
    parent: &Dir,
    target: &OsStr,
    temporary: &OsStr,
    cancel: &CancellationToken,
) -> io::Result<Replacement> {
    check_file(&review.current_base()?, file)?;
    if cancel.is_cancelled() {
        return Err(refuse("Cancelled before undoing this file creation"));
    }
    parent.rename_noreplace(Path::new(""), target, temporary)?;
    let checked = parent.sync(Path::new("")).and_then(|()| {
        check_displaced(file, parent, temporary)?;
        let (current_parent, current_target) = file.current_parent(&review.current_base()?)?;
        require_absent(&current_parent, current_target)
    });
    match checked {
        Ok(()) => Ok(Replacement::Applied(None)),
        Err(error) => Ok(Replacement::Uncertain(format!(
            "{error}. Inspect {temporary:?} and the creation target."
        ))),
    }
}

pub fn apply(home: &Path, review: Review, cancel: &CancellationToken) -> io::Result<Report> {
    apply_named(home, review, Uuid::new_v4(), cancel)
}

fn apply_named(
    home: &Path,
    review: Review,
    id: Uuid,
    cancel: &CancellationToken,
) -> io::Result<Report> {
    let base = review.current_base()?;
    for file in &review.files {
        file.preflight(&base)
            .map_err(|e| describe_path(file.path(), e))?;
    }
    if cancel.is_cancelled() {
        return Err(refuse("cancelled before writing files"));
    }
    let directory = state(home, id);
    private::ensure_dirs(home, &directory)?;
    for path in [home.join(AREA), directory.clone()] {
        let metadata = std::fs::symlink_metadata(path)?;
        // SAFETY: geteuid has no preconditions.
        if !metadata.is_dir()
            || metadata.mode() & 0o7777 != 0o700
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(refuse("edit recovery needs a private mode-0700 directory"));
        }
    }
    let durable = directory.canonicalize()?;
    let relative = durable
        .strip_prefix("/")
        .map_err(|_| refuse("recovery directory must be absolute"))?;
    Dir::open_base(Path::new("/"))?.walk_durable(relative, private::DIR_MODE)?;
    let version = if review.files.iter().all(|file| file.operation.is_replace()) {
        1
    } else {
        2
    };
    let manifest = Manifest { version, review };
    save(home, &directory, "review.json", &manifest)?;
    if let (Some(turn), Some(parent)) = (&manifest.review.turn, manifest.review.reverts) {
        history::record_revision(home, turn.original, id, parent)?;
    }
    let mut report = Report {
        recovery: id.to_string(),
        status: "applied",
        files: Vec::new(),
    };
    let mut installed = BTreeMap::new();
    for (index, file) in manifest.review.files.iter().enumerate() {
        let result = if report.status != "applied" || cancel.is_cancelled() {
            report.status = "incomplete";
            ("not_attempted", None)
        } else {
            match apply_file(&manifest.review, file, &temporary(id, index), cancel) {
                Ok(Replacement::Applied(stamp)) => {
                    if let Some(stamp) = stamp {
                        installed.insert(file.path().to_owned(), stamp);
                    }
                    ("applied", None)
                }
                Ok(Replacement::Conflict(error)) => ("conflict", Some(error)),
                Ok(Replacement::Uncertain(error)) => ("unconfirmed", Some(error)),
                Err(error) => ("refused", Some(error.to_string())),
            }
        };
        if result.0 != "applied" {
            report.status = "incomplete";
        }
        report.files.push(FileReport {
            path: file.path().to_owned(),
            status: result.0,
            detail: result.1,
        });
    }
    let result = SavedResult {
        report: &report,
        installed,
    };
    save(home, &directory, "result.json", &result).map_err(|error| {
        refuse(format!(
            "Could not save the edit result ({error}). Inspect recovery {}.",
            report.recovery
        ))
    })?;
    Ok(report)
}

fn read_manifest(home: &Path, id: Uuid) -> io::Result<Manifest> {
    read_manifest_bounded(home, id, &mut (MAX_RECORD as u64))
}

fn read_manifest_bounded(home: &Path, id: Uuid, budget: &mut u64) -> io::Result<Manifest> {
    let directory = state(home, id);
    let file = private::open_read(home, &directory.join("review.json"))?;
    let len = file.metadata()?.len();
    if len > MAX_RECORD as u64 || len > *budget {
        return Err(refuse("recovery record exceeds budget"));
    }
    *budget -= len;
    let manifest: Manifest = serde_json::from_reader(file.take(len))?;
    if !matches!(manifest.version, 1 | 2)
        || (manifest.version == 1
            && manifest
                .review
                .files
                .iter()
                .any(|file| !file.operation.is_replace()))
    {
        return Err(refuse("unsupported recovery record"));
    }
    Ok(manifest)
}

fn read_result(home: &Path, id: Uuid) -> io::Result<PriorResult> {
    let file = private::open_read(home, &state(home, id).join("result.json"))?;
    if file.metadata()?.len() > MAX_RESULT as u64 {
        return Err(refuse("edit outcome exceeds recovery budget"));
    }
    let result: PriorResult = serde_json::from_reader(file.take(MAX_RESULT as u64))?;
    if result.recovery != id || !(1..=MAX_EDITS).contains(&result.files.len()) {
        return Err(refuse("edit outcome does not match its recovery record"));
    }
    Ok(result)
}

/// Prepare the inverse of a recorded edit. Only files confirmed as applied
/// are eligible. All eligible files must still match before any can change.
pub fn preview_revert(
    home: &Path,
    root: &Path,
    id: &str,
    max_write: usize,
    cancel: &CancellationToken,
) -> io::Result<Review> {
    let id = Uuid::parse_str(id).map_err(|_| refuse("invalid edit recovery ID"))?;
    let mut original = read_manifest(home, id)?.review;
    if original.root != root.canonicalize()? {
        return Err(refuse("select the workspace recorded for this edit"));
    }
    let base = original.current_base()?;
    let result = read_result(home, id).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            refuse("edit has no durable outcome; inspect its recovery record")
        } else {
            error
        }
    })?;
    if result.files.len() != original.files.len() {
        return Err(refuse("edit outcome does not match its recovery record"));
    }
    let mut files = Vec::new();
    let mut budget = 0;
    for (mut file, outcome) in original.files.into_iter().zip(result.files) {
        if outcome.path != file.path() {
            return Err(refuse("edit outcome does not match its reviewed paths"));
        }
        if outcome.status != "applied" {
            continue;
        }
        if cancel.is_cancelled() {
            return Err(refuse("edit revert review cancelled"));
        }
        let cap = max_write.min(MAX_TEXT - budget);
        let size = file.before.len().max(file.after.len());
        if size > cap {
            return Err(describe_path(
                file.path(),
                refuse("file exceeds the edit budget"),
            ));
        }
        file.reverse(&base, result.installed.get(file.path()), cap)
            .map_err(|error| describe_path(file.path(), error))?;
        files.push(file);
        budget += size;
    }
    if files.is_empty() {
        return Err(refuse("edit has no confirmed applied files to revert"));
    }
    original.files = files;
    original.reverts = Some(id);
    Ok(original)
}

impl FileEdit {
    fn reverse(&mut self, base: &Dir, installed: Option<&Stamp>, cap: usize) -> io::Result<()> {
        let (parent, name) = self.current_parent(base)?;
        let operation = match self.operation {
            Operation::Remove => {
                require_absent(&parent, name)?;
                self.stamp = None;
                Operation::Create
            }
            Operation::Create | Operation::Replace => {
                let (current, stamp) = open_owned(&parent, name, self.parent.device)?;
                let matches = match (self.operation, installed) {
                    (_, Some(expected)) => *expected == stamp,
                    // v1 replacement outcomes could omit the installed inode.
                    (Operation::Replace, None) => {
                        let prior = self.expected_stamp()?;
                        (stamp.mode, stamp.uid, stamp.gid) == (prior.mode, prior.uid, prior.gid)
                    }
                    (Operation::Create, None) => {
                        return Err(refuse("creation has no confirmed installed identity"))
                    }
                    (Operation::Remove, None) => unreachable!(),
                };
                if !matches || load_file(&current, &stamp, cap)? != self.after {
                    return Err(refuse("file changed since this edit was applied"));
                }
                self.stamp = Some(stamp);
                if self.operation == Operation::Create {
                    Operation::Remove
                } else {
                    Operation::Replace
                }
            }
        };
        if operation == Operation::Replace {
            let mut fragments = self.reversed_fragments()?;
            self.first = fragments.remove(0);
            self.additional = fragments;
        } else {
            let edit = Edit {
                path: self.path().into(),
                old_string: self.after.clone(),
                new_string: self.before.clone(),
            };
            self.first = Fragment::whole_file(edit);
        }
        self.operation = operation;
        std::mem::swap(&mut self.before, &mut self.after);
        Ok(())
    }
}

pub fn inspect(home: &Path, id: &str, export: Option<&str>) -> io::Result<serde_json::Value> {
    let id = Uuid::parse_str(id).map_err(|_| refuse("invalid edit recovery ID"))?;
    let directory = state(home, id);
    let manifest = read_manifest(home, id)?;
    if let Some(path) = export {
        let file = manifest
            .review
            .files
            .iter()
            .find(|file| file.path() == path)
            .ok_or_else(|| refuse("path is absent from the reviewed edit"))?;
        if file.operation == Operation::Create {
            return Err(refuse("the reviewed creation had no original file"));
        }
        return Ok(serde_json::Value::String(file.before.clone()));
    }
    let base = manifest.review.current_base();
    let snapshot = |file: &FileEdit, index| {
        let base = base.as_ref().map_err(|error| refuse(error.to_string()))?;
        let (path, name) = approved_path(file.path())?;
        let parent = base.walk(path, None)?;
        if Directory::new(&parent)? != file.parent {
            return Ok(serde_json::json!({"current": "parent_changed"}));
        }
        // The displaced file may still be available after the user removes
        // the current file. Only look for it in the verified original parent.
        let artifact = temporary(id, index);
        let kept = parent.stat_nofollow(Path::new(&artifact)).is_ok();
        let mut observed = match file.current_version(&parent, name) {
            Ok(position) => serde_json::json!({"current": position}),
            Err(error) => serde_json::json!({"current":"unavailable","detail":error.to_string()}),
        };
        observed["preserved_name"] = serde_json::json!(kept.then_some(artifact));
        Ok::<_, io::Error>(observed)
    };
    let files: Vec<_> = manifest.review.files.iter().enumerate().map(|(index, file)| {
        let mut entry = serde_json::json!({
            "path": file.path(),
            "observed": snapshot(file, index).unwrap_or_else(|error| serde_json::json!({"current":"unavailable","detail":error.to_string()})),
        });
        if !file.operation.is_replace() {
            entry["operation"] = serde_json::json!(file.operation);
        }
        entry
    }).collect();
    let mut outcome: serde_json::Value =
        match private::open_read(home, &directory.join("result.json")) {
            Ok(file) => serde_json::from_reader(file.take(MAX_RESULT as u64))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => serde_json::Value::Null,
            Err(error) => return Err(error),
        };
    if let Some(record) = outcome.as_object_mut() {
        record.remove("installed");
    }
    let mut report = serde_json::json!({"recovery": id, "recorded": outcome, "files": files});
    if let Some(source) = manifest.review.reverts {
        report["reverts"] = serde_json::json!(source);
    }
    if let Some(turn) = manifest.review.turn {
        report["turn"] = serde_json::json!(turn);
    }
    Ok(report)
}

pub fn list_recovery(home: &Path) -> io::Result<serde_json::Value> {
    let directory = home.join(AREA);
    let ids = match private::list_names_bounded(home, &directory, 1024) {
        Ok(mut names) => {
            names.retain(|name| Uuid::parse_str(name).is_ok());
            names.sort();
            names
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok(serde_json::json!({"recovery":ids}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("work");
        let home = temp.path().join("home");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "apple\n").unwrap();
        std::fs::write(root.join("b.txt"), "berry\n").unwrap();
        std::fs::write(root.join("outside.txt"), "keep\n").unwrap();
        (temp, root, home)
    }

    fn plan(root: &Path) -> Review {
        let request = br#"{"edits":[{"path":"a.txt","old_string":"apple","new_string":"pear"},{"path":"b.txt","old_string":"berry","new_string":"plum"}]}"#;
        preview(
            root,
            read_edits(request.as_slice()).unwrap(),
            4096,
            &CancellationToken::new(),
        )
        .unwrap()
    }

    #[test]
    fn review_numbers_exact_fragments_without_exposing_neighboring_text() {
        let (_temp, root, _home) = fixtures();
        std::fs::write(root.join("a.txt"), "private\nλ old\r\n\tend suffix").unwrap();
        let request = br#"{"edits":[{"path":"a.txt","old_string":"old\r\n\tend","new_string":"new\n\u001b[2J\n "},{"path":"b.txt","old_string":"berry","new_string":""}]}"#;
        let review = preview(
            &root,
            read_edits(request.as_slice()).unwrap(),
            4096,
            &CancellationToken::new(),
        )
        .unwrap();
        let changes = review.changes();
        assert_eq!((changes[0].line, changes[0].column), (2, 3));
        assert_eq!(
            changes[0].diff,
            r#""a.txt" · line 2, column 3
- 2 | "old\r\n"
- 3 | "\tend"
+ 2 | "new\n"
+ 3 | "\u{1b}[2J\n"
+ 4 | " "
"#
        );
        assert!(changes[1].diff.ends_with("- 1 | \"berry\"\n+ (delete)\n"));
    }

    #[test]
    fn overlapping_replacements_have_no_unique_review_position() {
        let (_temp, root, home) = fixtures();
        std::fs::write(root.join("a.txt"), "λλλ").unwrap();
        let request = r#"{"edits":[{"path":"a.txt","old_string":"λλ","new_string":"λ"}]}"#;
        let error = preview(
            &root,
            read_edits(request.as_bytes()).unwrap(),
            4096,
            &CancellationToken::new(),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("unique"));
        assert!(!home.exists());
    }

    #[test]
    fn stale_review_is_refused_before_any_replacement_or_recovery_write() {
        let (_temp, root, home) = fixtures();
        let review = plan(&root);
        std::fs::write(root.join("b.txt"), "editor update\n").unwrap();
        assert!(apply(&home, review, &CancellationToken::new()).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "apple\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "editor update\n"
        );
        assert!(!home.exists());
    }

    #[test]
    fn partial_edit_reports_every_file_and_keeps_the_originals() {
        let (_temp, root, home) = fixtures();
        let review = plan(&root);
        let locked = File::open(root.join("b.txt")).unwrap();
        // SAFETY: the descriptor remains live until after apply.
        assert_eq!(
            unsafe { libc::flock(locked.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let report = apply(&home, review, &CancellationToken::new()).unwrap();
        assert_eq!(report.status, "incomplete");
        assert_eq!(report.files[0].status, "applied");
        assert_eq!(report.files[1].status, "refused");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "pear\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "berry\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("outside.txt")).unwrap(),
            "keep\n"
        );
        let record = inspect(&home, &report.recovery, None).unwrap();
        assert_eq!(record["files"][0]["observed"]["current"], "proposed");
        assert_eq!(record["files"][1]["observed"]["current"], "original");
        let old = root.join(
            record["files"][0]["observed"]["preserved_name"]
                .as_str()
                .unwrap(),
        );
        assert_eq!(std::fs::read_to_string(old).unwrap(), "apple\n");
        assert_eq!(
            inspect(&home, &report.recovery, Some("a.txt")).unwrap(),
            "apple\n"
        );
        let cancel = CancellationToken::new();
        let reverse = preview_revert(&home, &root, &report.recovery, 4096, &cancel).unwrap();
        let restored = apply(&home, reverse, &cancel).unwrap();
        assert_eq!(restored.status, "applied");
        assert_eq!(restored.files.len(), 1);
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"apple\n");
        assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"berry\n");
    }

    #[test]
    fn partial_batch_can_reverse_its_confirmed_creation_after_a_later_refusal() {
        let (_temp, root, home) = fixtures();
        let cancel = CancellationToken::new();
        let request = br#"{"edits":[
            {"path":"new.rs","create":true,"new_string":"pub const READY: bool = true;\n"},
            {"path":"b.txt","old_string":"berry","new_string":"plum"},
            {"path":"a.txt","old_string":"apple","new_string":"pear"}]}"#;
        let review = preview(
            &root,
            read_edits(request.as_slice()).unwrap(),
            4096,
            &cancel,
        )
        .unwrap();
        let locked = File::open(root.join("b.txt")).unwrap();
        locked.try_lock().unwrap();
        let report = apply(&home, review, &cancel).unwrap();
        assert_eq!(report.status, "incomplete");
        assert_eq!(
            report
                .files
                .iter()
                .map(|file| file.status)
                .collect::<Vec<_>>(),
            ["applied", "refused", "not_attempted"]
        );
        assert_eq!(
            std::fs::read(root.join("new.rs")).unwrap(),
            b"pub const READY: bool = true;\n"
        );
        assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"berry\n");
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"apple\n");
        let undo = preview_revert(&home, &root, &report.recovery, 4096, &cancel).unwrap();
        assert_eq!(undo.files.len(), 1);
        let restored = apply(&home, undo, &cancel).unwrap();
        assert_eq!(restored.status, "applied");
        assert!(!root.join("new.rs").exists());
        assert_eq!(
            std::fs::read(root.join(temporary(Uuid::parse_str(&restored.recovery).unwrap(), 0)))
                .unwrap(),
            b"pub const READY: bool = true;\n"
        );
    }

    #[test]
    fn creation_rejects_ambiguous_requests_and_unverified_parents() {
        let (_temp, root, home) = fixtures();
        let cancel = CancellationToken::new();
        std::os::unix::fs::symlink(".", root.join("alias")).unwrap();
        for request in [
            r#"{"edits":[{"path":"new","new_string":"x"}]}"#,
            r#"{"edits":[{"path":"new","create":true,"old_string":"","new_string":"x"}]}"#,
            r#"{"edits":[{"path":"new","create":true,"new_string":"x"},{"path":"new","create":true,"new_string":"y"}]}"#,
            r#"{"edits":[{"path":"new","create":true,"new_string":"x"},{"path":"new","old_string":"x","new_string":"y"}]}"#,
            r#"{"edits":[{"path":"new","remove":true,"new_string":""}]}"#,
            r#"{"edits":[{"path":"a.txt","create":true,"new_string":""}]}"#,
            r#"{"edits":[{"path":"missing/new","create":true,"new_string":""}]}"#,
            r#"{"edits":[{"path":"alias/new","create":true,"new_string":""}]}"#,
            r#"{"edits":[{"path":"../new","create":true,"new_string":""}]}"#,
        ] {
            assert!(
                read_edits(request.as_bytes())
                    .and_then(|edits| preview(&root, edits, 4096, &cancel))
                    .is_err(),
                "{request}"
            );
        }
        assert!(!root.join("new").exists());
        assert!(!home.exists());
    }

    #[test]
    fn concurrent_confirmed_creations_have_one_winner_and_do_not_overwrite() {
        let (_temp, root, home) = fixtures();
        let cancel = CancellationToken::new();
        let reviews = ["left", "right"].map(|contents| {
            let request =
                serde_json::json!({"edits":[{"path":"new","create":true,"new_string":contents}]});
            preview(
                &root,
                read_edits(request.to_string().as_bytes()).unwrap(),
                4096,
                &cancel,
            )
            .unwrap()
        });
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            reviews
                .map(|review| {
                    let (home, cancel, barrier) = (&home, &cancel, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        apply(home, review, cancel)
                    })
                })
                .map(|worker| worker.join().unwrap())
        });
        let winners: Vec<_> = results
            .iter()
            .enumerate()
            .filter(|(_, result)| {
                result
                    .as_ref()
                    .is_ok_and(|report| report.status == "applied")
            })
            .collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("new")).unwrap(),
            ["left", "right"][winners[0].0]
        );
    }

    #[test]
    fn pre_exchange_refusal_preserves_the_other_writers_temporary_file() {
        for stale_target in [false, true] {
            let (_temp, root, _) = fixtures();
            let review = plan(&root);
            let file = &review.files[0];
            let (parent, target, _opened) =
                check_file(&review.current_base().unwrap(), file).unwrap();
            let name = temporary(Uuid::new_v4(), 0);
            let temporary = OsStr::new(&name);
            let staged_path = root.join(&name);
            let moved = root.join("relocated-stage.txt");
            let staged = stage_file(&parent, temporary, file).unwrap();
            std::fs::rename(&staged_path, &moved).unwrap();
            std::fs::write(&staged_path, "a different writer's temporary contents").unwrap();
            if stale_target {
                std::fs::write(root.join(target), "another target version").unwrap();
            }
            let error = swap_staged(
                &review,
                file,
                &parent,
                target,
                temporary,
                &staged,
                &CancellationToken::new(),
            )
            .unwrap_err();
            assert!(error.to_string().contains(if stale_target {
                "The file changed"
            } else {
                "The staged file changed"
            }));
            assert_eq!(
                std::fs::read_to_string(staged_path).unwrap(),
                "a different writer's temporary contents"
            );
            assert_eq!(std::fs::read_to_string(moved).unwrap(), "pear\n");
            assert_eq!(
                std::fs::read_to_string(root.join(target)).unwrap(),
                if stale_target {
                    "another target version"
                } else {
                    "apple\n"
                }
            );
        }
    }

    #[test]
    fn symlinks_hard_links_and_unbounded_or_ambiguous_edits_are_refused() {
        let (_temp, root, home) = fixtures();
        let request = || {
            read_edits(
                br#"{"edits":[{"path":"a.txt","old_string":"apple","new_string":"pear"}]}"#
                    .as_slice(),
            )
            .unwrap()
        };
        std::fs::hard_link(root.join("a.txt"), root.join("alias")).unwrap();
        let cancel = CancellationToken::new();
        assert!(preview(&root, request(), 4096, &cancel).is_err());
        std::fs::remove_file(root.join("alias")).unwrap();
        assert!(preview(&root, request(), 3, &cancel).is_err());
        std::fs::write(root.join("a.txt"), "apple apple").unwrap();
        assert!(preview(&root, request(), 4096, &cancel).is_err());
        std::fs::remove_file(root.join("a.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("b.txt"), root.join("a.txt")).unwrap();
        assert!(preview(&root, request(), 4096, &cancel).is_err());
        assert!(!home.exists());
    }
}
