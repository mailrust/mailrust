// SPDX-License-Identifier: AGPL-3.0-only
//! TLS for IMAP and SMTP with support for self-signed certificates.
//!
//! Why this is needed at all: almost any self-hosted mail server presents a
//! self-signed certificate. A typical dovecot, for example, introduces itself
//! by the machine's host name, which matches no domain. The usual check
//! rejects such a connection, and rightly so.
//!
//! The trap is that most clients solve this with a "do not check the
//! certificate" switch. That kills the protection entirely: having agreed once, you
//! will never notice a real substitution.
//!
//! We do as SSH does: on the first connection we show the fingerprint and ask.
//! If the person agrees, the fingerprint is remembered, and from then on exactly it is checked. If
//! the certificate suddenly changes, the connection breaks with a clear error.
//!
//! Three modes, and the fourth ("do not check") is deliberately absent here:
//!
//! * `Strict`: the usual check against root authorities. That is how mail works at
//!   all big services and on any server with a proper certificate.
//! * `Pinned`: the person accepted a specific certificate; it and only it
//!   is accepted (or any that passes the usual check).
//! * `Observe`: getting acquainted: the handshake is completed to learn
//!   what the server presents. The password is not sent over such a connection:
//!   the calling code makes sure of that (`trust::observe` closes the connection
//!   right after the handshake).

use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio_rustls::TlsConnector;

/// How to treat the server's certificate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TrustPolicy {
    /// The usual check against the system root authorities. That is how mail works on
    /// normal domains with Let's Encrypt.
    #[default]
    Strict,
    /// Trust a specific certificate by its SHA-256 fingerprint.
    /// The user confirmed the fingerprint once by eye.
    ///
    /// Another certificate passes only if it passes the usual check:
    /// a server that finally got a real certificate must not
    /// fall off because it was once self-signed.
    Pinned(String),
    /// Accept anything and remember what was seen: the fingerprint and whether the usual
    /// check passed. Only for getting acquainted with a server; see the module
    /// description.
    Observe,
}

/// What was learned about the certificate during the handshake.
#[derive(Debug, Clone, Default)]
pub struct ObservedCert {
    pub fingerprint: Option<String>,
    /// The certificate passes the usual check: issued by a known authority for
    /// this name and not expired. Filled in only in `Observe` mode.
    pub chain_ok: bool,
}

/// A verifier that looks at the fingerprint first, and only then at the chain.
#[derive(Debug)]
struct PinAwareVerifier {
    /// The standard verifier: we use it in `Strict` mode and as
    /// a fallback if the fingerprint did not match.
    webpki: Arc<WebPkiServerVerifier>,
    policy: TrustPolicy,
    /// We put the seen fingerprint here, so that the calling code can show it
    /// to the user or save it to the database.
    observed: Arc<std::sync::Mutex<ObservedCert>>,
}

/// A certificate fingerprint: SHA-256 of the whole certificate, as a hex string.
pub fn fingerprint(cert: &CertificateDer<'_>) -> String {
    hex::encode(Sha256::digest(cert.as_ref()))
}

impl ServerCertVerifier for PinAwareVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let seen = fingerprint(end_entity);
        let usual = || {
            self.webpki
                .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        };

        let verdict = match &self.policy {
            TrustPolicy::Strict => usual(),

            // A case-insensitive comparison: the fingerprint may have come from
            // settings typed by hand.
            TrustPolicy::Pinned(expected) if expected.eq_ignore_ascii_case(&seen) => {
                Ok(ServerCertVerified::assertion())
            }

            // The fingerprint is wrong. Either the certificate was replaced with a real one
            // (then it passes the usual check), or this is not the right
            // server. The usual check is exactly what tells the second from the first.
            TrustPolicy::Pinned(_) => usual().map_err(|_| {
                rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
            }),

            TrustPolicy::Observe => {
                let chain_ok = usual().is_ok();
                if let Ok(mut observed) = self.observed.lock() {
                    observed.chain_ok = chain_ok;
                }
                Ok(ServerCertVerified::assertion())
            }
        };

        if let Ok(mut observed) = self.observed.lock() {
            observed.fingerprint = Some(seen);
        }

        verdict
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        // The handshake signature is always checked for real, regardless of
        // the trust policy: it confirms that the other side has the private
        // key of the presented certificate. Without this a pinned
        // fingerprint would be worth nothing: a certificate is not a secret, anyone
        // can present it.
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

/// Builds the verifier for a policy. Separate from the connector, so that it
/// can be tested without a network.
// rustls marks the ring provider deprecated (no post-quantum key exchange); it still
// works, and moving to another provider is a separate change.
#[allow(deprecated)]
fn verifier(
    policy: TrustPolicy,
) -> Result<(Arc<PinAwareVerifier>, Arc<std::sync::Mutex<ObservedCert>>)> {
    // rustls 0.23 requires choosing a crypto provider explicitly. We install it once per
    // process; a repeated call returns an error that can be ignored here.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let webpki = WebPkiServerVerifier::builder(Arc::new(roots))
        .build()
        .context("cannot build the standard certificate verifier")?;

    let observed = Arc::new(std::sync::Mutex::new(ObservedCert::default()));

    let verifier = Arc::new(PinAwareVerifier {
        webpki,
        policy,
        observed: Arc::clone(&observed),
    });

    Ok((verifier, observed))
}

/// Prepares a TLS connector for the chosen trust policy.
///
/// It also returns a handle to "what was seen": after the handshake the fingerprint can be
/// taken from it; it is needed both for showing to the user and for saving.
#[allow(deprecated)]
pub fn connector(
    policy: TrustPolicy,
) -> Result<(TlsConnector, Arc<std::sync::Mutex<ObservedCert>>)> {
    let (verifier, observed) = verifier(policy)?;

    let config = ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok((TlsConnector::from(Arc::new(config)), observed))
}

/// A refusal because of the certificate, not because of the network, the password or anything else.
///
/// Needed to show the person the right next step: not "check
/// the password" but "look at what the server presents".
pub fn is_cert_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        // rustls returns its error wrapped in an I/O error.
        let inner = cause
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
            .and_then(|inner| inner.downcast_ref::<rustls::Error>());

        matches!(
            inner.or_else(|| cause.downcast_ref::<rustls::Error>()),
            Some(rustls::Error::InvalidCertificate(_))
        )
    })
}

/// The fingerprint in human-readable form: pairs separated by colons, as browsers
/// show it. That is exactly what the user sees when we ask "trust it?".
pub fn format_fingerprint(hex_digest: &str) -> String {
    hex_digest
        .as_bytes()
        .chunks(2)
        .map(|pair| String::from_utf8_lossy(pair).to_uppercase())
        .collect::<Vec<_>>()
        .join(":")
}

/// The fingerprint for the screen: four groups of eight pairs.
///
/// It does not fit in one line, and wrapping "wherever" breaks pairs, and then
/// there is nothing to compare. The groups stand two per line, one per line on a phone;
/// the eye can still hold eight pairs, thirty-two in a row it cannot.
pub fn fingerprint_rows(hex_digest: &str) -> Vec<String> {
    hex_digest
        .as_bytes()
        .chunks(16)
        .map(|group| format_fingerprint(&String::from_utf8_lossy(group)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    /// A self-signed certificate for the name `mail.stand.test`, the same kind
    /// any mail server presents out of the box. Valid until 2126.
    const SELF_SIGNED: &str = include_str!("testdata/self-signed.b64");

    fn cert() -> CertificateDer<'static> {
        let der = base64::engine::general_purpose::STANDARD
            .decode(SELF_SIGNED.split_whitespace().collect::<String>())
            .unwrap();
        CertificateDer::from(der)
    }

    fn check(policy: TrustPolicy) -> (Result<ServerCertVerified, rustls::Error>, ObservedCert) {
        let (verifier, observed) = verifier(policy).unwrap();
        let name = ServerName::try_from("mail.stand.test").unwrap();
        let result = verifier.verify_server_cert(&cert(), &[], &name, &[], UnixTime::now());
        let seen = observed.lock().unwrap().clone();
        (result, seen)
    }

    #[test]
    fn a_self_signed_one_does_not_pass_the_strict_check() {
        let (result, seen) = check(TrustPolicy::Strict);
        assert!(matches!(result, Err(rustls::Error::InvalidCertificate(_))));
        assert_eq!(seen.fingerprint.as_deref(), Some(fingerprint(&cert()).as_str()));
    }

    #[test]
    fn a_pinned_fingerprint_lets_in_exactly_this_certificate() {
        let print = fingerprint(&cert());
        assert!(check(TrustPolicy::Pinned(print.clone())).0.is_ok());
        assert!(check(TrustPolicy::Pinned(print.to_uppercase())).0.is_ok(), "case does not matter");
    }

    #[test]
    fn a_foreign_certificate_is_rejected_with_a_pinned_fingerprint() {
        let (result, _) = check(TrustPolicy::Pinned("00".repeat(32)));
        assert!(matches!(
            result,
            Err(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
        ));
    }

    #[test]
    fn acquaintance_accepts_and_honestly_says_the_chain_did_not_pass() {
        let (result, seen) = check(TrustPolicy::Observe);
        assert!(result.is_ok());
        assert!(!seen.chain_ok);
        assert_eq!(seen.fingerprint.map(|f| f.len()), Some(64));
    }

    #[test]
    fn a_certificate_refusal_differs_from_others() {
        let refused = rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer);
        let wrapped = std::io::Error::new(std::io::ErrorKind::InvalidData, refused);
        assert!(is_cert_refusal(&anyhow::Error::new(wrapped).context("cannot connect")));

        let network = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        assert!(!is_cert_refusal(&anyhow::Error::new(network)));
    }

    #[test]
    fn the_fingerprint_is_shown_in_pairs() {
        assert_eq!(format_fingerprint("ab01ff"), "AB:01:FF");
    }

    #[test]
    fn on_screen_the_fingerprint_stands_in_even_groups() {
        let rows = fingerprint_rows(&"ab".repeat(32));
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|row| *row == ["AB"; 8].join(":")));
    }
}
