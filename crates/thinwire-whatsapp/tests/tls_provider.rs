//! The WhatsApp client connects over TLS with rustls. rustls needs a crypto
//! provider, and whatsapp-rust 3f8915e made that provider a feature of its
//! own. With no provider, the helper retries the connection forever and the
//! account row stays at "Connecting…".

/// rustls builds a client config only when the build has one crypto
/// provider: it panics with no provider.
#[cfg(feature = "whatsapp-web")]
#[test]
fn the_client_build_has_a_tls_crypto_provider() {
    let _config = rustls::ClientConfig::builder();
}
