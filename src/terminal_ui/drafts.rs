use soulsteads_harness::{beneath::Dir, instructions::sha256_hex, private};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const STASH: &str = "stash.txt";
pub(super) const EDITOR_ENV: &str = "SOULSTEADS_HARNESS_EDITOR";

pub(super) struct Store {
    home: PathBuf,
    dir: PathBuf,
}

impl Store {
    pub(super) fn new(home: &Path, agent: &str, project: Option<&Path>) -> Self {
        let scope = project.map_or_else(
            || "no-project".to_owned(),
            |path| sha256_hex(path.as_os_str().as_bytes()),
        );
        Self {
            home: home.to_owned(),
            dir: Path::new("agents").join(agent).join("drafts").join(scope),
        }
    }

    fn open(&self, create: bool) -> io::Result<Dir> {
        if create {
            private::ensure_dirs(&self.home, &self.home.join(&self.dir))?;
        }
        let dir = Dir::open_base(&self.home)?.walk(&self.dir, None)?;
        let meta = dir.metadata()?;
        if meta.mode() & 0o077 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "draft directory must be private and owned by the current user",
            ));
        }
        Ok(dir)
    }

    pub(super) fn stash(&self, text: &str) -> io::Result<()> {
        validate(text)?;
        let dir = self.open(true)?;
        let temp = format!(".stash-{}", uuid::Uuid::new_v4());
        let mut file = dir.open_file(
            Path::new(&temp),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            private::FILE_MODE,
            None,
        )?;
        let result = (|| {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            dir.rename_noreplace(Path::new(""), OsStr::new(&temp), OsStr::new(STASH))
        })();
        if result.is_err() {
            let _ = dir.unlink(Path::new(""), OsStr::new(&temp));
        }
        result?;
        dir.sync(Path::new(""))
    }

    pub(super) fn restore(&self) -> io::Result<String> {
        read(&self.open(false)?, Path::new(STASH), false)
    }

    pub(super) fn delete(&self) -> io::Result<()> {
        let dir = self.open(false)?;
        dir.unlink(Path::new(""), OsStr::new(STASH))?;
        dir.sync(Path::new(""))
    }

    pub(super) fn editor(&self, text: &str, program: OsString) -> io::Result<Editor> {
        validate(text)?;
        let path = self.home.join(&self.dir);
        let dir = self.open(true)?;
        let temp = tempfile::Builder::new()
            .prefix(".edit-")
            .permissions(std::fs::Permissions::from_mode(private::DIR_MODE))
            .tempdir_in(std::path::absolute(path)?)?;
        let name = Path::new(
            temp.path()
                .file_name()
                .ok_or_else(|| io::Error::other("missing temporary directory name"))?,
        )
        .join("draft.txt");
        let mut file = dir.open_file(
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            private::FILE_MODE,
            None,
        )?;
        file.write_all(text.as_bytes())?;
        Ok(Editor {
            temp,
            program,
            dir,
            name,
        })
    }
}

fn validate(text: &str) -> io::Result<()> {
    if text.len() > super::MAX_TEXT || super::terminal_safe(text, true) != text {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "draft must be at most 64 KiB and contain no terminal control characters",
        ));
    }
    Ok(())
}

fn read(dir: &Dir, name: &Path, editor: bool) -> io::Result<String> {
    let file = dir.open_file(name, libc::O_RDONLY, 0, None)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "draft must be a private regular file owned by the current user",
        ));
    }
    let mut text = String::new();
    file.take(super::MAX_TEXT as u64 + 1)
        .read_to_string(&mut text)?;
    if editor && text.len() <= super::MAX_TEXT {
        text = text.replace("\r\n", "\n");
    }
    validate(&text)?;
    Ok(text)
}

pub(super) struct Editor {
    temp: tempfile::TempDir,
    program: OsString,
    dir: Dir,
    name: PathBuf,
}

impl Editor {
    pub(super) async fn run(self, stop: &CancellationToken) -> io::Result<String> {
        let path = self.temp.path().join("draft.txt");
        let mut child = tokio::process::Command::new(&self.program)
            .arg(path)
            .kill_on_drop(true)
            .spawn()?;
        let status = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                child.kill().await?;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "editor interrupted"));
            }
            result = child.wait() => result?,
        };
        if !status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("editor exited with {status}"),
            ));
        }
        read(&self.dir, &self.name, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn stash_is_private_project_and_agent_scoped_and_never_replaced() {
        let home = tempfile::tempdir().unwrap();
        let build = Store::new(home.path(), "agent", Some(Path::new("/build")));
        let other = Store::new(home.path(), "agent", Some(Path::new("/other")));
        let other_agent = Store::new(home.path(), "other-agent", Some(Path::new("/build")));
        let no_project = Store::new(home.path(), "agent", None);

        build.stash("one\n\ttwo\n").unwrap();
        let scope = home.path().join(&build.dir);
        assert_eq!(fs::metadata(&scope).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(scope.join(STASH)).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            build.stash("replacement").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(build.restore().unwrap(), "one\n\ttwo\n");
        for store in [other, other_agent, no_project] {
            assert_eq!(store.restore().unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        assert_eq!(fs::read_dir(scope).unwrap().count(), 1);
        build.delete().unwrap();
        assert_eq!(build.restore().unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn stash_refuses_nonprivate_or_unsafe_state() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path(), "agent", None);
        let scope = home.path().join(&store.dir);
        private::ensure_dirs(home.path(), &scope).unwrap();
        let target = home.path().join("outside");
        fs::write(&target, "outside draft state").unwrap();
        symlink(&target, scope.join(STASH)).unwrap();
        assert!(store.restore().is_err());
        assert!(store.stash("new").is_err());
        store.delete().unwrap();
        assert_eq!(fs::read_to_string(target).unwrap(), "outside draft state");

        fs::set_permissions(&scope, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            store.stash("draft").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!scope.join(STASH).exists());
    }

    #[tokio::test]
    async fn editor_rejects_oversized_invalid_and_cancelled_results_and_removes_temp() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path(), "agent", None);
        let stop = CancellationToken::new();
        for bytes in [
            vec![b'a'; super::super::MAX_TEXT + 1],
            vec![0xff],
            vec![0x1b],
        ] {
            let editor = store.editor("original", "true".into()).unwrap();
            let temp = editor.temp.path().to_owned();
            fs::write(temp.join("draft.txt"), bytes).unwrap();
            assert_eq!(
                editor.run(&stop).await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(!temp.exists());
        }
        let editor = store.editor("original", "true".into()).unwrap();
        let temp = editor.temp.path().to_owned();
        stop.cancel();
        assert_eq!(
            editor.run(&stop).await.unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!temp.exists());
    }
}
