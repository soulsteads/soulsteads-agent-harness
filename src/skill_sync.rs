//! Optional, operator-only Skillstore profile passes. No model tool, prompt,
//! discovery or RPC request starts a helper. Only a local launch can do so.
use crate::{
    config::{Config, Loaded},
    policy::ApprovalMode,
    protected_forms, resolved, workspace_overlaps_root, HarnessError,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const MAX_REPLY: u64 = 512 * 1024;
const SCOPE: &str = "harness-profile";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    root_index: usize,
    registry: String,
    executable: PathBuf,
    token_file: PathBuf,
    #[serde(default)]
    backup: bool,
    #[serde(default)]
    catalog_updates: bool,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    include: Option<Vec<String>>,
    #[serde(default)]
    exclude: Option<Vec<String>>,
    #[serde(default = "enabled")]
    on_start: bool,
    #[serde(default)]
    required: bool,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default = "default_request_timeout")]
    request_timeout_secs: u64,
}

fn enabled() -> bool {
    true
}

fn default_timeout() -> u64 {
    25
}

fn default_request_timeout() -> u64 {
    10
}

fn problem(message: &str) -> HarnessError {
    HarnessError::Config(format!("[skills.sync] {message}"))
}

fn absolute(path: &Path) -> bool {
    path.to_str().is_some_and(|p| {
        p.starts_with('/')
            && p.len() <= 4096
            && !p.chars().any(char::is_control)
            && p[1..].split('/').all(|s| !matches!(s, "" | "." | ".."))
    })
}

fn valid_registry(value: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(value) else {
        return false;
    };
    let host = url.host_str().unwrap_or("");
    let local = matches!(host, "localhost" | "[::1]")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    !host.is_empty()
        && value.len() <= 4096
        && !value.contains(['@', '\\', '?', '#'])
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        && (value.starts_with("https://") || (local && value.starts_with("http://")))
}

fn distinct_names(names: &[String]) -> bool {
    let mut seen = HashSet::new();
    names.iter().all(|name| {
        name.len() <= 64
            && seen.insert(name)
            && name.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
    })
}

impl Settings {
    pub(crate) fn validate(&self, config: &Config) -> Result<(), HarnessError> {
        if !config
            .agent
            .id
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        {
            return Err(problem("agent.id must start with a letter or digit"));
        }
        if config.acp.planning_mode {
            return Err(problem(
                "acp.planning_mode is incompatible with skill sync; use a separate ordinary profile",
            ));
        }
        if config.trusted_launch.is_some() || config.goal.is_some() {
            return Err(problem(
                "use a separate ordinary profile for sync outside trusted launch or goal runs",
            ));
        }
        if !config
            .skills
            .roots
            .get(self.root_index)
            .is_some_and(|root| {
                let path: &Path = root.as_ref();
                path.ends_with("skills") && path != Path::new("/skills")
            })
        {
            return Err(problem(
                "root_index must select a profile's skills directory (starting at zero)",
            ));
        }
        if !valid_registry(&self.registry) {
            return Err(problem(
                "use an HTTPS registry or loopback HTTP URL without credentials, query or fragment",
            ));
        }
        if !absolute(&self.token_file) || !absolute(&self.executable) {
            return Err(problem(
                "executable and token_file must be absolute paths without dot segments",
            ));
        }
        if !(1..=300).contains(&self.timeout_secs) {
            return Err(problem("timeout_secs must be between 1 and 300"));
        }
        if !(1..=60).contains(&self.request_timeout_secs) {
            return Err(problem("request_timeout_secs must be between 1 and 60"));
        }
        if !self.backup && !self.catalog_updates && self.groups.is_empty() {
            return Err(problem(
                "enable backup, catalog_updates or at least one group",
            ));
        }
        if self.groups.len() > 16 || !distinct_names(&self.groups) {
            return Err(problem(
                "use at most 16 distinct lowercase group slugs of up to 64 characters",
            ));
        }
        if (self.include.is_some() && self.exclude.is_some())
            || self
                .include
                .as_ref()
                .or(self.exclude.as_ref())
                .is_some_and(|names| !(1..=128).contains(&names.len()) || !distinct_names(names))
        {
            return Err(problem(
                "choose include or exclude with 1 to 128 distinct lowercase skill slugs",
            ));
        }
        Ok(())
    }

    /// Check the original grant as well as every extra command write grant,
    /// even on resume and manual-only profiles. A later launch will trust
    /// these files. A narrower --workspace must not bypass these checks.
    pub(crate) fn check_paths(&self, loaded: &Loaded) -> Result<(), HarnessError> {
        let cfg = &loaded.config;
        let roots = cfg.skills.paths(&loaded.config_dir);
        let root = roots
            .get(self.root_index)
            .ok_or_else(|| problem("unknown root index"))?;
        let state = root.with_file_name("skillstore-sync");
        let control = [&loaded.config_file, &self.token_file, &self.executable];
        crate::config::admit_single_link_path(&self.token_file, "Skillstore token")
            .map_err(|_| problem("token_file must be a regular file with a single link"))?;
        let grants = cfg.grants.workspace.iter().cloned().chain(
            cfg.commands
                .iter()
                .flat_map(|c| &c.writable)
                .map(|w| loaded.config_dir.join(w)),
        );
        for grant in grants {
            let workspace = resolved(&grant);
            if roots
                .iter()
                .chain([&state])
                .chain(control)
                .any(|path| workspace_overlaps_root(&workspace, path))
            {
                return Err(problem("keep skills, journal, config, token and helper outside the workspace and command write grants"));
            }
        }
        for path in control {
            if protected_forms(path).iter().any(|p| {
                roots
                    .iter()
                    .chain([&state])
                    .any(|r| workspace_overlaps_root(p, r))
            }) {
                return Err(problem(
                    "keep config, token and helper outside all skill roots and the sync journal",
                ));
            }
        }
        if roots
            .iter()
            .any(|r| workspace_overlaps_root(&resolved(r), &state))
            || cfg.agent.instructions_files.iter().any(|p| {
                workspace_overlaps_root(&resolved(&loaded.config_dir.join(p)), &self.token_file)
            })
        {
            return Err(problem(
                "keep the journal and private token separate from instructions and skill libraries",
            ));
        }
        Ok(())
    }

    // Inspect only metadata. The selected CLI opens the private credential,
    // authenticates the owner and holds both sync and installer locks.
    fn request(&self, loaded: &Loaded) -> Result<Value, HarnessError> {
        if loaded.config.skills.approval == ApprovalMode::Deny {
            return Err(problem("skills are disabled by approval = deny"));
        }
        self.check_paths(loaded)?;
        let root = &loaded.config.skills.paths(&loaded.config_dir)[self.root_index];
        let parent = root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let profile = fs::canonicalize(parent)
            .map_err(|_| problem("create the selected profile directory first"))?;
        let uid = rustix::process::geteuid().as_raw();
        let private_dir = |path: &Path, required: bool, mask: u32| match fs::symlink_metadata(path)
        {
            Ok(m) => m.is_dir() && m.uid() == uid && m.mode() & mask == 0,
            Err(e) => !required && e.kind() == std::io::ErrorKind::NotFound,
        };
        if !absolute(&profile)
            || !private_dir(&profile, true, 0o022)
            || !private_dir(&profile.join("skills"), false, 0o022)
            || !private_dir(&profile.join("skillstore-sync"), false, 0o7077)
            || fs::symlink_metadata(profile.join("skillstore-sync"))
                .is_ok_and(|m| m.mode() & 0o700 != 0o700)
        {
            return Err(problem("use an owned, non-shared profile and skills directory and a private 0700 sync journal"));
        }
        if !fs::symlink_metadata(&self.token_file).is_ok_and(|m| {
            m.is_file()
                && m.uid() == uid
                && m.nlink() == 1
                && (1..=4096).contains(&m.len())
                && matches!(m.mode() & 0o7777, 0o400 | 0o600)
        }) || fs::canonicalize(&self.token_file).ok().as_ref() != Some(&self.token_file)
        {
            return Err(problem(
                "token_file must be a private owned regular file (0400 or 0600) without links",
            ));
        }
        if !fs::metadata(&self.executable).is_ok_and(|m| {
            m.is_file()
                && (m.uid() == uid || m.uid() == 0)
                && m.mode() & 0o111 != 0
                && m.mode() & 0o6022 == 0
        }) {
            return Err(problem("use a trusted executable owned by the operator or root, without shared write permissions"));
        }
        let mut policy = json!({
            "backup": self.backup, "catalog_updates": self.catalog_updates, "groups": self.groups,
            "request_timeout_secs": self.request_timeout_secs
        });
        if let Some(names) = &self.include {
            policy["include"] = json!(names);
        }
        if let Some(names) = &self.exclude {
            policy["exclude"] = json!(names);
        }
        Ok(json!({
            "schema": 1, "profile": profile, "root": profile, "scope": SCOPE,
            "state_dir": profile.join("skillstore-sync"),
            "owner": loaded.config.agent.id, "registry": self.registry,
            "token_file": self.token_file, "executable": self.executable,
            "profile_sync": policy,
        }))
    }

    async fn invoke(&self, data: Value, cancel: &CancellationToken) -> Result<Value, HarnessError> {
        let mut cmd = tokio::process::Command::new(&self.executable);
        cmd.arg("auto-sync")
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("PYTHONNOUSERSITE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for key in ["HOME", "LANG", "LC_ALL", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        // Preserve the no-launch behavior of an already cancelled operator run.
        if cancel.is_cancelled() {
            return Err(problem("cancelled"));
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| problem("could not start the Skillstore CLI"))?;
        let work = async {
            let mut input = child.stdin.take().unwrap();
            let mut output = child.stdout.take().unwrap().take(MAX_REPLY + 1);
            let mut bytes = Vec::new();
            let io_error = |_| problem("Skillstore CLI communication failed");
            input
                .write_all(data.to_string().as_bytes())
                .await
                .map_err(io_error)?;
            drop(input);
            output.read_to_end(&mut bytes).await.map_err(io_error)?;
            if bytes.len() as u64 > MAX_REPLY {
                return Err(problem("Skillstore reply exceeded the size limit"));
            }
            if !child.wait().await.map_err(io_error)?.success() {
                return Err(problem(
                    "sync failed, check registry access, permissions and profile binding",
                ));
            }
            // Never echo a helper's stdout, stderr, paths or individual
            // skill data to the terminal, journal or model.
            let invalid = || problem("unrecognized Skillstore profile report");
            let result: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if result["status"] == "busy" {
                return Err(problem("another sync is running"));
            }
            let summary = &result["summary"];
            if summary["runtime"] != SCOPE
                || summary["backup"] != self.backup
                || summary["catalog_updates"] != self.catalog_updates
                || summary["groups"] != data["profile_sync"]["groups"]
                || (self.include.is_some() && summary["selection"] != "include")
                || (self.exclude.is_some() && summary["selection"] != "exclude")
            {
                return Err(invalid());
            }
            let mut report = json!({
                "owner": data["owner"], "status": "completed", "reported": result["reported"].as_bool().ok_or_else(invalid)?,
            });
            for key in ["saved", "updated", "unchanged", "blocked", "pending"] {
                report[key] = json!(summary[key].as_u64().ok_or_else(invalid)?);
            }
            report["skipped"] = json!(result["skipped"].as_u64().ok_or_else(invalid)?);
            Ok(report)
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(problem("cancelled")),
            result = tokio::time::timeout(Duration::from_secs(self.timeout_secs), work) =>
                match result {
                    Ok(result) => result,
                    Err(_) => Err(problem("Skillstore CLI timed out")),
                },
        };
        // The pipe future is gone, but this invocation still owns its direct
        // child. Confirm termination before returning, with a short separate
        // cleanup bound. kill_on_drop remains a fallback on task drop.
        if result.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
            let settled = tokio::time::timeout(Duration::from_secs(2), child.kill()).await;
            if !matches!(settled, Ok(Ok(()))) && !matches!(child.try_wait(), Ok(Some(_))) {
                return Err(problem("could not confirm the Skillstore CLI stopped"));
            }
        }
        result
    }
}

/// A local operator command. The dry check never reads a token, creates state
/// or starts a process. No provider or MCP configuration is needed.
pub async fn manual(loaded: &Loaded, check: bool) -> Result<Value, HarnessError> {
    let settings = loaded
        .config
        .skills
        .sync
        .as_ref()
        .ok_or_else(|| problem("not configured"))?;
    let request = settings.request(loaded)?;
    if check {
        let mut policy = request["profile_sync"].clone();
        for mode in ["include", "exclude"] {
            if policy.as_object_mut().unwrap().remove(mode).is_some() {
                policy["selection"] = json!(mode);
            }
        }
        return Ok(json!({
            "status": "ready", "owner": request["owner"], "on_start": settings.on_start,
            "required": settings.required, "root_index": settings.root_index,
            "profile_sync": policy, "timeout_secs": settings.timeout_secs,
        }));
    }
    settings.invoke(request, &CancellationToken::new()).await
}

/// Called once by a fresh operator launch, never from the engine or a turn.
pub async fn on_start(loaded: &Loaded, cancel: &CancellationToken) -> Result<(), HarnessError> {
    let Some(settings) = &loaded.config.skills.sync else {
        return Ok(());
    };
    if !settings.on_start || loaded.config.skills.approval == ApprovalMode::Deny {
        return Ok(());
    }
    let result = match settings.request(loaded) {
        Ok(data) => settings.invoke(data, cancel).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(report) if report["blocked"] == 0 && report["reported"] == true => Ok(()),
        _ if cancel.is_cancelled() => Err(problem("cancelled")),
        Err(error) if settings.required => Err(error),
        Ok(_) if settings.required => {
            Err(problem("blocked actions or unconfirmed registry report"))
        }
        _ => {
            eprintln!("Skillstore sync incomplete. Check the agent library or run skill-sync for details.");
            Ok(())
        }
    }
}
