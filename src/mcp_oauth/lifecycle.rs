//! Explicit one-slot OAuth lifecycle. No retry, automatic refresh, or
//! best-effort fallback to bearer credentials after an uncertain operation.
use super::{
    code, introspection, pinned, refused,
    vault::{Credentials, Vault},
    Pins,
};
use reqwest::{header, Client, Url};
use std::{future::Future, io, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

pub enum Action<'a> {
    Enroll,
    Refresh,
    Revoke,
    Probe { tool: &'a str },
}

pub struct Options<'a> {
    pub home: &'a Path,
    pub slot: &'a str,
    pub key_file: &'a Path,
    pub issuer_credential: &'a Path,
    pub action: Action<'a>,
}

pub(super) async fn run(
    client: &Client,
    pins: &Pins,
    issuer: (Url, &introspection::IntrospectionPins),
    opts: &Options<'_>,
    vault: &Vault,
    cancel: &CancellationToken,
    publish_link: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<(&'static str, bool)> {
    let (introspect, binding) = issuer;
    let credential = introspection::read_secret(opts.issuer_credential)?;
    let operation = async {
        match &opts.action {
            Action::Enroll => {
                vault.vacant()?;
                let tokens = code::check(
                    client,
                    pins,
                    binding,
                    introspect,
                    opts.issuer_credential,
                    cancel,
                    publish_link,
                )
                .await?;
                if tokens.refresh_token.is_none() {
                    return Err(refused(
                        "issuer did not return a refresh credential; nothing stored",
                    ));
                }
                vault.save_new(&tokens)?;
                Ok(("enrolled", false))
            }
            Action::Refresh => {
                let old = vault.take()?;
                let refresh = old
                    .refresh_token
                    .ok_or_else(|| refused("OAuth slot had no refresh credential; re-enroll"))?;
                let payload = code::form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh),
                    ("client_id", &binding.client_id),
                    ("resource", &pins.resource),
                    ("scope", &pins.scopes.join(" ")),
                ]);
                let fresh =
                    code::token_request(client, pinned(&pins.token_endpoint)?, payload).await?;
                if fresh
                    .refresh_token
                    .as_ref()
                    .is_none_or(|next| next == &refresh)
                    || fresh.access_token == old.access_token
                {
                    return Err(refused(
                        "issuer did not rotate access and refresh credentials; re-enroll",
                    ));
                }
                introspection::check_token(
                    client,
                    introspect,
                    pins,
                    binding,
                    fresh.access_token.clone(),
                    credential,
                )
                .await?;
                vault.save_new(&fresh)?;
                Ok(("refreshed", false))
            }
            Action::Revoke => Err(refused("OAuth slot must be retired before remote cleanup")),
            Action::Probe { tool } => {
                if pins.probe_tool.as_deref() != Some(*tool) {
                    return Err(refused("tool must be separately granted in the pins and named explicitly for this invocation"));
                }
                let tokens = vault.read()?;
                let attest = || {
                    introspection::check_token(
                        client,
                        introspect.clone(),
                        pins,
                        binding,
                        tokens.access_token.clone(),
                        credential.clone(),
                    )
                };
                attest().await?;
                crate::mcp::probe_operator_read_only(client.clone(), &pins.resource, &tokens.access_token, tool, attest)
                    .await.map_err(|_| refused("pinned read-only MCP probe failed or the server did not offer the exact no-argument tool"))?;
                Ok(("read_probe_completed", true))
            }
        }
    };
    run_bounded(cancel, matches!(&opts.action, Action::Enroll), operation).await
}

pub(super) async fn revoke_retired(
    client: &Client,
    pins: &Pins,
    binding: &introspection::IntrospectionPins,
    tokens: &Credentials,
    cancel: &CancellationToken,
) -> io::Result<()> {
    run_bounded(cancel, false, async {
        let endpoint = pinned(&pins.revocation_endpoint)?;
        let refresh = if let Some(refresh) = &tokens.refresh_token {
            revoke(
                client,
                endpoint.clone(),
                &binding.client_id,
                "refresh_token",
                refresh,
            )
            .await
        } else {
            Ok(())
        };
        let access = revoke(
            client,
            endpoint,
            &binding.client_id,
            "access_token",
            &tokens.access_token,
        )
        .await;
        refresh.and(access)
    })
    .await
}

async fn run_bounded<T>(
    cancel: &CancellationToken,
    enrollment: bool,
    operation: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    let timeout = Duration::from_secs(if enrollment { 205 } else { 40 });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(refused("OAuth operation cancelled")),
        result = tokio::time::timeout(timeout, operation) => result.map_err(|_| refused("OAuth credential operation timed out"))?,
    }
}

async fn revoke(
    client: &Client,
    endpoint: Url,
    client_id: &str,
    hint: &str,
    token: &str,
) -> io::Result<()> {
    let response = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::CACHE_CONTROL, "no-store")
        .body(code::form(&[
            ("token", token),
            ("token_type_hint", hint),
            ("client_id", client_id),
        ]))
        .send()
        .await
        .map_err(|_| refused("OAuth issuer revocation failed"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(refused("OAuth issuer did not confirm revocation"));
    }
    Ok(())
}
