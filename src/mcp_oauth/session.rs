//! Explicit OAuth option for the existing MCP host. The model never sees the
//! vault, credentials, issuer receipts or remote server descriptions.
use super::{
    bounded_file, introspection, pinned, refused,
    vault::{Credentials, Vault},
    Pins, MAX_METADATA,
};
use crate::config::McpOAuthSlotConfig;
use reqwest::Client;
use std::{io, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

pub(crate) struct SessionSlot {
    config: McpOAuthSlotConfig,
    raw_pins: Vec<u8>,
    raw_ca: Vec<u8>,
    ca_file: std::path::PathBuf,
    pins: Pins,
    client: Client,
    access_hash: [u8; 32],
    pub(crate) gate: super::transport::Gate,
}

pub(crate) struct Lease {
    _vault: Vault,
    credentials: Credentials,
    verifier: String,
}

impl Lease {
    pub(crate) fn access(&self) -> &str {
        &self.credentials.access_token
    }
    pub(crate) fn reflects_secret(&self, value: &serde_json::Value) -> bool {
        let json = value.to_string();
        [&self.credentials.access_token, &self.verifier]
            .into_iter()
            .chain(self.credentials.refresh_token.iter())
            .any(|secret| json.contains(secret))
    }
}

fn hash(value: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(value.as_bytes()).into()
}

impl SessionSlot {
    pub(crate) async fn connect(
        cfg: &McpOAuthSlotConfig,
        ca: &Path,
        resource: &str,
    ) -> io::Result<(Self, Lease)> {
        let raw_pins = bounded_file(&cfg.pins, MAX_METADATA)?;
        let pins: Pins = toml::from_str(
            std::str::from_utf8(&raw_pins).map_err(|_| refused("invalid OAuth session pins"))?,
        )
        .map_err(|_| refused("invalid OAuth session pins"))?;
        if pins.resource != resource || pins.probe_tool.as_deref() != Some(cfg.tool.as_str()) {
            return Err(refused(
                "OAuth resource and separately granted tool must match the encrypted pins",
            ));
        }
        let issuer = pinned(&pins.issuer)?;
        let binding = pins
            .introspection
            .as_ref()
            .ok_or_else(|| refused("OAuth slot lacks introspection binding"))?;
        if !binding.valid() || pinned(&binding.endpoint)?.origin() != issuer.origin() {
            return Err(refused("invalid OAuth session introspection origin"));
        }
        let _ = pinned(resource)?;
        let raw_ca = bounded_file(ca, 1024 * 1024)?;
        let certificates = reqwest::Certificate::from_pem_bundle(&raw_ca)
            .ok()
            .filter(|certs| !certs.is_empty())
            .ok_or_else(|| refused("invalid OAuth session CA"))?;
        crate::tls::ensure_provider();
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(0)
            .tls_certs_only(certificates)
            .build()
            .map_err(|_| refused("could not configure the OAuth TLS transport"))?;
        let mut slot = Self {
            config: cfg.clone(),
            raw_pins,
            raw_ca,
            ca_file: ca.to_path_buf(),
            pins,
            client,
            access_hash: [0; 32],
            gate: super::transport::Gate::default(),
        };
        let lease = slot.acquire(false)?;
        slot.attest(&lease, &CancellationToken::new()).await?;
        slot.access_hash = hash(lease.access());
        Ok((slot, lease))
    }

    pub(crate) fn authority(&self) -> String {
        use sha2::{Digest, Sha256};
        let pins = &self.pins;
        let binding = pins.introspection.as_ref().expect("checked on connection");
        let scopes: std::collections::BTreeSet<_> = pins.scopes.iter().collect();
        let trust = format!("{:x}", Sha256::digest(&self.raw_ca));
        let authority = serde_json::json!({
            "version": 1, "issuer": pins.issuer, "resource": pins.resource,
            "client": binding.client_id, "subject": binding.subject, "scopes": scopes,
            "trust": trust, "introspection": binding.endpoint, "tool": self.config.tool,
            "authorization": pins.authorization_endpoint, "token": pins.token_endpoint,
            "revocation": pins.revocation_endpoint,
        });
        format!("{:x}", Sha256::digest(authority.to_string().as_bytes()))
    }

    pub(crate) fn transport_client(&self) -> Client {
        self.client.clone()
    }
    pub(crate) fn acquire(&self, must_match_connection: bool) -> io::Result<Lease> {
        if must_match_connection
            && (bounded_file(&self.config.pins, MAX_METADATA)? != self.raw_pins
                || bounded_file(&self.ca_file, 1024 * 1024)? != self.raw_ca)
        {
            return Err(refused(
                "OAuth pins or TLS CA changed; reconnect before dispatch",
            ));
        }
        let vault = Vault::open(
            &self.config.home,
            &self.config.slot,
            &self.config.key_file,
            &self.raw_pins,
            &self.raw_ca,
        )?;
        let credentials = vault.read()?;
        if must_match_connection && hash(&credentials.access_token) != self.access_hash {
            return Err(refused("OAuth slot changed; reconnect before dispatch"));
        }
        let verifier = introspection::read_secret(&self.config.issuer_credential)?;
        Ok(Lease {
            _vault: vault,
            credentials,
            verifier,
        })
    }

    pub(crate) async fn attest(&self, lease: &Lease, cancel: &CancellationToken) -> io::Result<()> {
        let binding = self
            .pins
            .introspection
            .as_ref()
            .ok_or_else(|| refused("OAuth slot lacks introspection binding"))?;
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(refused("OAuth session attestation cancelled")),
            r = introspection::check_token(&self.client, pinned(&binding.endpoint)?, &self.pins,
                binding, lease.credentials.access_token.clone(), lease.verifier.clone()) => r,
        }
    }
}
