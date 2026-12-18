//! Owner-only encrypted OAuth slots. Encrypted records are bound to exact
//! operator pins, TLS trust, and the chosen slot. No credentials in Debug.
use super::{introspection, refused};
use crate::{beneath::Dir, private};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
};
use uuid::Uuid;

const MAGIC: &[u8] = b"SHMO1";
const MAX_RECORD: usize = 20 * 1024;
const FOLDER: &str = "mcp-oauth-credentials";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

impl Credentials {
    pub(super) fn valid(&self) -> bool {
        introspection::valid_token(&self.access_token)
            && self
                .refresh_token
                .as_ref()
                .is_none_or(|t| introspection::valid_token(t))
            && self.refresh_token.as_ref() != Some(&self.access_token)
    }
}

pub(super) struct LockedSlot {
    dir: Dir,
    name: String,
    _lock: File,
}

pub(super) struct Vault {
    slot: LockedSlot,
    key: aead::LessSafeKey,
    binding: [u8; 32],
}

fn private_file(file: &File) -> io::Result<()> {
    let metadata = file
        .metadata()
        .map_err(|_| refused("cannot inspect OAuth private state"))?;
    // SAFETY: geteuid returns the caller's UID.
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7177 != 0
    {
        return Err(refused(
            "OAuth private state must be an owner-only, singly linked regular file",
        ));
    }
    Ok(())
}

fn key_file(path: &Path) -> io::Result<aead::LessSafeKey> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|_| refused("cannot open OAuth credential key"))?;
    private_file(&file)?;
    let mut key = [0u8; 32];
    let mut r = file.take(33);
    r.read_exact(&mut key)
        .map_err(|_| refused("OAuth key must contain exactly 32 raw bytes"))?;
    if r.read(&mut [0u8; 1])? != 0 {
        return Err(refused("OAuth key must contain exactly 32 raw bytes"));
    }
    let result = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &key)
        .map_err(|_| refused("cannot initialize OAuth encryption"));
    key.fill(0);
    result.map(aead::LessSafeKey::new)
}

fn sync_dir(dir: &Dir) -> io::Result<()> {
    dir.sync(Path::new(""))
}

impl LockedSlot {
    pub(super) fn open(home: &Path, name: &str) -> io::Result<Self> {
        if name.is_empty()
            || name.len() > 32
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(refused("invalid OAuth credential slot"));
        }
        let key_dir = home.join(FOLDER);
        private::ensure_dirs(home, &key_dir)?;
        let dir = Dir::open_base(home)?.walk(Path::new(FOLDER), None)?;
        // Refuse inherited shared directories. This is defense against different
        // UIDs, not processes with this operator's own effective privileges.
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: dir owns a live directory fd and metadata's buffer fits stat.
        if unsafe { libc::fstat(dir.as_raw_fd(), metadata.as_mut_ptr()) } != 0 {
            return Err(refused("cannot inspect OAuth credential directory"));
        }
        // SAFETY: successful fstat initialized the entire metadata record.
        let metadata = unsafe { metadata.assume_init() };
        if metadata.st_uid != unsafe { libc::geteuid() } || metadata.st_mode & 0o77 != 0 {
            return Err(refused("OAuth credential directory must be private"));
        }
        let lock_path = format!("{name}.lock");
        let lock = dir.open_file(
            Path::new(&lock_path),
            libc::O_RDWR | libc::O_CREAT,
            0o600,
            None,
        )?;
        private_file(&lock)?;
        // SAFETY: lock fd remains held and open for the lifetime of Vault.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(refused("OAuth credential slot is busy"));
        }
        Ok(Self {
            dir,
            name: format!("{name}.sealed"),
            _lock: lock,
        })
    }

    fn retire(&self) -> io::Result<()> {
        self.dir.unlink(Path::new(""), OsStr::new(&self.name))?;
        sync_dir(&self.dir)
    }

    pub(super) fn read_then_retire(
        self,
        key_path: &Path,
        binding: Option<(&[u8], &[u8])>,
    ) -> io::Result<(Self, Option<Credentials>)> {
        // Decryption is only needed for optional remote cleanup. An unreadable
        // record must not prevent retirement of the explicitly selected slot.
        let (this, contents) = if let Some((pins, ca)) = binding {
            match key_file(key_path) {
                Ok(key) => {
                    let vault = Vault::bind(self, key, pins, ca);
                    let contents = vault.read().ok();
                    (vault.slot, contents)
                }
                Err(_) => (self, None),
            }
        } else {
            (self, None)
        };
        this.retire()?;
        Ok((this, contents))
    }
}

impl Vault {
    pub(super) fn open(
        home: &Path,
        name: &str,
        key: &Path,
        pins: &[u8],
        ca: &[u8],
    ) -> io::Result<Self> {
        let key = key_file(key)?;
        let slot = LockedSlot::open(home, name)?;
        Ok(Self::bind(slot, key, pins, ca))
    }

    fn bind(slot: LockedSlot, key: aead::LessSafeKey, pins: &[u8], ca: &[u8]) -> Self {
        let mut aad = Sha256::new();
        aad.update(MAGIC);
        aad.update(
            slot.name
                .strip_suffix(".sealed")
                .expect("fixed suffix")
                .as_bytes(),
        );
        aad.update(Sha256::digest(pins));
        aad.update(Sha256::digest(ca));
        Self {
            slot,
            key,
            binding: aad.finalize().into(),
        }
    }

    pub(super) fn vacant(&self) -> io::Result<()> {
        match self
            .slot
            .dir
            .open_file(Path::new(&self.slot.name), libc::O_RDONLY, 0, None)
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(refused("OAuth slot already exists or cannot be inspected")),
        }
    }

    pub(super) fn read(&self) -> io::Result<Credentials> {
        let file = self
            .slot
            .dir
            .open_file(Path::new(&self.slot.name), libc::O_RDONLY, 0, None)
            .map_err(|_| refused("OAuth credential slot is missing or inaccessible"))?;
        private_file(&file)?;
        let mut bytes = Vec::new();
        file.take(MAX_RECORD as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD
            || bytes.len() < MAGIC.len() + 12 + 16
            || !bytes.starts_with(MAGIC)
        {
            return Err(refused("invalid encrypted OAuth record"));
        }
        let nonce = aead::Nonce::try_assume_unique_for_key(&bytes[MAGIC.len()..MAGIC.len() + 12])
            .map_err(|_| refused("invalid encrypted OAuth record"))?;
        let plaintext = self
            .key
            .open_in_place(
                nonce,
                aead::Aad::from(self.binding),
                &mut bytes[MAGIC.len() + 12..],
            )
            .map_err(|_| {
                refused("OAuth slot does not match this key, configuration or trust pin")
            })?;
        let decoded = serde_json::from_slice(plaintext);
        bytes.fill(0);
        let result: Credentials = decoded.map_err(|_| refused("invalid decrypted OAuth record"))?;
        if !result.valid() {
            return Err(refused("invalid credentials in OAuth slot"));
        }
        Ok(result)
    }

    /// Take out of active circulation durably BEFORE a consuming network request.
    /// This intentionally requires re-enrollment after an uncertain refresh.
    pub(super) fn take(&self) -> io::Result<Credentials> {
        let data = self.read()?;
        self.slot.retire()?;
        Ok(data)
    }

    pub(super) fn save_new(&self, credentials: &Credentials) -> io::Result<()> {
        self.vacant()?;
        if !credentials.valid() {
            return Err(refused("invalid OAuth credentials"));
        }
        let mut ciphertext =
            serde_json::to_vec(credentials).map_err(|_| refused("cannot encode OAuth record"))?;
        let mut nonce = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| refused("cannot obtain OAuth encryption nonce"))?;
        self.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(self.binding),
                &mut ciphertext,
            )
            .map_err(|_| refused("cannot encrypt OAuth record"))?;
        let temp = format!(".{}.sealed", Uuid::new_v4());
        let mut published = false;
        let result = (|| {
            let mut f = self.slot.dir.open_file(
                Path::new(&temp),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o600,
                None,
            )?;
            f.write_all(MAGIC)?;
            f.write_all(&nonce)?;
            f.write_all(&ciphertext)?;
            f.sync_all()?;
            self.slot.dir.rename_noreplace(
                Path::new(""),
                OsStr::new(&temp),
                OsStr::new(&self.slot.name),
            )?;
            published = true;
            sync_dir(&self.slot.dir)
        })();
        if result.is_err() {
            if published {
                let _ = self
                    .slot
                    .dir
                    .unlink(Path::new(""), OsStr::new(&self.slot.name));
                let _ = sync_dir(&self.slot.dir);
            }
            let _ = self.slot.dir.unlink(Path::new(""), OsStr::new(&temp));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn sealed_slots_bind_configuration_key_and_slot_and_fail_closed_after_take() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let key = temp.path().join("key");
        let other = temp.path().join("other");
        for (path, bytes) in [(&key, [7; 32]), (&other, [8; 32])] {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            file.write_all(&bytes).unwrap();
        }
        let credentials = Credentials {
            access_token: "synthetic-access".into(),
            refresh_token: Some("synthetic-refresh".into()),
        };
        let vault = Vault::open(&home, "agent", &key, b"pins", b"ca").unwrap();
        vault.save_new(&credentials).unwrap();
        assert!(Vault::open(&home, "agent", &key, b"pins", b"ca").is_err());
        let slot = home.join(FOLDER).join("agent.sealed");
        let bytes = std::fs::read(&slot).unwrap();
        assert!(!bytes
            .windows(credentials.access_token.len())
            .any(|w| w == credentials.access_token.as_bytes()));
        assert_eq!(
            std::fs::metadata(&slot).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(vault);
        for (k, pins, ca) in [
            (other.as_path(), b"pins".as_slice(), b"ca".as_slice()),
            (&key, b"changed", b"ca"),
            (&key, b"pins", b"other"),
        ] {
            assert!(Vault::open(&home, "agent", k, pins, ca)
                .unwrap()
                .read()
                .is_err());
        }
        std::fs::write(home.join(FOLDER).join("copied.sealed"), &bytes).unwrap();
        std::fs::set_permissions(
            home.join(FOLDER).join("copied.sealed"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(Vault::open(&home, "copied", &key, b"pins", b"ca")
            .unwrap()
            .read()
            .is_err());
        let vault = Vault::open(&home, "agent", &key, b"pins", b"ca").unwrap();
        assert!(vault.take().is_ok());
        assert!(vault.read().is_err());
        assert!(vault.vacant().is_ok());
    }
}
