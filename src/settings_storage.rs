//! Portable terminal display preferences. Model and agent configuration use
//! their existing host-owned files and are never loaded by this command.
use crate::{
    config_cli::{status_text, Decision, StorageArgs},
    config_store::{Error, Status, Store},
    product_settings::{Constraint, Field, FieldValue, Product, Snapshot},
};
use clap::Subcommand;
use rustix::fs::{flock, FlockOperation, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use soulsteads_harness::private;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const DISPLAY_FILE: &str = "terminal.json";
const DISPLAY_LIMIT: u64 = 4096;

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Read or set the two local display preferences.
    Display {
        #[arg(long, value_name = "BOOL")]
        render_markdown: Option<bool>,
        #[arg(long, value_name = "BOOL")]
        show_elapsed: Option<bool>,
    },
    /// Choose local or shared storage and review changes before saving.
    Storage {
        #[command(flatten)]
        args: StorageArgs,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Display {
    version: u8,
    pub(crate) render_markdown: bool,
    pub(crate) show_elapsed: bool,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            version: 1,
            render_markdown: true,
            show_elapsed: true,
        }
    }
}

impl Display {
    fn snapshot(self) -> Snapshot {
        Snapshot {
            fields: [
                ("render_markdown", "Render Markdown", self.render_markdown),
                ("show_elapsed", "Show elapsed times", self.show_elapsed),
            ]
            .into_iter()
            .map(|(id, label, value)| Field {
                id: id.into(),
                label: label.into(),
                value: FieldValue::Boolean(value),
                constraint: Constraint::Boolean,
                restart_required: false,
            })
            .collect(),
        }
    }
}

fn root(home: &Path, create: bool) -> Result<Option<PathBuf>, Error> {
    if create {
        private::create_dir_all(home).map_err(|_| Error::Unavailable)?;
    }
    let home = match home.canonicalize() {
        Ok(home) => home,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::Unsafe),
    };
    let root = home.join("preferences");
    if create {
        private::ensure_dirs(&home, &root).map_err(|_| Error::Unsafe)?;
    } else if std::fs::symlink_metadata(&root)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    crate::config_sqlite::check_root(&root)?;
    Ok(Some(root))
}

fn private_file(path: &Path, lock: bool) -> Result<Option<File>, Error> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32);
    if lock {
        options.write(true).create(true).mode(0o600);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if !lock && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::Unsafe),
    };
    let meta = file.metadata().map_err(|_| Error::Unsafe)?;
    if !meta.is_file()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(Error::Unsafe);
    }
    Ok(Some(file))
}

fn read(root: &Path) -> Result<(Option<Vec<u8>>, Display), Error> {
    let Some(file) = private_file(&root.join(DISPLAY_FILE), false)? else {
        return Ok((None, Display::default()));
    };
    let mut bytes = Vec::new();
    file.take(DISPLAY_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Unavailable)?;
    if bytes.len() as u64 > DISPLAY_LIMIT {
        return Err(Error::Invalid);
    }
    let json = crate::strict_json::parse_object(&bytes).map_err(|_| Error::Invalid)?;
    let prefs: Display = serde_json::from_value(serde_json::Value::Object(json.into_map()))
        .map_err(|_| Error::Invalid)?;
    if prefs.version != 1 {
        return Err(Error::Incompatible);
    }
    Ok((Some(bytes), prefs))
}

pub(crate) fn display(home: &Path) -> Result<Display, Error> {
    match root(home, false)? {
        Some(root) => Ok(read(&root)?.1),
        None => Ok(Display::default()),
    }
}

fn lock(root: &Path) -> Result<File, Error> {
    let file = private_file(&root.join(".terminal.lock"), true)?.ok_or(Error::Unsafe)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(|_| Error::Conflict)?;
    Ok(file)
}

fn encode(prefs: Display) -> Result<Vec<u8>, Error> {
    let mut encoded = serde_json::to_vec_pretty(&prefs).map_err(|_| Error::Invalid)?;
    encoded.push(b'\n');
    Ok(encoded)
}

fn stage(root: &Path, data: &[u8]) -> Result<tempfile::NamedTempFile, Error> {
    let mut file = tempfile::NamedTempFile::new_in(root).map_err(|_| Error::Unavailable)?;
    file.write_all(data)
        .and_then(|()| file.as_file().sync_all())
        .map_err(|_| Error::Unavailable)?;
    Ok(file)
}

fn publish(root: &Path, file: tempfile::NamedTempFile) -> Result<(), Error> {
    file.persist(root.join(DISPLAY_FILE))
        .map_err(|_| Error::Unconfirmed)?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| Error::Unconfirmed)
}

fn status(args: &StorageArgs, status: &Status) -> Result<String, Error> {
    if args.json {
        serde_json::to_string(status).map_err(|_| Error::Invalid)
    } else {
        Ok(status_text(status))
    }
}

async fn storage(root: &Path, args: &StorageArgs) -> Result<String, Error> {
    let store = Store::new(root, Product::Harness, "terminal")?;
    let (before, prefs) = read(root)?;
    let snapshot = prefs.snapshot();
    let Some(intent) = args.request_for(Product::Harness)? else {
        return status(args, &store.status(&snapshot).await?);
    };
    let mut plan = store.preview(&snapshot, &intent).await?;
    let store_receipt = plan.confirmation.clone();
    let mut hash = Sha256::new();
    hash.update(b"harness-terminal-settings-review-v1\0");
    hash.update(store_receipt.as_bytes());
    hash.update(before.as_deref().unwrap_or_default());
    plan.confirmation = format!("{:x}", hash.finalize());
    let mut updated = prefs;
    for change in &plan.changes {
        match (change.field.as_str(), &change.value) {
            ("render_markdown", FieldValue::Boolean(value)) => updated.render_markdown = *value,
            ("show_elapsed", FieldValue::Boolean(value)) => updated.show_elapsed = *value,
            _ => return Err(Error::Invalid),
        }
    }
    match args.decision(&plan, "Only terminal display preferences are shared.")? {
        Decision::Report(output) => return Ok(output),
        Decision::Apply => {}
    }
    let _guard = lock(root)?;
    if read(root)?.0 != before {
        return Err(Error::Conflict);
    }
    let encoded = (prefs != updated).then(|| encode(updated)).transpose()?;
    let staged = encoded
        .as_deref()
        .map(|data| stage(root, data))
        .transpose()?;
    store.commit(&snapshot, &intent, &store_receipt).await?;
    if read(root).map_err(|_| Error::Unconfirmed)?.0 != before {
        return Err(Error::Unconfirmed);
    }
    if let Some(staged) = staged {
        publish(root, staged)?;
    }
    let (saved, preferences) = read(root).map_err(|_| Error::Unconfirmed)?;
    let current = store
        .status(&preferences.snapshot())
        .await
        .map_err(|_| Error::Unconfirmed)?;
    if saved != encoded.or(before)
        || current.local_changed
        || current.backend != plan.backend
        || current.scope != plan.scope
        || Some(current.revision) != plan.revision.checked_add(1)
    {
        return Err(Error::Unconfirmed);
    }
    status(args, &current)
}

pub(crate) async fn execute(home: &Path, command: &Command) -> Result<String, Error> {
    match command {
        Command::Display {
            render_markdown: None,
            show_elapsed: None,
        } => serde_json::to_string(&display(home)?).map_err(|_| Error::Invalid),
        Command::Display {
            render_markdown,
            show_elapsed,
        } => {
            let root = root(home, true)?.ok_or(Error::Unsafe)?;
            let _guard = lock(&root)?;
            let (_, mut prefs) = read(&root)?;
            if let Some(value) = render_markdown {
                prefs.render_markdown = *value;
            }
            if let Some(value) = show_elapsed {
                prefs.show_elapsed = *value;
            }
            publish(&root, stage(&root, &encode(prefs)?)?)?;
            serde_json::to_string(&prefs).map_err(|_| Error::Invalid)
        }
        Command::Storage { args } => {
            if matches!(args.command, crate::config_cli::Command::Status) {
                args.request_for(Product::Harness)?;
                if root(home, false)?.is_none() {
                    return status(
                        args,
                        &Status {
                            product: Product::Harness,
                            backend: crate::config_store::Backend::Sqlite,
                            scope: "default".into(),
                            revision: 0,
                            shared_revision: None,
                            local_changed: false,
                            reset_required: false,
                            host: None,
                            port: None,
                            database: None,
                            fields: Display::default().snapshot().fields.len(),
                        },
                    );
                }
            }
            let root = root(home, true)?.ok_or(Error::Unsafe)?;
            storage(&root, args).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    async fn run(home: &Path, args: &[&str]) -> Result<serde_json::Value, Error> {
        let cli = Cli::parse_from(std::iter::once("settings").chain(args.iter().copied()));
        execute(home, &cli.command)
            .await
            .map(|text| serde_json::from_str(&text).unwrap())
    }

    #[tokio::test]
    async fn storage_status_is_local_and_confirmations_require_the_reviewed_display() {
        let temp = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(private::DIR_MODE))
            .tempdir()
            .unwrap();
        let home = temp.path().join("harness");
        let status = ["storage", "status", "--json"];
        assert_eq!(run(&home, &status).await.unwrap()["revision"], 0);
        assert!(!home.exists());
        let preview = run(&home, &["storage", "sqlite", "--json"]).await.unwrap();
        assert_eq!(run(&home, &status).await.unwrap()["revision"], 0);
        run(&home, &["display", "--show-elapsed", "false"])
            .await
            .unwrap();
        let stale = [
            "storage",
            "sqlite",
            "--json",
            "--confirm",
            preview["confirmation"].as_str().unwrap(),
        ];
        assert_eq!(run(&home, &stale).await, Err(Error::Conflict));
        let preview = run(&home, &["storage", "sqlite", "--json"]).await.unwrap();
        let verify = [
            "storage",
            "sqlite",
            "--json",
            "--confirm",
            preview["confirmation"].as_str().unwrap(),
        ];
        assert_eq!(run(&home, &verify).await.unwrap()["revision"], 1);
        assert_eq!(run(&home, &verify).await, Err(Error::Conflict));
        assert!(!display(&home).unwrap().show_elapsed);
    }
}

pub(crate) async fn summary(home: &Path) -> Result<String, Error> {
    let Some(root) = root(home, false)? else {
        return Ok(
            "Terminal preferences are local. Choose SQLite or PostgreSQL to save a reviewed copy."
                .into(),
        );
    };
    let store = Store::new(&root, Product::Harness, "terminal")?;
    Ok(status_text(
        &store.status(&read(&root)?.1.snapshot()).await?,
    ))
}

// The child owns the cooked terminal while the shared CLI asks for a
// connection and confirmation. Restore echo even when it is interrupted.
pub(crate) struct TerminalMode(libc::termios);

impl TerminalMode {
    pub(crate) fn save() -> std::io::Result<Self> {
        let mut mode = std::mem::MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes the record on success for stdin's terminal.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, mode.as_mut_ptr()) } == 0 {
            // SAFETY: tcgetattr succeeded above.
            Ok(Self(unsafe { mode.assume_init() }))
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        // SAFETY: restore the previous settings on the same terminal.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0);
        }
    }
}

pub(crate) async fn terminal_review(
    home: &Path,
    operation: &str,
    stop: &tokio_util::sync::CancellationToken,
) -> std::io::Result<std::process::ExitStatus> {
    let _mode = TerminalMode::save()?;
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg("--home")
        .arg(home)
        .args(["settings", "storage", operation])
        .kill_on_drop(true)
        .spawn()?;
    tokio::select! {
        result = child.wait() => result,
        _ = stop.cancelled() => {
            child.kill().await?;
            Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Settings review interrupted"))
        }
    }
}
