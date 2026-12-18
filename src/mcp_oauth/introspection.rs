//! Constrained RFC 7662 preflight: the pinned issuer, not token syntax, attests
//! to active state and exact account/client/audience/scope binding.
use super::{refused, Pins, MAX_METADATA};
use reqwest::{
    header::{self, HeaderValue},
    Client, Url,
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IntrospectionPins {
    pub endpoint: String,
    pub(super) client_id: String,
    pub(super) subject: String,
}

impl IntrospectionPins {
    pub(super) fn valid(&self) -> bool {
        [&self.client_id, &self.subject].into_iter().all(|s| {
            !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Array(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    active: bool,
    iss: Option<String>,
    aud: Option<Audience>,
    sub: Option<String>,
    client_id: Option<String>,
    scope: Option<String>,
    token_type: Option<String>,
    exp: Option<u64>,
    nbf: Option<u64>,
}

pub(super) fn read_secret(path: &Path) -> io::Result<String> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|_| refused("cannot read private token file"))?;
    let metadata = file
        .metadata()
        .map_err(|_| refused("cannot inspect private token file"))?;
    // SAFETY: this process's effective UID is not dependent on external input.
    let effective_uid = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != effective_uid
        || metadata.mode() & 0o7177 != 0
    {
        return Err(refused(
            "token files must be owner-only, singly linked regular files",
        ));
    }
    let mut token = String::new();
    (&mut file)
        .take(8194)
        .read_to_string(&mut token)
        .map_err(|_| refused("invalid private token file"))?;
    if token.ends_with('\n') {
        token.pop();
    }
    if !valid_token(&token) {
        return Err(refused("invalid bearer credential"));
    }
    Ok(token)
}

pub(super) fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 8192
        && !token.starts_with('=')
        && token.trim_end_matches('=').bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
}

fn body(token: &str) -> String {
    use std::fmt::Write;
    let mut body = String::from("token_type_hint=access_token&token=");
    for b in token.bytes() {
        // Encode all bytes (RFC 3986 %-encoding is accepted by form decoders).
        write!(body, "%{b:02X}").expect("writing to String cannot fail");
    }
    body
}

impl Claims {
    fn check(self, pins: &Pins, binding: &IntrospectionPins, now: u64) -> io::Result<()> {
        if !self.active {
            return Err(refused("issuer did not attest an active access token"));
        }
        let aud = match &self.aud {
            Some(Audience::One(aud)) => Some(aud),
            Some(Audience::Array(aud)) if aud.len() == 1 => aud.first(),
            _ => None,
        };
        if aud != Some(&pins.resource)
            || self.iss.as_ref() != Some(&pins.issuer)
            || self.sub.as_ref() != Some(&binding.subject)
            || self.client_id.as_ref() != Some(&binding.client_id)
        {
            return Err(refused(
                "active token does not match the pinned issuer, audience, account and client",
            ));
        }
        let expected: BTreeSet<_> = pins.scopes.iter().map(String::as_str).collect();
        let scope: BTreeSet<_> = self.scope.as_deref().unwrap_or("").split(' ').collect();
        if scope != expected
            || self
                .token_type
                .as_ref()
                .is_none_or(|v| !v.eq_ignore_ascii_case("bearer"))
            || self.exp.is_none_or(|exp| exp <= now)
            || self.nbf.is_some_and(|nbf| nbf > now)
        {
            return Err(refused(
                "active token does not match the pinned scopes, type or validity window",
            ));
        }
        Ok(())
    }
}

pub(super) async fn check(
    client: &Client,
    endpoint: Url,
    pins: &Pins,
    binding: &IntrospectionPins,
    token_paths: (&Path, &Path),
    cancel: &CancellationToken,
) -> io::Result<()> {
    let op = async {
        let token = read_secret(token_paths.0)?;
        let credential = read_secret(token_paths.1)?;
        check_token(client, endpoint, pins, binding, token, credential).await
    };
    tokio::select! { biased; _ = cancel.cancelled() => Err(refused("qualification cancelled")), result = op => result }
}

pub(super) async fn check_token(
    client: &Client,
    endpoint: Url,
    pins: &Pins,
    binding: &IntrospectionPins,
    token: String,
    credential: String,
) -> io::Result<()> {
    if token == credential {
        return Err(refused("use a separate issuer introspection credential"));
    }
    let mut auth = HeaderValue::from_str(&format!("Bearer {credential}"))
        .map_err(|_| refused("invalid introspection credential"))?;
    auth.set_sensitive(true);
    let request_body = body(&token);
    drop(token);
    drop(credential);
    let mut response = client
        .post(endpoint)
        .header(header::AUTHORIZATION, auth)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(request_body)
        .send()
        .await
        .map_err(|_| refused("issuer introspection HTTPS request failed"))?;
    if response.status().is_redirection() {
        return Err(refused("issuer introspection redirects are refused"));
    }
    if response.status() != reqwest::StatusCode::OK {
        return Err(refused("issuer introspection did not return HTTP 200"));
    }
    let mut result = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| refused("issuer introspection response could not be read"))?
    {
        if chunk.len() > MAX_METADATA - result.len() {
            return Err(refused("issuer introspection response exceeds 64 KiB"));
        }
        result.extend_from_slice(&chunk);
    }
    let claims: Claims = serde_json::from_slice(&result)
        .map_err(|_| refused("invalid issuer introspection response"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| refused("system clock is invalid"))?
        .as_secs();
    claims.check(pins, binding, now)
}
