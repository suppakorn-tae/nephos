//! The process-level rustls `CryptoProvider`.
//!
//! The dependency graph carries both `aws-lc-rs` and `ring`, so rustls cannot
//! pick a provider on its own and panics the first time a task builds a
//! default TLS config (the release check, for one). `nephos` installs
//! `aws-lc-rs`, the provider `pve-client` already pins, once at start-up.

use tracing::debug;

/// Installs the `aws-lc-rs` provider as the process default.
///
/// Calling it again, or after another provider was installed, is harmless:
/// the first install wins and the rest only log at debug level.
pub fn install_crypto_provider() {
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        debug!("a rustls CryptoProvider is already installed; keeping it");
    }
}

#[cfg(test)]
mod tests {
    use super::install_crypto_provider;

    #[test]
    fn installing_twice_does_not_panic() {
        install_crypto_provider();
        install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn workspace_reqwest_client_builds_after_install() {
        install_crypto_provider();
        // Building the client resolves the process-level provider.
        let client = reqwest::Client::builder().build();
        assert!(client.is_ok(), "{client:?}");
    }
}
