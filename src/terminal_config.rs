//! Owner-operated local LLM profile setup. Never mutates the active engine,
//! reuses the old credential reference, or sends requests while configuring.
use soulsteads_harness::{
    config::{Config, Loaded, ProviderConfig},
    instructions::sha256_hex,
    private,
    provider::{OfflineIdentity, Provider},
};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

const FIRST_PROFILE: &str =
    "[agent]\nid = 'local'\ninstructions = 'You are a helpful assistant.'\n";

/// A first-run draft is only an in-memory, no-tools configuration.
pub(crate) fn first_run(path: &Path) -> Result<Loaded, soulsteads_harness::error::HarnessError> {
    let config: Config = toml::from_str(FIRST_PROFILE).expect("static no-tools profile");
    config.validate()?;
    let digest = sha256_hex(FIRST_PROFILE.as_bytes());
    Ok(Loaded {
        config,
        config_dir: path.parent().unwrap_or(Path::new(".")).to_path_buf(),
        config_sha256: digest.clone(),
        config_file: path.to_path_buf(),
        source_sha256: digest,
    })
}

/// Produce a copyable POSIX-shell command only for safely displayable paths.
pub(crate) fn first_profile_relaunch(path: &Path, home: &Path, system: bool) -> Option<String> {
    fn quoted(path: &Path) -> Option<String> {
        let absolute = std::path::absolute(path).ok()?;
        let raw = absolute.to_str()?;
        if raw.chars().any(char::is_control)
            || soulsteads_harness::interactive::terminal_safe(raw, false) != raw
        {
            return None;
        }
        Some(format!("'{}'", raw.replace('\'', "'\\''")))
    }
    Some(format!(
        "soulsteads-harness{} --config {} --home {} chat --tui",
        if system { " --system" } else { "" },
        quoted(path)?,
        quoted(home)?
    ))
}

// HOME itself is operator-selected and may be a symlink, just like the
// established state home. Anchor default config writes at its resolved
// physical, trusted base. No symlink inside the shared config tree is allowed.
fn default_profile_parent(path: &Path, create: bool) -> Result<(PathBuf, PathBuf), &'static str> {
    use std::os::unix::fs::MetadataExt;
    let parent = path.parent().ok_or("Invalid default profile directory.")?;
    let base = parent
        .parent()
        .and_then(Path::parent)
        .ok_or("Invalid default profile directory.")?;
    let relative = parent
        .strip_prefix(base)
        .map_err(|_| "Invalid default profile directory.")?;
    let base = base
        .canonicalize()
        .map_err(|_| "The default profile base must already be a trusted directory.")?;
    let uid = unsafe { libc::geteuid() };
    let trusted = |metadata: &std::fs::Metadata| {
        metadata.is_dir() && (metadata.uid() == uid || metadata.uid() == 0)
    };
    // Root-owned sticky temporary ancestors are safe only for the trusted
    // child entries checked here, never for the base or config directories.
    for dir in base.ancestors() {
        let metadata = std::fs::symlink_metadata(dir)
            .map_err(|_| "Could not inspect the first profile base.")?;
        let sticky_ancestor =
            dir != base.as_path() && metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
        if !trusted(&metadata) || (metadata.mode() & 0o022 != 0 && !sticky_ancestor) {
            return Err("Could not create a private first profile directory: untrusted or shared-writable base.");
        }
    }
    let parent = base.join(relative);
    let validate_dirs = |must_exist: bool| -> Result<(), &'static str> {
        for dir in [parent.parent().unwrap(), parent.as_path()] {
            let metadata = match std::fs::symlink_metadata(dir) {
                Err(e) if !must_exist && e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("Could not inspect the first profile directory."),
                Ok(metadata) => metadata,
            };
            if !trusted(&metadata) || metadata.mode() & 0o022 != 0 {
                return Err("Could not create a private first profile directory: shared-writable or symlinked path.");
            }
        }
        Ok(())
    };
    validate_dirs(!create)?;
    if create {
        private::ensure_dirs(&base, &parent)
            .map_err(|_| "Could not create the first profile directory.")?;
        validate_dirs(true)?;
    }
    Ok((base, parent))
}

// Only suggest an existing default profile after refusing an unsafe shared
// config path. This does not read the profile or select it automatically.
pub(crate) fn safe_existing_default_profile(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok((_, parent)) = default_profile_parent(path, false) else {
        return false;
    };
    let Some(name) = path.file_name() else {
        return false;
    };
    std::fs::symlink_metadata(parent.join(name)).is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.nlink() == 1
            && (metadata.uid() == unsafe { libc::geteuid() } || metadata.uid() == 0)
            && metadata.mode() & 0o077 == 0
    })
}

/// The first-profile wizard writes a deliberately small no-tools profile.
/// Keep that boundary when offering a file implicitly on a later launch.
pub(crate) struct PendingFirstProfile {
    path: PathBuf,
    default_path: bool,
    fingerprint: (u64, u64, i64, i64),
    loaded: Loaded,
    endpoint: String,
    model: String,
}

impl PendingFirstProfile {
    pub(crate) fn load(
        path: &Path,
        default_path: bool,
        model_override: Option<&str>,
    ) -> Result<Self, &'static str> {
        use std::os::unix::fs::MetadataExt;
        const LIMIT: u64 = 16 * 1024;
        let unavailable = "The first profile must be a private, regular file. Choose it explicitly with --config if you trust it.";
        let (anchor, parent) = if default_path {
            default_profile_parent(path, false)?
        } else {
            let parent = path
                .parent()
                .ok_or(unavailable)?
                .canonicalize()
                .map_err(|_| unavailable)?;
            let meta = parent.metadata().map_err(|_| unavailable)?;
            if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
                return Err(unavailable);
            }
            (parent.clone(), parent)
        };
        let physical = parent.join(path.file_name().ok_or(unavailable)?);
        let file = private::open_read(&anchor, &physical).map_err(|_| unavailable)?;
        let fingerprint = |meta: std::fs::Metadata| {
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.mode() & 0o7077 != 0
                || meta.len() > LIMIT
                || meta.uid() != unsafe { libc::geteuid() }
            {
                return Err(unavailable);
            }
            Ok((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
        };
        let original = fingerprint(file.metadata().map_err(|_| unavailable)?)?;
        let mut source = String::new();
        (&file)
            .take(LIMIT + 1)
            .read_to_string(&mut source)
            .map_err(|_| unavailable)?;
        if source.len() as u64 > LIMIT
            || fingerprint(file.metadata().map_err(|_| unavailable)?)? != original
        {
            return Err("The first profile changed while it was being read. Review it again.");
        }
        let invalid =
            "This file is more than a first-run LLM profile. Use --config to choose it explicitly.";
        let mut table: toml::Table = toml::from_str(&source).map_err(|_| invalid)?;
        let provider = table.remove("provider").ok_or(invalid)?;
        let provider_table = provider.as_table().ok_or(invalid)?;
        if table != toml::from_str::<toml::Table>(FIRST_PROFILE).expect("static first profile")
            || provider_table
                .keys()
                .any(|key| !matches!(key.as_str(), "base_url" | "model" | "kind" | "api_key_env"))
        {
            return Err(invalid);
        }
        let config: Config = toml::from_str(&source).map_err(|_| invalid)?;
        config.validate().map_err(|_| invalid)?;
        let base = config
            .provider
            .base_url
            .as_deref()
            .and_then(endpoint)
            .ok_or(invalid)?;
        let endpoint = base.to_string();
        if let Some(key) = &config.provider.api_key_env {
            if !env_name(key) || (base.scheme() != "https" && !loopback(&base)) {
                return Err(invalid);
            }
        }
        let model = model_override
            .or(config.provider.model.as_deref())
            .filter(|model| model_id(model))
            .ok_or(invalid)?
            .to_owned();
        let digest = sha256_hex(source.as_bytes());
        let loaded = Loaded {
            config,
            config_file: physical,
            config_dir: parent,
            config_sha256: digest.clone(),
            source_sha256: digest,
        };
        Ok(Self {
            path: path.to_path_buf(),
            default_path,
            fingerprint: original,
            loaded,
            endpoint,
            model,
        })
    }

    pub(crate) fn description(&self) -> String {
        format!("Review saved profile\nModel: {}\nEndpoint: {}\nUse /config start to start a chat. Use /config cancel to decline.", self.model, self.endpoint)
    }

    pub(crate) fn confirm(self, model_override: Option<&str>) -> Result<Loaded, &'static str> {
        let current = Self::load(&self.path, self.default_path, model_override).map_err(|_| {
            "The saved profile changed or became unsafe. Use /config review to review it again."
        })?;
        if current.fingerprint != self.fingerprint
            || current.loaded.source_sha256 != self.loaded.source_sha256
            || current.loaded.config_file != self.loaded.config_file
            || current.model != self.model
            || current.endpoint != self.endpoint
        {
            return Err("The saved profile changed. Use /config review to review it again.");
        }
        if needs_setup(&current.loaded.config.provider, model_override) {
            return Err(
                "Set the profile's credential environment variable before starting this chat.",
            );
        }
        Ok(current.loaded)
    }

    pub(crate) fn matches_saved(&self, digest: &str) -> bool {
        self.loaded.source_sha256 == digest
    }
}

const GUIDE: &str = "LLM setup (new profile, current session unchanged)\n/config endpoint URL · /config model ID\n/config kind openai-compat|openai-responses|anthropic-messages|gemini-generate-content\n/config key-env NAME (or none; never paste an API key)\n/config save · /config cancel";

#[derive(Default)]
pub(crate) struct Wizard {
    draft: Option<Draft>,
    first_run: bool,
    create_parent: bool,
    workspace: Option<PathBuf>,
    first_saved: Option<(PathBuf, String)>,
}

struct Draft {
    endpoint: Option<String>,
    model: Option<String>,
    kind: &'static str,
    key: Option<String>,
    // An explicit choice is required: do not inherit the old credential.
    key_set: bool,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            endpoint: None,
            model: None,
            kind: "openai-compat",
            key: None,
            key_set: false,
        }
    }
}

fn endpoint(input: &str) -> Option<reqwest::Url> {
    if input.len() > 2048 || input.chars().any(char::is_whitespace) {
        return None;
    }
    let u = reqwest::Url::parse(input).ok()?;
    if !matches!(u.scheme(), "http" | "https")
        || !u.has_host()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return None;
    }
    Some(u)
}

fn loopback(u: &reqwest::Url) -> bool {
    u.host_str().is_some_and(|host| {
        host.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    })
}

pub(super) fn model_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/:-".contains(&b))
}

fn env_name(s: &str) -> bool {
    s.len() <= 128
        && s.as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_uppercase() || *b == b'_')
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Do not let URL normalization promote a path to a visible host when the
/// operator omitted the authority (for example, https:///private).
pub(super) fn display_origin(raw: &str) -> Option<String> {
    let url = endpoint(raw)?;
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case(url.scheme())
        || rest.starts_with('/')
        || rest.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn safe_origin(raw: &str) -> String {
    display_origin(raw)
        .map(|origin| format!("{origin} (path omitted)"))
        .unwrap_or_else(|| "(not set or hidden for privacy)".into())
}

/// Compare adapter declarations locally. Neither endpoint paths nor arbitrary
/// provider options belong on the terminal.
fn profile_comparison(active: &ProviderConfig, candidate: &ProviderConfig) -> Option<Vec<String>> {
    let selected = OfflineIdentity::from_config(candidate).ok()?;
    let next = selected.capabilities();
    let previous = OfflineIdentity::from_config(active).ok();
    let old = previous.as_ref().map(Provider::capabilities);
    let origin = |provider: &ProviderConfig| {
        let url = endpoint(&provider.resolve_base_url().ok()?)?;
        Some(url.origin().ascii_serialization())
    };
    let target = origin(candidate)?;
    let mut lines = Vec::new();
    let route = match (previous.as_ref(), origin(active)) {
        (Some(current), Some(_)) if current.endpoint_id() == selected.endpoint_id() => {
            "Same endpoint".to_string()
        }
        (Some(_), Some(source)) if source == target => "Endpoint path changes".to_string(),
        (Some(_), Some(source)) => format!("From: {source}"),
        _ => "Current endpoint unavailable".to_string(),
    };
    lines.push(route);
    lines.push(format!("Endpoint: {target}"));
    fn transition(before: Option<&str>, after: &str) -> String {
        match before {
            Some(value) if value == after => after.into(),
            Some(value) => format!("{value} → {after}"),
            None => format!("? → {after}"),
        }
    }
    let flag = |enabled: bool| if enabled { "on" } else { "off" };
    lines.push(format!(
        "API: {}",
        transition(old.as_ref().map(|c| c.provider), next.provider)
    ));
    lines.push(format!(
        "Vision {} · Stream {}",
        transition(old.as_ref().map(|c| flag(c.vision)), flag(next.vision)),
        transition(
            old.as_ref().map(|c| flag(c.streaming)),
            flag(next.streaming)
        )
    ));
    lines.push("Declared settings · same grants".into());
    Some(lines)
}

pub(crate) struct ProfileChoice {
    pub source_sha256: String,
    pub transfer: Option<soulsteads_harness::engine::continuation::Transfer>,
    pub id: String,
    pub model: String,
    pub origin: String,
    pub comparison: Vec<String>,
    pub configured_provider: ProviderConfig,
    pub active: bool,
    pub resume: bool,
}

/// Numbered choices are snapshots of private profiles next to this config.
/// Only provider values can change. A sibling config cannot add authority.
pub(crate) fn profiles(
    loaded: &Loaded,
    current: Option<&str>,
    override_model: Option<&str>,
) -> Result<Vec<ProfileChoice>, &'static str> {
    use std::os::unix::fs::MetadataExt;
    const MAX_BYTES: usize = 1024 * 1024;
    let path = loaded
        .config_file
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .map_err(|_| "Could not open the private profile directory.")?;
    let name = loaded
        .config_file
        .file_name()
        .ok_or("Could not find the active profile.")?;
    let base = private::open_read(&path, &path.join(name))
        .map_err(|_| "Could not reopen the original profile.")?;
    let mut source = String::new();
    base.take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut source)
        .map_err(|_| "Could not read the original profile.")?;
    if source.len() > MAX_BYTES || sha256_hex(source.as_bytes()) != loaded.source_sha256 {
        return Err("The base profile changed. Reopen Harness to review the new configuration.");
    }
    let mut base: toml::Table =
        toml::from_str(&source).map_err(|_| "Could not verify the original profile.")?;
    base.remove("provider");
    let uid = unsafe { libc::geteuid() };
    let mut files = std::fs::read_dir(&path)
        .map_err(|_| "Could not list the private profile directory.")?
        .take(513)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            (name.len() <= 120
                && name.ends_with(".toml")
                && !name.starts_with('.')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
            .then_some(name)
        })
        .collect::<Vec<_>>();
    files.sort_unstable();
    if let Some(base_name) = name.to_str() {
        if let Some(index) = files.iter().position(|name| name == base_name) {
            let initial = files.remove(index);
            files.insert(0, initial);
        }
    }
    let mut active = loaded.config.provider.clone();
    if let Some(model) = override_model {
        active.model = Some(model.to_owned());
    }
    let mut choices = Vec::new();
    for id in files.into_iter().take(64) {
        let Ok(file) = private::open_read(&path, &path.join(&id)) else {
            continue;
        };
        let Ok(meta) = file.metadata() else { continue };
        if meta.uid() != uid
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
            || meta.len() > MAX_BYTES as u64
        {
            continue;
        }
        let mut text = String::new();
        if file
            .take(MAX_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .is_err()
            || text.len() > MAX_BYTES
        {
            continue;
        }
        let Ok(mut candidate) = toml::from_str::<toml::Table>(&text) else {
            continue;
        };
        let Some(toml::Value::Table(provider)) = candidate.remove("provider") else {
            continue;
        };
        if candidate != base {
            continue;
        }
        let Ok(parsed) = toml::Value::Table(provider.clone()).try_into::<ProviderConfig>() else {
            continue;
        };
        let (Ok(model), Ok(origin)) = (parsed.resolve_model(), parsed.resolve_base_url()) else {
            continue;
        };
        if needs_setup(&parsed, None) {
            continue;
        }
        let Some(url) = endpoint(&origin) else {
            continue;
        };
        if !model_id(&model)
            || parsed.api_key_env.is_some() && url.scheme() != "https" && !loopback(&url)
        {
            continue;
        }
        let mut compatible = loaded.config.clone();
        compatible.provider = parsed.clone();
        if compatible.validate().is_err() {
            continue;
        }
        let Some(comparison) = profile_comparison(&active, &parsed) else {
            continue;
        };
        choices.push(ProfileChoice {
            source_sha256: sha256_hex(text.as_bytes()),
            transfer: None,
            comparison,
            active: current.map_or_else(|| name == std::ffi::OsStr::new(&id), |name| name == id),
            id,
            model,
            origin: url.origin().ascii_serialization(),
            configured_provider: parsed,
            resume: false,
        });
        if choices.len() == 24 {
            break;
        }
    }
    Ok(choices)
}

pub(crate) fn needs_setup(p: &ProviderConfig, override_model: Option<&str>) -> bool {
    p.resolve_base_url().is_err()
        || override_model.filter(|m| !m.trim().is_empty()).is_none() && p.resolve_model().is_err()
        || p.api_key_env
            .as_ref()
            .is_some_and(|name| std::env::var(name).map_or(true, |v| v.trim().is_empty()))
}

impl Wizard {
    pub(crate) fn new(first_run: bool, create_parent: bool, workspace: Option<PathBuf>) -> Self {
        Self {
            draft: None,
            first_run,
            create_parent,
            workspace,
            first_saved: None,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.draft.is_some()
    }

    pub(crate) fn take_first_saved(&mut self) -> Option<(PathBuf, String)> {
        self.first_saved.take()
    }

    pub(crate) fn command(
        &mut self,
        args: &str,
        loaded: &Loaded,
        home: &Path,
        model_override: Option<&str>,
    ) -> String {
        let args = args.trim();
        if args.is_empty() {
            let current = &loaded.config.provider;
            let active_endpoint = current
                .resolve_base_url()
                .map(|u| safe_origin(&u))
                .unwrap_or_else(|_| "(not set)".into());
            let current_model = model_override
                .or(current.model.as_deref())
                .filter(|m| model_id(m))
                .unwrap_or("(not set or hidden)");
            let key_status = match &current.api_key_env {
                Some(name) if std::env::var(name).is_ok_and(|v| !v.trim().is_empty()) => {
                    "environment reference set"
                }
                Some(_) => "environment reference missing",
                None => "none",
            };
            let draft = self.draft.get_or_insert_with(Draft::default);
            return format!("Current: {}; {current_model}; {active_endpoint}; credential: {key_status}\n{GUIDE}\n{}", current.kind.as_deref().filter(|k| matches!(*k, "openai-compat" | "openai-responses" | "anthropic-messages" | "gemini-generate-content")).unwrap_or("openai-compat"), draft.summary());
        }
        if args == "cancel" {
            self.draft = None;
            return "LLM setup cancelled. Nothing changed.".into();
        }
        let Some(draft) = self.draft.as_mut() else {
            return "Start with /config before entering setup options.".into();
        };
        let (cmd, value) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let value = value.trim();
        match cmd {
            "endpoint" => {
                let Some(url) = endpoint(value) else {
                    return "Enter an HTTP(S) base URL without credentials, query or fragment."
                        .into();
                };
                draft.endpoint = Some(url.to_string().trim_end_matches('/').to_string());
            }
            "model" => {
                if !model_id(value) {
                    return "Enter a model ID (letters, numbers, . _ / : -).".into();
                }
                draft.model = Some(value.into());
            }
            "kind" => {
                draft.kind = match value {
                    "openai-compat" => "openai-compat",
                    "openai-responses" => "openai-responses",
                    "anthropic-messages" => "anthropic-messages",
                    "gemini-generate-content" => "gemini-generate-content",
                    _ => return "Use /config kind openai-compat, openai-responses, anthropic-messages, or gemini-generate-content.".into(),
                };
            }
            "key-env" => {
                draft.key = if value == "none" {
                    None
                } else if env_name(value) {
                    Some(value.into())
                } else {
                    return "Enter an uppercase environment-variable name, or none. Never enter the key itself.".into();
                };
                draft.key_set = true;
            }
            "save" if value.is_empty() => {
                match draft.save(
                    loaded,
                    home,
                    self.first_run,
                    self.create_parent,
                    self.workspace.as_deref(),
                ) {
                    Ok((path, digest)) => {
                        self.draft = None;
                        if self.first_run {
                            self.first_saved = Some((path.clone(), digest));
                            return format!(
                                "LLM profile saved: {}",
                                crate::terminal_safe(&path.display().to_string(), false)
                            );
                        }
                        return format!("LLM profile saved: {}\nCurrent session unchanged. Exit, then start a new chat (no --session). Use --config with the saved path and the same --home / --workspace, if any. Retain --system if used.\nNo connection test was made. Export the chosen credential variable first if required.", crate::terminal_safe(&path.display().to_string(), false));
                    }
                    Err(note) => return note.into(),
                }
            }
            _ => return GUIDE.into(),
        }
        format!(
            "{}\nUse /config save to create a separate private profile, or /config cancel.",
            draft.summary()
        )
    }
}

impl Draft {
    fn summary(&self) -> String {
        format!(
            "Draft · {} · endpoint {} · model {} · key {}",
            self.kind,
            self.endpoint
                .as_deref()
                .map(safe_origin)
                .unwrap_or_else(|| "(not set)".into()),
            self.model.as_deref().unwrap_or("(not set)"),
            if !self.key_set {
                "(choose NAME or none)"
            } else if self.key.is_some() {
                "explicit environment reference"
            } else {
                "none"
            }
        )
    }

    fn save(
        &self,
        loaded: &Loaded,
        home: &Path,
        first_run: bool,
        create_parent: bool,
        workspace: Option<&Path>,
    ) -> Result<(PathBuf, String), &'static str> {
        let (Some(base), Some(model)) = (&self.endpoint, &self.model) else {
            return Err("Set both endpoint and model before saving.");
        };
        if !self.key_set {
            return Err("Choose /config key-env NAME or /config key-env none first.");
        }
        if matches!(
            self.kind,
            "openai-responses" | "anthropic-messages" | "gemini-generate-content"
        ) && self.key.is_none()
        {
            return Err("This provider requires an explicit credential environment variable.");
        }
        let url = endpoint(base).ok_or("Invalid endpoint.")?;
        if self.key.is_some() && url.scheme() != "https" && !loopback(&url) {
            return Err("Credential references require HTTPS or a loopback HTTP endpoint.");
        }
        // Use the exact originally loaded config, not a changed on-disk file.
        let mut source = String::new();
        if first_run {
            match std::fs::symlink_metadata(&loaded.config_file) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err("The intended first profile already exists or is unavailable. Reopen with an explicit config."),
            }
            source.push_str(FIRST_PROFILE);
        } else {
            std::fs::File::open(&loaded.config_file)
                .map_err(|_| "Could not read the original config.")?
                .take(1024 * 1024 + 1)
                .read_to_string(&mut source)
                .map_err(|_| "Could not read the original config.")?;
        }
        if source.len() > 1024 * 1024 || sha256_hex(source.as_bytes()) != loaded.source_sha256 {
            return Err(
                "Original config changed or is too large. Reopen it before creating a profile.",
            );
        }
        let mut table: toml::Table =
            toml::from_str(&source).map_err(|_| "Original config could not be parsed.")?;
        // Do not transfer old provider-specific knobs or its credential reference.
        let mut provider = toml::Table::new();
        provider.insert("kind".into(), self.kind.into());
        provider.insert("base_url".into(), base.clone().into());
        provider.insert("model".into(), model.clone().into());
        if let Some(key) = &self.key {
            provider.insert("api_key_env".into(), key.clone().into());
        }
        table.insert("provider".into(), toml::Value::Table(provider));
        let contents =
            toml::to_string_pretty(&table).map_err(|_| "Could not encode the new profile.")?;
        let parent = loaded
            .config_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let (anchor, parent) = if first_run && create_parent {
            default_profile_parent(&loaded.config_file, true)?
        } else {
            let parent = parent
                .canonicalize()
                .map_err(|_| "Could not open the original config directory.")?;
            (parent.clone(), parent)
        };
        let id = uuid::Uuid::new_v4();
        let target = if first_run {
            parent.join(
                loaded
                    .config_file
                    .file_name()
                    .ok_or("Invalid first profile filename.")?,
            )
        } else {
            parent.join(format!("llm-{id}.toml"))
        };
        let temp = parent.join(format!(".llm-{id}.tmp"));
        let mut file = private::create_new(&anchor, &temp, false)
            .map_err(|_| "Could not create the private profile.")?;
        let result = (|| {
            file.write_all(contents.as_bytes())
                .and_then(|_| file.sync_all())
                .map_err(|_| "Could not write the private profile.")?;
            let mut checked = Config::load_for_home(&temp, home).map_err(|_| {
                "The new profile does not pass config validation; nothing was saved."
            })?;
            checked.config_file = target.clone();
            crate::check_workspace_selection(&checked, home, workspace).map_err(|_| {
                "The new profile conflicts with the existing command authority; nothing was saved."
            })?;
            private::rename_new(&anchor, &temp, &target).map_err(|_| {
                "Could not publish the private profile without replacing an existing file."
            })?;
            Ok((target, checked.source_sha256))
        })();
        if result.is_err() {
            private::remove_quiet(&anchor, &temp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_comparison_shows_declared_differences_without_endpoint_paths_or_credentials() {
        let active = ProviderConfig {
            base_url: Some("https://example.org/private-alpha".into()),
            model: Some("current".into()),
            ..Default::default()
        };
        let mut candidate = ProviderConfig {
            base_url: Some("https://example.org/private-beta".into()),
            kind: Some("openai-responses".into()),
            api_key_env: Some("PRIVATE_KEY_NAME".into()),
            stream: Some(true),
            vision: Some(true),
            ..active.clone()
        };
        let lines = profile_comparison(&active, &candidate).unwrap().join("\n");
        assert!(lines.contains("Endpoint path changes"));
        assert!(lines.contains("Endpoint: https://example.org"));
        assert!(lines.contains("API: openai-compat → openai-responses"));
        assert!(lines.contains("Vision off → on · Stream off → on"));
        assert!(!lines.contains("private"));
        assert!(!lines.contains("PRIVATE_KEY_NAME"));
        candidate.base_url = Some("https://example.org/private-alpha/".into());
        assert_eq!(
            profile_comparison(&active, &candidate).unwrap()[0],
            "Same endpoint"
        );
        let missing = profile_comparison(&ProviderConfig::default(), &active).unwrap();
        assert_eq!(missing[0], "Current endpoint unavailable");
        assert!(missing[3].contains("Vision ? → off"));
    }

    fn private_profile_home() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn default_profile_does_not_follow_the_shared_directory_symlink() {
        let root = private_profile_home();
        let unrelated = root.path().join("unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        std::os::unix::fs::symlink(&unrelated, root.path().join(".soulsteads")).unwrap();
        let profile = root.path().join(".soulsteads/harness/llm-profile.toml");
        let home = root.path().join("session-data");
        let loaded = first_run(&profile).unwrap();
        let mut wizard = Wizard::new(true, true, None);
        wizard.command("", &loaded, &home, None);
        wizard.command("endpoint http://127.0.0.1:8000/v1", &loaded, &home, None);
        wizard.command("model fixture", &loaded, &home, None);
        wizard.command("key-env none", &loaded, &home, None);
        assert!(wizard
            .command("save", &loaded, &home, None)
            .contains("Could not create"));
        assert_eq!(std::fs::read_dir(&unrelated).unwrap().count(), 0);
        assert!(!home.exists());
    }

    #[test]
    fn default_profile_refuses_writable_base_and_shared_directories_without_writes() {
        use std::os::unix::fs::PermissionsExt;
        for level in 0..3 {
            let root = private_profile_home();
            let profile = root.path().join(".soulsteads/harness/llm-profile.toml");
            let home = root.path().join("session-data");
            let bad = match level {
                0 => root.path().to_path_buf(),
                1 => root.path().join(".soulsteads"),
                _ => root.path().join(".soulsteads/harness"),
            };
            std::fs::create_dir_all(&bad).unwrap();
            let original = bad.metadata().unwrap().permissions();
            std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o777)).unwrap();
            let loaded = first_run(&profile).unwrap();
            let mut wizard = Wizard::new(true, true, None);
            wizard.command("", &loaded, &home, None);
            wizard.command("endpoint http://127.0.0.1:8000/v1", &loaded, &home, None);
            wizard.command("model fixture", &loaded, &home, None);
            wizard.command("key-env none", &loaded, &home, None);
            let error = wizard.command("save", &loaded, &home, None);
            std::fs::set_permissions(&bad, original).unwrap();
            assert!(error.contains("shared-writable"), "{error}");
            assert_eq!(std::fs::read_dir(&bad).unwrap().count(), 0);
            assert!(!profile.exists());
            assert!(!home.exists());
        }
    }

    #[test]
    fn existing_default_profile_suggestion_requires_private_file_and_safe_tree() {
        use std::os::unix::fs::PermissionsExt;
        let root = private_profile_home();
        let profile = root.path().join(".soulsteads/harness/llm-profile.toml");
        let (anchor, parent) = default_profile_parent(&profile, true).unwrap();
        let physical = parent.join("llm-profile.toml");
        let mut file = private::create_new(&anchor, &physical, false).unwrap();
        file.write_all(b"existing fixture").unwrap();
        drop(file);
        assert!(safe_existing_default_profile(&profile));
        std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!safe_existing_default_profile(&profile));
        std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o600)).unwrap();
        let shared = root.path().join(".soulsteads");
        let original = shared.metadata().unwrap().permissions();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!safe_existing_default_profile(&profile));
        std::fs::set_permissions(&shared, original).unwrap();
        assert!(safe_existing_default_profile(&profile));
        assert_eq!(std::fs::read(&physical).unwrap(), b"existing fixture");
        let unrelated = root.path().join("other.toml");
        std::fs::copy(&physical, &unrelated).unwrap();
        std::fs::remove_file(&physical).unwrap();
        std::os::unix::fs::symlink(&unrelated, &physical).unwrap();
        assert!(!safe_existing_default_profile(&profile));
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"existing fixture");
    }

    #[test]
    fn draft_references_only_the_explicit_credential_and_leaves_original_untouched() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original.toml");
        let home = root.path().join("home");
        let text = "[agent]\nid = 'fixture'\ninstructions = 'test'\n[provider]\nbase_url = 'https://example.invalid/v1'\nmodel = 'old'\napi_key_env = 'OLD_MODEL_KEY'\n";
        std::fs::write(&original, text).unwrap();
        let loaded = Config::load_for_home(&original, &home).unwrap();
        let mut wizard = Wizard::default();
        wizard.command("", &loaded, &home, None);
        let mut synthetic_url = reqwest::Url::parse("https://example.invalid/v1").unwrap();
        synthetic_url.set_username("fixture-user").unwrap();
        synthetic_url
            .set_password(Some("fixture-password"))
            .unwrap();
        assert!(wizard
            .command(&format!("endpoint {synthetic_url}"), &loaded, &home, None)
            .contains("without credentials"));
        wizard.command("endpoint https://example.invalid/v1", &loaded, &home, None);
        wizard.command("model new-model", &loaded, &home, None);
        assert!(wizard
            .command("save", &loaded, &home, None)
            .contains("Choose"));
        wizard.command("key-env NEW_MODEL_KEY", &loaded, &home, None);
        assert!(wizard
            .command("save", &loaded, &home, None)
            .contains("LLM profile saved"));
        assert!(!wizard.active());
        assert_eq!(std::fs::read_to_string(&original).unwrap(), text);
        let profile = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("llm-"))
            .unwrap();
        let cfg = Config::load_for_home(&profile, &home).unwrap();
        assert_eq!(
            cfg.config.provider.api_key_env.as_deref(),
            Some("NEW_MODEL_KEY")
        );
        assert_eq!(cfg.config.provider.model.as_deref(), Some("new-model"));
        assert!(!std::fs::read_to_string(&profile)
            .unwrap()
            .contains("OLD_MODEL_KEY"));
    }

    #[test]
    fn rejects_plain_remote_credentials_and_changed_original() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original.toml");
        let home = root.path().join("home");
        std::fs::write(
            &original,
            "[agent]\nid = 'fixture'\ninstructions = 'test'\n",
        )
        .unwrap();
        let loaded = Config::load_for_home(&original, &home).unwrap();
        let mut wizard = Wizard::default();
        wizard.command("", &loaded, &home, None);
        wizard.command("endpoint http://example.invalid/v1", &loaded, &home, None);
        wizard.command("model new-model", &loaded, &home, None);
        wizard.command("key-env NEW_MODEL_KEY", &loaded, &home, None);
        assert!(wizard
            .command("save", &loaded, &home, None)
            .contains("require HTTPS"));
        wizard.command("endpoint https://example.invalid/v1", &loaded, &home, None);
        std::fs::write(&original, "[agent]\nid = 'changed'\n").unwrap();
        assert!(wizard
            .command("save", &loaded, &home, None)
            .contains("Original config changed"));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
