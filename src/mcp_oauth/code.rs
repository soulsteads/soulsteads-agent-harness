//! Restricted public-client authorization code + S256 over a loopback callback.
//! No browser launch, automatic reauthorization, persistence, refresh or tool dispatch.
use super::{introspection, pinned, refused, vault::Credentials, Pins, MAX_METADATA};
use reqwest::{header, Client, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CALLBACK: &str = "/oauth/callback";
const MAX_CALLBACK: usize = 8192;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Deserialize)]
struct CodeResponse {
    access_token: String,
    refresh_token: Option<String>,
    token_type: String,
}

fn challenge(verifier: &str) -> String {
    crate::image::base64_encode(&Sha256::digest(verifier.as_bytes()))
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn same_state(got: &str, expected: &str) -> bool {
    got.len() == expected.len()
        && got
            .bytes()
            .zip(expected.bytes())
            .fold(0, |different, (a, b)| different | (a ^ b))
            == 0
}

fn parse_callback(
    request: &str,
    local: &str,
    expected_state: &str,
    issuer: &str,
) -> io::Result<String> {
    let failure = || refused("invalid OAuth loopback callback");
    let headers = request.strip_suffix("\r\n\r\n").ok_or_else(failure)?;
    let mut lines = headers.split("\r\n");
    let mut request_line = lines.next().ok_or_else(failure)?.split(' ');
    if request_line.next() != Some("GET") {
        return Err(failure());
    }
    let target = request_line.next().ok_or_else(failure)?;
    if request_line.next() != Some("HTTP/1.1") || request_line.next().is_some() {
        return Err(failure());
    }
    if target.split_once('?').map(|(path, _)| path) != Some(CALLBACK) {
        return Err(failure());
    }
    let mut hosts = 0;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(failure)?;
        if line.starts_with([' ', '\t'])
            || name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(failure());
        }
        if name.eq_ignore_ascii_case("host") {
            hosts += 1;
            if value.trim() != local {
                return Err(failure());
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length") && value.trim() != "0")
        {
            return Err(failure());
        }
    }
    if hosts != 1 {
        return Err(failure());
    }
    let url = Url::parse(&format!("http://{local}{target}")).map_err(|_| failure())?;
    if url.fragment().is_some() {
        return Err(failure());
    }
    let mut query = BTreeMap::new();
    for (key, value) in url.query_pairs() {
        if query.insert(key.into_owned(), value.into_owned()).is_some() {
            return Err(failure());
        }
    }
    if query
        .get("state")
        .is_none_or(|state| !same_state(state, expected_state))
        || query.get("iss").map(String::as_str) != Some(issuer)
    {
        return Err(refused(
            "OAuth callback did not match this transaction or issuer",
        ));
    }
    if query.contains_key("error") {
        return Err(refused("OAuth authorization was denied or not completed"));
    }
    query
        .remove("code")
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 4096
                && code.bytes().all(|b| (0x21..=0x7e).contains(&b))
        })
        .ok_or_else(failure)
}

async fn read_callback(stream: &mut TcpStream) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut block = [0; 1024];
    loop {
        let n = stream.read(&mut block).await?;
        if n == 0 || buf.len() + n > MAX_CALLBACK {
            return Err(refused("invalid or oversized OAuth loopback request"));
        }
        buf.extend_from_slice(&block[..n]);
        if let Some(end) = buf.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            if end + 4 != buf.len() {
                return Err(refused("OAuth callback request body is not allowed"));
            }
            return String::from_utf8(buf).map_err(|_| refused("invalid OAuth loopback request"));
        }
    }
}

pub(super) fn form(push: &[(&str, &str)]) -> String {
    use std::fmt::Write;
    let mut body = String::new();
    for (name, value) in push {
        if !body.is_empty() {
            body.push('&');
        }
        body.push_str(name);
        body.push('=');
        for b in value.bytes() {
            write!(body, "%{b:02X}").expect("writing to String cannot fail");
        }
    }
    body
}

async fn exchange(
    client: &Client,
    endpoint: Url,
    pins: &Pins,
    binding: &introspection::IntrospectionPins,
    code: String,
    redirect: &str,
    verifier: &str,
) -> io::Result<Credentials> {
    let payload = form(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("client_id", &binding.client_id),
        ("redirect_uri", redirect),
        ("code_verifier", verifier),
        ("resource", &pins.resource),
    ]);
    token_request(client, endpoint, payload).await
}

pub(super) async fn token_request(
    client: &Client,
    endpoint: Url,
    payload: String,
) -> io::Result<Credentials> {
    let mut response = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(payload)
        .send()
        .await
        .map_err(|_| refused("OAuth token endpoint HTTPS request failed"))?;
    if response.status().is_redirection() {
        return Err(refused("OAuth token endpoint redirects are refused"));
    }
    if response.status() != reqwest::StatusCode::OK {
        return Err(refused("OAuth token endpoint did not return HTTP 200"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| refused("OAuth token response could not be read"))?
    {
        if chunk.len() > MAX_METADATA - body.len() {
            return Err(refused("OAuth token response exceeds 64 KiB"));
        }
        body.extend_from_slice(&chunk);
    }
    let result: CodeResponse =
        serde_json::from_slice(&body).map_err(|_| refused("invalid OAuth token response"))?;
    if !result.token_type.eq_ignore_ascii_case("Bearer")
        || !introspection::valid_token(&result.access_token)
    {
        return Err(refused(
            "issuer did not return a usable Bearer access token",
        ));
    }
    let credentials = Credentials {
        access_token: result.access_token,
        refresh_token: result.refresh_token,
    };
    if !credentials.valid() {
        return Err(refused("issuer returned invalid OAuth credentials"));
    }
    Ok(credentials)
}

pub(super) async fn check(
    client: &Client,
    pins: &Pins,
    binding: &introspection::IntrospectionPins,
    endpoint: Url,
    issuer_credential: &Path,
    cancel: &CancellationToken,
    publish_link: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<Credentials> {
    let op = async {
        // Reject missing/insecure credentials before producing an authorization URL.
        let credential = introspection::read_secret(issuer_credential)?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| refused("cannot reserve the OAuth loopback callback port"))?;
        let addr = listener.local_addr()?.to_string();
        let redirect = format!("http://{addr}{CALLBACK}");
        let verifier = format!(
            "{}{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let state = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut authorize = pinned(&pins.authorization_endpoint)?;
        authorize
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &binding.client_id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("scope", &pins.scopes.join(" "))
            .append_pair("resource", &pins.resource)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge(&verifier))
            .append_pair("code_challenge_method", "S256");
        publish_link(authorize.as_str())?;
        let (mut stream, peer) = listener.accept().await?;
        if !peer.ip().is_loopback() {
            return Err(refused("OAuth callback was not local"));
        }
        let result =
            match tokio::time::timeout(Duration::from_secs(3), read_callback(&mut stream)).await {
                Ok(Ok(request)) => parse_callback(&request, &addr, &state, &pins.issuer),
                _ => Err(refused("invalid or slow OAuth loopback request")),
            };
        let body = if result.is_ok() {
            "Callback received. Return to Harness for the result."
        } else {
            "Callback refused. Return to Harness for the result."
        };
        let status = if result.is_ok() {
            "200 OK"
        } else {
            "400 Bad Request"
        };
        let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            stream.write_all(response.as_bytes()),
        )
        .await;
        drop(stream);
        drop(listener);
        let token = exchange(
            client,
            pinned(&pins.token_endpoint)?,
            pins,
            binding,
            result?,
            &redirect,
            &verifier,
        )
        .await?;
        introspection::check_token(
            client,
            endpoint,
            pins,
            binding,
            token.access_token.clone(),
            credential,
        )
        .await?;
        Ok(token)
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(refused("qualification cancelled")),
        result = tokio::time::timeout(CALLBACK_TIMEOUT, op) => result.map_err(|_| refused("OAuth authorization timed out"))?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_rfc_pkce_example_and_rejects_wrong_callback_identity() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let req = "GET /oauth/callback?code=fixture&state=expected&iss=https%3A%2F%2Fissuer.example HTTP/1.1\r\nHost: 127.0.0.1:4321\r\n\r\n";
        let run =
            |raw: &str| parse_callback(raw, "127.0.0.1:4321", "expected", "https://issuer.example");
        assert_eq!(run(req).unwrap(), "fixture");
        for (old, new) in [
            ("4321", "4322"),
            ("/oauth/callback", "/foreign"),
            ("state=expected", "state=bad"),
            ("issuer.example", "other.example"),
            ("code=fixture", "code=fixture&code=duplicate"),
            ("code=fixture", "error=access_denied"),
            ("Host:", "Transfer-Encoding:"),
        ] {
            assert!(run(&req.replace(old, new)).is_err());
        }
    }
}
