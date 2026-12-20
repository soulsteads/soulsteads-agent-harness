//! Operator-only readiness check for one explicitly pinned OAuth resource.
//! No automatic redirects, credential persistence, or MCP tool operations.
mod code;
mod introspection;
mod lifecycle;
pub(crate) mod session;
pub(crate) mod transport;
mod vault;
pub use lifecycle::{Action as CredentialAction, Options as CredentialOptions};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io, path::Path, time::Duration};

const MAX_METADATA: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pins {
    resource: String,
    resource_metadata: String,
    issuer: String,
    issuer_metadata: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: String,
    scopes: Vec<String>,
    introspection: Option<introspection::IntrospectionPins>,
    probe_tool: Option<String>,
}

#[derive(Deserialize)]
struct ResourceMetadata {
    resource: String,
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
    bearer_methods_supported: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct IssuerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: String,
    code_challenge_methods_supported: Vec<String>,
    response_types_supported: Vec<String>,
    grant_types_supported: Vec<String>,
    introspection_endpoint: Option<String>,
    authorization_response_iss_parameter_supported: Option<bool>,
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct Qualification {
    pub resource_metadata_verified: bool,
    pub issuer_metadata_verified: bool,
    pub sign_in_tested: bool,
    pub tools_dispatched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_binding_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_code_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_action: Option<&'static str>,
}

fn refused(reason: &str) -> io::Error {
    io::Error::other(reason)
}

fn pinned(value: &str) -> io::Result<Url> {
    if value.len() > 2048 || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(refused("invalid pinned URL"));
    }
    let u = Url::parse(value).map_err(|_| refused("invalid pinned URL"))?;
    if u.scheme() != "https"
        || u.host().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || (u.as_str() != value
            && !(u.path() == "/" && u.as_str().strip_suffix('/') == Some(value)))
    {
        return Err(refused(
            "pins must use canonical HTTPS URLs without credentials, query or fragment",
        ));
    }
    Ok(u)
}

fn bounded_file(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    use std::{
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY)
        .open(path)
        .map_err(|_| refused("cannot open operator-selected file"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(refused(
            "operator-selected file must be a singly linked regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(refused("operator-selected file exceeds its size budget"));
    }
    Ok(bytes)
}

fn contains(values: &[String], expected: &str) -> bool {
    values.iter().any(|value| value == expected)
}

async fn metadata<T: serde::de::DeserializeOwned>(
    client: &Client,
    endpoint: Url,
    cancel: &tokio_util::sync::CancellationToken,
) -> io::Result<T> {
    let op = async {
        let mut response = client
            .get(endpoint)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| refused("metadata HTTPS request failed"))?;
        if response.status().is_redirection() {
            return Err(refused("metadata redirects are refused"));
        }
        if response.status() != reqwest::StatusCode::OK {
            return Err(refused("metadata endpoint did not return HTTP 200"));
        }
        let mut body = Vec::new();
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|_| refused("metadata response could not be read"))?
        {
            if bytes.len() > MAX_METADATA - body.len() {
                return Err(refused("metadata response exceeds 64 KiB"));
            }
            body.extend_from_slice(&bytes);
        }
        serde_json::from_slice(&body).map_err(|_| refused("invalid or incomplete OAuth metadata"))
    };
    tokio::select! { biased; _ = cancel.cancelled() => Err(refused("qualification cancelled")), result = op => result }
}

/// Validate the declared OAuth metadata for one resource against operator pins.
/// The metadata tells us what a server advertises, not what a token permits.
pub async fn qualify(
    config: &Path,
    ca: Option<&Path>,
    cancel: &tokio_util::sync::CancellationToken,
) -> io::Result<Qualification> {
    qualify_with_binding(config, ca, None, cancel).await
}

/// Optionally attest the binding of a token already obtained by the operator.
/// Credential files are input-only; neither token is persisted or returned.
pub async fn qualify_with_binding(
    config: &Path,
    ca: Option<&Path>,
    token_paths: Option<(&Path, &Path)>,
    cancel: &tokio_util::sync::CancellationToken,
) -> io::Result<Qualification> {
    qualify_internal(
        config,
        ca,
        token_paths,
        None,
        None,
        None,
        cancel,
        |_| Ok(()),
    )
    .await
}

/// Qualify an operator-mediated public-client authorization code with S256,
/// attesting the resulting access token before reporting success. The link
/// callback is operator-facing only and receives no token or authorization code.
pub async fn qualify_authorization_code(
    config: &Path,
    ca: Option<&Path>,
    issuer_credential: &Path,
    cancel: &tokio_util::sync::CancellationToken,
    publish_link: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<Qualification> {
    qualify_internal(
        config,
        ca,
        None,
        Some(issuer_credential),
        None,
        None,
        cancel,
        publish_link,
    )
    .await
}

/// Explicit encrypted credential action for one pinned issuer, account and resource.
pub async fn qualify_credential_lifecycle(
    config: &Path,
    ca: &Path,
    opts: &CredentialOptions<'_>,
    cancel: &tokio_util::sync::CancellationToken,
    publish_link: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<Qualification> {
    if matches!(&opts.action, CredentialAction::Revoke) {
        let slot = vault::LockedSlot::open(opts.home, opts.slot)?;
        let pins = bounded_file(config, MAX_METADATA).ok();
        let ca_bytes = bounded_file(ca, 1024 * 1024).ok();
        let bytes = pins.as_deref().zip(ca_bytes.as_deref());
        let (_slot, tokens) = slot.read_then_retire(opts.key_file, bytes)?;
        let unconfirmed =
            || refused("local credential cleared; issuer revocation could not be confirmed");
        let (pins, ca_bytes) = bytes.ok_or_else(unconfirmed)?;
        let tokens = tokens.ok_or_else(unconfirmed)?;
        return qualify_internal(
            config,
            Some(ca),
            None,
            None,
            Some(opts),
            Some((pins, ca_bytes, &tokens)),
            cancel,
            publish_link,
        )
        .await
        .map_err(|_| unconfirmed());
    }
    qualify_internal(
        config,
        Some(ca),
        None,
        None,
        Some(opts),
        None,
        cancel,
        publish_link,
    )
    .await
}

async fn qualify_internal(
    config: &Path,
    ca: Option<&Path>,
    token_paths: Option<(&Path, &Path)>,
    authorization_credential: Option<&Path>,
    credential_options: Option<&CredentialOptions<'_>>,
    retirement: Option<(&[u8], &[u8], &vault::Credentials)>,
    cancel: &tokio_util::sync::CancellationToken,
    publish_link: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<Qualification> {
    let config_bytes = match retirement {
        Some((pins, _, _)) => pins.to_vec(),
        None => bounded_file(config, MAX_METADATA)?,
    };
    let raw = std::str::from_utf8(&config_bytes).map_err(|_| refused("pins file must be UTF-8"))?;
    let pins: Pins = toml::from_str(raw).map_err(|_| refused("invalid pins file"))?;

    let resource = pinned(&pins.resource)?;
    let resource_metadata = pinned(&pins.resource_metadata)?;
    let issuer = pinned(&pins.issuer)?;
    let issuer_metadata = pinned(&pins.issuer_metadata)?;
    if resource.origin() != resource_metadata.origin() {
        return Err(refused(
            "resource metadata origin differs from the resource pin",
        ));
    }
    for url in [
        &issuer_metadata,
        &pinned(&pins.authorization_endpoint)?,
        &pinned(&pins.token_endpoint)?,
        &pinned(&pins.revocation_endpoint)?,
    ] {
        if url.origin() != issuer.origin() {
            return Err(refused(
                "issuer endpoint origin differs from the issuer pin",
            ));
        }
    }
    let introspection = if let Some(binding) = &pins.introspection {
        let endpoint = pinned(&binding.endpoint)?;
        if endpoint.origin() != issuer.origin() || !binding.valid() {
            return Err(refused("invalid issuer introspection pins"));
        }
        Some((endpoint, binding))
    } else {
        if token_paths.is_some()
            || authorization_credential.is_some()
            || credential_options.is_some()
        {
            return Err(refused(
                "token binding requires explicit introspection pins",
            ));
        }
        None
    };
    let scopes: BTreeSet<_> = pins.scopes.iter().collect();
    if scopes.is_empty()
        || scopes.len() > 32
        || scopes.len() != pins.scopes.len()
        || scopes.iter().any(|s| {
            s.is_empty()
                || s.len() > 128
                || !s
                    .bytes()
                    .all(|b| matches!(b, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
        })
    {
        return Err(refused("pin 1 to 32 distinct valid OAuth scope tokens"));
    }
    crate::tls::ensure_provider();
    let mut builder = Client::builder()
        .no_proxy()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(0)
        .https_only(true);
    let mut ca_bytes = None;
    if let Some(ca) = ca {
        let pem = match retirement {
            Some((_, trust, _)) => trust.to_vec(),
            None => {
                bounded_file(ca, 1024 * 1024).map_err(|_| refused("invalid pinned TLS CA file"))?
            }
        };
        let certs = reqwest::Certificate::from_pem_bundle(&pem)
            .ok()
            .filter(|list| !list.is_empty())
            .ok_or_else(|| refused("invalid pinned TLS CA file"))?;
        builder = builder.tls_certs_only(certs);
        ca_bytes = Some(pem);
    }
    let client = builder
        .build()
        .map_err(|_| refused("could not construct TLS client"))?;

    let r: ResourceMetadata = metadata(&client, resource_metadata, cancel).await?;
    if r.resource != pins.resource {
        return Err(refused(
            "protected resource audience differs from the resource pin",
        ));
    }
    if !contains(&r.authorization_servers, &pins.issuer) {
        return Err(refused("resource does not advertise the pinned issuer"));
    }
    if r.scopes_supported
        .as_ref()
        .is_none_or(|available| scopes.iter().any(|s| !contains(available, s)))
    {
        return Err(refused("resource does not advertise the pinned scopes"));
    }
    if r.bearer_methods_supported
        .as_ref()
        .is_some_and(|m| !contains(m, "header"))
    {
        return Err(refused("resource does not advertise header bearer tokens"));
    }
    let a: IssuerMetadata = metadata(&client, issuer_metadata, cancel).await?;
    if a.issuer != pins.issuer
        || a.authorization_endpoint != pins.authorization_endpoint
        || a.token_endpoint != pins.token_endpoint
        || a.revocation_endpoint != pins.revocation_endpoint
    {
        return Err(refused(
            "issuer identity or endpoint differs from the operator pins",
        ));
    }
    if !contains(&a.code_challenge_methods_supported, "S256")
        || !contains(&a.response_types_supported, "code")
        || !contains(&a.grant_types_supported, "authorization_code")
        || !contains(&a.grant_types_supported, "refresh_token")
    {
        return Err(refused(
            "issuer does not advertise authorization code with S256 and refresh",
        ));
    }

    let mut token_binding_verified = None;
    let mut authorization_code_verified = None;
    let mut credential_action = None;
    let mut tools_dispatched = false;
    if let Some((endpoint, binding)) = introspection {
        if a.introspection_endpoint.as_ref() != Some(&binding.endpoint) {
            return Err(refused(
                "issuer introspection endpoint differs from the operator pin",
            ));
        }
        if let Some(opts) = credential_options {
            if a.token_endpoint_auth_methods_supported
                .as_ref()
                .is_none_or(|methods| !contains(methods, "none"))
            {
                return Err(refused(
                    "issuer must advertise public-client token exchange",
                ));
            }
            if matches!(opts.action, CredentialAction::Enroll)
                && a.authorization_response_iss_parameter_supported != Some(true)
            {
                return Err(refused(
                    "issuer must advertise RFC 9207 callback issuer identification",
                ));
            }
            if let Some((_, _, tokens)) = retirement {
                lifecycle::revoke_retired(&client, &pins, binding, tokens, cancel).await?;
                credential_action = Some("revoked");
            } else {
                let ca = ca_bytes.as_deref().ok_or_else(|| {
                    refused("encrypted credential actions require a pinned CA file")
                })?;
                let vault =
                    vault::Vault::open(opts.home, opts.slot, opts.key_file, &config_bytes, ca)?;
                let (outcome, called) = lifecycle::run(
                    &client,
                    &pins,
                    (endpoint, binding),
                    opts,
                    &vault,
                    cancel,
                    publish_link,
                )
                .await?;
                credential_action = Some(outcome);
                tools_dispatched = called;
                token_binding_verified = Some(true);
                if outcome == "enrolled" {
                    authorization_code_verified = Some(true);
                }
            }
        } else if let Some(paths) = token_paths {
            introspection::check(&client, endpoint, &pins, binding, paths, cancel).await?;
            token_binding_verified = Some(true);
        } else if let Some(credential) = authorization_credential {
            if a.authorization_response_iss_parameter_supported != Some(true)
                || a.token_endpoint_auth_methods_supported
                    .as_ref()
                    .is_none_or(|methods| !contains(methods, "none"))
            {
                return Err(refused("issuer must advertise RFC 9207 callback issuer and public-client token exchange"));
            }
            code::check(
                &client,
                &pins,
                binding,
                endpoint,
                credential,
                cancel,
                publish_link,
            )
            .await?;
            token_binding_verified = Some(true);
            authorization_code_verified = Some(true);
        }
    }

    Ok(Qualification {
        resource_metadata_verified: true,
        issuer_metadata_verified: true,
        sign_in_tested: authorization_code_verified.is_some(),
        tools_dispatched,
        token_binding_verified,
        authorization_code_verified,
        credential_action,
    })
}
