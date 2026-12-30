//! Shared TLS provider and listener credentials.
//!
//! Harness HTTP clients explicitly select `rustls/ring` before construction.
//! Reqwest honors the process default before falling back to its own provider.
//! An embedding application can install a different process default first.

use crate::HarnessError;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Once};
use tokio_rustls::TlsAcceptor;

const MAX_TLS_KEY_BYTES: usize = 64 * 1024;
const MAX_TLS_CHAIN_BYTES: usize = 256 * 1024;

pub fn ensure_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Err means another provider was already installed process-wide (an
        // embedding application's choice): keep theirs.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn config(message: impl Into<String>) -> HarnessError {
    HarnessError::Config(message.into())
}

pub(crate) fn private_bytes(
    path: &Path,
    workspace: Option<&Path>,
    max: usize,
    label: &str,
) -> Result<Vec<u8>, HarnessError> {
    let refuse = || {
        config(format!("Listener {label} requires a bounded, owner-only, single-link regular file outside the workspace"))
    };
    let canonical = path.canonicalize().map_err(|_| refuse())?;
    if workspace.is_some_and(|root| canonical.starts_with(root)) {
        return Err(refuse());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| refuse())?;
    let meta = file.metadata().map_err(|_| refuse())?;
    let stable = path.canonicalize().map_err(|_| refuse())?;
    let named = stable.metadata().map_err(|_| refuse())?;
    if stable != canonical
        || named.dev() != meta.dev()
        || named.ino() != meta.ino()
        || !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || !matches!(meta.mode() & 0o7777, 0o400 | 0o600)
        || meta.nlink() != 1
        || meta.len() > max as u64
    {
        return Err(refuse());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| refuse())?;
    if bytes.len() > max {
        return Err(refuse());
    }
    Ok(bytes)
}

pub(crate) fn acceptor(
    workspace: Option<&Path>,
    chain: &Path,
    key: &Path,
    http2: bool,
) -> Result<TlsAcceptor, HarnessError> {
    let invalid_chain = || {
        config("Listener TLS certificate chain requires a bounded regular PEM file outside the workspace")
    };
    let canonical = chain.canonicalize().map_err(|_| invalid_chain())?;
    if workspace.is_some_and(|root| canonical.starts_with(root)) {
        return Err(invalid_chain());
    }
    let chain = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(canonical)
        .map_err(|_| invalid_chain())?;
    if !chain.metadata().map_err(|_| invalid_chain())?.is_file() {
        return Err(invalid_chain());
    }
    let mut pem = Vec::new();
    chain
        .take(MAX_TLS_CHAIN_BYTES as u64 + 1)
        .read_to_end(&mut pem)
        .map_err(|_| invalid_chain())?;
    if pem.len() > MAX_TLS_CHAIN_BYTES {
        return Err(invalid_chain());
    }
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| config("Listener TLS certificate chain is invalid"))?;
    let key = private_bytes(key, workspace, MAX_TLS_KEY_BYTES, "TLS key")?;
    let key = PrivateKeyDer::from_pem_slice(&key)
        .map_err(|_| config("Listener TLS private key is invalid"))?;
    let mut settings = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| config("Listener TLS versions are unavailable"))?
    .with_no_client_auth()
    .with_single_cert(certificates, key)
    .map_err(|_| config("Listener TLS certificate and key are incompatible"))?;
    if http2 {
        settings.alpn_protocols.push(b"h2".to_vec());
    }
    settings.alpn_protocols.push(b"http/1.1".to_vec());
    Ok(TlsAcceptor::from(Arc::new(settings)))
}
