use crate::beneath::Dir;
use crate::error::HarnessError;
use crate::tools::{open_regular_beneath, Workspace};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const MISSING: &str = "goal_artifact_evidence_unavailable: the approved Workboard submission lacks a supported manifest for the configured files";
const UNREADABLE: &str =
    "goal_artifact_evidence_unavailable: a configured artifact file cannot be read safely";
const CHANGED: &str = "goal_artifact_changed: the configured artifact bytes differ from the approved Workboard submission";
const MAX_LOCAL_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    files: Vec<ArtifactFile>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArtifactFile {
    path: String,
    sha256: String,
}

fn valid_path(path: &str) -> bool {
    path.len() <= 240
        && path.trim() == path
        && !path
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | ':'))
        && path.split('/').count() <= 32
        && path
            .split('/')
            .all(|part| !part.is_empty() && part.trim() == part && !matches!(part, "." | ".."))
}

pub(super) fn valid_paths(paths: &[String]) -> bool {
    paths.len() <= 32
        && paths.iter().all(|path| valid_path(path))
        && paths.iter().collect::<BTreeSet<_>>().len() == paths.len()
}

pub(super) async fn verify(
    workspace: Arc<Workspace>,
    paths: &[String],
    manifest: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    let manifest: Manifest = serde_json::from_value(manifest.clone()).map_err(|_| MISSING)?;
    verify_manifest(workspace, paths, manifest, cancel).await
}

pub(super) async fn capture(
    workspace: Arc<Workspace>,
    paths: Vec<String>,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, &'static str> {
    let cancel = cancel.child_token();
    let _cancel_on_exit = cancel.clone().drop_guard();
    let files = tokio::task::spawn_blocking(move || {
        hash_files(
            &workspace,
            paths.into_iter().map(|path| (path, None)),
            &cancel,
        )
    })
    .await
    .map_err(|_| UNREADABLE)??;
    serde_json::to_value(Manifest { version: 1, files }).map_err(|_| UNREADABLE)
}

pub enum LocalArtifactVerification {
    Matches,
    Blocked(&'static str),
}

/// Compare configured workspace files with the v1 manifest whose digest the
/// operator obtained from an independent evaluator.
pub async fn verify_local_artifacts(
    workspace_root: &Path,
    paths: &[String],
    manifest_path: &Path,
    manifest_sha256: &str,
) -> Result<LocalArtifactVerification, HarnessError> {
    use LocalArtifactVerification::{Blocked, Matches};
    if paths.is_empty() || !valid_paths(paths) {
        return Err(HarnessError::Config(
            "require 1–32 unique canonical workspace-relative artifact paths".into(),
        ));
    }
    if !valid_digest(manifest_sha256) {
        return Err(HarnessError::Config(
            "manifest SHA-256 must be exactly 64 lowercase hex digits".into(),
        ));
    }
    let workspace = Arc::new(Workspace::new(workspace_root, 0, 0)?);
    let invalid = || {
        HarnessError::Config(
            "manifest must be a single-link regular file outside grants.workspace".into(),
        )
    };
    let name = manifest_path.file_name().ok_or_else(invalid)?;
    let parent = manifest_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    if parent.starts_with(workspace.root()) {
        return Err(invalid());
    }
    let absolute_manifest = parent.join(name);
    let file = open_regular_beneath(
        &Dir::open_base(Path::new("/"))?,
        absolute_manifest.strip_prefix("/").map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    let metadata = file.metadata()?;
    if metadata.nlink() != 1 {
        return Err(invalid());
    }
    let too_large = || HarnessError::Config("manifest exceeds 64 KiB".into());
    if metadata.len() > MAX_LOCAL_MANIFEST_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_LOCAL_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LOCAL_MANIFEST_BYTES {
        return Err(too_large());
    }
    if crate::instructions::sha256_hex(&bytes) != manifest_sha256 {
        return Ok(Blocked(
            "supplied manifest does not match the evaluator's pinned digest",
        ));
    }
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return Ok(Blocked(
            "manifest does not contain a supported v1 file list",
        ));
    };
    Ok(
        match verify_manifest(workspace, paths, manifest, &CancellationToken::new()).await {
            Ok(()) => Matches,
            Err(CHANGED) => {
                Blocked("configured artifact bytes differ from the evaluator's manifest")
            }
            Err(UNREADABLE) => Blocked("a configured artifact could not be read safely"),
            Err(_) => Blocked(
                "manifest does not contain exactly the configured artifact paths and digests",
            ),
        },
    )
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|ch| ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
}

async fn verify_manifest(
    workspace: Arc<Workspace>,
    paths: &[String],
    manifest: Manifest,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    if manifest.version != 1 || manifest.files.len() != paths.len() {
        return Err(MISSING);
    }
    let mut expected = BTreeMap::new();
    for file in manifest.files {
        if !valid_digest(&file.sha256) || expected.insert(file.path, file.sha256).is_some() {
            return Err(MISSING);
        }
    }
    // Build the read plan using only operator-configured paths.
    let files: Vec<_> = paths
        .iter()
        .map(|path| Ok((path.clone(), expected.remove(path).ok_or(MISSING)?)))
        .collect::<Result<_, &'static str>>()?;
    let cancel = cancel.child_token();
    let _cancel_on_exit = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || verify_files(&workspace, files, &cancel))
        .await
        .map_err(|_| UNREADABLE)?
}

fn verify_files(
    workspace: &Workspace,
    files: Vec<(String, String)>,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    hash_files(
        workspace,
        files.into_iter().map(|(path, digest)| (path, Some(digest))),
        cancel,
    )
    .map(|_| ())
}

fn hash_files(
    workspace: &Workspace,
    paths: impl Iterator<Item = (String, Option<String>)>,
    cancel: &CancellationToken,
) -> Result<Vec<ArtifactFile>, &'static str> {
    let mut checked = Vec::with_capacity(paths.size_hint().0);
    let mut buf = [0; 8192];
    for (path, expected) in paths {
        let mut file = workspace.open_regular(&path).map_err(|_| UNREADABLE)?;
        let before = file.metadata().map_err(|_| UNREADABLE)?;
        if expected.is_none() && before.nlink() != 1 {
            return Err(UNREADABLE);
        }
        let mut digest = Sha256::new();
        loop {
            if cancel.is_cancelled() {
                return Err(UNREADABLE);
            }
            let count = file.read(&mut buf).map_err(|_| UNREADABLE)?;
            if count == 0 {
                break;
            }
            digest.update(&buf[..count]);
        }
        let sha256 = format!("{:x}", digest.finalize());
        if expected.is_some_and(|expected| expected != sha256) {
            return Err(CHANGED);
        }
        checked.push((ArtifactFile { path, sha256 }, before));
    }
    for (artifact, before) in &checked {
        let file = workspace
            .open_regular(&artifact.path)
            .map_err(|_| UNREADABLE)?;
        let after = file.metadata().map_err(|_| UNREADABLE)?;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return Err(CHANGED);
        }
    }
    Ok(checked.into_iter().map(|(artifact, _)| artifact).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn checks_exact_approved_bytes_only_at_configured_regular_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pricing.py");
        let original = b"approved repair\n";
        std::fs::write(&path, original).unwrap();
        let digest = format!("{:x}", Sha256::digest(original));
        let workspace = Arc::new(Workspace::new(dir.path(), 0, 0).unwrap());
        let cancel = CancellationToken::new();
        let paths = vec!["pricing.py".to_owned()];
        let manifest = json!({"version":1,"files":[{"path":"pricing.py","sha256":digest}]});
        assert_eq!(
            verify(workspace.clone(), &paths, &manifest, &cancel).await,
            Ok(())
        );
        std::fs::write(&path, b"changed after approval\n").unwrap();
        assert_eq!(
            verify(workspace.clone(), &paths, &manifest, &cancel).await,
            Err(CHANGED)
        );
        for manifest in [
            json!({"version":2,"files":[{"path":"pricing.py","sha256":digest}]}),
            json!({"version":1,"files":[{"path":"other.py","sha256":digest}]}),
            json!({"version":1,"files":[]}),
        ] {
            assert_eq!(
                verify(workspace.clone(), &paths, &manifest, &cancel).await,
                Err(MISSING)
            );
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("other.py", &path).unwrap();
        std::fs::write(dir.path().join("other.py"), original).unwrap();
        assert_eq!(
            verify(workspace, &paths, &manifest, &cancel).await,
            Err(UNREADABLE)
        );
    }
}
