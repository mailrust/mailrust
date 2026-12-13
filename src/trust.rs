// SPDX-License-Identifier: AGPL-3.0-only
//! Trust in a mail server: what it presented, what we believe, what to ask about.
//!
//! The certificate is checked on every connection (`imap::tls`), while here it is
//! decided *how* to check it for a particular mailbox. The decision is made
//! once, when the mailbox is connected, and kept in the database:
//!
//! * a genuine certificate (issued by a known authority for this name): from then on
//!   the usual strict check, nothing to ask;
//! * a self-signed certificate, but the person already accepted it on another
//!   of their mailboxes: pinned silently: forty mailboxes on one server must not
//!   turn into forty identical questions;
//! * a self-signed and unknown certificate: show the fingerprint and
//!   ask. Until the answer, the password goes nowhere.
//!
//! Getting acquainted with a server (`observe`) is a handshake without signing in: we learned
//! what is presented and closed the connection.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;

use crate::imap::tls::{ObservedCert, TrustPolicy};
use crate::store::Store;
use crate::store::models::Security;
use crate::store::users::Account;

/// The mark for mailboxes connected before certificates started being checked.
/// Set by migration 29, cleared by the very first acquaintance (`settle`).
pub const LEGACY: &str = "first";

/// How long we wait for a server when getting acquainted. Trying the options in autoconfig
/// hits exactly this number, so it is small.
const ATTEMPT: Duration = Duration::from_secs(8);

/// Whether a value looks like a SHA-256 fingerprint: 64 hex characters.
pub fn is_print(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Turns what is in the database into a connection policy.
pub fn policy(stored: Option<&str>) -> TrustPolicy {
    match stored.map(str::trim) {
        Some(print) if is_print(print) => TrustPolicy::Pinned(print.to_lowercase()),
        // Empty, the "not found out yet" mark or garbage: strict. A mailbox whose
        // trust is not settled stands for a minute with a clear error; the opposite
        // would mean handing the password to who knows whom.
        _ => TrustPolicy::Strict,
    }
}

/// Which service of the server: receiving and sending may have different certificates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Imap,
    Smtp,
}

/// Where we knock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub service: Service,
    pub host: String,
    pub port: u16,
    pub security: Security,
}

impl Endpoint {
    pub fn imap(account: &Account) -> Self {
        Self {
            service: Service::Imap,
            host: account.imap_host.clone(),
            port: account.imap_port,
            security: account.imap_security,
        }
    }

    pub fn smtp(account: &Account) -> Self {
        Self {
            service: Service::Smtp,
            host: account.smtp_host.clone(),
            port: account.smtp_port,
            security: account.smtp_security,
        }
    }

    /// The address for display: `mail.example.com:993`.
    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// What the server presented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub fingerprint: String,
    /// Passes the usual check.
    pub chain_ok: bool,
}

/// Gets acquainted with a server: a handshake without signing in.
///
/// `Ok(None)` means a connection without encryption, no certificate.
pub async fn observe(endpoint: &Endpoint) -> Result<Option<Seen>> {
    let attempt = async {
        match endpoint.service {
            Service::Imap => {
                crate::imap::observe(&endpoint.host, endpoint.port, endpoint.security).await
            }
            Service::Smtp => {
                crate::smtp::observe(&endpoint.host, endpoint.port, endpoint.security).await
            }
        }
    };

    let observed: Option<ObservedCert> = match tokio::time::timeout(ATTEMPT, attempt).await {
        Ok(result) => result?,
        Err(_) => {
            return Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out",
            )));
        }
    };

    Ok(observed.and_then(|cert| {
        cert.fingerprint.map(|fingerprint| Seen {
            fingerprint: fingerprint.to_lowercase(),
            chain_ok: cert.chain_ok,
        })
    }))
}

/// What was decided about the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A genuine certificate: checked the usual way.
    Public,
    /// Self-signed but accepted: pin the fingerprint.
    Pinned(String),
    /// Self-signed and unknown: the person's answer is needed.
    Ask(String),
}

impl Verdict {
    /// What to write to the database. A question without an answer has nothing to write.
    pub fn stored(&self) -> Option<String> {
        match self {
            Verdict::Pinned(print) => Some(print.clone()),
            Verdict::Public | Verdict::Ask(_) => None,
        }
    }

    /// Which policy to connect with. A question without an answer gets strict:
    /// the connection will not happen, and that is exactly what is needed.
    pub fn policy(&self) -> TrustPolicy {
        match self {
            Verdict::Pinned(print) => TrustPolicy::Pinned(print.clone()),
            Verdict::Public | Verdict::Ask(_) => TrustPolicy::Strict,
        }
    }
}

/// Decides how to treat the certificate seen.
///
/// `trusted` holds the fingerprints the person already accepted.
pub fn judge(seen: Option<&Seen>, trusted: &HashSet<String>) -> Verdict {
    match seen {
        // No encryption, nothing to trust.
        None => Verdict::Public,
        Some(seen) if seen.chain_ok => Verdict::Public,
        Some(seen) if trusted.contains(&seen.fingerprint) => Verdict::Pinned(seen.fingerprint.clone()),
        Some(seen) => Verdict::Ask(seen.fingerprint.clone()),
    }
}

/// Whether a mailbox is waiting for its trust to be settled.
pub fn awaits(account: &Account) -> bool {
    account.imap_trust.as_deref() == Some(LEGACY) || account.smtp_trust.as_deref() == Some(LEGACY)
}

/// Settles trust for a mailbox connected before certificates were checked.
///
/// Such a mailbox worked for months accepting any certificate. Here it gets
/// a final acquaintance: whatever the server presents now is pinned
/// (and a genuine certificate moves the mailbox to the usual check). If the server did not
/// answer, the mark stays, and we will try next time.
///
/// Returns the mailbox with its trust settled.
pub async fn settle(store: &Store, account: &Account) -> Account {
    let mut account = account.clone();

    if account.imap_trust.as_deref() == Some(LEGACY) {
        if let Some(stored) = first_look(&Endpoint::imap(&account), &account.email).await {
            if store.set_imap_trust(account.id, stored.as_deref()).is_ok() {
                account.imap_trust = stored;
            }
        }
    }

    if account.smtp_trust.as_deref() == Some(LEGACY) {
        if let Some(stored) = first_look(&Endpoint::smtp(&account), &account.email).await {
            if store.set_smtp_trust(account.id, stored.as_deref()).is_ok() {
                account.smtp_trust = stored;
            }
        }
    }

    account
}

/// One acquaintance for `settle`. The outer `None` means the server did not answer.
async fn first_look(endpoint: &Endpoint, email: &str) -> Option<Option<String>> {
    match observe(endpoint).await {
        Ok(Some(seen)) if !seen.chain_ok => {
            tracing::info!(
                "{email}: certificate {} is self-signed, pinned fingerprint {}",
                endpoint.address(),
                crate::imap::tls::format_fingerprint(&seen.fingerprint)
            );
            Some(Some(seen.fingerprint))
        }
        Ok(_) => {
            tracing::info!("{email}: certificate {} is verified the usual way", endpoint.address());
            Some(None)
        }
        Err(e) => {
            tracing::warn!("{email}: could not probe {}: {e:#}", endpoint.address());
            None
        }
    }
}

/// Settles trust for every mailbox whose trust is not settled yet.
pub async fn settle_all(store: &Store) {
    let waiting = match store.accounts_awaiting_trust() {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("could not read mailboxes to check certificates: {e:#}");
            return;
        }
    };

    for account in waiting {
        settle(store, &account).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(byte: &str) -> String {
        byte.repeat(32)
    }

    fn seen(fingerprint: &str, chain_ok: bool) -> Seen {
        Seen { fingerprint: fingerprint.to_string(), chain_ok }
    }

    #[test]
    fn a_genuine_certificate_raises_no_questions() {
        let verdict = judge(Some(&seen(&print("ab"), true)), &HashSet::new());
        assert_eq!(verdict, Verdict::Public);
        assert_eq!(verdict.stored(), None);
        assert_eq!(verdict.policy(), TrustPolicy::Strict);
    }

    #[test]
    fn an_unknown_self_signed_one_needs_an_answer_and_lets_nobody_in_before_it() {
        let verdict = judge(Some(&seen(&print("ab"), false)), &HashSet::new());
        assert_eq!(verdict, Verdict::Ask(print("ab")));
        assert_eq!(verdict.stored(), None);
        assert_eq!(verdict.policy(), TrustPolicy::Strict, "without an answer there is no connection");
    }

    #[test]
    fn an_already_accepted_self_signed_one_is_pinned_silently() {
        let trusted: HashSet<String> = [print("ab")].into();
        let verdict = judge(Some(&seen(&print("ab"), false)), &trusted);
        assert_eq!(verdict, Verdict::Pinned(print("ab")));
        assert_eq!(verdict.stored(), Some(print("ab")));

        // Another certificate of the same person: a question again.
        assert_eq!(judge(Some(&seen(&print("cd"), false)), &trusted), Verdict::Ask(print("cd")));
    }

    #[test]
    fn without_encryption_there_is_nothing_to_trust() {
        assert_eq!(judge(None, &HashSet::new()), Verdict::Public);
    }

    #[test]
    fn policy_from_the_database() {
        assert_eq!(policy(None), TrustPolicy::Strict);
        assert_eq!(policy(Some("")), TrustPolicy::Strict);
        assert_eq!(policy(Some(&print("AB"))), TrustPolicy::Pinned(print("ab")));
        // Unsettled trust and garbage are strict, not "let everyone in".
        assert_eq!(policy(Some(LEGACY)), TrustPolicy::Strict);
        assert_eq!(policy(Some("something wrong")), TrustPolicy::Strict);
    }

    #[test]
    fn a_fingerprint_is_recognised_by_its_shape() {
        assert!(is_print(&print("0f")));
        assert!(!is_print(LEGACY));
        assert!(!is_print(&"zz".repeat(32)));
        assert!(!is_print(&print("ab")[..62]));
    }
}
