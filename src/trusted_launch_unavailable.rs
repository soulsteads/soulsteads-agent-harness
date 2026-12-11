//! The delegated launch uses Linux x86-64 kernel interfaces.

use crate::{config::Config, HarnessError};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedLaunch {
    uid: u32,
    gid: u32,
}

impl TrustedLaunch {
    pub(crate) fn validate(self, _cfg: &Config) -> Result<(), HarnessError> {
        self.admit(Path::new("."))
    }

    pub(crate) fn admit(self, _home: &Path) -> Result<(), HarnessError> {
        Err(HarnessError::Config(
            "[trusted_launch] requires Linux x86_64".into(),
        ))
    }

    pub(crate) fn identity(self) -> String {
        format!("uid={}:gid={}", self.uid, self.gid)
    }
}
