//! HTTP policy for release checks and update downloads.

use std::time::Duration;

/// Longest wait to open a connection to the release server.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Which URL schemes the release client may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseTransport {
    /// Refuse plain HTTP, including a redirect to it: a release build fetches itself
    /// only over TLS.
    HttpsOnly,
    /// Also accept plain HTTP, for a controlled release server in development.
    AllowPlainHttp,
}

/// Client for [`GitHubUpdateSource`](crate::GitHubUpdateSource) and its downloads.
///
/// It sets no read or overall timeout: the release check has its own overall limit, and
/// [`UpdateDownloader`](crate::UpdateDownloader) fails a download that stops receiving
/// data, without limiting how long a download that progresses may take.
pub fn release_client(transport: ReleaseTransport) -> reqwest::Result<reqwest::Client> {
    release_client_builder(transport).build()
}

/// The policy of [`release_client`], for a caller that must add to it, such as a test
/// that keeps the environment's proxy away from a local server.
pub fn release_client_builder(transport: ReleaseTransport) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .tls_certs_only(bundled_root_certificates())
        .https_only(transport == ReleaseTransport::HttpsOnly)
        .connect_timeout(CONNECT_TIMEOUT)
}

/// The Mozilla root certificates built into EmuSync, the only roots its clients trust:
/// no system store read from disk and no online revocation check, as before reqwest 0.13.
/// `Certificate::from_der` fails only with the native-tls backend, which EmuSync does not
/// build; a root dropped anyway would make TLS fail closed, never trust more.
fn bundled_root_certificates() -> impl Iterator<Item = reqwest::Certificate> {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .filter(|root| is_trusted_for_every_name(root))
        .filter_map(|der| reqwest::Certificate::from_der(der).ok())
}

/// Whether `root` may vouch for any server name: `webpki-roots` holds the same root with
/// no name limit. Mozilla limits a few roots to some names (one only to `.tr`); the
/// certificate does not carry that limit, `webpki-roots` records it beside the root, and a
/// whole certificate would be trusted for every name. A limited root is left out, and so is
/// one that does not parse or that `webpki-roots` lacks (the two crates out of step), so
/// TLS fails closed for its servers instead of trusting more.
fn is_trusted_for_every_name(root: &rustls_pki_types::CertificateDer<'_>) -> bool {
    let Ok(anchor) = webpki::anchor_from_trusted_cert(root) else {
        return false;
    };
    webpki_roots::TLS_SERVER_ROOTS.iter().any(|unlimited| {
        unlimited.name_constraints.is_none()
            && unlimited.subject == anchor.subject
            && unlimited.subject_public_key_info == anchor.subject_public_key_info
    })
}

#[cfg(test)]
mod bundled_roots_tests {
    use super::*;

    /// Mozilla limits one bundled root to `.tr` names (its subject below); the next root
    /// update that changes this must be checked by hand.
    const TURKISH_ONLY_ROOT: &[u8] = b"TUBITAK Kamu SM SSL Kok Sertifikasi - Surum 1";

    #[test]
    fn only_the_root_limited_to_turkish_names_is_left_out() {
        let left_out: Vec<_> = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter(|root| !is_trusted_for_every_name(root))
            .collect();

        assert_eq!(left_out.len(), 1, "roots left out: {}", left_out.len());
        let subject = webpki::anchor_from_trusted_cert(left_out[0])
            .unwrap()
            .subject;
        assert!(
            subject
                .as_ref()
                .windows(TURKISH_ONLY_ROOT.len())
                .any(|window| window == TURKISH_ONLY_ROOT)
        );
        assert_eq!(
            bundled_root_certificates().count(),
            webpki_root_certs::TLS_SERVER_ROOT_CERTS.len() - 1
        );
    }
}
