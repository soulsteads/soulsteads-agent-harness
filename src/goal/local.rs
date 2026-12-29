//! Closed verifier for a single operator-pinned artifact. It cannot run a
//! test supplied by the model, dispatch tools, or grant access to a new path.
use super::{pause, GoalDecision};
use crate::error::HarnessError;
use crate::instructions::sha256_hex;
use serde::{Deserialize, Serialize};
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::Arc;

const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalArtifactConfig {
    pub artifact: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<super::GoalCheckpoints>,
}

impl LocalArtifactConfig {
    pub(super) fn validate(&self) -> Result<(), HarnessError> {
        let path = Path::new(&self.artifact);
        if self.artifact.is_empty()
            || self.artifact.len() > 512
            || self.artifact.chars().any(char::is_control)
            || !path.components().all(|c| matches!(c, Component::Normal(_)))
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(HarnessError::Config(
                "local [goal] requires a relative workspace artifact and a lowercase SHA-256"
                    .into(),
            ));
        }
        Ok(())
    }

    pub(super) fn identity(&self) -> String {
        format!(
            "local-artifact:v1:{}",
            sha256_hex(&serde_json::to_vec(self).expect("local goal config serializes"))
        )
    }
}

#[derive(Clone)]
pub struct LocalArtifact {
    config: LocalArtifactConfig,
    workspace: Arc<crate::tools::Workspace>,
}

impl LocalArtifact {
    pub(super) fn checkpoints(&self) -> Option<super::GoalCheckpoints> {
        self.config.checkpoints
    }

    pub(super) fn new(
        config: LocalArtifactConfig,
        workspace: Arc<crate::tools::Workspace>,
    ) -> Self {
        Self { config, workspace }
    }

    pub(super) fn identity(&self) -> String {
        let mut id = self.config.identity();
        id.push(':');
        id.push_str(&sha256_hex(
            self.workspace.root().as_os_str().as_encoded_bytes(),
        ));
        id
    }

    pub(super) async fn check(&self) -> (GoalDecision, Option<String>) {
        let verifier = self.clone();
        tokio::task::spawn_blocking(move || verifier.inspect())
            .await
            .unwrap_or_else(|_| (unavailable(), None))
    }

    fn inspect(&self) -> (GoalDecision, Option<String>) {
        let path = &self.config.artifact;
        let outcome = (|| {
            let file = self.workspace.open_regular(path).ok()?;
            let before = file.metadata().ok()?;
            if before.nlink() != 1 || before.len() > MAX_BYTES {
                return None;
            }
            let mut bytes = Vec::new();
            (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 != before.len() || !same_snapshot(&before, &file.metadata().ok()?)
            {
                return None;
            }
            let current = self.workspace.open_regular(path).ok()?;
            if !same_snapshot(&before, &current.metadata().ok()?) {
                return None;
            }
            Some(sha256_hex(&bytes))
        })();
        match outcome {
            Some(digest) if digest == self.config.sha256 => (GoalDecision::Finish, Some(digest)),
            Some(digest) => (
                GoalDecision::Continue {
                    next_step: format!(
                        "The fresh digest for {:?} does not match the operator's approved artifact. Correct the original objective and recheck. The verifier checks bytes, not your description of them.",
                        self.config.artifact
                    ),
                },
                Some(digest),
            ),
            None => (unavailable(), None),
        }
    }
}

fn same_snapshot(before: &Metadata, after: &Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.nlink() == after.nlink()
        && before.len() == after.len()
        && (before.mtime(), before.mtime_nsec()) == (after.mtime(), after.mtime_nsec())
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
}

fn unavailable() -> GoalDecision {
    pause("goal_evidence_unavailable: local artifact is not a stable single-link regular file of at most 1 MiB")
}
