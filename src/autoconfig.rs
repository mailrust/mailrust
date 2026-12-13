// SPDX-License-Identifier: AGPL-3.0-only
//! Automatic detection of mailbox settings.
//!
//! A person knows their address and password. Everything else (server name, port,
//! encryption method, a separate login for sending) they do not know and should
//! not have to: it is the protocol's inner kitchen. So here we look for
//! the settings ourselves and check them with a live connection, not "save and
//! hope".
//!
//! The order of tries goes from the most common to the rare. The very first successful
//! attempt wins: there is no point trying the rest.
//!
//! Each try goes in two steps. First the acquaintance, a handshake without signing in:
//! what certificate the server has. And only if it can be trusted, the second step:
//! signing in with the password. An unknown self-signed certificate stops
//! the search and goes back up as a question to the person: the password is not shown
//! to such a server until the person has answered.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::imap::{ImapConfig, ImapConnection};
use crate::smtp::SmtpConfig;
use crate::store::models::Security;
use crate::trust::{self, Endpoint, Service, Verdict};

/// What we connect.
#[derive(Debug, Clone)]
pub struct Wish {
    pub address: String,
    pub password: String,
    /// The incoming server, if the person named it. If not, we search.
    pub imap: Option<(String, u16)>,
    /// The outgoing server, if named. If not, the same as for incoming.
    pub smtp: Option<(String, u16)>,
}

/// The mailbox settings found.
#[derive(Debug)]
pub struct Found {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: Security,
    /// The pinned certificate fingerprint, if it is self-signed and
    /// the person accepted it. See `trust.rs`.
    pub imap_trust: Option<String>,
    /// What was found on the server: proof that the connection is alive.
    pub folders: usize,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
    pub smtp_trust: Option<String>,
    /// Why sending could not be checked. The mailbox is connected anyway:
    /// it can read mail, and the person is told about sending at once, not
    /// on the first email that fails to leave.
    pub smtp_problem: Option<anyhow::Error>,
}

/// A certificate the person must be asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    pub endpoint: Endpoint,
    pub fingerprint: String,
}

/// How the search ended.
#[derive(Debug)]
pub enum Outcome {
    Found(Found),
    /// A server was found, but its certificate is self-signed and unknown.
    Ask(Vec<Unknown>),
}

/// How long we wait for sign-in on one try.
///
/// A nonexistent server name answers not with a refusal but with silence: DNS thinks,
/// then the connection waits. Without a limit, trying six options hangs
/// for minutes, and the person just sees a frozen form.
const ATTEMPT: Duration = Duration::from_secs(8);

/// The server is named by the person: there is no search, and we can wait longer: dovecot,
/// opening a big mailbox for the first time (hundreds of megabytes of mbox), builds an index,
/// and the folder list arrives after a dozen seconds. With eight seconds such a
/// mailbox would not connect on the first try.
const NAMED_ATTEMPT: Duration = Duration::from_secs(30);

/// The names a mail server most often lives under.
fn candidates(domain: &str) -> Vec<String> {
    vec![
        format!("mail.{domain}"),
        format!("imap.{domain}"),
        domain.to_string(),
    ]
}

/// The encryption method by the incoming port: 143 upgrades on command, the rest
/// (993 and non-standard ones) encrypt from the first byte.
fn imap_security(port: u16) -> Security {
    if port == 143 { Security::Starttls } else { Security::Tls }
}

/// The same for sending: 587 and 25 upgrade on command, 465 from the first byte.
fn smtp_security(port: u16) -> Security {
    if port == 587 || port == 25 { Security::Starttls } else { Security::Tls }
}

/// Where to look for the incoming server.
fn imap_endpoints(wish: &Wish, domain: &str) -> Vec<Endpoint> {
    let point = |host: &str, port: u16| Endpoint {
        service: Service::Imap,
        host: host.to_string(),
        port,
        security: imap_security(port),
    };

    match &wish.imap {
        // Manual settings override the automatic search: if the person filled them in,
        // they have a non-standard server and know better.
        Some((host, port)) => vec![point(host, *port)],
        // First plain IMAPS, then STARTTLS: the first is more widespread and
        // safer by default.
        None => candidates(domain)
            .iter()
            .flat_map(|host| [point(host, 993), point(host, 143)])
            .collect(),
    }
}

/// Where to look for the outgoing server. It almost always lives under the same name.
fn smtp_endpoints(wish: &Wish, imap_host: &str) -> Vec<Endpoint> {
    let point = |host: &str, port: u16| Endpoint {
        service: Service::Smtp,
        host: host.to_string(),
        port,
        security: smtp_security(port),
    };

    match &wish.smtp {
        Some((host, port)) => vec![point(host, *port)],
        None => vec![point(imap_host, 465), point(imap_host, 587)],
    }
}

/// Finds settings by trying options and checks them by connecting.
///
/// Returns the first one that actually let us in. The password is genuinely
/// needed here: a server answering on a port and a server accepting
/// this particular login are different things, and the second is what must be checked.
///
/// `trusted` holds the certificate fingerprints the person already accepted.
pub async fn discover(wish: &Wish, trusted: &HashSet<String>) -> Result<Outcome> {
    let address = wish.address.as_str();
    let Some((_, domain)) = address.split_once('@') else {
        bail!(crate::i18n::told("told_address"));
    };

    let mut last_error = None;
    let mut found = None;

    for endpoint in imap_endpoints(wish, domain) {
        let seen = match trust::observe(&endpoint).await {
            Ok(seen) => seen,
            Err(e) => {
                tracing::debug!("{} did not work: {e:#}", endpoint.address());
                last_error = Some(e);
                continue;
            }
        };

        let verdict = trust::judge(seen.as_ref(), trusted);

        if let Verdict::Ask(fingerprint) = &verdict {
            // The server is there, but there is no reason to trust it yet. Meanwhile we look at
            // sending: asking about both certificates at once is more honest than
            // sending the person around in circles.
            let mut unknown = vec![Unknown { endpoint: endpoint.clone(), fingerprint: fingerprint.clone() }];
            if let Some(more) = unknown_sender(wish, &endpoint.host, trusted).await {
                unknown.push(more);
            }
            return Ok(Outcome::Ask(unknown));
        }

        let config = ImapConfig::new(&endpoint.host, address, &wish.password)
            .with_port(endpoint.port)
            .with_security(endpoint.security)
            .with_trust(verdict.policy());

        let limit = if wish.imap.is_some() { NAMED_ATTEMPT } else { ATTEMPT };
        match tokio::time::timeout(limit, try_connect(&config))
            .await
            .unwrap_or_else(|_| Err(timed_out()))
        {
            Ok(folders) => {
                tracing::info!("settings for {address}: {}", endpoint.address());
                found = Some((endpoint, verdict, folders));
                break;
            }
            Err(e) => {
                tracing::debug!("{} refused sign-in: {e:#}", endpoint.address());
                last_error = Some(e);
            }
        }
    }

    let Some((imap, imap_verdict, folders)) = found else {
        return match last_error {
            Some(e) => Err(e.context(format!("cannot find settings for {address}"))),
            None => bail!("cannot find settings for {address}"),
        };
    };

    // Sending. The first server that answers is ours; if none answered,
    // we record the most common setup and say honestly that it was not checked.
    let senders = smtp_endpoints(wish, &imap.host);
    let mut smtp = senders[0].clone();
    let mut smtp_trust = None;
    let mut smtp_problem = None;

    for endpoint in senders {
        match trust::observe(&endpoint).await {
            Ok(seen) => {
                let verdict = trust::judge(seen.as_ref(), trusted);
                if let Verdict::Ask(fingerprint) = verdict {
                    return Ok(Outcome::Ask(vec![Unknown { endpoint, fingerprint }]));
                }

                let config = SmtpConfig {
                    host: endpoint.host.clone(),
                    port: endpoint.port,
                    security: endpoint.security,
                    user: address.to_string(),
                    password: wish.password.clone(),
                    trust: verdict.policy(),
                    bearer: false,
                };
                smtp_problem = crate::smtp::check(&config).await.err();
                smtp_trust = verdict.stored();
                smtp = endpoint;
                break;
            }
            Err(e) => {
                tracing::debug!("SMTP {} does not respond: {e:#}", endpoint.address());
                smtp_problem = Some(e);
            }
        }
    }

    if let Some(e) = &smtp_problem {
        tracing::info!("{address}: SMTP {} not checked: {e:#}", smtp.address());
    }

    Ok(Outcome::Found(Found {
        imap_host: imap.host,
        imap_port: imap.port,
        imap_security: imap.security,
        imap_trust: imap_verdict.stored(),
        folders,
        smtp_host: smtp.host,
        smtp_port: smtp.port,
        smtp_security: smtp.security,
        smtp_trust,
        smtp_problem,
    }))
}

/// An unknown certificate of the outgoing server, if there is one and it differs from
/// the one already seen on incoming.
async fn unknown_sender(wish: &Wish, imap_host: &str, trusted: &HashSet<String>) -> Option<Unknown> {
    for endpoint in smtp_endpoints(wish, imap_host) {
        let Ok(seen) = trust::observe(&endpoint).await else {
            continue;
        };
        return match trust::judge(seen.as_ref(), trusted) {
            Verdict::Ask(fingerprint) => Some(Unknown { endpoint, fingerprint }),
            _ => None,
        };
    }
    None
}

fn timed_out() -> anyhow::Error {
    anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))
}

/// Checks one combination: connect, sign in, look at the folders.
pub async fn try_connect(config: &ImapConfig) -> Result<usize> {
    let mut conn = ImapConnection::connect(config).await?;
    let folders = conn.list_folders().await?.len();
    conn.logout().await.ok();
    Ok(folders)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wish(imap: Option<(&str, u16)>, smtp: Option<(&str, u16)>) -> Wish {
        Wish {
            address: "derek@example.com".into(),
            password: "secret".into(),
            imap: imap.map(|(host, port)| (host.to_string(), port)),
            smtp: smtp.map(|(host, port)| (host.to_string(), port)),
        }
    }

    fn brief(points: &[Endpoint]) -> Vec<String> {
        points
            .iter()
            .map(|p| format!("{} {}", p.address(), p.security.as_str()))
            .collect()
    }

    #[test]
    fn without_hints_common_names_and_both_ports_are_tried() {
        assert_eq!(
            brief(&imap_endpoints(&wish(None, None), "example.com")),
            [
                "mail.example.com:993 tls",
                "mail.example.com:143 starttls",
                "imap.example.com:993 tls",
                "imap.example.com:143 starttls",
                "example.com:993 tls",
                "example.com:143 starttls",
            ]
        );
    }

    #[test]
    fn manual_settings_override_the_search() {
        assert_eq!(
            brief(&imap_endpoints(&wish(Some(("mx.host.net", 143)), None), "example.com")),
            ["mx.host.net:143 starttls"]
        );
    }

    #[test]
    fn sending_is_looked_for_under_the_same_name_and_encryption_is_chosen_by_port() {
        assert_eq!(
            brief(&smtp_endpoints(&wish(None, None), "mail.example.com")),
            ["mail.example.com:465 tls", "mail.example.com:587 starttls"]
        );
        // Earlier any sending port was considered encrypted from the first byte,
        // and a mailbox sending through 587 was connected with broken sending.
        assert_eq!(
            brief(&smtp_endpoints(&wish(None, Some(("smtp.host.net", 587))), "mail.example.com")),
            ["smtp.host.net:587 starttls"]
        );
    }
}
