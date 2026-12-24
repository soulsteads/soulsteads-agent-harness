//! TLS crypto provider selection.
//!
//! Harness HTTP clients explicitly select `rustls/ring` before construction.
//! Reqwest honors the process default before falling back to its own provider.
//! An embedding application can install a different process default first.

use std::sync::Once;

pub fn ensure_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Err means another provider was already installed process-wide (an
        // embedding application's choice): keep theirs.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
