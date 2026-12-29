//! Redacted profile readiness and opt-in, synthetic provider checks.
use crate::{
    config::{Config, Loaded, ProviderConfig, ProviderKind, KNOWN_TOOLS},
    image::ImageRef,
    policy::ApprovalMode,
    provider::{
        self, Message, ModelRequest, ModelResponse, OfflineIdentity, OpenAiCompat, Provider,
        ToolDef,
    },
    tools::Effect,
    Engine, HarnessError,
};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(45);
const PROBE_OUTPUT_TOKENS: u32 = 1024;
const PROBE_RESPONSE_BYTES: usize = 128 * 1024;
const PROBE_TOKEN: &str = "HARNESS_DOCTOR_OK";
const PROBE_TOOL: &str = "harness_doctor_echo";
const TEXT_PROMPT: &str =
    "Reply with exactly HARNESS_DOCTOR_OK. Do not add punctuation or explanation.";
const TOOL_PROMPT: &str =
    "Call harness_doctor_echo exactly once with the token HARNESS_DOCTOR_OK and no other fields.";
const VISION_PROMPT: &str = "The sample has three vertical colored stripes. Read the stripe colors from left to right, using RED, GREEN, or BLUE. Reply only with all three color names separated by spaces.";
// A 96 by 48 RGB PNG made from three fixed, equal-width color fields.
const TEST_IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAGAAAAAwCAIAAABhdOiYAAAAlUlEQVR4nO2QwQkAMAyEsv/S7RSJCMK9T3HezOp23w8Adv8C0QC7f4FogN2/QDTA7l8gGmD3LxANsPsXiAbY/QtEA+z+BaIBdv8C0QC7f4FogN2/QDTA7l8gGmD3LxANsPsXiAbY/QtEA+z+BaIBdv8C0QC7f4FogN2/QDTA7l8gGmD3LxANsPsXiAbY/QtEA+z+24AP/ozvAHBIOp0AAAAASUVORK5CYII=";

#[derive(clap::Args)]
pub struct Args {
    /// Check a directory inside the configured workspace grant.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Print a versioned JSON report.
    #[arg(long)]
    json: bool,
    /// Send bounded synthetic provider checks. Without a value, check text.
    #[arg(long, value_enum, value_delimiter = ',', num_args = 0..=1, default_missing_value = "text")]
    live: Vec<Probe>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Probe {
    Text,
    Streaming,
    Tools,
    Vision,
}

impl Probe {
    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Streaming => "streaming",
            Self::Tools => "tools",
            Self::Vision => "vision",
        }
    }
}

#[derive(Serialize)]
struct Finding {
    check: &'static str,
    status: &'static str,
    code: &'static str,
    detail: &'static str,
}

#[derive(Serialize)]
struct ProviderView {
    adapter: &'static str,
    model: Option<String>,
    origin: Option<String>,
    credential: &'static str,
    declared_tool_calls: Option<bool>,
    configured_streaming: bool,
    declared_vision: bool,
    configured_reasoning: bool,
    request_extras_configured: bool,
    unsupported: Vec<&'static str>,
}

#[derive(Serialize)]
struct ToolGrant {
    tool: String,
    availability: &'static str,
    approval: Option<&'static str>,
}

#[derive(Serialize)]
struct ProbeResult {
    feature: Probe,
    status: &'static str,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    detail: &'static str,
}

#[derive(Serialize)]
struct Report {
    version: u8,
    mode: &'static str,
    ready: bool,
    provider: Option<ProviderView>,
    findings: Vec<Finding>,
    tools: Vec<ToolGrant>,
    probes: Vec<ProbeResult>,
}

impl Report {
    fn new(live: bool) -> Self {
        Self {
            version: 1,
            mode: if live { "live" } else { "offline" },
            ready: true,
            provider: None,
            findings: Vec::new(),
            tools: Vec::new(),
            probes: Vec::new(),
        }
    }

    fn finding(
        &mut self,
        check: &'static str,
        status: &'static str,
        code: &'static str,
        detail: &'static str,
    ) {
        self.ready &= status != "blocked";
        self.findings.push(Finding {
            check,
            status,
            code,
            detail,
        });
    }

    fn print(&self, json: bool) {
        if json {
            println!(
                "{}",
                serde_json::to_string(self).expect("doctor report serializes")
            );
            return;
        }
        let readiness = if self.ready {
            "ready"
        } else {
            "needs attention"
        };
        println!("Harness doctor · {} · {readiness}", self.mode);
        if let Some(provider) = &self.provider {
            println!(
                "Provider {} · model {} · origin {}",
                provider.adapter,
                provider.model.as_deref().unwrap_or("(unset or hidden)"),
                provider.origin.as_deref().unwrap_or("(unset or hidden)"),
            );
            let tools = provider.declared_tool_calls.map_or("unverified", enabled);
            println!(
                "  Credential {} · tools {tools} · streaming {} · vision {} · reasoning {}",
                provider.credential,
                enabled(provider.configured_streaming),
                enabled(provider.declared_vision),
                enabled(provider.configured_reasoning),
            );
            println!("  Unsupported {}", provider.unsupported.join(", "));
        }
        for item in &self.findings {
            println!("{} · {} — {}", item.check, item.status, item.detail);
        }
        for tool in &self.tools {
            println!(
                "Tool {} · {}{}",
                tool.tool,
                tool.availability,
                tool.approval
                    .map_or(String::new(), |mode| format!(" · {mode}")),
            );
        }
        for result in &self.probes {
            let status = result
                .http_status
                .map_or(String::new(), |status| format!(" · HTTP {status}"));
            println!(
                "Live {} · {}{status} — {}",
                result.feature.label(),
                result.status,
                result.detail
            );
        }
    }
}

fn enabled(value: bool) -> &'static str {
    if value {
        "enabled"
    } else {
        "off"
    }
}

pub async fn run(path: Option<&Path>, home: &Path, args: &Args) -> u8 {
    let mut report = Report::new(!args.live.is_empty());
    match path {
        Some(path) => match Config::load_for_home(path, home) {
            Ok(loaded) => inspect(&loaded, home, args, &mut report).await,
            Err(_) => report.finding(
                "profile", "blocked", "profile_unavailable",
                "Open the selected profile privately and check its TOML, configured grants, and selected home.",
            ),
        },
        None => report.finding(
            "profile", "blocked", "profile_missing", "Select a profile with --config.",
        ),
    }
    if !report.ready && report.probes.is_empty() {
        for feature in args.live.iter().copied().collect::<BTreeSet<_>>() {
            report.probes.push(ProbeResult::new(
                feature,
                "skipped",
                "profile_not_ready",
                "Resolve the local readiness issues before probing.",
            ));
        }
    }
    report.print(args.json);
    u8::from(!report.ready)
}

async fn inspect(loaded: &Loaded, home: &Path, args: &Args, report: &mut Report) {
    let config = &loaded.config;
    let cfg = &config.provider;
    let adapter = cfg.kind().ok();
    let model = cfg.resolve_model().ok();
    let endpoint = cfg.resolve_base_url().ok();
    let credential = cfg.resolve_api_key();
    let credential_required = cfg.api_key_env.is_some()
        || matches!(
            cfg.kind.as_deref(),
            Some("openai-responses" | "anthropic-messages" | "gemini-generate-content")
        );
    let has_credential = credential.as_ref().is_ok_and(Option::is_some);
    let credential = credential.ok().flatten();
    let origin = endpoint.as_deref().and_then(visible_origin);
    let safe_model = model
        .as_deref()
        .and_then(|model| visible_model(model, credential.as_deref().map(str::trim)));
    let identity = OfflineIdentity::from_config(cfg);
    let declarations = identity.as_ref().ok().map(Provider::capabilities);
    let adapter_name = adapter.map_or("unavailable", ProviderKind::as_str);
    let mut unsupported = vec!["parallel_tool_execution"];
    for feature in [Probe::Streaming, Probe::Vision] {
        if matches!(
            synthetic_profile(cfg, feature).kind(),
            Err(HarnessError::Unsupported(_))
        ) {
            unsupported.push(feature.label());
        }
    }
    if matches!(
        adapter_name,
        "anthropic-messages" | "gemini-generate-content"
    ) {
        unsupported.push("reasoning_effort");
    }
    let live_model_visible = safe_model.is_some();
    report.provider = Some(ProviderView {
        adapter: adapter_name,
        model: safe_model,
        origin: origin.clone().filter(|host| {
            !credential
                .as_deref()
                .is_some_and(|value| host.contains(value.trim()))
        }),
        credential: if has_credential {
            "available"
        } else if credential_required {
            "missing"
        } else {
            "not_configured"
        },
        declared_tool_calls: declarations.map(|caps| caps.tool_calls),
        configured_streaming: cfg.stream == Some(true),
        declared_vision: cfg.vision == Some(true),
        configured_reasoning: cfg.reasoning.is_some(),
        request_extras_configured: cfg.extra_body.is_some(),
        unsupported,
    });
    drop(credential);

    if model.is_none() {
        report.finding(
            "model",
            "blocked",
            "model_missing",
            "Set provider.model to the exact served model ID.",
        );
    } else if !args.live.is_empty() && !live_model_visible {
        report.finding(
            "model",
            "blocked",
            "model_label_unsafe",
            "Use a plain provider model ID for a live diagnostic request.",
        );
    }
    if origin.is_none() {
        report.finding("destination", "blocked", "endpoint_unavailable", "Set provider.base_url or provider.base_url_env to a complete HTTP(S) URL without userinfo, query or fragment.");
    } else if identity.is_err() && model.is_some() {
        report.finding(
            "destination",
            "blocked",
            "endpoint_rejected",
            "Check the selected adapter's endpoint and credential transport requirements.",
        );
    } else {
        report.finding(
            "destination",
            "checked",
            "endpoint_selected",
            "Checked the configured destination locally.",
        );
    }
    if credential_required && !has_credential {
        report.finding(
            "credential",
            "blocked",
            "credential_missing",
            "Configure and set the provider's credential environment variable.",
        );
    }
    if cfg
        .reasoning
        .as_ref()
        .is_some_and(|reasoning| reasoning.validate(cfg).is_err())
    {
        report.finding(
            "reasoning",
            "blocked",
            "reasoning_profile_rejected",
            "Check the reasoning policy against the selected adapter and model.",
        );
    }

    let resolved_workspace = workspace(loaded, args.workspace.as_deref());
    if resolved_workspace.is_err() {
        report.finding(
            "workspace",
            "blocked",
            "workspace_unavailable",
            "Use an existing directory inside the configured workspace grant.",
        );
    } else if config.grants.workspace.is_none() {
        report.finding(
            "workspace",
            "not_configured",
            "workspace_not_granted",
            "This profile has no file workspace grant.",
        );
    } else {
        report.finding(
            "workspace",
            "checked",
            "workspace_resolved",
            "Checked the configured or narrowed workspace.",
        );
    }
    match std::fs::metadata(home) {
        Ok(meta) if meta.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.finding(
                "home",
                "not_created",
                "home_missing",
                "The selected home can be created by a later operation that writes state.",
            );
        }
        _ => report.finding(
            "home",
            "blocked",
            "home_unavailable",
            "Select an accessible Harness home directory.",
        ),
    }

    let engine = if identity.is_ok() && origin.is_some() {
        resolved_workspace.ok().and_then(|selected| match crate::build_offline_engine(loaded, home, selected) {
            Ok(engine) => {
                report.finding("local_policy", "checked", "policy_loaded", "Loaded the local policy and built-in tool definitions.");
                Some(engine)
            }
            Err(HarnessError::SandboxUnavailable(_)) => {
                report.finding("local_policy", "blocked", "sandbox_unavailable", "Check the required command confinement on this host.");
                None
            }
            Err(_) => {
                report.finding("local_policy", "blocked", "policy_unavailable", "Review workspace authority, instruction files, skills and integration configuration locally.");
                None
            }
        })
    } else {
        None
    };
    report.tools = grants(config, engine.as_ref());
    if !config.mcp_servers.is_empty() {
        report.finding(
            "mcp",
            "unchecked",
            "mcp_not_started",
            "Configured MCP servers need a separate connection and tool review.",
        );
    }
    if let Some(context) = &config.limits.model_context {
        if model.as_deref() != Some(context.model.as_str()) {
            report.finding(
                "model_context",
                "advisory",
                "context_model_mismatch",
                "The configured context window applies to a different model.",
            );
        }
    }

    if report.ready {
        for feature in args.live.iter().copied().collect::<BTreeSet<_>>() {
            let result = probe(cfg, feature).await;
            report.ready &= result.status == "passed";
            report.probes.push(result);
        }
    }
}

fn visible_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split('/').next()?;
    if !matches!(url.scheme(), "http" | "https")
        || !scheme.eq_ignore_ascii_case(url.scheme())
        || authority.is_empty()
        || authority.contains('@')
        || !url.has_host()
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn visible_model(model: &str, credential: Option<&str>) -> Option<String> {
    let drive_path = model.as_bytes().get(1..3) == Some(b":/");
    if drive_path || model.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return None;
    }
    provider::safe_served_model(model, credential)
}

fn workspace(loaded: &Loaded, selection: Option<&Path>) -> Result<Option<PathBuf>, HarnessError> {
    match (&loaded.config.grants.workspace, selection) {
        (Some(_), Some(path)) => crate::permitted_workspace(loaded, path).map(Some),
        (None, Some(_)) => Err(HarnessError::Config("workspace is not granted".into())),
        (Some(path), None) => {
            let path = path.canonicalize()?;
            if !path.is_dir() {
                return Err(HarnessError::Config("workspace must be a directory".into()));
            }
            Ok(None)
        }
        (None, None) => Ok(None),
    }
}

fn grants(config: &Config, engine: Option<&Engine>) -> Vec<ToolGrant> {
    let names: BTreeSet<_> = config.grants.tools.iter().map(String::as_str).collect();
    names
        .into_iter()
        .filter(|name| KNOWN_TOOLS.contains(name))
        .map(|name| {
            let (availability, approval) = match engine {
                Some(engine) => match engine.registry.get(name) {
                    Some(tool) => {
                        let mode = engine.policy.effective_approval(name, tool.effect());
                        (
                            if mode == ApprovalMode::Deny {
                                "denied"
                            } else {
                                "available"
                            },
                            Some(mode),
                        )
                    }
                    None if name == crate::background::QUESTION_TOOL => {
                        let mode = engine.policy.effective_approval(name, Effect::ReadOnly);
                        let status = if mode == ApprovalMode::Deny {
                            "denied"
                        } else {
                            "requires_live_operator_surface"
                        };
                        (status, Some(mode))
                    }
                    None => ("requires_runtime_context", None),
                },
                None => ("unchecked", None),
            };
            ToolGrant {
                tool: name.into(),
                availability,
                approval: approval.map(ApprovalMode::as_str),
            }
        })
        .collect()
}

impl ProbeResult {
    fn new(feature: Probe, status: &'static str, code: &'static str, detail: &'static str) -> Self {
        Self {
            feature,
            status,
            code,
            detail,
            http_status: None,
        }
    }

    fn error(feature: Probe, error: &HarnessError) -> Self {
        let HarnessError::Provider { kind, facts, .. } = error else {
            return Self::new(
                feature,
                "failed",
                error.code(),
                "The adapter could not complete this synthetic check.",
            );
        };
        let http_status = facts.as_ref().and_then(|facts| facts.http_status);
        let detail = match http_status {
            Some(401 | 403) => "Check the provider credential and permission for this model.",
            Some(404) => "Check the provider base path, adapter, and model ID.",
            Some(429) => "The provider rate-limited the check. Review the provider limits.",
            Some(_) => "The provider returned an HTTP error for this synthetic request.",
            None => "The adapter could not validate a complete response from the provider.",
        };
        Self {
            http_status,
            ..Self::new(feature, "failed", kind, detail)
        }
    }
}

fn synthetic_profile(cfg: &ProviderConfig, feature: Probe) -> ProviderConfig {
    let mut probe_config = cfg.clone();
    probe_config.extra_body = None;
    probe_config.responses_encrypted_replay = None;
    probe_config.stream = (feature == Probe::Streaming).then_some(true);
    probe_config.vision = (feature == Probe::Vision).then_some(true);
    probe_config
}

async fn probe(cfg: &ProviderConfig, feature: Probe) -> ProbeResult {
    let mut probe_config = synthetic_profile(cfg, feature);
    // Pin the selected destination before creating the credentialed adapter.
    probe_config.base_url = cfg.resolve_base_url().ok();
    probe_config.base_url_env = None;
    let kind = match probe_config.kind() {
        Ok(kind) => kind,
        Err(HarnessError::Unsupported(_)) => {
            return ProbeResult::new(
                feature,
                "unsupported",
                "unsupported_by_adapter",
                "The selected adapter does not implement this feature.",
            )
        }
        Err(error) => return ProbeResult::error(feature, &error),
    };
    let built = match kind {
        ProviderKind::ChatCompletions => OpenAiCompat::direct(&probe_config)
            .map(|provider| Arc::new(provider) as Arc<dyn Provider>),
        _ => provider::from_config(&probe_config, false),
    };
    let provider = match built {
        Ok(provider) => provider,
        Err(error) => return ProbeResult::error(feature, &error),
    };
    let message = match feature {
        Probe::Vision => {
            let image = crate::image::base64_decode(TEST_IMAGE, 64 * 1024).expect("fixed PNG");
            let image =
                ImageRef::from_bytes(image, Some("image/png"), 64 * 1024).expect("valid fixed PNG");
            Message::UserImages {
                content: VISION_PROMPT.into(),
                images: vec![image],
            }
        }
        Probe::Tools => Message::User {
            content: TOOL_PROMPT.into(),
        },
        _ => Message::User {
            content: TEXT_PROMPT.into(),
        },
    };
    let definition = ToolDef {
        name: PROBE_TOOL.into(),
        description: "Synthetic diagnostic placeholder. Nothing will execute.".into(),
        parameters: json!({"type":"object","properties":{"token":{"type":"string"}},"required":["token"],"additionalProperties":false}),
    };
    let request = ModelRequest {
        reasoning_effort: None,
        max_output_tokens: Some(PROBE_OUTPUT_TOKENS),
        messages: vec![message],
        tools: if feature == Probe::Tools {
            vec![definition]
        } else {
            vec![]
        },
        require_tool_call: feature == Probe::Tools,
        max_response_bytes: PROBE_RESPONSE_BYTES,
    };
    let streamed = AtomicBool::new(false);
    let response = async {
        if feature == Probe::Streaming {
            provider
                .complete_streaming(&request, &|text| {
                    if !text.is_empty() {
                        streamed.store(true, Ordering::Relaxed);
                    }
                })
                .await
        } else {
            provider.complete(&request).await
        }
    };
    match tokio::time::timeout(PROBE_TIMEOUT, response).await {
        Ok(Ok(response)) => assess_probe(feature, kind, response, streamed.into_inner()),
        Ok(Err(error)) => ProbeResult::error(feature, &error),
        Err(_) => ProbeResult::new(
            feature,
            "failed",
            "probe_deadline",
            "The synthetic check reached its 45-second deadline.",
        ),
    }
}

fn assess_probe(
    feature: Probe,
    kind: ProviderKind,
    response: ModelResponse,
    streamed: bool,
) -> ProbeResult {
    if feature == Probe::Streaming && kind == ProviderKind::ChatCompletions && !streamed {
        return ProbeResult::new(
            feature,
            "failed",
            "stream_not_observed",
            "The adapter did not observe streamed text.",
        );
    }
    let content = response
        .content
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    let matches = match feature {
        Probe::Tools => {
            response.tool_calls.len() == 1
                && response.tool_calls[0].name == PROBE_TOOL
                && serde_json::from_str::<serde_json::Value>(&response.tool_calls[0].arguments)
                    .is_ok_and(|arguments| arguments == json!({"token":PROBE_TOKEN}))
        }
        Probe::Vision => {
            response.tool_calls.is_empty() && content.eq_ignore_ascii_case("RED GREEN BLUE")
        }
        _ => response.tool_calls.is_empty() && content == PROBE_TOKEN,
    };
    if matches {
        ProbeResult::new(
            feature,
            "passed",
            "expected_response",
            "Received the expected synthetic response.",
        )
    } else {
        ProbeResult::new(
            feature,
            "failed",
            "unexpected_response",
            "The provider replied without the expected synthetic result.",
        )
    }
}
