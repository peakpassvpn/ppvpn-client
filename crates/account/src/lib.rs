//! PPVPN account client: the backend HTTP API a signed-in app uses and the
//! browser device login that issues its credentials.
//!
//! The crate's only platform code reads the OS proxy for its API calls
//! ([`sysproxy`]). A host provides:
//! - an [`api::ApiConfig`] (backend base URL, product audiences, language,
//!   local-backend test relaxations);
//! - an [`auth::AuthConfig`] (where the browser authorization page lives);
//! - a [`auth::CredentialStore`] over its secret store (Keychain, Credential
//!   Manager, Secret Service).
//!
//! [`profile`] is the UI view of a proxy profile, [`device`] registers an
//! install for push, and [`session`] holds the rules a signed-in host
//! follows between calls. [`reachability`] checks what the resolvers
//! answer for the API and node hosts and whether each address completes TLS.
//!
//! Errors stay structured ([`api::ApiError`], [`auth::AuthError`]); hosts map
//! them to their own user-facing codes.

pub mod api;
pub mod auth;
pub mod bootstrap_code;
pub mod device;
mod doh_https;
mod hpke_ring;
pub mod physical_net;
pub mod profile;
pub mod reachability;
pub mod recovery;
mod recovery_http;
pub mod relay;
pub mod route_dispatch;
mod service_dns;
pub mod session;
pub mod sse;
mod sysproxy;

/// Unstable helpers for workspace integration tests.
#[doc(hidden)]
pub mod internal {
    pub fn build_ech_client_config(
        ech_config_list: &[u8],
        roots: rustls::RootCertStore,
    ) -> Result<rustls::ClientConfig, rustls::Error> {
        let mode = crate::hpke_ring::ech_mode_from_config_list(ech_config_list)?;
        crate::hpke_ring::tls_config_with_ech(mode, roots)
    }

    pub fn build_grease_ech_client_config(
        roots: rustls::RootCertStore,
    ) -> Result<rustls::ClientConfig, rustls::Error> {
        let mode = crate::hpke_ring::grease_ech_mode()?;
        crate::hpke_ring::tls_config_with_ech(mode, roots)
    }

    pub fn extract_ech_retry_configs(err: &std::io::Error) -> Option<Vec<u8>> {
        crate::hpke_ring::extract_ech_retry_configs(err)
    }

    pub fn configure_test_tls_and_dns(
        api: &crate::api::Api,
        root_certs_der: Vec<Vec<u8>>,
        host_addrs: Vec<(String, std::net::SocketAddr)>,
        disable_doh: bool,
    ) {
        api.set_test_tls_and_dns(crate::api::TestTlsDnsOverride {
            root_certs_der,
            host_addrs,
            disable_doh,
            sysproxy_url: None,
        });
    }
}
