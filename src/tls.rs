//! TLS crypto provider selection.
//!
//! `reqwest` is built with `rustls-no-provider` and `rmcp` with
//! `reqwest-tls-no-provider`, so NO provider is compiled in implicitly. This
//! crate enables exactly one (`rustls/ring`, pure Rust + assembly, no cmake or
//! C++ toolchain at build time) and installs it as the process default here
//! before the first HTTP client is built. Idempotent and cheap.

use std::sync::Once;

pub fn ensure_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Err means another provider was already installed process-wide (an
        // embedding application's choice): keep theirs.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
