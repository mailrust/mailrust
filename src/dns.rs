// SPDX-License-Identifier: AGPL-3.0-only
//! Checking a domain's mail records: SPF, DKIM, DMARC.
//!
//! This is the first thing to look at before any sending outside. A domain without
//! SPF and DMARC goes to spam almost guaranteed, and no warm-up will fix
//! it: warm-up treats reputation, while here the recipient's mail
//! server cannot even check whether these emails are ours.
//!
//! We use the system `dig`: pulling our own resolver into the project for three queries
//! makes no sense, and `dig` exists on any server that runs mail.

use std::process::Command;

use anyhow::Result;

/// What the domain has.
#[derive(Debug, Clone, Default)]
pub struct DomainCheck {
    pub domain: String,
    /// The SPF record: who may send emails on behalf of the domain.
    pub spf: Option<String>,
    /// The DMARC policy: what the recipient should do if the checks fail.
    pub dmarc: Option<String>,
    /// The DKIM key found: looked up by the usual selector names.
    pub dkim_selector: Option<String>,
    /// Where the domain's mail is delivered.
    pub mx: Vec<String>,
}

impl DomainCheck {
    /// Whether the domain is ready for sending outside.
    ///
    /// Three required conditions. DKIM is required here too: without a signature
    /// an email cannot be told from a forgery, and mail systems know it.
    pub fn ready(&self) -> bool {
        self.spf.is_some() && self.dmarc.is_some() && self.dkim_selector.is_some()
    }

    /// What is missing, as a list to show the person.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut gaps = Vec::new();
        if self.mx.is_empty() {
            gaps.push("MX");
        }
        if self.spf.is_none() {
            gaps.push("SPF");
        }
        if self.dkim_selector.is_none() {
            gaps.push("DKIM");
        }
        if self.dmarc.is_none() {
            gaps.push("DMARC");
        }
        gaps
    }

    /// Whether the DMARC policy is soft.
    ///
    /// `p=none` means "do nothing": the record exists, but it is of no
    /// use. Worth showing separately: the domain looks configured but
    /// is not protected.
    pub fn dmarc_is_none(&self) -> bool {
        self.dmarc
            .as_deref()
            .map(|v| v.replace(' ', "").contains("p=none"))
            .unwrap_or(false)
    }
}

/// The DKIM selectors set most often.
///
/// Trying them is the only way: the selector name cannot be learned from DNS, it
/// is known only to whoever signs the emails. The list covers the mail
/// panels hosts are set up with.
pub(crate) const SELECTORS: [&str; 9] = [
    "default", "mail", "dkim", "selector1", "selector2", "s1", "s2", "google", "k1",
];

fn dig(args: &[&str]) -> Option<String> {
    let out = Command::new("dig").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// How long a DNS answer is kept.
///
/// A domain's records change once a year, while the settings page is opened
/// often: without a cache every view of it cost four queries per mailbox and
/// a noticeable delay.
const CACHE_TTL: u64 = 600;

type Cache = std::sync::Mutex<std::collections::HashMap<String, (u64, DomainCheck)>>;

fn cache() -> &'static Cache {
    use std::sync::OnceLock;
    static CELL: OnceLock<Cache> = OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn domain_part(raw: &str) -> String {
    // A whole address may be passed too: the domain in it is what follows the at sign.
    crate::store::outreach::clean_domain(raw.rsplit('@').next().unwrap_or(raw))
}

/// A domain's records, if already known, without a single query.
///
/// The settings page shows the records of all mailboxes at once. Asking
/// DNS for them on every view would mean starting a dozen `dig` per mailbox and
/// holding the page until the last one answers: with forty-five mailboxes
/// that is half a minute of an empty screen. Here the page takes what is already there,
/// and what is missing is fetched in the background for the next view.
pub fn peek(domain: &str) -> Option<DomainCheck> {
    let domain = domain_part(domain);
    if domain.is_empty() {
        return None;
    }

    let known = cache().lock().ok().and_then(|map| map.get(&domain).cloned());

    let fresh = known
        .as_ref()
        .is_some_and(|(at, _)| seconds_now().saturating_sub(*at) < CACHE_TTL);
    if !fresh {
        refresh_in_background(domain);
    }

    // A stale answer is better than none: a domain's records change once a
    // year, and fresh ones are on the way.
    known.map(|(_, found)| found)
}

/// Domains already being fetched: a second request the same way is not needed.
fn in_flight() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    use std::sync::OnceLock;
    static CELL: OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

fn refresh_in_background(domain: String) {
    let Ok(mut busy) = in_flight().lock() else { return };
    if !busy.insert(domain.clone()) {
        return;
    }
    drop(busy);

    // `dig` is someone else's process and a network wait: it belongs in a thread for
    // blocking work, not among request handlers.
    let job = move || {
        if let Err(e) = lookup(&domain) {
            tracing::debug!("DNS records of {domain} not collected: {e:#}");
        }
        if let Ok(mut busy) = in_flight().lock() {
            busy.remove(&domain);
        }
    };

    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(job);
        }
        // Outside the runtime (in tests) we go directly.
        Err(_) => job(),
    }
}

/// A domain's records right now, bypassing what is remembered. Goes to the network and waits:
/// call it from a thread for blocking work.
pub fn check_now(domain: &str) -> DomainCheck {
    let domain = domain_part(domain);
    lookup(&domain).unwrap_or_else(|_| DomainCheck { domain, ..Default::default() })
}

/// Goes to DNS and remembers the answer.
fn lookup(domain: &str) -> Result<DomainCheck> {
    let domain = domain.to_string();
    anyhow::ensure!(!domain.is_empty(), "empty domain");

    let mut result = DomainCheck {
        domain: domain.clone(),
        ..Default::default()
    };

    result.mx = dig(&["+short", "MX", &domain])
        .map(|out| out.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default();

    // SPF lies among the domain's TXT records, and it is not alone there.
    result.spf = dig(&["+short", "TXT", &domain]).and_then(|out| {
        out.lines()
            .map(|line| line.trim_matches('"').to_string())
            .find(|line| line.to_lowercase().starts_with("v=spf1"))
    });

    result.dmarc = dig(&["+short", "TXT", &format!("_dmarc.{domain}")]).and_then(|out| {
        out.lines()
            .map(|line| line.trim_matches('"').to_string())
            .find(|line| line.to_lowercase().starts_with("v=dmarc1"))
    });

    for selector in SELECTORS {
        let name = format!("{selector}._domainkey.{domain}");
        if let Some(out) = dig(&["+short", "TXT", &name]) {
            if out.to_lowercase().contains("p=") {
                result.dkim_selector = Some(selector.to_string());
                break;
            }
        }
    }

    if let Ok(mut map) = cache().lock() {
        map.insert(domain.clone(), (seconds_now(), result.clone()));
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_a_domain_ready_only_with_the_full_set() {
        let mut check = DomainCheck {
            domain: "fornax.org".into(),
            mx: vec!["10 mail.fornax.org.".into()],
            ..Default::default()
        };
        assert!(!check.ready());
        assert!(check.missing().contains(&"SPF"));

        check.spf = Some("v=spf1 mx -all".into());
        check.dkim_selector = Some("default".into());
        check.dmarc = Some("v=DMARC1; p=reject".into());
        assert!(check.ready());
        assert!(check.missing().is_empty());
        assert!(!check.dmarc_is_none());
    }

    #[test]
    fn a_soft_policy_shows_separately() {
        let check = DomainCheck {
            dmarc: Some("v=DMARC1; p=none; rua=mailto:a@b.c".into()),
            ..Default::default()
        };
        assert!(check.dmarc_is_none());
    }
}
