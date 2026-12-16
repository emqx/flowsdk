// SPDX-License-Identifier: Apache-2.0

pub fn client_config() -> Result<rustls::ClientConfig, Box<dyn std::error::Error>> {
    #[cfg(feature = "quic-proto-openssl")]
    let provider = rustls_openssl::default_provider();
    #[cfg(not(feature = "quic-proto-openssl"))]
    #[allow(deprecated, reason = "ring is an explicitly supported provider")]
    let provider = rustls::crypto::ring::default_provider();

    let native_certs = rustls_native_certs::load_native_certs();
    if let Some(error) = native_certs.errors.into_iter().next() {
        return Err(error.into());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(native_certs.certs);
    Ok(rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}
