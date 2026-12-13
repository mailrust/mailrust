// SPDX-License-Identifier: AGPL-3.0-only
//! Checking an address before the first email.
//!
//! An email to a non-existent address does not just vanish: it bounces, and
//! mail services count every such bounce against the sender.
//! A dozen bounces per hundred emails, and the domain is seen as a mass mailer
//! that does not know whom it writes to. So bad addresses are dropped in advance.
//!
//! What is checked is what can be learned without bothering anyone: the address's shape,
//! a known typo in a mail service's name, a disposable mailbox, whether the
//! domain has mail at all. What is deliberately not here is "knocking on
//! the recipient's server and asking whether such a mailbox exists". Paid
//! checkers do that, and their addresses end up on blocklists for it: the knocking
//! would come from our own server. Besides, half of the servers answer
//! "exists" for any address.

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// What was found out about an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Fine to write to.
    Good,
    /// Does not look like an address.
    Shape,
    /// A typo in a mail service's name; inside, what it should be.
    Typo(String),
    /// A disposable mailbox: created for ten minutes and never read.
    Disposable,
    /// The domain has no mail: the email will bounce.
    NoMail,
}

impl Verdict {
    /// The reason to record on the prospect: see the `outreach_why_*` words.
    pub fn why(&self) -> &'static str {
        match self {
            Self::Good => "",
            Self::Shape => "bad_address",
            Self::Typo(_) => "typo",
            Self::Disposable => "disposable",
            Self::NoMail => "no_mail",
        }
    }
}

/// A check by the address itself, without the network.
pub fn shape(email: &str) -> Verdict {
    let email = email.trim().to_lowercase();
    let Some((local, host)) = email.rsplit_once('@') else {
        return Verdict::Shape;
    };

    let local_ok = !local.is_empty()
        && local.len() <= 64
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local.chars().all(|c| c.is_alphanumeric() || "!#$%&'*+/=?^_`{|}~.-".contains(c));

    let labels: Vec<&str> = host.split('.').collect();
    let host_ok = labels.len() >= 2
        && host.len() <= 253
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
        // The zone is letters (or `xn--…` for non-Latin domains), not digits:
        // `user@192.168.0.1` is not an address anyone writes emails to.
        && labels.last().is_some_and(|zone| zone.len() >= 2 && !zone.chars().all(|c| c.is_ascii_digit()));

    if !local_ok || !host_ok {
        return Verdict::Shape;
    }

    if let Some(right) = typo_of(host) {
        return Verdict::Typo(format!("{local}@{right}"));
    }
    if DISPOSABLE.contains(&host) {
        return Verdict::Disposable;
    }
    Verdict::Good
}

/// Known typos in mail service names: on the left how people type them, on the right
/// how it should be. Only what is never a real domain.
const TYPOS: &[(&str, &str)] = &[
    ("gmial.com", "gmail.com"),
    ("gmai.com", "gmail.com"),
    ("gamil.com", "gmail.com"),
    ("gnail.com", "gmail.com"),
    ("gmal.com", "gmail.com"),
    ("gmaill.com", "gmail.com"),
    ("gmail.co", "gmail.com"),
    ("gmail.cm", "gmail.com"),
    ("gmail.ru", "gmail.com"),
    ("googlemail.co", "googlemail.com"),
    ("yahooo.com", "yahoo.com"),
    ("yaho.com", "yahoo.com"),
    ("yhoo.com", "yahoo.com"),
    ("hotmial.com", "hotmail.com"),
    ("hotmal.com", "hotmail.com"),
    ("hotmai.com", "hotmail.com"),
    ("outlok.com", "outlook.com"),
    ("outloo.com", "outlook.com"),
    ("iclod.com", "icloud.com"),
    ("icoud.com", "icloud.com"),
    ("yandx.ru", "yandex.ru"),
    ("yande.ru", "yandex.ru"),
    ("yanex.ru", "yandex.ru"),
    ("yandex.r", "yandex.ru"),
    ("mai.ru", "mail.ru"),
    ("maill.ru", "mail.ru"),
    ("mail.r", "mail.ru"),
    ("mial.ru", "mail.ru"),
    ("rambler.r", "rambler.ru"),
    ("protonmai.com", "protonmail.com"),
];

/// Swapped letters in the most common zone.
const ZONE_TYPOS: &[(&str, &str)] = &[
    (".con", ".com"),
    (".cmo", ".com"),
    (".ocm", ".com"),
    (".comm", ".com"),
    (".coom", ".com"),
    (".vom", ".com"),
    (".xom", ".com"),
    (".rru", ".ru"),
    (".nett", ".net"),
    (".orgg", ".org"),
];

fn typo_of(host: &str) -> Option<String> {
    if let Some((_, right)) = TYPOS.iter().find(|(wrong, _)| *wrong == host) {
        return Some(right.to_string());
    }
    ZONE_TYPOS
        .iter()
        .find(|(wrong, _)| host.ends_with(wrong))
        .map(|(wrong, right)| format!("{}{right}", &host[..host.len() - wrong.len()]))
}

/// The most common disposable mailbox services. The list is not complete and never
/// will be: there are thousands of such services. It catches what actually turns up.
const DISPOSABLE: &[&str] = &[
    "mailinator.com",
    "guerrillamail.com",
    "guerrillamail.net",
    "guerrillamail.org",
    "sharklasers.com",
    "grr.la",
    "10minutemail.com",
    "10minutemail.net",
    "tempmail.com",
    "temp-mail.org",
    "temp-mail.io",
    "tempmail.net",
    "tempmailo.com",
    "tempr.email",
    "tmpmail.org",
    "tmpmail.net",
    "yopmail.com",
    "yopmail.fr",
    "trashmail.com",
    "trashmail.net",
    "getnada.com",
    "nada.email",
    "dispostable.com",
    "maildrop.cc",
    "throwawaymail.com",
    "fakeinbox.com",
    "mintemail.com",
    "mohmal.com",
    "emailondeck.com",
    "moakt.com",
    "mytemp.email",
    "1secmail.com",
    "1secmail.net",
    "1secmail.org",
    "mailnesia.com",
    "spamgourmet.com",
    "getairmail.com",
    "burnermail.io",
    "inboxkitten.com",
    "mail.tm",
    "dropmail.me",
    "spam4.me",
    "tempinbox.com",
    "discard.email",
];

/// How long an answer about a domain is kept. A domain's mail does not appear or
/// vanish within an hour, and one domain may have hundreds of prospects.
const CACHE_TTL: u64 = 3600;

fn cache() -> &'static Mutex<HashMap<String, (u64, bool)>> {
    static CELL: OnceLock<Mutex<HashMap<String, (u64, bool)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether the domain accepts mail. `None` means it could not be found out: the network, the name server,
/// or no `dig` at all. Not knowing is no verdict: such an address is written to.
///
/// Goes to the network and waits: call it from a thread for blocking work.
pub fn accepts_mail(domain: &str) -> Option<bool> {
    let domain = domain.trim().trim_end_matches('.').to_lowercase();
    if domain.is_empty() {
        return Some(false);
    }

    if let Ok(known) = cache().lock() {
        if let Some((at, answer)) = known.get(&domain) {
            if seconds_now().saturating_sub(*at) < CACHE_TTL {
                return Some(*answer);
            }
        }
    }

    let out = Command::new("dig")
        .args(["+short", "+time=3", "+tries=2", "MX", &domain])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // A `dig` failure prints a line with two semicolons, and that is not
    // "no records" but "no answer".
    if !out.status.success() || text.contains(";;") {
        return None;
    }

    let answer = read_mx(&text);
    if let Ok(mut known) = cache().lock() {
        known.insert(domain, (seconds_now(), answer));
    }
    Some(answer)
}

/// Whether the answer has a server that accepts mail.
///
/// A domain without an MX record is treated as mute. By the letter of the standard, mail then goes
/// to the address of the site itself, but in practice almost nobody expects mail there, and
/// a bounce is certain. The `0 .` record means the domain itself declared it takes no mail.
fn read_mx(answer: &str) -> bool {
    let hosts: Vec<&str> = answer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().last())
        .collect();
    !hosts.is_empty() && hosts.iter().any(|host| *host != ".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_shape_is_checked_without_the_network() {
        assert_eq!(shape("olga@partner.test"), Verdict::Good);
        assert_eq!(shape("  Olga.V+news@Partner-Firm.co.uk "), Verdict::Good);
        // Internationalised domains are addresses too.
        assert_eq!(shape("инфо@пример.рф"), Verdict::Good);

        for bad in ["", "olga", "olga@", "@partner.test", "olga@partner", "ol ga@partner.test",
                    "olga@@partner.test", "olga@partner..test", ".olga@partner.test", "olga@-partner.test",
                    "olga@192.168.0.1"] {
            assert_eq!(shape(bad), Verdict::Shape, "{bad}");
        }
    }

    #[test]
    fn a_typo_in_a_service_name_is_named_with_its_fix() {
        assert_eq!(shape("vasya@gmial.com"), Verdict::Typo("vasya@gmail.com".into()));
        assert_eq!(shape("vasya@yandx.ru"), Verdict::Typo("vasya@yandex.ru".into()));
        // A swapped zone, for any domain.
        assert_eq!(shape("info@firma.con"), Verdict::Typo("info@firma.com".into()));
        // Real domains are not taken for a typo.
        assert_eq!(shape("vasya@gmail.com"), Verdict::Good);
        assert_eq!(shape("info@falcon.com"), Verdict::Good);
    }

    #[test]
    fn a_disposable_mailbox_is_seen_by_its_domain() {
        assert_eq!(shape("x@mailinator.com"), Verdict::Disposable);
        assert_eq!(shape("x@yopmail.com"), Verdict::Disposable);
    }

    #[test]
    fn the_answer_about_a_domains_mail_reads_correctly() {
        assert!(read_mx("10 mx1.partner.test.\n20 mx2.partner.test.\n"));
        // No records means no mail.
        assert!(!read_mx(""));
        assert!(!read_mx("\n"));
        // The domain itself declared it takes no mail.
        assert!(!read_mx("0 .\n"));
    }
}
