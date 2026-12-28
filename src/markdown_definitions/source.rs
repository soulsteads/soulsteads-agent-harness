//! Bounded read and final rebind for a selected definition preview. No
//! canonicalization, ambient discovery, or permission to use it at runtime.

use super::{InspectionError, MAX_DEFINITION_BYTES};
use crate::beneath::Dir;
use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

pub(super) struct Source {
    path: PathBuf,
    snapshot: Snapshot,
}

struct Snapshot {
    directories: Vec<DirectoryIdentity>,
    _file: File,
    identity: FileIdentity,
    bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    gid: u32,
}

impl From<&Metadata> for Identity {
    fn from(md: &Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            mode: md.mode(),
            uid: md.uid(),
            gid: md.gid(),
        }
    }
}

#[derive(Default)]
pub(super) struct ReadSet(BTreeMap<Identity, Rc<Dir>>);

struct DirectoryIdentity {
    identity: Identity,
    // Initial capture pins each inode through recheck. The recheck itself
    // needs only the fresh, live path walk; it retains no second set of pins.
    _pin: Option<Rc<Dir>>,
}

impl DirectoryIdentity {
    fn capture(dir: &Dir, readers: Option<&mut ReadSet>) -> Result<Self, InspectionError> {
        let md = dir.metadata().map_err(|_| InspectionError::Unavailable)?;
        let identity = Identity::from(&md);
        let pin = readers.map(|pool| pool.pin(dir, &identity)).transpose()?;
        Ok(Self {
            identity,
            _pin: pin,
        })
    }
}

impl ReadSet {
    fn pin(&mut self, dir: &Dir, identity: &Identity) -> Result<Rc<Dir>, InspectionError> {
        // Shares inode lifetime only. The path walk still uses freshly opened
        // descriptors, which can differ in mount context for the same inode.
        let retained = match self.0.entry(identity.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => Rc::clone(entry.get()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let pin = dir
                    .walk(Path::new(""), None)
                    .map_err(|_| InspectionError::Unavailable)?;
                Rc::clone(entry.insert(Rc::new(pin)))
            }
        };
        Ok(retained)
    }
}

#[derive(PartialEq, Eq)]
struct FileIdentity {
    inode: Identity,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    fn check(file: &File) -> Result<Self, InspectionError> {
        let md = file.metadata().map_err(|_| InspectionError::Unavailable)?;
        if !md.is_file() || md.nlink() != 1 {
            return Err(InspectionError::Unavailable);
        }
        if md.len() > MAX_DEFINITION_BYTES as u64 {
            return Err(InspectionError::TooLarge);
        }
        Ok(Self {
            inode: (&md).into(),
            size: md.len(),
            modified: (md.mtime(), md.mtime_nsec()),
            changed: (md.ctime(), md.ctime_nsec()),
        })
    }
}

impl Source {
    pub(super) fn read(root: &Path, relative: &Path) -> Result<Self, InspectionError> {
        Self::read_with(root, relative, &mut ReadSet::default())
    }

    pub(super) fn read_with(
        root: &Path,
        relative: &Path,
        readers: &mut ReadSet,
    ) -> Result<Self, InspectionError> {
        if root.as_os_str().is_empty()
            || relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(InspectionError::Unavailable);
        }
        let path = if root.is_absolute() {
            root.join(relative)
        } else {
            std::env::current_dir()
                .map_err(|_| InspectionError::Unavailable)?
                .join(root)
                .join(relative)
        };
        let snapshot = Snapshot::capture(&path, Some(readers))?;
        Ok(Self { path, snapshot })
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.snapshot.bytes
    }

    pub(super) fn recheck(&self) -> Result<(), InspectionError> {
        // Reopen the original name from /, not from a retained parent that
        // could now refer to a detached tree with the same leaf and bytes.
        let reopened = Snapshot::capture(&self.path, None).map_err(|_| InspectionError::Changed)?;
        if !self
            .snapshot
            .directory_identities()
            .eq(reopened.directory_identities())
            || self.snapshot.identity != reopened.identity
            || self.snapshot.bytes != reopened.bytes
        {
            return Err(InspectionError::Changed);
        }
        Ok(())
    }
}

impl Snapshot {
    fn directory_identities(&self) -> impl Iterator<Item = &Identity> {
        self.directories.iter().map(|directory| &directory.identity)
    }

    fn capture(path: &Path, mut readers: Option<&mut ReadSet>) -> Result<Self, InspectionError> {
        let slash = Path::new("/");
        let rel = path
            .strip_prefix(slash)
            .map_err(|_| InspectionError::Unavailable)?;
        let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) else {
            return Err(InspectionError::Unavailable);
        };
        let mut dir = Dir::open_base(slash).map_err(|_| InspectionError::Unavailable)?;
        let mut directories = vec![DirectoryIdentity::capture(&dir, readers.as_deref_mut())?];
        for part in parent.components() {
            let Component::Normal(part) = part else {
                return Err(InspectionError::Unavailable);
            };
            dir = dir
                .walk(Path::new(part), None)
                .map_err(|_| InspectionError::Unavailable)?;
            directories.push(DirectoryIdentity::capture(&dir, readers.as_deref_mut())?);
        }

        let leaf = Path::new(name);
        // Refuse known special leaves before open. The open itself also uses
        // NOFOLLOW, NONBLOCK and NOCTTY; only descriptor metadata admits bytes.
        let (mode, links) = dir
            .stat_nofollow(leaf)
            .map_err(|_| InspectionError::Unavailable)?;
        if u64::from(mode) != u64::from(libc::S_IFREG) || links != 1 {
            return Err(InspectionError::Unavailable);
        }
        let file = dir
            .open_file(leaf, libc::O_RDONLY, 0, None)
            .map_err(|_| InspectionError::Unavailable)?;
        let identity = FileIdentity::check(&file)?;
        let mut bytes = Vec::with_capacity(identity.size as usize);
        (&file)
            .take(MAX_DEFINITION_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| InspectionError::Unavailable)?;
        if bytes.len() as u64 != identity.size
            || FileIdentity::check(&file).map_err(|_| InspectionError::Changed)? != identity
        {
            return Err(InspectionError::Changed);
        }
        Ok(Self {
            directories,
            _file: file,
            identity,
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture_dir() -> tempfile::TempDir {
        // The OS may spell its temporary directory through a symlink.
        tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
    }

    #[test]
    fn recheck_checks_ancestors_even_when_the_leaf_itself_did_not_change() {
        let dir = fixture_dir();
        let root = dir.path().join("ancestor/team");
        let rel = Path::new("reviewer/AGENT.md");
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"original").unwrap();
        let source = Source::read(&root, rel).unwrap();

        let old_ancestor = dir.path().join("old");
        fs::rename(root.parent().unwrap(), &old_ancestor).unwrap();
        fs::create_dir(root.parent().unwrap()).unwrap();
        fs::rename(old_ancestor.join("team"), &root).unwrap();
        let reopened = Source::read(&root, rel).unwrap();
        assert!(source.snapshot.identity == reopened.snapshot.identity);
        assert_eq!(source.bytes(), reopened.bytes());
        assert!(matches!(source.recheck(), Err(InspectionError::Changed)));
    }

    #[test]
    fn recheck_rejects_same_byte_replacements_at_every_level() {
        let rel = Path::new("reviewer/AGENT.md");
        for replaced in [
            "ancestor",
            "ancestor/team",
            "ancestor/team/reviewer",
            "ancestor/team/reviewer/AGENT.md",
        ] {
            let dir = fixture_dir();
            let root = dir.path().join("ancestor/team");
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"original").unwrap();
            let source = Source::read(&root, rel).unwrap();
            fs::rename(dir.path().join(replaced), dir.path().join("old")).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"original").unwrap();
            assert!(
                matches!(source.recheck(), Err(InspectionError::Changed)),
                "{replaced}"
            );
        }
    }

    #[test]
    fn recheck_ignores_unrelated_directory_entry_changes_but_not_new_bytes() {
        let dir = fixture_dir();
        let root = dir.path().join("team");
        let rel = Path::new("reviewer/AGENT.md");
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"before").unwrap();
        let source = Source::read(&root, rel).unwrap();
        fs::create_dir(root.join("unrelated")).unwrap();
        fs::write(root.join("reviewer/unrelated"), b"unrelated").unwrap();
        source.recheck().unwrap();
        fs::write(&path, b"edited").unwrap();
        assert!(matches!(source.recheck(), Err(InspectionError::Changed)));
    }
}
